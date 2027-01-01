//! LiveKit: access tokens for devices and server participants, rooms, and webhook verification.

use std::time::Duration;

use livekit_api::access_token::{AccessToken, TokenVerifier, VideoGrants};
use livekit_api::services::room::{CreateRoomOptions, RoomClient, UpdateParticipantOptions};
use livekit_api::webhooks::WebhookReceiver;
use livekit_protocol::ParticipantPermission;
use ring_proto::{Account, MediaGrant, Time, internal::SILICON_VIDEO_ATTRIBUTE};

use crate::config::Config;

/// ring-server deletes a call's room when the call ends. LiveKit closes one by itself this long after
/// it was created, if no carbon has been in it since this LiveKit runs: recorders and representatives
/// do not count. When LiveKit had to start again during a call, they are back before the carbons, so
/// this is longer than any call.
const EMPTY_TIMEOUT_SECS: u32 = 24 * 3600;
/// LiveKit closes a room this long after the last carbon left. By then ring-server has given up
/// waiting for them.
const DEPARTURE_TIMEOUT_SECS: u32 = 60;
const DEVICE_TOKEN_TTL: Duration = Duration::from_secs(10 * 60);
const SERVER_TOKEN_TTL: Duration = Duration::from_secs(6 * 3600);

/// LiveKit's `TrackSource` numbers.
const SOURCE_CAMERA: i32 = 1;
const SOURCE_MICROPHONE: i32 = 2;
const SOURCE_SCREEN_SHARE: i32 = 3;
/// A device publishes its microphone well within this many seconds of joining.
const MICROPHONE_EXPECTED_SECS: i64 = 5;
const ON_DEVICE_TIMEOUT: Duration = Duration::from_secs(2);
const UNLOCK_TIMEOUT: Duration = Duration::from_secs(2);

pub struct LiveKit {
    api_key: String,
    api_secret: String,
    public_url: String,
    rooms: RoomClient,
    receiver: WebhookReceiver,
}

pub fn carbon_identity(uuid: &str, device_id: &str) -> String {
    format!("carbon:{uuid}:{device_id}")
}

pub fn representative_identity(uuid: &str) -> String {
    format!("rep:{uuid}")
}

pub const RECORDER_IDENTITY: &str = "ring:recorder";
pub const VOICEMAIL_IDENTITY: &str = "ring:voicemail";

/// `carbon:<uuid>:<device_id>` → (uuid, device_id).
pub fn parse_carbon_identity(identity: &str) -> Option<(&str, &str)> {
    let rest = identity.strip_prefix("carbon:")?;
    rest.split_once(':')
}

impl LiveKit {
    pub fn new(config: &Config) -> LiveKit {
        let rooms = RoomClient::with_api_key(
            &config.livekit_url,
            &config.livekit_api_key,
            &config.livekit_api_secret,
        )
        .with_request_timeout(Duration::from_secs(8));
        LiveKit {
            api_key: config.livekit_api_key.clone(),
            api_secret: config.livekit_api_secret.clone(),
            public_url: config.livekit_public_url.clone(),
            rooms,
            receiver: WebhookReceiver::new(TokenVerifier::with_api_key(
                &config.livekit_api_key,
                &config.livekit_api_secret,
            )),
        }
    }

    fn token(&self) -> AccessToken {
        AccessToken::with_api_key(&self.api_key, &self.api_secret)
    }

