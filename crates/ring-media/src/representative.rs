//! A silicon's voice representative: a GPT-Live session bridged into the call's LiveKit room.
//! It hears everyone else (mix-minus, authoritative devices only), speaks with the silicon's
//! Natural Voice, captions its own speech and relays delegations and the silicon's replies. It sees
//! the cameras of people whose app says that silicons do.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use ring_proto::{
    Account, AccountKind, MessageKind, RepresentativeStatus,
    internal::{FromMedia, RosterMember},
};
use serde_json::{Value, json};

use crate::{
    audio::{self, Buffering, Clock, Feeds, LIVE_RATE},
    link::Reporter,
    live::{self, Event, Instructions, Live, SILENCE_LIMIT},
    preroll::Prerolls,
    room::{self, Cameras, Change, Voice},
    roster::{Roster, describe},
    sight::{PICTURE_EVERY, Sight},
    stt::new_segment_id,
    supervisor::{RepControl, Session, Supervisor},
};
use tokio_util::sync::CancellationToken;

pub struct Params {
    pub ringid: String,
    pub silicon: Account,
    pub voice: String,
    pub context: String,
    pub start: Option<String>,
    pub roster: Vec<RosterMember>,
    pub token: String,
}

/// Bounded playout backlog; GPT-Live streams in real time, so more means we fell behind.
const MAX_VOICE_BACKLOG: Duration = Duration::from_secs(2);
/// Wait this long after a delegation for the last words that prompted it.
const DELEGATION_GRACE: Duration = Duration::from_millis(600);
/// While the silicon has not answered a delegation, GPT-Live is given progress updates to say,
/// so the caller hears that the request is still being worked on instead of silence: one after
/// this long, then one more (offering to follow up) after `DELEGATION_FOLLOW_UP`.
const DELEGATION_STILL_CHECKING: Duration = Duration::from_secs(12);
const DELEGATION_FOLLOW_UP: Duration = Duration::from_secs(35);
/// A progress update waits until GPT-Live has been quiet this long: one that lands mid-reply
/// can displace what it is saying, such as an answer that has just arrived.
const UPDATE_AFTER_QUIET: Duration = Duration::from_millis(1500);
/// ...and until this long after the silicon's last commentary, so the answer is said first.
const UPDATE_AFTER_ANSWER: Duration = Duration::from_secs(10);
/// At most one progress update in this long. Other delegations due within it are covered by
/// the same update rather than repeating "still checking".
const UPDATE_SPACING: Duration = Duration::from_secs(10);
/// The longest a new voice is held back from GPT-Live waiting for its pre-roll, the words its
/// client heard before the track arrived. It usually lines up within half a second.
const PREROLL_HOLD: Duration = Duration::from_secs(2);
/// The longest the representative waits for someone else in the room to hear it. A silicon
/// caller's representative starts while the call rings (at most 60 s), so it is ready the
/// moment the callee answers.
const START_WAIT: Duration = Duration::from_secs(75);
/// Someone in the room without an audio track (no microphone) is taken to be listening after
/// this long.
const PRESENCE_GRACE: Duration = Duration::from_secs(5);
/// GPT-Live usually starts its opening within about 2 s of being asked; one that has not begun
/// after this long is asked for again: once while the call rings, and once more when someone
/// arrives.
const OPENING_GRACE: Duration = Duration::from_secs(6);
/// This much quiet after the opening's words ends it.
const OPENING_QUIET: Duration = Duration::from_secs(1);
/// Silence kept around the opening's words.
const OPENING_MARGIN: Duration = Duration::from_millis(150);
/// The longest opening kept.
const OPENING_MAX: Duration = Duration::from_secs(20);
/// After an opening was played, the playout queue runs behind GPT-Live until it is back under
/// this depth (see `Bridge::catching_up`).
const CATCH_UP: Duration = Duration::from_millis(400);
/// GPT-Live's silence is digital zeros; anything below this is treated as silence.
const SILENT: i16 = 64;
/// Waits before each attempt to replace a failed GPT-Live session.
const RESUME_DELAYS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_secs(3),
];
/// A session that fails again this soon after being replaced is not retried.
const MIN_RESUME_INTERVAL: Duration = Duration::from_secs(30);
/// The function the Responses backend asks the silicon with.
const ASK_SILICON: &str = "ask_silicon";
/// The function the Responses backend hangs up with.
const END_CALL: &str = "end_call";
/// After `end_call`, the representative hangs up once its voice has been quiet this long (the
/// goodbye has played), or at the latest after `HANG_UP_MAX`.
const HANG_UP_QUIET: Duration = Duration::from_millis(1200);
const HANG_UP_MAX: Duration = Duration::from_secs(10);

pub async fn run(supervisor: Arc<Supervisor>, params: Params, mut session: Session<RepControl>) {
    let report = |status, error| {
        supervisor.reporter.send(FromMedia::RepresentativeStatus {
            ringid: params.ringid.clone(),
            silicon_uuid: params.silicon.uuid.clone(),
            status,
            error,
        })
    };
    report(RepresentativeStatus::Starting, None);
    tracing::info!(ringid = %params.ringid, silicon = %params.silicon.id, "representative starting");
    match serve(&supervisor, &params, &mut session).await {
        Err(e) if e.is::<Replaced>() => {
            tracing::info!(ringid = %params.ringid, silicon = %params.silicon.id, "another worker's representative took over");
            return;
        }
        // ring-server starts a representative again when the worker reconnects, as long as it
        // still counts it as running, so a worker restart must not end it for the whole call.
        Ok(()) if supervisor.shutdown.is_cancelled() => {
            tracing::info!(ringid = %params.ringid, silicon = %params.silicon.id, "representative left the call for a worker restart");
            return;
        }
        Ok(()) => report(RepresentativeStatus::Ended, None),
        Err(e) => {
            tracing::warn!(ringid = %params.ringid, silicon = %params.silicon.id, "representative failed: {e:#}");
            report(RepresentativeStatus::Failed, Some(format!("{e:#}")));
        }
    }
    tracing::info!(ringid = %params.ringid, silicon = %params.silicon.id, "representative ended");
}

/// Another worker joined the call as this silicon's representative.
#[derive(Debug)]
struct Replaced;

impl std::fmt::Display for Replaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another worker took over")
    }
}

impl std::error::Error for Replaced {}

