//! Calls: stored rows, rendering to the contract's `Call`, and the side effects a state change
//! produces (events, media commands, pushes), written with the change or sent right after it.

pub mod api;
pub mod engine;
pub mod handoff;

use std::collections::{HashMap, HashSet};

use ring_proto::internal::{RosterMember, ToMedia};
use ring_proto::{
    Account, AccountKind, Call, CallState, DeviceRef, Direction, EndReason, Event, Invitation,
    InvitationState, Participant, ParticipantState, RecordingStatus, RecordingSummary,
    RepresentativeInfo, RepresentativeStatus, RingingStoppedReason, TranscriptEntry, Voicemail,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::FromRow;

use crate::accounts;
use crate::app::AppState;
use crate::db::{Conn, Result, Tx, exec, maybe, rows};
use crate::error::{ApiError, ApiResult};
use crate::events;
use crate::realtime::frame;
use crate::sessions;
use crate::timers::{self, Job};
use crate::util::{opt_time, time};

pub fn enum_from<T: DeserializeOwned>(s: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(s.to_string())).ok()
}

pub fn enum_str<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

#[derive(Clone, Debug)]
pub struct CallRow {
    pub ringid: String,
    pub state: CallState,
    pub created_by: String,
    pub created_at: i64,
    pub answered_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub end_reason: Option<EndReason>,
    pub voicemail_id: Option<String>,
    pub voicemail_reason: Option<String>,
    pub decline_reason: Option<String>,
    pub recording_status: RecordingStatus,
    pub recording_duration_ms: Option<i64>,
    pub recording_key: Option<String>,
    pub video: bool,
}

#[derive(Clone, Debug)]
pub struct ParticipantRow {
    pub account_uuid: String,
    pub state: ParticipantState,
    /// Somebody on the call took them off it, and they have not been on it since.
    pub removed: bool,
    pub joined_at: i64,
    pub left_at: Option<i64>,
    pub invited_by: Option<String>,
    pub device_id: Option<String>,
    pub media_identity: Option<String>,
    pub rep_status: Option<RepresentativeStatus>,
    pub rep_voice: Option<String>,
    pub rep_context: Option<String>,
    pub rep_start: Option<String>,
    pub ting_seq: i64,
}

impl ParticipantRow {
    pub fn joined(&self) -> bool {
        self.state == ParticipantState::Joined
    }
}

#[derive(Clone, Debug)]
pub struct InvitationRow {
    pub invitation_id: String,
    pub ringid: String,
    pub from_uuid: String,
    pub to_uuid: String,
    pub state: InvitationState,
    pub reason: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    pub answered_at: Option<i64>,
    pub silenced: bool,
    pub call_uuid: String,
    /// From someone the invitee blocked: it rings none of the invitee's devices, and the invitee
    /// never sees it or the call through it. To everyone else it looks like any other invitation.
    pub hidden: bool,
}

/// A call with everything needed to render or change it.
#[derive(Clone, Debug)]
pub struct CallData {
    pub call: CallRow,
    pub participants: Vec<ParticipantRow>,
    pub invitations: Vec<InvitationRow>,
    pub accounts: HashMap<String, Account>,
    /// Accounts on this call that have since deleted their Ring account. Their rows stay so the
    /// others see the call unchanged, but the call is no longer theirs, even if they sign in to
    /// Ring again.
    pub departed: HashSet<String>,
    /// The devices the participants are on.
    pub devices: HashMap<String, DeviceRef>,
}

impl CallData {
    pub fn participant(&self, uuid: &str) -> Option<&ParticipantRow> {
        self.participants.iter().find(|p| p.account_uuid == uuid)
    }

    pub fn joined(&self) -> impl Iterator<Item = &ParticipantRow> {
        self.participants.iter().filter(|p| p.joined())
    }

    pub fn ringing(&self) -> impl Iterator<Item = &InvitationRow> {
        self.invitations
            .iter()
            .filter(|i| i.state == InvitationState::Ringing)
    }

    pub fn account(&self, uuid: &str) -> Account {
        self.accounts
            .get(uuid)
            .cloned()
            .unwrap_or_else(|| accounts::placeholder(uuid))
    }