    /// A grant for one carbon device: join `room`, publish a microphone and a camera or its screen
    /// (never the screen's sound), and subscribe.
    /// With `preroll`, the device joins a call in progress, where the recorder is listening: it
    /// may also send data, to stream its microphone's pre-roll to the recorder. `silicon_video`:
    /// silicons on the call see its camera or screen.
    pub fn device_grant(
        &self,
        room: &str,
        account: &Account,
        device_id: &str,
        preroll: bool,
        silicon_video: bool,
    ) -> Result<MediaGrant, String> {
        let identity = carbon_identity(&account.uuid, device_id);
        let grants = VideoGrants {
            room_join: true,
            room: room.to_string(),
            can_publish: Some(true),
            can_subscribe: Some(true),
            can_publish_data: Some(preroll),
            can_publish_sources: vec!["microphone".into(), "camera".into(), "screen_share".into()],
            can_update_own_metadata: Some(false),
            ..Default::default()
        };
        let mut attributes = attributes(account, "device", Some(device_id));
        if silicon_video {
            attributes.push((SILICON_VIDEO_ATTRIBUTE.to_string(), "1".to_string()));
        }
        let jwt = self
            .token()
            .with_identity(&identity)
            .with_name(account.label())
            .with_kind("standard")
            .with_ttl(DEVICE_TOKEN_TTL)
            .with_grants(grants)
            .with_attributes(attributes)
            .to_jwt()
            .map_err(|e| e.to_string())?;
        Ok(MediaGrant {
            url: self.public_url.clone(),
            token: jwt,
            room: room.to_string(),
            identity,
            expires_at: Time(
                chrono::Utc::now()
                    + chrono::Duration::from_std(DEVICE_TOKEN_TTL).unwrap_or_default(),
            ),
            preroll_to: preroll.then(|| RECORDER_IDENTITY.to_owned()),
            silicon_video,
        })
    }

    /// A hidden, locked grant for a ringing carbon device: it connects to the room while ringing
    /// but may neither hear nor speak nor send data until `accept` calls `unlock_participant`.
    pub fn standby_grant(
        &self,
        room: &str,
        account: &Account,
        device_id: &str,
        silicon_video: bool,
    ) -> Result<MediaGrant, String> {
        let identity = carbon_identity(&account.uuid, device_id);
        let grants = VideoGrants {
            room_join: true,
            room: room.to_string(),
            can_publish: Some(false),
            can_subscribe: Some(false),
            can_publish_data: Some(false),
            can_publish_sources: vec![],
            can_update_own_metadata: Some(false),
            hidden: true,
            ..Default::default()
        };
        let mut attributes = attributes(account, "device", Some(device_id));
        if silicon_video {
            attributes.push((SILICON_VIDEO_ATTRIBUTE.to_string(), "1".to_string()));
        }
        let jwt = self
            .token()
            .with_identity(&identity)
            .with_name(account.label())
            .with_kind("standard")
            .with_ttl(DEVICE_TOKEN_TTL)
            .with_grants(grants)
            .with_attributes(attributes)
            .to_jwt()
            .map_err(|e| e.to_string())?;
        Ok(MediaGrant {
            url: self.public_url.clone(),
            token: jwt,
            room: room.to_string(),
            identity,
            expires_at: Time(
                chrono::Utc::now()
                    + chrono::Duration::from_std(DEVICE_TOKEN_TTL).unwrap_or_default(),
            ),
            preroll_to: None,
            silicon_video,
        })
    }