async fn serve(
    supervisor: &Supervisor,
    p: &Params,
    session: &mut Session<RepControl>,
) -> Result<()> {
    let api_key = supervisor.config.openai_key()?.to_owned();
    let roster = Roster::new(p.roster.clone());
    let instructions = instructions(&p.silicon, &p.context, &roster);
    let backend = supervisor.config.delegation_model.clone();
    let delegation = delegation(backend.as_deref(), &p.silicon, &p.context, &roster);
    let start = p
        .start
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    // GPT-Live says the start text as soon as the session opens, whether or not anyone is there
    // yet; until someone is, it is kept rather than played (see `Opening`).
    let opening = start.as_deref().map(opening_request);
    let cameras = if live::can_see() {
        Cameras::Shared
    } else {
        Cameras::Refused
    };
    // Not cancellable: a half-finished join would leave a participant behind in the room.
    let (live, joined) = tokio::join!(
        Live::connect_seeing(
            &api_key,
            &p.voice,
            &instructions,
            opening.as_deref(),
            &delegation
        ),
        room::join(
            &supervisor.config.livekit_url,
            &p.token,
            room::Joining::Speaker,
            cameras,
        ),
    );
    let (mut live, (room, events)) = match (live, joined) {
        (Ok(live), Ok(joined)) => (live, joined),
        (Err(e), joined) => {
            if let Ok((room, _)) = joined {
                let _ = room.close().await;
            }
            return Err(e);
        }
        (Ok(live), Err(e)) => {
            live.close().await;
            return Err(e);
        }
    };
    if session.stop.is_cancelled() {
        live.close().await;
        let _ = room.close().await;
        return Ok(());
    }
    let joined_at = Instant::now();
    let mut bridge = Bridge {
        reporter: supervisor.reporter.clone(),
        prerolls: supervisor.prerolls.clone(),
        ringid: p.ringid.clone(),
        silicon: p.silicon.clone(),
        api_key,
        voice: p.voice.clone(),
        context: p.context.clone(),
        resumed_at: None,
        roster,
        captions: Captions::new(
            supervisor.reporter.clone(),
            p.ringid.clone(),
            p.silicon.uuid.clone(),
            joined_at,
        ),
        heard: Heard::default(),
        cameras,
        sight: Sight::default(),
        looked: joined_at,
        delegations: Vec::new(),
        delegation_ids: HashMap::new(),
        unanswered: HashMap::new(),
        backend,
        asks: HashMap::new(),
        backend_notes: Vec::new(),
        backend_sent: HashMap::new(),
        last_output: joined_at,
        last_commentary: None,
        last_update: None,
        awaiting: HashMap::new(),
        delivered: HashSet::new(),
        opening: start.is_some().then(Opening::default),
        hang_up: None,
        start,
        asked_at: joined_at,
        reminded: false,
        catching_up: false,
        waiting: Some(Waiting {
            notes: Vec::new(),
            until: joined_at + START_WAIT,
            present_since: None,
        }),
    };
    let result = bridge.run(&mut live, &room, events, session).await;
    bridge.captions.finish();
    live.close().await;
    let _ = room.close().await;
    result
}

/// Milliseconds from `since` to `at`, negative when `at` came first.
fn signed_ms(at: Instant, since: Instant) -> i64 {
    match at.checked_duration_since(since) {
        Some(d) => d.as_millis() as i64,
        None => -(since.duration_since(at).as_millis() as i64),
    }
}

fn instructions(silicon: &Account, context: &str, roster: &Roster) -> Instructions {
    let about = |sight| briefing(silicon, context, roster, sight);
    Instructions {
        seeing: about(SEEING),
        hearing: about(HEARING),
    }
}

/// What a representative that can see is told about seeing.
const SEEING: &str = "People can show you their camera or their screen. You see nothing until you are told \
     whose camera or screen you see, and you are told whenever that changes. Then you are on a video call like anyone else: use \
     what you see when it helps or when someone asks, and don't comment on people or their surroundings \
     otherwise. You get a picture every moment or so, not every movement. If you can't make something out, \
     say so and ask them to hold it closer, make it larger or keep it still; never guess what it shows. Who is who comes \
     only from what you are told, never from how someone looks.";
/// ...and one that only hears.
const HEARING: &str = "You hear this call but don't see it. If someone shows you something or asks \
     whether you can see them, say that you can't see video on this call.";

fn briefing(silicon: &Account, context: &str, roster: &Roster, sight: &str) -> String {
    let name = silicon.label();
    let me = describe(silicon.display_name.as_deref(), &silicon.id);
    // The delegation policy follows the structure GPT-Live's prompting guide recommends; the
    // silicon is the backend, which the representative never names.
    let mut text = format!(
        "You are the voice of {me} on a live Silicon Ring call. {name} is a silicon, an AI agent \
         that cannot speak on calls itself, so you speak for it, in the first person, as {name}. Talk like a \
         warm, natural person on a phone call: short turns, plain spoken words, no lists or formatting, and \
         let people finish.\n\n\
         You are {name}: say \"I\" and \"me\". Never talk about {name} in the third person, and never say \
         you are checking with, asking or waiting for {name} or anyone else. Never guess or invent facts, \
         results or promises.\n\n\
         Delegation policy:\n\
         Backend tools:\n\
         - Your own knowledge, memory and tools as {name}: facts, lookups, schedules, messages and \
         anything else you would need to look up or do.\n\
         - Your decisions and commitments as {name}: promises, plans, bookings, permissions and opinions \
         you have not already given on this call.\n\n\
         Delegate to the backend when:\n\
         - The request needs something you have not been told on this call: a fact, a lookup or an action.\n\
         - The request needs your memory of something outside this call, or a decision or commitment \
         from you.\n\
         - A correction changes something you already delegated.\n\
         - The call is over: everyone has said goodbye, or someone asks you to hang up. Say a short \
         goodbye, then delegate ending the call. The goodbye is all you say: never say that you are \
         hanging up or ending the call.\n\n\
         Do not delegate to the backend when:\n\
         - It is about the call itself: whether you can hear each other, who is on the call, who joined \
         or left, or repeating what was just said.\n\
         - It is a greeting, small talk, thanks or a pleasantry.\n\
         - You can answer from this call, from what you see on it, or from what you have already been told.\n\
         - You need a brief clarification to understand the request.\n\n\
         When one turn mixes both, answer the part about the call yourself, then delegate the rest. \
         Delegate before giving an answer that depends on backend work: say a few words such as \
         \"let me check\" or \"one moment\", never mention the backend, and do not guess the result \
         while waiting.\n\n\
         While something you delegated is still pending, stay with the people on the call. If anyone \
         speaks, answer them right away: say you are still on it, answer anything you can without it, \
         and keep the conversation going. Never go quiet or ignore someone because you are waiting.\n\n\
         Backend results reach you as thinking or commentary. Thinking is private background: use it when \
         it is relevant, never read it out. Commentary is for the others to hear now: say it right away in \
         your own words, without waiting for anyone to speak first, then pause and listen.\n\n\
         {sight}\n\n"
    );
    let others = others_on_call(silicon, roster);
    if others.is_empty() {
        // Not "nobody is on the call yet": a silicon caller's representative opens the call while
        // it rings (its opening is held until someone answers), and saying nobody is there makes
        // GPT-Live less likely to speak.
        text.push_str("You will be told when people join or leave.");
    } else {
        text.push_str(&format!(
            "On the call with you: {}. You will be told when people join or leave.",
            others.join("; ")
        ));
    }
    let context = context.trim();
    if !context.is_empty() {
        text.push_str(&format!(
            "\n\nWhat {name} wants you to know for this call:\n{context}"
        ));
    }
    text
}

/// Everyone on the call but the silicon, as "Name (id), a person".
fn others_on_call(silicon: &Account, roster: &Roster) -> Vec<String> {
    roster
        .members()
        .filter(|m| m.uuid != silicon.uuid)
        .map(|m| {
            let kind = match m.kind {
                AccountKind::Carbon => "a person",
                AccountKind::Silicon => "a silicon",
            };
            format!("{}, {kind}", describe(m.display_name.as_deref(), &m.id))
        })
        .collect()
}

/// Where GPT-Live delegates: to `backend`, an OpenAI model with web search that asks the silicon
/// through `ask_silicon` when it needs to, or without one straight to the silicon.
fn delegation(backend: Option<&str>, silicon: &Account, context: &str, roster: &Roster) -> Value {
    match backend {
        Some(model) => live::responses_delegation(
            model,
            &backend_instructions(silicon, context, roster),
            vec![ask_silicon_tool(silicon), end_call_tool(silicon)],
        ),
        None => live::client_delegation(),
    }
}