    pub fn is_silicon(&self, uuid: &str) -> bool {
        self.account(uuid).kind == AccountKind::Silicon
    }

    /// Everyone who should hear about changes: participants (any state), invitees and the creator.
    pub fn audience(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let all = std::iter::once(self.call.created_by.as_str())
            .chain(self.participants.iter().map(|p| p.account_uuid.as_str()))
            .chain(self.visible_invitations().map(|i| i.to_uuid.as_str()));
        for uuid in all {
            if !self.departed.contains(uuid) && seen.insert(uuid) {
                out.push(uuid.to_string());
            }
        }
        out
    }

    pub fn can_view(&self, uuid: &str) -> bool {
        !self.departed.contains(uuid)
            && (self.call.created_by == uuid
                || self.participant(uuid).is_some()
                || self.visible_invitations().any(|i| i.to_uuid == uuid))
    }

    /// Invitations their invitee sees (all but those from someone the invitee blocked).
    pub fn visible_invitations(&self) -> impl DoubleEndedIterator<Item = &InvitationRow> + Clone {
        self.invitations.iter().filter(|i| !i.hidden)
    }

    /// The newest invitation to `uuid` that it sees.
    pub fn newest_invitation(&self, uuid: &str) -> Option<&InvitationRow> {
        self.visible_invitations().rfind(|i| i.to_uuid == uuid)
    }

    /// Whether somebody who is not on the call may come in without being rung (again): their ring was
    /// missed or declined, or they were on the call and left. Not when they were removed, or their
    /// ring was taken back, and nobody has called them since.
    pub fn may_come_in(&self, uuid: &str) -> bool {
        let newest = self.newest_invitation(uuid);
        let taken_back = |i: &InvitationRow| i.state == InvitationState::Cancelled;
        match self.participant(uuid) {
            Some(p) => {
                match newest.filter(|i| p.left_at.is_some_and(|left| i.created_at >= left)) {
                    Some(since) => !taken_back(since),
                    None => !p.removed,
                }
            }
            None => newest.is_some_and(|i| !taken_back(i)),
        }
    }

    /// True when `uuid` was ever on the call (and the call is still its own).
    pub fn joined_ever(&self, uuid: &str) -> bool {
        !self.departed.contains(uuid) && self.participant(uuid).is_some()
    }

    pub fn roster(&self) -> Vec<RosterMember> {
        self.joined()
            .map(|p| {
                let account = self.account(&p.account_uuid);
                let identity = if account.kind == AccountKind::Silicon {
                    Some(crate::livekit::representative_identity(&account.uuid))
                } else {
                    p.media_identity.clone()
                };
                RosterMember {
                    uuid: account.uuid,
                    id: account.id,
                    display_name: account.display_name,
                    kind: account.kind,
                    identity,
                }
            })
            .collect()
    }

    /// A direct call has exactly one invitation: the callee of `POST /v1/calls`.
    pub fn is_direct(&self) -> bool {
        self.invitations.len() == 1
    }
}

#[derive(FromRow)]
struct StoredCall {
    ringid: String,
    state: String,
    created_by: String,
    created_at: i64,
    answered_at: Option<i64>,
    ended_at: Option<i64>,
    end_reason: Option<String>,
    voicemail_id: Option<String>,
    voicemail_reason: Option<String>,
    decline_reason: Option<String>,
    recording_status: String,
    recording_duration_ms: Option<i64>,
    recording_key: Option<String>,
    video: bool,
}

impl From<StoredCall> for CallRow {
    fn from(r: StoredCall) -> CallRow {
        CallRow {
            ringid: r.ringid,
            state: CallState::parse(&r.state).unwrap_or(CallState::Ended),
            created_by: r.created_by,
            created_at: r.created_at,
            answered_at: r.answered_at,
            ended_at: r.ended_at,
            end_reason: r.end_reason.as_deref().and_then(enum_from),
            voicemail_id: r.voicemail_id,
            voicemail_reason: r.voicemail_reason,
            decline_reason: r.decline_reason,
            recording_status: enum_from(&r.recording_status).unwrap_or(RecordingStatus::None),
            recording_duration_ms: r.recording_duration_ms,
            recording_key: r.recording_key,
            video: r.video,
        }
    }
}