    /// Unlocks a ringing carbon device that already joined in standby. Returns `Ok(true)` when the
    /// participant was in the room and is now unlocked, `Ok(false)` when it had not connected yet
    /// (such as an older app that joins only after `accept`).
    pub async fn unlock_participant(
        &self,
        room: &str,
        identity: &str,
        preroll: bool,
    ) -> Result<bool, String> {
        let options = UpdateParticipantOptions {
            permission: Some(ParticipantPermission {
                can_subscribe: true,
                can_publish: true,
                can_publish_data: preroll,
                can_publish_sources: vec![SOURCE_MICROPHONE, SOURCE_CAMERA, SOURCE_SCREEN_SHARE],
                hidden: false,
                can_update_metadata: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        let asked = tokio::time::timeout(
            UNLOCK_TIMEOUT,
            self.rooms.update_participant(room, identity, options),
        );
        match asked.await {
            Ok(Ok(_)) => Ok(true),
            Ok(Err(error)) => {
                let text = error.to_string();
                if text.contains("not_found") || text.contains("404") {
                    Ok(false)
                } else {
                    Err(text)
                }
            }
            Err(_) => Err("timed out unlocking participant".into()),
        }
    }

    /// Removes any standby connections for `account_uuid` in `room`, except `keep_device`.
    pub async fn remove_standby_participants(
        &self,
        room: &str,
        account_uuid: &str,
        keep_device: Option<&str>,
    ) {
        let Some(participants) = self.participants(room).await else {
            return;
        };
        for identity in participants {
            let Some((uuid, device)) = parse_carbon_identity(&identity) else {
                continue;
            };
            if uuid == account_uuid && keep_device != Some(device) {
                let _ = self.remove_participant(room, &identity).await;
            }
        }
    }

    /// The token ring-media uses to join as a silicon's representative.
    pub fn representative_token(&self, room: &str, silicon: &Account) -> Result<String, String> {
        let grants = VideoGrants {
            room_join: true,
            room: room.to_string(),
            can_publish: Some(true),
            can_subscribe: Some(true),
            can_publish_data: Some(false),
            can_publish_sources: vec!["microphone".into()],
            agent: true,
            ..Default::default()
        };
        self.token()
            .with_identity(&representative_identity(&silicon.uuid))
            .with_name(silicon.label())
            .with_kind("agent")
            .with_ttl(SERVER_TOKEN_TTL)
            .with_grants(grants)
            .with_attributes(attributes(silicon, "representative", None))
            .to_jwt()
            .map_err(|e| e.to_string())
    }

    pub fn recorder_token(&self, room: &str) -> Result<String, String> {
        let grants = VideoGrants {
            room_join: true,
            room: room.to_string(),
            can_publish: Some(false),
            can_subscribe: Some(true),
            can_publish_data: Some(false),
            hidden: true,
            recorder: true,
            ..Default::default()
        };
        self.token()
            .with_identity(RECORDER_IDENTITY)
            .with_name("Ring recorder")
            .with_ttl(SERVER_TOKEN_TTL)
            .with_grants(grants)
            .with_attributes([("role", "recorder")])
            .to_jwt()
            .map_err(|e| e.to_string())
    }

    pub fn voicemail_token(&self, room: &str) -> Result<String, String> {
        let grants = VideoGrants {
            room_join: true,
            room: room.to_string(),
            can_publish: Some(true),
            can_subscribe: Some(true),
            can_publish_data: Some(false),
            can_publish_sources: vec!["microphone".into()],
            ..Default::default()
        };
        self.token()
            .with_identity(VOICEMAIL_IDENTITY)
            .with_name("Voicemail")
            .with_kind("agent")
            .with_ttl(SERVER_TOKEN_TTL)
            .with_grants(grants)
            .with_attributes([("role", "voicemail")])
            .to_jwt()
            .map_err(|e| e.to_string())
    }

    pub async fn create_room(&self, room: &str) -> Result<(), String> {
        let options = CreateRoomOptions {
            empty_timeout: EMPTY_TIMEOUT_SECS,
            departure_timeout: DEPARTURE_TIMEOUT_SECS,
            // Every device that rings waits in the room too, and must not take the place of one that answers.
            max_participants: 200,
            ..Default::default()
        };
        self.rooms
            .create_room(room, options)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub async fn delete_room(&self, room: &str) -> Result<(), String> {
        self.rooms
            .delete_room(room)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn remove_participant(&self, room: &str, identity: &str) -> Result<(), String> {
        self.rooms
            .remove_participant(room, identity)
            .await
            .map_err(|e| e.to_string())
    }

    /// Whether `identity` is connected to `room` right now; `None` when LiveKit could not say.
    pub async fn has_participant(&self, room: &str, identity: &str) -> Option<bool> {
        let present = self.participants(room).await?;
        Some(present.iter().any(|i| i == identity))
    }

    /// Whether `identity` is in `room` and may neither hear nor speak there. False when LiveKit
    /// could not say.
    pub async fn is_locked(&self, room: &str, identity: &str) -> bool {
        let Ok(participants) = self.rooms.list_participants(room).await else {
            return false;
        };
        participants
            .iter()
            .find(|p| p.identity == identity)
            .and_then(|p| p.permission.as_ref())
            .is_some_and(|may| !may.can_subscribe && !may.can_publish && !may.can_publish_data)
    }

    /// The identities connected to `room` right now; `None` when LiveKit could not say.
    pub async fn participants(&self, room: &str) -> Option<Vec<String>> {
        match self.rooms.list_participants(room).await {
            Ok(participants) => Some(participants.into_iter().map(|p| p.identity).collect()),
            Err(error) => {
                let error = error.to_string();
                if error.contains("not_found") || error.contains("404") {
                    Some(vec![])
                } else {
                    tracing::warn!(%error, "could not list LiveKit participants");
                    None
                }
            }
        }
    }

    /// How `identity` is on the call right now, for the device that takes it over; `None` when it
    /// is not connected or LiveKit could not say.
    pub async fn on_device(&self, room: &str, identity: &str) -> Option<OnDevice> {
        // Moving the call matters more than how it was: do not wait long for the answer.
        let asked = tokio::time::timeout(ON_DEVICE_TIMEOUT, self.rooms.list_participants(room));
        let participants = match asked.await {
            Ok(Ok(participants)) => participants,
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not list LiveKit participants");
                return None;
            }
            Err(_) => {
                tracing::warn!("LiveKit did not list participants in time");
                return None;
            }
        };
        let participant = participants.iter().find(|p| p.identity == identity)?;
        let track = |source: i32| participant.tracks.iter().find(|t| t.source == source);
        let muted = match track(SOURCE_MICROPHONE) {
            Some(microphone) => microphone.muted,
            // No microphone yet right after joining is a device still starting up, not a mute.
            None => {
                chrono::Utc::now().timestamp() - participant.joined_at > MICROPHONE_EXPECTED_SECS
            }
        };
        Some(OnDevice {
            muted,
            camera: track(SOURCE_CAMERA).is_some_and(|camera| !camera.muted),
        })
    }

    /// Verifies a webhook body against its `Authorization` JWT (signed with our API key).
    pub fn verify_webhook(&self, body: &str, authorization: &str) -> Result<WebhookEvent, String> {
        let token = authorization
            .strip_prefix("Bearer ")
            .unwrap_or(authorization)
            .trim();
        let event = self
            .receiver
            .receive(body, token)
            .map_err(|e| e.to_string())?;
        Ok(WebhookEvent {
            event: event.event,
            room: event.room.map(|r| r.name).unwrap_or_default(),
            identity: event.participant.map(|p| p.identity),
            camera: event.track.is_some_and(|t| t.source == SOURCE_CAMERA),
            id: event.id,
        })
    }
}

/// The parts of a LiveKit webhook Ring acts on.
pub struct WebhookEvent {
    pub event: String,
    pub room: String,
    pub identity: Option<String>,
    /// The track of a `track_*` event is a camera.
    pub camera: bool,
    pub id: String,
}

/// A carbon's microphone and camera on the device carrying its call.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OnDevice {
    pub muted: bool,
    pub camera: bool,
}

fn attributes(account: &Account, role: &str, device_id: Option<&str>) -> Vec<(String, String)> {
    let mut out = vec![
        ("account_uuid".to_string(), account.uuid.clone()),
        ("account_id".to_string(), account.id.clone()),
        ("display_name".to_string(), account.label().to_string()),
        ("kind".to_string(), account.kind.as_str().to_string()),
        ("role".to_string(), role.to_string()),
    ];
    if let Some(device_id) = device_id {
        out.push(("device_id".to_string(), device_id.to_string()));
    }
    out
}