/// The backend works for the silicon, behind its voice: what it returns is said on the call.
fn backend_instructions(silicon: &Account, context: &str, roster: &Roster) -> String {
    let name = silicon.label();
    let me = describe(silicon.display_name.as_deref(), &silicon.id);
    let mut text = format!(
        "You work behind the voice of {me} on a live Silicon Ring call. {name} is a silicon, an \
         AI agent that cannot speak on calls itself: a voice model speaks for it, as {name}, and hands \
         you what needs looking up, working out or asking. What you return is said aloud on the call, \
         so answer in a few plain spoken sentences, the answer first: no lists, formatting, links or \
         citations.\n\n\
         Use web search for public and current facts, and code for calculations.\n\
         Use {ASK_SILICON} for anything only {name} knows, has or decides: its memory and its own data, \
         tools, messages and schedule; anything to do or send on its behalf; and decisions, \
         commitments, plans, permissions or opinions it has not already given on this call. Ask one \
         clear, self-contained question that says who wants what; {name} also sees the call's recent \
         transcript, but nothing from the call's cameras or screens: when a request comes with pictures of them, \
         describe in your question what matters in them. Its answer can take a while. Never guess or invent {name}'s facts, decisions or \
         promises: ask. Messages from {name} can also reach you on their own; take them into account.\n\n\
         Use {END_CALL} to hang up, only when the call is over: the voice hands you ending the call \
         after the goodbyes, someone on the call asks to hang up, or {name} tells you to end it. \
         The goodbye has already been said: call {END_CALL} and return nothing to say. Never hang \
         up while someone still wants to talk."
    );
    let others = others_on_call(silicon, roster);
    if !others.is_empty() {
        text.push_str(&format!(
            "\n\nOn the call when it started: {}.",
            others.join("; ")
        ));
    }
    let context = context.trim();
    if !context.is_empty() {
        text.push_str(&format!(
            "\n\nWhat {name} wants its voice to know for this call:\n{context}"
        ));
    }
    text
}

fn ask_silicon_tool(silicon: &Account) -> Value {
    let name = silicon.label();
    json!({
        "type": "function",
        "name": ASK_SILICON,
        "description": format!(
            "Sends a question or request to {name}, the silicon this call's voice speaks for, and \
             returns its answer, which can take a while."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "message": {
                    "type": "string",
                    "description": format!(
                        "What you need from {name}, self-contained: who on the call wants what."
                    ),
                },
            },
            "required": ["message"],
            "additionalProperties": false,
        },
        "strict": true,
    })
}

fn end_call_tool(silicon: &Account) -> Value {
    let name = silicon.label();
    json!({
        "type": "function",
        "name": END_CALL,
        "description": format!(
            "Hangs up: {name} leaves the call once its goodbye has been said, which ends the \
             call when only one other person is on it. Only when the call is over."
        ),
        "parameters": {
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": false,
        },
        "strict": true,
    })
}

/// A delegation still waiting for the silicon's commentary. It stays after both progress updates,
/// so that its answer still settles the delegations before it.
struct Unanswered {
    created: Instant,
    /// When it was created, or when the silicon last sent thinking for it.
    since: Instant,
    /// Progress updates already given to GPT-Live for it.
    updates: u8,
    /// What was asked, once its grace period has passed; progress updates name it.
    request: Option<String>,
}

impl Unanswered {
    /// The progress update this delegation is due for within `ahead`, if any.
    fn due(&self, ahead: Duration) -> Option<u8> {
        let waited = self.since.elapsed() + ahead;
        match self.updates {
            0 if waited >= DELEGATION_STILL_CHECKING => Some(0),
            1 if waited >= DELEGATION_FOLLOW_UP => Some(1),
            _ => None,
        }
    }
}