#[derive(FromRow)]
struct StoredParticipant {
    ringid: String,
    account_uuid: String,
    state: String,
    removed: bool,
    joined_at: i64,
    left_at: Option<i64>,
    invited_by: Option<String>,
    device_id: Option<String>,
    media_identity: Option<String>,
    rep_status: Option<String>,
    rep_voice: Option<String>,
    rep_context: Option<String>,
    rep_start: Option<String>,
    ting_seq: i64,
}

impl From<StoredParticipant> for ParticipantRow {
    fn from(r: StoredParticipant) -> ParticipantRow {
        ParticipantRow {
            account_uuid: r.account_uuid,
            state: if r.state == "joined" {
                ParticipantState::Joined
            } else {
                ParticipantState::Left
            },
            removed: r.removed && r.state != "joined",
            joined_at: r.joined_at,
            left_at: r.left_at,
            invited_by: r.invited_by,
            device_id: r.device_id,
            media_identity: r.media_identity,
            rep_status: r.rep_status.as_deref().and_then(enum_from),
            rep_voice: r.rep_voice,
            rep_context: r.rep_context,
            rep_start: r.rep_start,
            ting_seq: r.ting_seq,
        }
    }
}

#[derive(FromRow)]
struct StoredInvitation {
    invitation_id: String,
    ringid: String,
    from_uuid: String,
    to_uuid: String,
    state: String,
    reason: Option<String>,
    created_at: i64,
    expires_at: i64,
    answered_at: Option<i64>,
    silenced: bool,
    call_uuid: String,
    hidden: bool,
}

impl From<StoredInvitation> for InvitationRow {
    fn from(r: StoredInvitation) -> InvitationRow {
        InvitationRow {
            invitation_id: r.invitation_id,
            ringid: r.ringid,
            from_uuid: r.from_uuid,
            to_uuid: r.to_uuid,
            state: enum_from(&r.state).unwrap_or(InvitationState::Cancelled),
            reason: r.reason,
            created_at: r.created_at,
            expires_at: r.expires_at,
            answered_at: r.answered_at,
            silenced: r.silenced,
            call_uuid: r.call_uuid,
            hidden: r.hidden,
        }
    }
}

/// Locks a call until the transaction ends and returns it as it is now. Every change to a call
/// starts with this, so nothing it decides on can change under it, on any copy.
pub async fn lock(tx: &mut Tx, ringid: &str) -> Result<Option<CallData>> {
    let found: Option<i32> = maybe!(
        tx,
        "SELECT 1 FROM calls WHERE ringid = $1 FOR UPDATE",
        ringid
    )?;
    if found.is_none() {
        return Ok(None);
    }
    load(tx, ringid).await
}

pub async fn load(conn: &mut Conn, ringid: &str) -> Result<Option<CallData>> {
    Ok(load_many(conn, &[ringid]).await?.pop())
}

/// Several calls with a fixed number of queries, in the order asked for; unknown ones are left out.
pub async fn load_many(conn: &mut Conn, ringids: &[&str]) -> Result<Vec<CallData>> {
    if ringids.is_empty() {
        return Ok(vec![]);
    }
    let calls: Vec<StoredCall> = rows!(
        conn,
        "SELECT ringid, state, created_by, created_at, answered_at, ended_at, end_reason, voicemail_id, voicemail_reason,
           decline_reason, recording_status, recording_duration_ms, recording_key, video FROM calls WHERE ringid = ANY($1)",
        ringids
    )?;
    if calls.is_empty() {
        return Ok(vec![]);
    }
    let participants: Vec<StoredParticipant> = rows!(
        conn,
        "SELECT ringid, account_uuid, state, removed, joined_at, left_at, invited_by, device_id, media_identity, rep_status, rep_voice,
           rep_context, rep_start, ting_seq FROM participants WHERE ringid = ANY($1) ORDER BY joined_at, account_uuid",
        ringids
    )?;
    let invitations: Vec<StoredInvitation> = rows!(
        conn,
        "SELECT invitation_id, ringid, from_uuid, to_uuid, state, reason, created_at, expires_at, answered_at, silenced,
           call_uuid, hidden FROM invitations WHERE ringid = ANY($1) ORDER BY created_at, invitation_id",
        ringids
    )?;
    let uuids: Vec<&str> =
        calls
            .iter()
            .map(|c| c.created_by.as_str())
            .chain(participants.iter().flat_map(|p| {
                std::iter::once(p.account_uuid.as_str()).chain(p.invited_by.as_deref())
            }))
            .chain(
                invitations
                    .iter()
                    .flat_map(|i| [i.from_uuid.as_str(), i.to_uuid.as_str()]),
            )
            .collect();
    let accounts = accounts::load_with_deletion(conn, &uuids).await?;
    let on: Vec<&str> = participants
        .iter()
        .filter_map(|p| p.device_id.as_deref())
        .collect();
    let devices = sessions::device_refs(conn, &on).await?;

    let mut by_ring: HashMap<String, CallData> = calls
        .into_iter()
        .map(|call| {
            let data = CallData {
                call: call.into(),
                participants: vec![],
                invitations: vec![],
                accounts: HashMap::new(),
                departed: HashSet::new(),
                devices: HashMap::new(),
            };
            (data.call.ringid.clone(), data)
        })
        .collect();
    for p in participants {
        if let Some(data) = by_ring.get_mut(&p.ringid) {
            data.participants.push(p.into());
        }
    }
    for i in invitations {
        if let Some(data) = by_ring.get_mut(&i.ringid) {
            data.invitations.push(i.into());
        }
    }
    for data in by_ring.values_mut() {
        let on_it: HashSet<&str> = std::iter::once(data.call.created_by.as_str())
            .chain(data.participants.iter().flat_map(|p| {
                std::iter::once(p.account_uuid.as_str()).chain(p.invited_by.as_deref())
            }))
            .chain(
                data.invitations
                    .iter()
                    .flat_map(|i| [i.from_uuid.as_str(), i.to_uuid.as_str()]),
            )
            .collect();
        for uuid in on_it {
            let (account, deleted_at) = match accounts.get(uuid) {
                Some((account, deleted_at)) => (account.clone(), *deleted_at),
                None => (accounts::placeholder(uuid), None),
            };
            if deleted_at.is_some_and(|at| at > data.call.created_at) {
                data.departed.insert(uuid.to_string());
            }
            data.accounts.insert(uuid.to_string(), account);
        }
        for device_id in data
            .participants
            .iter()
            .filter_map(|p| p.device_id.as_ref())
        {
            if let Some(device) = devices.get(device_id) {
                data.devices.insert(device_id.clone(), device.clone());
            }
        }
    }
    Ok(ringids
        .iter()
        .filter_map(|ringid| by_ring.remove(*ringid))
        .collect())
}

pub fn render_invitation(data: &CallData, inv: &InvitationRow) -> Invitation {
    Invitation {
        invitation_id: inv.invitation_id.clone(),
        ringid: inv.ringid.clone(),
        from: data.account(&inv.from_uuid),
        to: data.account(&inv.to_uuid),
        state: inv.state,
        reason: inv.reason.clone(),
        created_at: time(inv.created_at),
        expires_at: time(inv.expires_at),
        answered_at: opt_time(inv.answered_at),
        silenced: inv.silenced,
        call_uuid: inv.call_uuid.clone(),
    }
}

/// A device as named on a call (participants, `call.handoff`).
pub async fn device_ref(conn: &mut Conn, device_id: &str) -> Result<DeviceRef> {
    let mut found = sessions::device_refs(conn, &[device_id]).await?;
    Ok(found
        .remove(device_id)
        .unwrap_or_else(|| unknown_device(device_id)))
}

fn unknown_device(device_id: &str) -> DeviceRef {
    DeviceRef {
        device_id: device_id.to_string(),
        name: None,
        platform: None,
        app: None,
    }
}