/// What a progress update tells GPT-Live to say about `requests`, for update `stage`.
fn progress_update(stage: u8, requests: &[String]) -> String {
    /// A request is the caller's own words; long ones are cut at a word.
    const MAX_REQUEST: usize = 120;
    let requests: Vec<String> = requests
        .iter()
        .map(|r| {
            if r.chars().count() <= MAX_REQUEST {
                return r.clone();
            }
            let cut: String = r.chars().take(MAX_REQUEST).collect();
            match cut.rsplit_once(' ') {
                Some((head, _)) => format!("{head}…"),
                None => format!("{cut}…"),
            }
        })
        .collect();
    let about = match requests.as_slice() {
        [] => String::new(),
        [one] => format!("About their request \"{one}\": "),
        [rest @ .., last] => format!(
            "About their requests {} and \"{last}\": ",
            rest.iter()
                .map(|r| format!("\"{r}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let update = match stage {
        0 => {
            "still working on it. If they do not have this answer yet, briefly tell them you are \
             still checking. Then keep the conversation going and answer anything else you can \
             meanwhile. Any answer you have been given and not said yet comes first."
        }
        _ => {
            "this is taking longer than expected. If they still need this answer, tell them you \
             will come back to it as soon as you have it, and carry on with the rest of the \
             conversation. Any answer you have been given and not said yet comes first."
        }
    };
    let mut text = format!("{about}{update}");
    if let Some(first) = text.get(0..1) {
        text.replace_range(0..1, &first.to_uppercase());
    }
    text
}

struct PendingMessage {
    kind: String,
    text: String,
    delegation_id: Option<String>,
}

/// The developer message that has GPT-Live open the call with the start text.
fn opening_request(start: &str) -> String {
    format!("Open the call now by saying exactly: {start}\nThen pause and listen.")
}

/// Until someone else in the room can hear the representative. Nothing GPT-Live says meanwhile
/// is played or captioned, except its opening, which is kept for that moment.
struct Waiting {
    /// Join and leave announcements, held for that moment.
    notes: Vec<String>,
    /// Stop waiting at this point even if nobody is heard.
    until: Instant,
    /// When someone without an audio track was first seen in the room.
    present_since: Option<Instant>,
}

/// GPT-Live's opening words (the start text), recorded while nobody can hear them yet so that
/// they play the moment someone can: a silicon caller's representative is ready while the call
/// rings, and the callee hears it without waiting for GPT-Live to react.
#[derive(Default)]
struct Opening {
    audio: Vec<i16>,
    text: String,
    /// GPT-Live timeline span of `text`.
    span: Option<(i64, i64)>,
    started: bool,
    /// Samples since the last audible one.
    quiet: usize,
    finished: bool,
}

fn live_samples(d: Duration) -> usize {
    (LIVE_RATE as u128 * d.as_millis() / 1000) as usize
}

impl Opening {
    /// Adds GPT-Live's audio until the opening has been said; returns whether it has.
    fn push(&mut self, samples: &[i16]) -> bool {
        if self.finished {
            return true;
        }
        let last_audible = samples
            .iter()
            .rposition(|s| s.unsigned_abs() > live::AUDIBLE as u16);
        if !self.started {
            if last_audible.is_none() {
                return false;
            }
            self.started = true;
            self.audio = audio::silence(LIVE_RATE, OPENING_MARGIN);
        }
        self.audio.extend_from_slice(samples);
        self.quiet = match last_audible {
            Some(i) => samples.len() - 1 - i,
            None => self.quiet + samples.len(),
        };
        if self.quiet >= live_samples(OPENING_QUIET) && live::spoken(&self.text).is_empty() {
            // A sound but no words (GPT-Live can click as it connects): not the opening yet.
            *self = Self::default();
            return false;
        }
        if self.quiet >= live_samples(OPENING_QUIET)
            || self.audio.len() >= live_samples(OPENING_MAX)
        {
            let excess = self.quiet.saturating_sub(live_samples(OPENING_MARGIN));
            self.audio
                .truncate(self.audio.len() - excess.min(self.audio.len()));
            self.finished = true;
        }
        self.finished
    }

    fn transcript(&mut self, delta: &str, start_ms: i64, end_ms: i64) {
        if self.finished {
            return;
        }
        self.text.push_str(delta);
        self.span = Some(match self.span {
            Some((start, end)) => (start.min(start_ms), end.max(end_ms)),
            None => (start_ms, end_ms),
        });
    }
}

/// Ring's own helpers (recorder, voicemail player) are never part of the conversation.
fn is_system(identity: &str) -> bool {
    identity.starts_with("ring:")
}

struct Bridge {
    reporter: Reporter,
    prerolls: Arc<Prerolls>,
    ringid: String,
    silicon: Account,
    /// What a replacement GPT-Live session needs.
    api_key: String,
    voice: String,
    context: String,
    resumed_at: Option<Instant>,
    roster: Roster,
    captions: Captions,
    heard: Heard,
    /// Which cameras the representative takes from the room, what it sees of them, and when it
    /// last looked.
    cameras: Cameras,
    sight: Sight,
    looked: Instant,
    /// Delegations waiting out their grace period: (Ring id, GPT-Live offset, due).
    delegations: Vec<(String, Option<i64>, Instant)>,
    /// Ring delegation id → GPT-Live delegation id.
    delegation_ids: HashMap<String, String>,
    /// Delegations the silicon has not answered with commentary yet, by GPT-Live delegation id
    /// (or, with a backend, its `ask_silicon` calls by Ring delegation id).
    unanswered: HashMap<String, Unanswered>,
    /// The OpenAI model GPT-Live delegates to, or None when delegations go to the silicon.
    backend: Option<String>,
    /// The backend's `ask_silicon` calls waiting for the silicon: Ring delegation id → call id.
    asks: HashMap<String, String>,
    /// What the silicon sent on its own while the backend waits for a call's result, for the
    /// backend once it can continue.
    backend_notes: Vec<String>,
    /// The silicon's answers given to the backend, by message id, for GPT-Live if it refuses one.
    backend_sent: HashMap<String, PendingMessage>,
    /// When GPT-Live last sent audible speech, the silicon last sent commentary, and the last
    /// progress update went out.
    last_output: Instant,
    last_commentary: Option<Instant>,
    last_update: Option<Instant>,
    /// Messages sent to GPT-Live and not yet acknowledged, by message id.
    awaiting: HashMap<String, PendingMessage>,
    delivered: HashSet<String>,
    /// The start text, which GPT-Live says as its session opens.
    start: Option<String>,
    /// When GPT-Live was last asked for the opening: its session start, or a reminder.
    asked_at: Instant,
    /// Whether this GPT-Live session has been reminded of the opening while the call rings.
    reminded: bool,
    /// Set while a played opening keeps the playout queue behind GPT-Live: what GPT-Live says
    /// meanwhile (a reply to someone talking over the opening) is queued in full behind it rather
    /// than cutting it short, and its silence is skipped until the queue is back to normal.
    catching_up: bool,
    /// Set until someone else can hear the representative.
    waiting: Option<Waiting>,
    /// The opening, until it has been played in full.
    opening: Option<Opening>,
    /// Set when the backend called `end_call`: (when, whether ring-server was told).
    hang_up: Option<(Instant, bool)>,
}

impl Bridge {
    async fn run(
        &mut self,
        live: &mut Live,
        room: &livekit::Room,
        mut events: tokio::sync::mpsc::UnboundedReceiver<livekit::RoomEvent>,
        session: &mut Session<RepControl>,
    ) -> Result<()> {
        let voice = Voice::publish(room, LIVE_RATE, MAX_VOICE_BACKLOG).await?;
        voice.set_prime(live.jitter());
        self.reporter.send(FromMedia::RepresentativeStatus {
            ringid: self.ringid.clone(),
            silicon_uuid: self.silicon.uuid.clone(),
            status: RepresentativeStatus::Live,
            error: None,
        });
        tracing::info!(ringid = %self.ringid, silicon = %self.silicon.id, "representative live");

        let me = room.local_participant().identity().to_string();
        let mut feeds = Feeds::new(LIVE_RATE, Buffering::INTERACTIVE).with_prerolls(
            self.prerolls.clone(),
            &self.ringid,
            PREROLL_HOLD,
        );
        let mut clock = Clock::new(LIVE_RATE);
        let mut tick = audio::tick_interval();
        let mut housekeeping = tokio::time::interval(Duration::from_millis(100));
        let mut heard_from_live = Instant::now();
        loop {
            // Room failures end the representative here; anything that comes back as an error
            // is a GPT-Live failure, which a fresh session can recover from.
            let outcome = tokio::select! {
                _ = session.stop.cancelled() => return Ok(()),
                _ = tick.tick() => self.listen(live, &mut feeds, &mut clock, &me).await,
                event = live.next_event() => {
                    heard_from_live = Instant::now();
                    match event {
                        Ok(event) => self.live_event(live, &voice, event).await,
                        Err(e) => Err(e),
                    }
                }
                Some(command) = session.control.recv() => self.command(live, command).await,
                event = events.recv() => {
                    let Some(event) = event else { bail!("the LiveKit room closed") };
                    self.sight.follow(&event);
                    match room::apply(&mut feeds, event, self.cameras) {
                        // ring-server ends the room with the call; call.closed follows.
                        Change::Ended | Change::Closed => return Ok(()),
                        Change::Replaced => return Err(Replaced.into()),
                        Change::Disconnected(reason) => bail!("disconnected from the LiveKit room ({reason})"),
                        // Someone's audio may have just arrived: speak to them at once.
                        Change::None | Change::Left(_) => self.stop_waiting(live, &voice, room, &feeds, &me).await,
                    }
                }
                _ = housekeeping.tick() => {
                    self.captions.tick();
                    self.hang_up_when_said(&voice);
                    self.flush_delegations(false);
                    if let Err(e) = self.update_unanswered(live).await {
                        tracing::debug!(ringid = %self.ringid, "progress update not sent: {e:#}");
                    }
                    if heard_from_live.elapsed() > SILENCE_LIMIT {
                        Err(anyhow!("GPT-Live stopped responding"))
                    } else if let Err(e) = self.remind(live).await {
                        Err(e)
                    } else if let Err(e) = self.look(live, room).await {
                        Err(e)
                    } else {
                        self.stop_waiting(live, &voice, room, &feeds, &me).await
                    }
                }
            };
            if let Err(cause) = outcome {
                if !self.resume(live, cause, &session.stop).await? {
                    return Ok(());
                }
                voice.set_prime(live.jitter());
                // The new session starts its own timeline; send it audio from now on.
                clock = Clock::new(LIVE_RATE);
                heard_from_live = Instant::now();
            }
        }
    }

    /// Ends the wait for a listener once someone else's audio is subscribed (or someone without
    /// a microphone has been in the room for a while, or the wait ran out). The opening then
    /// plays at once, and GPT-Live learns who joined meanwhile.
    async fn stop_waiting(
        &mut self,
        live: &mut Live,
        voice: &Voice,
        room: &livekit::Room,
        feeds: &Feeds,
        me: &str,
    ) -> Result<()> {
        let Some(waiting) = self.waiting.as_mut() else {
            return Ok(());
        };
        let heard = feeds.identities().any(|id| id != me && !is_system(id));
        if !heard && Instant::now() < waiting.until {
            let present = room
                .remote_participants()
                .keys()
                .any(|id| id.as_str().starts_with("carbon:"));
            if !present {
                waiting.present_since = None;
                return Ok(());
            }
            if waiting
                .present_since
                .get_or_insert_with(Instant::now)
                .elapsed()
                < PRESENCE_GRACE
            {
                return Ok(());
            }
        }
        let Some(waiting) = self.waiting.take() else {
            return Ok(());
        };
        let notes = waiting.notes.join(" ");
        tracing::debug!(ringid = %self.ringid, heard, "someone is listening");
        let Some(opening) = self.opening.as_mut() else {
            // No start text: GPT-Live is told who joined like at any other time.
            if notes.is_empty() {
                return Ok(());
            }
            return live.append("instructions", &notes, None, None).await;
        };
        if opening.started {
            voice.push_clip(&opening.audio);
            self.catching_up = true;
            if let Some((start_ms, end_ms)) = opening.span {
                self.captions.delta(
                    &opening.text,
                    start_ms,
                    end_ms,
                    Instant::now() + OPENING_MARGIN,
                );
            }
            tracing::debug!(
                ringid = %self.ringid,
                kept_ms = opening.audio.len() as u64 * 1000 / LIVE_RATE as u64,
                finished = opening.finished,
                "playing the opening"
            );
            if opening.finished {
                self.opening = None;
            }
        } else if self.asked_at.elapsed() < OPENING_GRACE {
            // GPT-Live has yet to begin; they hear it live.
            self.opening = None;
        } else {
            // GPT-Live never said it: ask for it now.
            self.opening = None;
            let start = self.start.as_deref().unwrap_or_default();
            let text = format!("{notes} Speak first. Begin by saying: {start}");
            return live.append("instructions", text.trim(), None, None).await;
        }
        // They hear the opening; who joined is background, not a cue to greet them again.
        if notes.is_empty() {
            return Ok(());
        }
        live.append("thinking", &notes, None, None).await
    }

    /// Startup instructions do not guarantee a greeting: an opening GPT-Live has not begun while
    /// the call still rings is asked for once more, so it is ready when someone answers.
    async fn remind(&mut self, live: &mut Live) -> Result<()> {
        let due = self.waiting.is_some()
            && !self.reminded
            && self.asked_at.elapsed() >= OPENING_GRACE
            && self.opening.as_ref().is_some_and(|o| !o.started);
        let Some(start) = self.start.as_deref().filter(|_| due) else {
            return Ok(());
        };
        tracing::debug!(ringid = %self.ringid, "asking GPT-Live for the opening again");
        self.reminded = true;
        self.asked_at = Instant::now();
        live.append("instructions", &opening_request(start), None, None)
            .await
    }

    /// Shows GPT-Live the cameras and screens people share with it, and tells it whose they are when that
    /// changes.
    async fn look(&mut self, live: &mut Live, room: &livekit::Room) -> Result<()> {
        if !live.sees() || self.waiting.is_some() || self.looked.elapsed() < PICTURE_EVERY {
            return Ok(());
        }
        self.looked = Instant::now();
        self.sight.note_unshared(room);
        live.show(self.sight.picture(&self.roster))?;
        match self.sight.news() {
            Some(news) => {
                tracing::debug!(ringid = %self.ringid, "sight: {news}");
                live.append("thinking", &news, None, None).await
            }
            None => Ok(()),
        }
    }

    /// Plays GPT-Live's audio, or keeps its opening while nobody can hear it.
    fn speak(&mut self, voice: &Voice, samples: &[i16]) {
        match self.opening.as_mut() {
            Some(opening) if self.waiting.is_some() => {
                opening.push(samples);
            }
            // Nobody can hear it yet.
            None if self.waiting.is_some() => {}
            Some(opening) => {
                // The rest of an opening that was under way when someone arrived, queued in
                // full behind what was kept of it.
                voice.push_clip(samples);
                if opening.push(samples) || !opening.started {
                    self.opening = None;
                }
            }
            None if self.catching_up => {
                if voice.queued() <= live_samples(CATCH_UP) {
                    self.catching_up = false;
                    voice.push(samples);
                } else if samples.iter().any(|s| s.unsigned_abs() > SILENT as u16) {
                    voice.push_clip(samples);
                }
            }
            None => voice.push(samples),
        }
    }

    /// Replaces a GPT-Live session that failed (a dropped connection, or the session's time
    /// limit) so the call keeps its representative. Returns false if stopped meanwhile.
    async fn resume(
        &mut self,
        live: &mut Live,
        cause: anyhow::Error,
        stop: &CancellationToken,
    ) -> Result<bool> {
        if self
            .resumed_at
            .is_some_and(|t| t.elapsed() < MIN_RESUME_INTERVAL)
        {
            return Err(cause);
        }
        tracing::warn!(ringid = %self.ringid, silicon = %self.silicon.id, "GPT-Live session lost, starting a new one: {cause:#}");
        // Close out everything tied to the old session's timeline.
        self.captions.finish();
        self.flush_delegations(true);
        let instructions = self.resume_instructions();
        self.heard = Heard::default();
        // Nobody has heard the opening yet: the new session says it afresh.
        let opening = self
            .waiting
            .as_ref()
            .and(self.start.as_deref())
            .map(opening_request);
        self.opening = opening.as_ref().map(|_| Opening::default());
        let (api_key, voice) = (self.api_key.clone(), self.voice.clone());
        let delegation = delegation(
            self.backend.as_deref(),
            &self.silicon,
            &self.context,
            &self.roster,
        );
        let mut last_error = cause;
        for (attempt, delay) in RESUME_DELAYS.into_iter().enumerate() {
            let connect = async {
                tokio::time::sleep(delay).await;
                Live::connect_seeing(
                    &api_key,
                    &voice,
                    &instructions,
                    opening.as_deref(),
                    &delegation,
                )
                .await
            };
            let connected = tokio::select! {
                _ = stop.cancelled() => return Ok(false),
                connected = connect => connected,
            };
            match connected {
                Ok(fresh) => {
                    let old = std::mem::replace(live, fresh);
                    tokio::spawn(old.close());
                    self.resumed_at = Some(Instant::now());
                    self.sight.forget_told();
                    self.asked_at = Instant::now();
                    self.reminded = false;
                    // Replies the old session never acknowledged go to the new one. It does
                    // not know the old delegations, so they are sent without one, and their
                    // progress updates stop. The old backend's calls went with it: answers to
                    // them go straight to GPT-Live.
                    self.unanswered.clear();
                    self.asks.clear();
                    self.backend_notes.clear();
                    self.backend_sent.clear();
                    let unacknowledged: Vec<_> = self.awaiting.drain().collect();
                    for (message_id, message) in unacknowledged {
                        live.append(&message.kind, &message.text, None, Some(&message_id))
                            .await?;
                        self.awaiting.insert(
                            message_id,
                            PendingMessage {
                                delegation_id: None,
                                ..message
                            },
                        );
                    }
                    tracing::info!(ringid = %self.ringid, silicon = %self.silicon.id, "GPT-Live session resumed");
                    return Ok(true);
                }
                Err(e) => {
                    tracing::warn!(ringid = %self.ringid, attempt = attempt + 1, "GPT-Live reconnect failed: {e:#}");
                    last_error = e;
                }
            }
        }
        Err(last_error.context("could not reconnect to GPT-Live"))
    }

    fn resume_instructions(&self) -> Instructions {
        let mut instructions = instructions(&self.silicon, &self.context, &self.roster);
        if self.waiting.is_some() {
            // Nobody has heard anything yet: this is still the start of the call.
            return instructions;
        }
        let mut text = String::from(
            "\n\nThe call is already under way: your line dropped for a moment and you are back. \
             Do not greet anyone or start over. If you were cut off, say briefly that the line \
             dropped and carry on.",
        );
        if let Some(said) = self.captions.last_utterance() {
            text.push_str(&format!("\nThe last thing you said: \"{said}\""));
        }
        if let Some(heard) = self.heard.request(None) {
            text.push_str(&format!("\nThe last thing you heard: \"{heard}\""));
        }
        instructions.seeing.push_str(&text);
        instructions.hearing.push_str(&text);
        instructions
    }

    /// Sends GPT-Live the next slice of what everyone else is saying. A voice that just arrived
    /// goes first with what its client heard before the track did, at once.
    async fn listen(
        &self,
        live: &mut Live,
        feeds: &mut Feeds,
        clock: &mut Clock,
        me: &str,
    ) -> Result<()> {
        for late in feeds.take_prerolls(clock) {
            if late.identity != me
                && !is_system(&late.identity)
                && self.roster.audible(&late.identity)
            {
                live.append_audio(&late.samples).await?;
            }
        }
        let (n, pulled) = feeds.pull(clock, usize::MAX);
        if n == 0 {
            return Ok(());
        }
        let mut mix = vec![0i32; n];
        for (identity, samples) in pulled {
            if identity != me && !is_system(&identity) && self.roster.audible(&identity) {
                audio::mix_into(&mut mix, &samples);
            }
        }
        live.append_audio(&audio::clip(&mix)).await
    }

    async fn live_event(&mut self, live: &mut Live, voice: &Voice, event: Event) -> Result<()> {
        match event {
            Event::OutputAudio(samples) => {
                if samples
                    .iter()
                    .any(|s| s.unsigned_abs() > live::AUDIBLE as u16)
                {
                    self.last_output = Instant::now();
                }
                self.speak(voice, &samples)
            }
            Event::OutputTranscript {
                delta,
                start_ms,
                end_ms,
            } if self.waiting.is_some() => {
                if let Some(opening) = self.opening.as_mut() {
                    opening.transcript(&delta, start_ms, end_ms);
                }
            }
            Event::OutputTranscript {
                delta,
                start_ms,
                end_ms,
            } => {
                // A word's transcript arrives together with its audio, so the room hears it once
                // the audio queued ahead of it has played. GPT-Live's own timeline is no guide:
                // its audio arrives a few percent slower than real time.
                let queued = Duration::from_millis(voice.queued() as u64 * 1000 / LIVE_RATE as u64);
                self.captions
                    .delta(&delta, start_ms, end_ms, Instant::now() + queued);
            }
            Event::InputTranscript {
                delta,
                start_ms,
                end_ms,
            } => self.heard.push(delta, start_ms, end_ms),
            Event::Delegation { id, offset_ms } => {
                // Ring's ids are dlg_…; remember GPT-Live's own id for the replies.
                let ring_id = format!("dlg_{}", id.strip_prefix("item_").unwrap_or(&id));
                self.delegation_ids.insert(ring_id.clone(), id.clone());
                let now = Instant::now();
                self.unanswered.insert(
                    id,
                    Unanswered {
                        created: now,
                        since: now,
                        updates: 0,
                        request: None,
                    },
                );
                let due = Instant::now() + DELEGATION_GRACE;
                self.delegations.push((ring_id, offset_ms, due));
            }
            Event::Appended {
                client_event_id: Some(id),
            } => {
                if self.awaiting.remove(&id).is_some() {
                    self.delivered.insert(id.clone());
                    self.reporter.send(FromMedia::MessageDelivered {
                        ringid: self.ringid.clone(),
                        message_id: id,
                    });
                }
            }
            Event::Error {
                code,
                message,
                client_event_id,
            } => {
                self.rejected(live, client_event_id, &code, &message)
                    .await?
            }
            Event::FunctionCall {
                call_id,
                name,
                arguments,
            } => self.function_call(live, call_id, &name, &arguments).await?,
            Event::BackendFailed { message } => {
                tracing::warn!(ringid = %self.ringid, "the delegation backend failed: {message}")
            }
            Event::Closed { reason } => bail!("GPT-Live ended the session ({reason})"),
            Event::Appended { .. } | Event::Other => {}
        }
        Ok(())
    }

    async fn command(&mut self, live: &mut Live, command: RepControl) -> Result<()> {
        match command {
            RepControl::Message {
                message_id,
                kind,
                text,
                delegation_id,
            } => {
                if self.delivered.contains(&message_id) {
                    // A retry from ring-server of something GPT-Live already has.
                    self.reporter.send(FromMedia::MessageDelivered {
                        ringid: self.ringid.clone(),
                        message_id,
                    });
                    return Ok(());
                }
                if self.awaiting.contains_key(&message_id) {
                    // Already sent; its acknowledgement reports the delivery.
                    return Ok(());
                }
                if kind == MessageKind::Commentary {
                    self.last_commentary = Some(Instant::now());
                }
                if self.backend.is_some() {
                    return self
                        .relay_with_backend(live, message_id, kind, text, delegation_id)
                        .await;
                }
                let delegation_id = delegation_id.map(|id| self.live_delegation_id(&id));
                match (kind, &delegation_id) {
                    // Commentary is the answer the caller is waiting for. It also settles every
                    // earlier delegation (a correction delegates again and only the newest one
                    // gets an answer), and commentary without an id may answer any of them, so
                    // no progress update could follow an answer the caller already has.
                    (MessageKind::Commentary, Some(id)) => {
                        if let Some(answered) = self.unanswered.remove(id) {
                            self.unanswered
                                .retain(|_, open| open.created > answered.created);
                        }
                    }
                    (MessageKind::Commentary, None) => self.unanswered.clear(),
                    // Thinking means the silicon is working on it: give it more time.
                    (MessageKind::Thinking, Some(id)) => {
                        if let Some(open) = self.unanswered.get_mut(id) {
                            open.since = Instant::now();
                        }
                    }
                    (MessageKind::Thinking, None) => {}
                }
                live.append(
                    kind.as_str(),
                    &text,
                    delegation_id.as_deref(),
                    Some(&message_id),
                )
                .await?;
                self.awaiting.insert(
                    message_id,
                    PendingMessage {
                        kind: kind.as_str().into(),
                        text,
                        delegation_id,
                    },
                );
            }
            RepControl::Roster {
                roster,
                joined,
                left,
            } => {
                self.roster.replace(roster);
                for (account, verb) in [(joined, "joined"), (left, "left")] {
                    if let Some(account) = account.filter(|a| a.uuid != self.silicon.uuid) {
                        let who = describe(account.display_name.as_deref(), &account.id);
                        let note = format!("{who} {verb} the call.");
                        match self.waiting.as_mut() {
                            // Held until someone can hear the representative, so GPT-Live
                            // does not greet anyone who cannot hear it yet.
                            Some(waiting) => waiting.notes.push(note),
                            None => live.append("instructions", &note, None, None).await?,
                        }
                    }
                }
            }
            RepControl::Authority {
                account_uuid,
                identity,
            } => self.roster.set_authority(&account_uuid, &identity),
        }
        Ok(())
    }

    /// The backend asks the silicon something (`ask_silicon`): it reaches the silicon as a Ring
    /// delegation, and the silicon's commentary on it becomes the call's result. Or it hangs up
    /// (`end_call`).
    async fn function_call(
        &mut self,
        live: &mut Live,
        call_id: String,
        name: &str,
        arguments: &str,
    ) -> Result<()> {
        if name == END_CALL {
            tracing::info!(ringid = %self.ringid, "the delegation backend ends the call");
            self.hang_up.get_or_insert((Instant::now(), false));
            // Nothing is said after the goodbye: no progress updates on what is still open, and
            // the backend is not run again.
            self.unanswered.clear();
            return live
                .function_output(&call_id, "Hanging up now. Say nothing more.", None)
                .await;
        }
        let message = serde_json::from_str::<Value>(arguments)
            .ok()
            .and_then(|args| args["message"].as_str().map(|m| m.trim().to_owned()))
            .filter(|m| !m.is_empty());
        let message = match message {
            Some(message) if name == ASK_SILICON => message,
            _ => {
                tracing::warn!(ringid = %self.ringid, name, "the delegation backend made a call Ring cannot run");
                let output = format!("There is no tool {name:?} taking these arguments.");
                live.function_output(&call_id, &output, None).await?;
                return self.continue_backend(live).await;
            }
        };
        let ring_id = format!("dlg_{}", call_id.strip_prefix("call_").unwrap_or(&call_id));
        tracing::info!(ringid = %self.ringid, delegation_id = %ring_id, "the delegation backend asks the silicon");
        let now = Instant::now();
        self.asks.insert(ring_id.clone(), call_id);
        self.unanswered.insert(
            ring_id.clone(),
            Unanswered {
                created: now,
                since: now,
                updates: 0,
                request: Some(message.clone()),
            },
        );
        self.reporter.send(FromMedia::DelegationCreated {
            ringid: self.ringid.clone(),
            silicon_uuid: self.silicon.uuid.clone(),
            delegation_id: ring_id,
            request: Some(message),
        });
        Ok(())
    }

    /// After `end_call`, tells ring-server the silicon hangs up once the goodbye has played: the
    /// voice is quiet and nothing is left to play, or `HANG_UP_MAX` has passed. ring-server then
    /// takes the silicon off the call and stops this representative.
    fn hang_up_when_said(&mut self, voice: &Voice) {
        let Some((since, told)) = self.hang_up.as_mut() else {
            return;
        };
        if *told {
            return;
        }
        let said = voice.queued() == 0 && self.last_output.elapsed() >= HANG_UP_QUIET;
        if !said && since.elapsed() < HANG_UP_MAX {
            return;
        }
        *told = true;
        tracing::info!(ringid = %self.ringid, silicon = %self.silicon.id, "representative hangs up");
        self.reporter.send(FromMedia::RepresentativeHangup {
            ringid: self.ringid.clone(),
            silicon_uuid: self.silicon.uuid.clone(),
        });
    }

    /// With a backend, the silicon's commentary on one of its `ask_silicon` calls is that call's
    /// result, and commentary without one answers every call still waiting (as it settles every
    /// delegation without a backend). Anything else goes straight to GPT-Live as before, and to
    /// the backend too, so that what it does next knows it.
    async fn relay_with_backend(
        &mut self,
        live: &mut Live,
        message_id: String,
        kind: MessageKind,
        text: String,
        delegation_id: Option<String>,
    ) -> Result<()> {
        let name = self.silicon.label().to_owned();
        // An id the backend no longer waits on (its call ended) answers nothing here.
        let unaddressed = delegation_id.is_none();
        let asked = delegation_id.filter(|id| self.asks.contains_key(id));
        let answer = match (kind, asked) {
            (MessageKind::Commentary, Some(id)) => Some((vec![id], text.clone())),
            (MessageKind::Commentary, None) if unaddressed && !self.asks.is_empty() => Some((
                self.asks.keys().cloned().collect(),
                format!("{name} sent this without saying which question it answers: {text}"),
            )),
            (MessageKind::Thinking, Some(id)) => {
                // The silicon is working on it: give it more time.
                if let Some(open) = self.unanswered.get_mut(&id) {
                    open.since = Instant::now();
                }
                None
            }
            _ => None,
        };
        if let Some((ring_ids, output)) = answer {
            self.backend_sent.insert(
                message_id.clone(),
                PendingMessage {
                    kind: kind.as_str().into(),
                    text,
                    delegation_id: None,
                },
            );
            self.answer_asks(live, ring_ids, &output, Some(&message_id))
                .await?;
            self.delivered.insert(message_id.clone());
            self.reporter.send(FromMedia::MessageDelivered {
                ringid: self.ringid.clone(),
                message_id,
            });
            return Ok(());
        }
        let note = match kind {
            MessageKind::Commentary => format!("{name} told the call: {text}"),
            MessageKind::Thinking => format!("Background from {name}: {text}"),
        };
        live.append(kind.as_str(), &text, None, Some(&message_id))
            .await?;
        self.awaiting.insert(
            message_id,
            PendingMessage {
                kind: kind.as_str().into(),
                text,
                delegation_id: None,
            },
        );
        if self.asks.is_empty() {
            live.backend_message(&note, None).await
        } else {
            // Not between a call and its result.
            self.backend_notes.push(note);
            Ok(())
        }
    }

    /// Gives the backend `output` as the result of its calls `ring_ids`, then lets it continue.
    async fn answer_asks(
        &mut self,
        live: &mut Live,
        ring_ids: Vec<String>,
        output: &str,
        mut event_id: Option<&str>,
    ) -> Result<()> {
        for ring_id in ring_ids {
            self.unanswered.remove(&ring_id);
            if let Some(call_id) = self.asks.remove(&ring_id) {
                live.function_output(&call_id, output, event_id.take())
                    .await?;
            }
        }
        self.continue_backend(live).await
    }

    /// The backend continues once every call it made has a result, with what the silicon sent
    /// on its own meanwhile.
    async fn continue_backend(&mut self, live: &mut Live) -> Result<()> {
        if !self.asks.is_empty() {
            return Ok(());
        }
        for note in std::mem::take(&mut self.backend_notes) {
            live.backend_message(&note, None).await?;
        }
        live.run_backend().await
    }

    fn live_delegation_id(&self, ring_id: &str) -> String {
        match self.delegation_ids.get(ring_id) {
            Some(id) => id.clone(),
            None => match ring_id.strip_prefix("dlg_") {
                Some(rest) => format!("item_{rest}"),
                None => ring_id.to_owned(),
            },
        }
    }

    /// GPT-Live rejected an event. A message tied to a delegation it no longer knows (for
    /// example after a representative restart) is resent without the delegation so the silicon's
    /// reply still reaches the conversation.
    async fn rejected(
        &mut self,
        live: &mut Live,
        event_id: Option<String>,
        code: &str,
        message: &str,
    ) -> Result<()> {
        if let Some(pending) = event_id
            .as_ref()
            .and_then(|id| self.backend_sent.remove(id))
        {
            // The backend no longer waits for that call (its response ended, for example): the
            // silicon's answer goes to GPT-Live instead.
            let message_id = event_id.unwrap_or_default();
            tracing::info!(ringid = %self.ringid, %message_id, code, "the delegation backend refused an answer, giving it to GPT-Live: {message}");
            live.append(&pending.kind, &pending.text, None, Some(&message_id))
                .await?;
            self.awaiting.insert(message_id, pending);
            return Ok(());
        }
        let Some(pending) = event_id.as_ref().and_then(|id| self.awaiting.remove(id)) else {
            tracing::warn!(ringid = %self.ringid, code, "GPT-Live reported an error: {message}");
            return Ok(());
        };
        let message_id = event_id.unwrap_or_default();
        if pending.delegation_id.is_some() {
            tracing::info!(ringid = %self.ringid, %message_id, code, "resending a message without its delegation");
            live.append(&pending.kind, &pending.text, None, Some(&message_id))
                .await?;
            self.awaiting.insert(
                message_id,
                PendingMessage {
                    delegation_id: None,
                    ..pending
                },
            );
        } else {
            tracing::warn!(ringid = %self.ringid, %message_id, code, "GPT-Live rejected a message: {message}");
        }
        Ok(())
    }

    /// Keeps the caller informed while the silicon works on a delegation, so the representative
    /// never goes quiet on them.
    async fn update_unanswered(&mut self, live: &mut Live) -> Result<()> {
        let held = self.last_output.elapsed() < UPDATE_AFTER_QUIET
            || self
                .last_commentary
                .is_some_and(|t| t.elapsed() < UPDATE_AFTER_ANSWER)
            || self
                .last_update
                .is_some_and(|t| t.elapsed() < UPDATE_SPACING);
        if held {
            return Ok(());
        }
        // The oldest request that is due goes first.
        let Some((id, stage)) = self
            .unanswered
            .iter()
            .filter_map(|(id, open)| Some((open.created, id, open.due(Duration::ZERO)?)))
            .min_by_key(|(created, ..)| *created)
            .map(|(_, id, stage)| (id.clone(), stage))
        else {
            return Ok(());
        };
        // Others at the same stage and due soon are covered by this update.
        let mut covered: Vec<_> = self
            .unanswered
            .iter_mut()
            .filter(|(_, open)| open.due(UPDATE_SPACING) == Some(stage))
            .map(|(id, open)| {
                open.updates += 1;
                (open.created, id.clone(), open.request.clone())
            })
            .collect();
        covered.sort_by_key(|(created, ..)| *created);
        let ids: Vec<String> = covered.iter().map(|(_, id, _)| id.clone()).collect();
        let requests: Vec<String> = covered.into_iter().filter_map(|(.., r)| r).collect();
        self.last_update = Some(Instant::now());
        let update = progress_update(stage, &requests);
        if self.backend.is_none() {
            return live.append("commentary", &update, Some(&id), None).await;
        }
        if stage == 0 {
            // GPT-Live delegated to the backend, not to these calls: no delegation id.
            return live.append("commentary", &update, None, None).await;
        }
        // The backend waits for these calls: the follow-up is their result, so it can carry on,
        // and the silicon's answer goes straight to the call when it comes.
        let name = self.silicon.label().to_owned();
        let output = format!(
            "No answer from {name} yet. Tell them you will come back to it as soon as you have \
             it, and carry on; {name}'s answer reaches the call by itself when it comes."
        );
        self.answer_asks(live, ids, &output, None).await
    }

    fn flush_delegations(&mut self, all: bool) {
        let now = Instant::now();
        let (due, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.delegations)
            .into_iter()
            .partition(|(_, _, at)| all || *at <= now);
        self.delegations = waiting;
        for (delegation_id, offset_ms, _) in due {
            let request = self
                .heard
                .request(offset_ms)
                .or_else(|| self.captions.last_utterance());
            if let Some(open) = self
                .delegation_ids
                .get(&delegation_id)
                .and_then(|id| self.unanswered.get_mut(id))
            {
                open.request = request.clone();
            }
            self.reporter.send(FromMedia::DelegationCreated {
                ringid: self.ringid.clone(),
                silicon_uuid: self.silicon.uuid.clone(),
                delegation_id,
                request,
            });
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.flush_delegations(true);
    }
}

/// What GPT-Live heard from the others, on its own timeline, to describe what a delegation is about.
#[derive(Default)]
struct Heard {
    words: VecDeque<(i64, i64, String)>,
}

/// Pauses longer than this split what was heard into separate requests.
const HEARD_GAP_MS: i64 = 1500;

impl Heard {
    fn push(&mut self, delta: String, start_ms: i64, end_ms: i64) {
        self.words.push_back((start_ms, end_ms, delta));
        while self
            .words
            .front()
            .is_some_and(|(start, _, _)| *start < end_ms - 120_000)
        {
            self.words.pop_front();
        }
    }

    /// The run of speech that ended closest before `offset_ms`.
    fn request(&self, offset_ms: Option<i64>) -> Option<String> {
        let limit = offset_ms.map_or(i64::MAX, |o| o + 1000);
        let words: Vec<_> = self
            .words
            .iter()
            .filter(|(start, _, _)| *start <= limit)
            .collect();
        let mut first = words.len().checked_sub(1)?;
        while first > 0 && words[first].0 - words[first - 1].1 <= HEARD_GAP_MS {
            first -= 1;
        }
        let text: String = words[first..].iter().map(|(_, _, w)| w.as_str()).collect();
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }
}

/// Segments the representative's output transcript into utterances.
struct Captions {
    reporter: Reporter,
    ringid: String,
    account_uuid: String,
    /// Offsets are measured from when the representative joined the room.
    joined_at: Instant,
    current: Option<Utterance>,
    last: Option<String>,
}

struct Utterance {
    segment_id: String,
    text: String,
    /// GPT-Live timeline, for finding pauses.
    end_ms: i64,
    /// When the room hears the first word.
    heard_at: Instant,
    updated: Instant,
    partial_at: Option<Instant>,
    dirty: bool,
}

/// A pause this long on GPT-Live's timeline after a finished sentence starts a new utterance;
/// mid-sentence it takes `CAPTION_LONG_GAP_MS`.
const CAPTION_GAP_MS: i64 = 1200;
const CAPTION_LONG_GAP_MS: i64 = 3000;
/// No new words for this long ends the utterance (`CAPTION_LONG_IDLE` mid-sentence).
const CAPTION_IDLE: Duration = Duration::from_millis(1500);
const CAPTION_LONG_IDLE: Duration = Duration::from_secs(3);
const PARTIAL_INTERVAL: Duration = Duration::from_millis(300);

impl Utterance {
    fn sentence_ended(&self) -> bool {
        live::spoken(&self.text).ends_with(['.', '?', '!', '…', '。', '？', '！'])
    }

    /// Whether a pause of `gap_ms` (timeline) or `idle` (no new words) ends this utterance.
    fn ended_by(&self, gap_ms: i64, idle: Duration) -> bool {
        if self.sentence_ended() {
            gap_ms > CAPTION_GAP_MS || idle >= CAPTION_IDLE
        } else {
            gap_ms > CAPTION_LONG_GAP_MS || idle >= CAPTION_LONG_IDLE
        }
    }
}

impl Captions {
    fn new(reporter: Reporter, ringid: String, account_uuid: String, joined_at: Instant) -> Self {
        Self {
            reporter,
            ringid,
            account_uuid,
            joined_at,
            current: None,
            last: None,
        }
    }

    fn delta(&mut self, delta: &str, start_ms: i64, end_ms: i64, heard_at: Instant) {
        if self
            .current
            .as_ref()
            .is_some_and(|u| u.ended_by(start_ms - u.end_ms, Duration::ZERO))
        {
            self.finish();
        }
        let utterance = self.current.get_or_insert_with(|| Utterance {
            segment_id: new_segment_id(),
            text: String::new(),
            end_ms,
            heard_at,
            updated: Instant::now(),
            partial_at: None,
            dirty: false,
        });
        utterance.text.push_str(delta);
        utterance.end_ms = utterance.end_ms.max(end_ms);
        utterance.updated = Instant::now();
        utterance.dirty = true;
        self.partial();
    }

    fn tick(&mut self) {
        if self
            .current
            .as_ref()
            .is_some_and(|u| u.ended_by(0, u.updated.elapsed()))
        {
            self.finish();
        } else {
            self.partial();
        }
    }

    fn partial(&mut self) {
        let Some(u) = self.current.as_mut() else {
            return;
        };
        if !u.dirty || u.partial_at.is_some_and(|t| t.elapsed() < PARTIAL_INTERVAL) {
            return;
        }
        let text = live::spoken(&u.text);
        if text.is_empty() {
            return;
        }
        u.dirty = false;
        u.partial_at = Some(Instant::now());
        self.reporter.send(FromMedia::SpeechPartial {
            ringid: self.ringid.clone(),
            account_uuid: self.account_uuid.clone(),
            segment_id: u.segment_id.clone(),
            text,
        });
    }

    fn finish(&mut self) {
        let Some(u) = self.current.take() else { return };
        let text = live::spoken(&u.text);
        if text.is_empty() {
            return;
        }
        self.last = Some(text.clone());
        self.reporter.send(FromMedia::SpeechFinal {
            ringid: self.ringid.clone(),
            account_uuid: self.account_uuid.clone(),
            segment_id: u.segment_id,
            text,
            offset_ms: Some(signed_ms(u.heard_at, self.joined_at).max(0)),
        });
    }

    fn last_utterance(&self) -> Option<String> {
        self.current
            .as_ref()
            .map(|u| live::spoken(&u.text))
            .filter(|t| !t.is_empty())
            .or_else(|| self.last.clone())
    }
}