/// Renders the call as seen by `viewer`. Only `direction` depends on the viewer, and invitations
/// to the viewer from someone it blocked are left out.
pub fn render(data: &CallData, viewer: &str) -> Call {
    view(render_all(data), data, viewer)
}

/// True when the call has an invitation `viewer` must not see (from someone it blocked).
fn hides_from(data: &CallData, viewer: &str) -> bool {
    data.invitations
        .iter()
        .any(|i| i.hidden && i.to_uuid == viewer)
}

/// A call rendered by `render_all` as `viewer` sees it: its own direction, and without the
/// invitations to it from someone it blocked. Everyone else still sees those invitations.
fn view(mut call: Call, data: &CallData, viewer: &str) -> Call {
    call.direction = if data.call.created_by == viewer {
        Direction::Outgoing
    } else {
        Direction::Incoming
    };
    if hides_from(data, viewer) {
        call.invitations.retain(|rendered| {
            !data.invitations.iter().any(|i| {
                i.hidden && i.to_uuid == viewer && i.invitation_id == rendered.invitation_id
            })
        });
    }
    call
}

/// Renders the call with every invitation and `direction: incoming`, before `view` fits it to
/// one viewer.
fn render_all(data: &CallData) -> Call {
    let mut participants = Vec::with_capacity(data.participants.len());
    for p in &data.participants {
        let account = data.account(&p.account_uuid);
        let device = p.device_id.as_ref().map(|device_id| {
            data.devices
                .get(device_id)
                .cloned()
                .unwrap_or_else(|| unknown_device(device_id))
        });
        let representative = (account.kind == AccountKind::Silicon).then(|| RepresentativeInfo {
            status: p.rep_status.unwrap_or(if p.joined() {
                RepresentativeStatus::Starting
            } else {
                RepresentativeStatus::Ended
            }),
            voice: p
                .rep_voice
                .clone()
                .unwrap_or_else(|| ring_proto::DEFAULT_SILICON_VOICE.to_string()),
        });
        let media_identity = if account.kind == AccountKind::Silicon {
            p.rep_status
                .filter(|s| {
                    matches!(
                        s,
                        RepresentativeStatus::Starting | RepresentativeStatus::Live
                    )
                })
                .map(|_| crate::livekit::representative_identity(&account.uuid))
        } else {
            p.media_identity.clone()
        };
        participants.push(Participant {
            account,
            state: p.state,
            removed: p.removed,
            joined_at: time(p.joined_at),
            left_at: opt_time(p.left_at),
            invited_by: p.invited_by.as_deref().map(|u| data.account(u)),
            device,
            representative,
            media_identity: media_identity.filter(|_| p.joined()),
        });
    }
    Call {
        ringid: data.call.ringid.clone(),
        state: data.call.state,
        created_at: time(data.call.created_at),
        answered_at: opt_time(data.call.answered_at),
        ended_at: opt_time(data.call.ended_at),
        end_reason: data.call.end_reason,
        created_by: data.account(&data.call.created_by),
        direction: Direction::Incoming,
        participants,
        invitations: data
            .invitations
            .iter()
            .map(|i| render_invitation(data, i))
            .collect(),
        recording: RecordingSummary {
            status: data.call.recording_status,
            duration_ms: data.call.recording_duration_ms.map(|d| d.max(0) as u64),
        },
        voicemail_id: data.call.voicemail_id.clone(),
        video: data.call.video,
    }
}

/// Who should receive a transcript entry written at `at`: joined participants, plus anyone who
/// left in the same change (so the `left`/`call_ended` entries reach them), and only the owner
/// for private kinds.
pub fn entry_recipients(data: &CallData, owner: Option<&str>, at: i64) -> Vec<String> {
    data.participants
        .iter()
        .filter(|p| p.joined() || p.left_at.is_some_and(|left| left >= at - 5_000))
        .map(|p| p.account_uuid.clone())
        .filter(|uuid| owner.is_none_or(|o| o == uuid))
        .collect()
}

/// Side effects of one state change. `commit` ends the transaction with them.
#[derive(Default)]
pub struct Effects {
    pub call_updated: bool,
    pub call_ended: bool,
    pub entries: Vec<(TranscriptEntry, Option<String>)>,
    pub incoming: Vec<String>,
    pub stopped: Vec<(InvitationRow, RingingStoppedReason, Option<String>)>,
    pub missed: Vec<InvitationRow>,
    pub events: Vec<(String, Event)>,
    pub media: Vec<ToMedia>,
    pub delete_room: bool,
    pub schedule_expiry: Vec<InvitationRow>,
    /// A voicemail that was just left.
    pub voicemail: Option<String>,
}

impl Effects {
    pub fn entry(&mut self, entry: TranscriptEntry, owner: Option<String>) {
        self.entries.push((entry, owner));
    }

    pub fn stop(
        &mut self,
        inv: &InvitationRow,
        reason: RingingStoppedReason,
        acting_device: Option<&str>,
    ) {
        self.stopped
            .push((inv.clone(), reason, acting_device.map(String::from)));
    }

    /// The last step of every change to a call: writes the events, media commands and timers into
    /// the same transaction, commits it, and sends the pushes. Returns the call as it is now.
    pub async fn commit(self, app: &AppState, mut tx: Tx, ringid: &str) -> ApiResult<CallData> {
        let data = load(&mut tx, ringid)
            .await?
            .ok_or_else(ApiError::internal)?;
        let voicemail = self.write(&mut tx, &data).await?;
        // On its own task: a caller that hangs up right now must not keep the pushes from going out.
        let app2 = app.clone();
        let committed = app.tasks.spawn(async move {
            tx.commit().await?;
            self.push(&app2, &data);
            if let Some(voicemail) = voicemail {
                crate::push::voicemail(&app2, &voicemail);
            }
            Ok::<_, ApiError>(data)
        });
        committed
            .await
            .unwrap_or_else(|_| Err(ApiError::internal()))
    }

    /// Everything that is stored or sent with the transaction. Returns a voicemail to push.
    async fn write(&self, tx: &mut Tx, data: &CallData) -> Result<Option<Voicemail>> {
        let ringid = data.call.ringid.as_str();
        for (entry, owner) in &self.entries {
            let to = entry_recipients(data, owner.as_deref(), entry.at.millis());
            let to: Vec<&str> = to.iter().map(String::as_str).collect();
            let event = Event::TranscriptEntry {
                ringid: ringid.to_string(),
                entry: entry.clone(),
            };
            events::send_frame(tx, &to, &frame(&event)).await?;
        }
        if !self.entries.is_empty() {
            crate::transcript::schedule_batch(tx, data).await?;
        }
        for inv in self.rung(data) {
            let event = Event::CallIncoming {
                call: render(data, &inv.to_uuid),
                invitation: render_invitation(data, inv),
            };
            events::send(tx, &inv.to_uuid, &event).await?;
        }
        for (uuid, event) in &self.events {
            events::send(tx, uuid, event).await?;
        }
        if self.call_updated || self.call_ended {
            broadcast_call(tx, data, self.call_ended).await?;
        }
        for (inv, reason, _) in self.stopped.iter().filter(|s| !s.0.hidden) {
            let event = Event::CallRingingStopped {
                ringid: ringid.to_string(),
                invitation_id: inv.invitation_id.clone(),
                reason: *reason,
                from: Some(data.account(&inv.from_uuid)),
            };
            events::send(tx, &inv.to_uuid, &event).await?;
        }
        crate::media::send(tx, &self.media).await?;
        for inv in &self.schedule_expiry {
            engine::schedule_expiry(tx, inv).await?;
        }
        if self.delete_room {
            timers::schedule(
                tx,
                &format!("room:{ringid}"),
                std::time::Duration::ZERO,
                &Job::DeleteRoom {
                    ringid: ringid.to_string(),
                },
            )
            .await?;
        }
        match &self.voicemail {
            Some(id) => crate::voicemail::announce(tx, id, true).await,
            None => Ok(None),
        }
    }

    /// Invitations to ring for: only those still ringing, and never one from someone the invitee
    /// blocked.
    fn rung<'a>(&self, data: &'a CallData) -> Vec<&'a InvitationRow> {
        self.incoming
            .iter()
            .filter_map(|id| {
                data.visible_invitations()
                    .find(|i| &i.invitation_id == id && i.state == InvitationState::Ringing)
            })
            .collect()
    }

    /// Pushes to carbons' devices, once the change is stored.
    fn push(&self, app: &AppState, data: &CallData) {
        for inv in self.rung(data) {
            if !data.is_silicon(&inv.to_uuid) {
                crate::push::incoming(app, data, inv);
            }
        }
        for (inv, reason, acting_device) in self.stopped.iter().filter(|s| !s.0.hidden) {
            if !data.is_silicon(&inv.to_uuid) {
                crate::push::cancel(app, inv, *reason, acting_device.as_deref());
            }
        }
        for inv in self.missed.iter().filter(|i| !i.hidden) {
            if !data.is_silicon(&inv.to_uuid) {
                crate::push::missed(app, data, inv);
            }
        }
    }
}

/// Sends `call.updated` (or `call.ended`) to everyone involved, each as they see the call: the
/// creator with `direction: outgoing`, and anyone with an invitation from someone it blocked
/// without that invitation. Everyone else gets the same frame.
pub async fn broadcast_call(conn: &mut Conn, data: &CallData, ended: bool) -> Result<()> {
    let all = render_all(data);
    let make = |call: Call| {
        frame(&if ended {
            Event::CallEnded { call }
        } else {
            Event::CallUpdated { call }
        })
    };
    let (own, shared): (Vec<String>, Vec<String>) = data
        .audience()
        .into_iter()
        .partition(|uuid| *uuid == data.call.created_by || hides_from(data, uuid));
    for uuid in &own {
        let frame = make(view(all.clone(), data, uuid));
        events::send_frame(conn, &[uuid], &frame).await?;
    }
    if let Some(first) = shared.first() {
        let frame = make(view(all, data, first));
        let shared: Vec<&str> = shared.iter().map(String::as_str).collect();
        events::send_frame(conn, &shared, &frame).await?;
    }
    Ok(())
}

/// Inserts an invitation row.
pub async fn insert_invitation(conn: &mut Conn, inv: &InvitationRow) -> Result<()> {
    exec!(
        conn,
        "INSERT INTO invitations (invitation_id, ringid, from_uuid, to_uuid, state, reason, created_at, expires_at, answered_at, silenced, call_uuid,
           hidden)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        &inv.invitation_id,
        &inv.ringid,
        &inv.from_uuid,
        &inv.to_uuid,
        inv.state.as_str(),
        inv.reason.as_deref(),
        inv.created_at,
        inv.expires_at,
        inv.answered_at,
        inv.silenced,
        &inv.call_uuid,
        inv.hidden
    )?;
    Ok(())
}

/// Ends an invitation's ringing. Returns false when it had stopped already.
pub async fn set_invitation_state(
    conn: &mut Conn,
    invitation_id: &str,
    state: InvitationState,
    reason: Option<&str>,
    acted_device: Option<&str>,
) -> Result<bool> {
    let now = crate::util::now_ms();
    let answered =
        matches!(state, InvitationState::Accepted | InvitationState::Declined).then_some(now);
    let changed = exec!(
        conn,
        "UPDATE invitations SET state = $2, reason = COALESCE($3, reason), answered_at = COALESCE($4, answered_at),
           acted_device_id = COALESCE($5, acted_device_id) WHERE invitation_id = $1 AND state = 'ringing'",
        invitation_id,
        state.as_str(),
        reason,
        answered,
        acted_device
    )?;
    Ok(changed == 1)
}

/// Somebody came onto the call after all, whom their newest invitation no longer rang for: it counts
/// as accepted, so nobody's call log says they missed the call.
pub async fn accept_late(conn: &mut Conn, invitation_id: &str, device_id: &str) -> Result<()> {
    exec!(
        conn,
        "UPDATE invitations SET state = 'accepted', reason = NULL, answered_at = $2, acted_device_id = $3
         WHERE invitation_id = $1 AND state IN ('missed', 'declined', 'busy')",
        invitation_id,
        crate::util::now_ms(),
        device_id
    )?;
    Ok(())
}
