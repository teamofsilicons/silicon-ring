//! Measurement harness: drives real GPT-Live sessions the way the representative does and
//! measures what the model does. It is not part of any build. To run it, include it into
//! representative.rs as a child module (see README.md here), so it can use the representative's
//! own instructions, opening request, progress-update text and `Opening` detector.
//!
//! HARNESS_DIR=<folder> HARNESS_SCENARIO=opening|delegation|responses|transcribe|readback|probe
//! RING_GPT_LIVE_MODEL=<model> HARNESS_RUNS=n HARNESS_NOISE=<peak>
//! cargo test -p silicon-ring-media harness -- --ignored --nocapture

use std::{
    collections::VecDeque,
    io::Write as _,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

use super::*;

const VOICE: &str = "gleam";
const CONTEXT: &str = "You answer the customer line for Oak and Ember, a small furniture shop. \
                       Sam is a customer.";
const START: &str = "Hi Sam, this is Juniper from Oak and Ember Furniture. I'm calling about \
                     your recent order. Do you have a minute?";
const ANSWER: &str = "The blue standing desk shipped this morning with UPS and should arrive \
                      on Thursday.";

fn dir() -> PathBuf {
    PathBuf::from(std::env::var("HARNESS_DIR").expect("HARNESS_DIR"))
}

fn key() -> String {
    std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY")
}

/// Sessions use `live::model()` (RING_GPT_LIVE_MODEL), one model per process; only the raw
/// probe takes HARNESS_MODELS.
fn models() -> Vec<String> {
    vec![live::model().to_owned()]
}

fn probe_models() -> Vec<String> {
    std::env::var("HARNESS_MODELS")
        .unwrap_or_else(|_| "gpt-live-1,gpt-live-1.1".into())
        .split(',')
        .map(str::to_owned)
        .collect()
}

fn client() -> Value {
    live::client_delegation()
}

fn runs() -> usize {
    std::env::var("HARNESS_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3)
}

fn silicon() -> Account {
    Account {
        uuid: "00000000-0000-4000-8000-000000000001".into(),
        id: "si:juniper".into(),
        kind: AccountKind::Silicon,
        display_name: Some("Juniper".into()),
        pfp_url: None,
    }
}

fn roster() -> Roster {
    Roster::new(vec![RosterMember {
        uuid: "00000000-0000-4000-8000-000000000002".into(),
        id: "c:sam".into(),
        display_name: Some("Sam".into()),
        kind: AccountKind::Carbon,
        identity: Some("carbon:00000000-0000-4000-8000-000000000002:dev".into()),
    }])
}

fn speech(name: &str) -> Vec<i16> {
    let bytes = std::fs::read(dir().join("speech").join(format!("{name}.pcm"))).expect("speech");
    audio::pcm_samples(&bytes)
}

fn emit(record: Value) {
    let line = record.to_string();
    println!("RESULT {line}");
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir().join("results.jsonl"))
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0).round()
}

/// Words for comparison: lowercase alphanumerics, "dr" as "doctor".
fn words(text: &str) -> Vec<String> {
    live::spoken(text)
        .split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .map(|w| if w == "dr" { "doctor".into() } else { w })
        .collect()
}

fn wer(reference: &str, hypothesis: &str) -> f64 {
    let r = words(reference);
    let h = words(hypothesis);
    let mut prev: Vec<usize> = (0..=h.len()).collect();
    for i in 1..=r.len() {
        let mut cur = vec![i; h.len() + 1];
        for j in 1..=h.len() {
            let sub = prev[j - 1] + usize::from(r[i - 1] != h[j - 1]);
            cur[j] = sub.min(prev[j] + 1).min(cur[j - 1] + 1);
        }
        prev = cur;
    }
    prev[h.len()] as f64 / r.len().max(1) as f64
}

fn brackets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(['[', '(', '<', '*']) {
        let open = rest[i..].chars().next().unwrap();
        let close = match open {
            '[' => ']',
            '(' => ')',
            '<' => '>',
            _ => '*',
        };
        match rest[i + 1..].find(close) {
            Some(j) => {
                out.push(rest[i..i + 2 + j].to_owned());
                rest = &rest[i + 2 + j..];
            }
            None => break,
        }
    }
    out
}

/// One GPT-Live session paced like the representative: 20 ms ticks of input (queued speech,
/// otherwise digital silence), every event timestamped from `session.started`.
struct Run {
    live: Live,
    started: Instant,
    sent: u64,
    queue: VecDeque<i16>,
    out: Vec<(f64, String)>,
    inp: Vec<(f64, i64, i64, String)>,
    out_audio: Vec<i16>,
    first_audible: Option<f64>,
    last_audible: Option<Instant>,
    audible_at: Vec<f64>,
    last_event: Instant,
    max_gap: Duration,
    /// Output chunks: all zero, peak <= SILENT, peak <= AUDIBLE, louder.
    chunks: [u64; 4],
    /// Quiet chunks (peak <= AUDIBLE) that are not all zeros: their peaks.
    quiet_peaks: Vec<u16>,
    delegations: Vec<(String, f64, Option<i64>)>,
    calls: Vec<(String, String, String, f64)>,
    backend_failed: Vec<String>,
    acks: Vec<(String, f64)>,
    errors: Vec<String>,
    closed: Option<String>,
    opening: Option<Opening>,
    opening_done: Option<f64>,
    /// HARNESS_NOISE: a white-noise floor of this peak amplitude under all input.
    noise: i32,
    seed: u64,
}

fn noise_level() -> i32 {
    std::env::var("HARNESS_NOISE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

impl Run {
    fn new(live: Live) -> Self {
        let now = Instant::now();
        Self {
            live,
            started: now,
            sent: 0,
            queue: VecDeque::new(),
            out: Vec::new(),
            inp: Vec::new(),
            out_audio: Vec::new(),
            first_audible: None,
            last_audible: None,
            audible_at: Vec::new(),
            last_event: now,
            max_gap: Duration::ZERO,
            chunks: [0; 4],
            quiet_peaks: Vec::new(),
            delegations: Vec::new(),
            calls: Vec::new(),
            backend_failed: Vec::new(),
            acks: Vec::new(),
            errors: Vec::new(),
            closed: None,
            opening: None,
            opening_done: None,
            noise: noise_level(),
            seed: 0x9E3779B97F4A7C15,
        }
    }

    fn t(&self) -> f64 {
        ms(self.started.elapsed())
    }

    fn quiet_for(&self) -> Duration {
        self.last_audible
            .map_or(self.started.elapsed(), |t| t.elapsed())
    }

    async fn tick(&mut self) -> Result<()> {
        let due = (self.started.elapsed().as_nanos() * LIVE_RATE as u128 / 1_000_000_000) as u64;
        let n = due.saturating_sub(self.sent) as usize;
        if n == 0 {
            return Ok(());
        }
        let mut chunk = Vec::with_capacity(n);
        for _ in 0..n {
            let mut s = self.queue.pop_front().unwrap_or(0) as i32;
            if self.noise > 0 {
                self.seed ^= self.seed << 13;
                self.seed ^= self.seed >> 7;
                self.seed ^= self.seed << 17;
                s += (self.seed % (2 * self.noise as u64 + 1)) as i32 - self.noise;
            }
            chunk.push(s.clamp(i16::MIN as i32, i16::MAX as i32) as i16);
        }
        self.sent += n as u64;
        self.live.append_audio(&chunk).await
    }

    fn event(&mut self, event: Event) {
        let gap = self.last_event.elapsed();
        self.max_gap = self.max_gap.max(gap);
        self.last_event = Instant::now();
        let t = self.t();
        match event {
            Event::OutputAudio(samples) => {
                let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
                let class = if peak == 0 {
                    0
                } else if peak <= SILENT as u16 {
                    1
                } else if peak <= live::AUDIBLE as u16 {
                    2
                } else {
                    3
                };
                self.chunks[class] += 1;
                if class == 1 || class == 2 {
                    self.quiet_peaks.push(peak);
                }
                if class == 3 {
                    self.first_audible.get_or_insert(t);
                    self.last_audible = Some(Instant::now());
                    self.audible_at.push(t);
                }
                if let Some(opening) = self.opening.as_mut()
                    && self.opening_done.is_none()
                    && opening.push(&samples)
                {
                    self.opening_done = Some(t);
                }
                self.out_audio.extend(samples);
            }
            Event::OutputTranscript {
                delta,
                start_ms,
                end_ms,
            } => {
                if let Some(opening) = self.opening.as_mut() {
                    opening.transcript(&delta, start_ms, end_ms);
                }
                self.out.push((t, delta));
            }
            Event::InputTranscript {
                delta,
                start_ms,
                end_ms,
            } => self.inp.push((t, start_ms, end_ms, delta)),
            Event::Delegation { id, offset_ms } => self.delegations.push((id, t, offset_ms)),
            Event::FunctionCall {
                call_id,
                name,
                arguments,
            } => self.calls.push((call_id, name, arguments, t)),
            Event::BackendFailed { message } => self.backend_failed.push(message),
            Event::Appended {
                client_event_id: Some(id),
            } => self.acks.push((id, t)),
            Event::Error { code, message, .. } => self.errors.push(format!("{code}: {message}")),
            Event::Closed { reason } => self.closed = Some(reason),
            _ => {}
        }
    }

    /// Runs the session until `done` holds or `max` passes.
    async fn pump(&mut self, max: Duration, done: impl Fn(&Run) -> bool) -> Result<()> {
        let until = Instant::now() + max;
        let mut tick = audio::tick_interval();
        while Instant::now() < until && !done(self) && self.closed.is_none() {
            tokio::select! {
                _ = tick.tick() => self.tick().await?,
                event = self.live.next_event() => {
                    let event = event?;
                    self.event(event);
                }
            }
        }
        Ok(())
    }

    fn out_between(&self, from: f64, to: f64) -> String {
        self.out
            .iter()
            .filter(|(t, _)| *t >= from && *t < to)
            .map(|(_, d)| d.as_str())
            .collect()
    }

    fn inp_between(&self, from: f64, to: f64) -> String {
        self.inp
            .iter()
            .filter(|(t, ..)| *t >= from && *t < to)
            .map(|(.., d)| d.as_str())
            .collect()
    }

    fn first_audible_after(&self, from: f64) -> Option<f64> {
        self.audible_at.iter().copied().find(|t| *t >= from)
    }

    fn save(&self, name: &str) {
        let _ = std::fs::write(
            dir().join("out").join(format!("{name}.wav")),
            audio::wav_bytes(&self.out_audio, LIVE_RATE),
        );
    }

    fn common(&self) -> Value {
        let all_out: String = self.out.iter().map(|(_, d)| d.as_str()).collect();
        let all_in: String = self.inp.iter().map(|(.., d)| d.as_str()).collect();
        let mut peaks = self.quiet_peaks.clone();
        peaks.sort_unstable();
        json!({
            "max_event_gap_ms": ms(self.max_gap),
            "chunks_zero_quiet_lowaudible_audible": self.chunks,
            "quiet_nonzero_peak_median": peaks.get(peaks.len() / 2),
            "quiet_nonzero_peak_max": peaks.last(),
            "out_brackets": brackets(&all_out),
            "in_brackets": brackets(&all_in),
            "errors": self.errors,
            "closed": self.closed,
        })
    }
}

fn merge(mut a: Value, b: Value) -> Value {
    if let (Some(a), Value::Object(b)) = (a.as_object_mut(), b) {
        a.extend(b);
    }
    a
}

async fn opening(model: &str, run: usize) -> Result<()> {
    let t0 = Instant::now();
    let live = Live::connect(
        &key(),
        VOICE,
        &instructions(&silicon(), CONTEXT, &roster()).hearing,
        Some(&opening_request(START)),
        &client(),
    )
    .await?;
    let connect = t0.elapsed();
    let mut r = Run::new(live);
    r.opening = Some(Opening::default());
    // As while the call rings: digital silence in, nothing played. Then keep listening a while.
    r.pump(Duration::from_secs(22), |_| false).await?;
    let opening = r.opening.take().unwrap();
    let said = opening.text.clone();
    let done = r.opening_done;
    let after = done.map(|d| r.out_between(d + 300.0, f64::MAX));
    emit(merge(
        json!({
            "scenario": "opening", "model": model, "run": run,
            "connect_ms": ms(connect),
            "first_audible_ms": r.first_audible,
            "first_transcript_ms": r.out.first().map(|(t, _)| *t),
            "opening_finished_ms": done,
            "opening_kept_ms": opening.audio.len() as u64 * 1000 / LIVE_RATE as u64,
            "opening_said": live::spoken(&said),
            "opening_exact": words(&said) == words(START),
            "opening_wer": wer(START, &said),
            "spoke_after_opening": after.map(|a| live::spoken(&a)),
        }),
        r.common(),
    ));
    r.save(&format!("opening-{model}-{run}"));
    r.live.close().await;
    Ok(())
}

async fn client_delegation_run(model: &str, run: usize) -> Result<()> {
    let t0 = Instant::now();
    let live = Live::connect(
        &key(),
        VOICE,
        &instructions(&silicon(), CONTEXT, &roster()).hearing,
        None,
        &client(),
    )
    .await?;
    let connect = t0.elapsed();
    let mut r = Run::new(live);
    r.pump(Duration::from_millis(1500), |_| false).await?;
    let speech_start = r.t();
    r.queue.extend(speech("ask"));
    r.pump(Duration::from_secs(10), |r| r.queue.is_empty())
        .await?;
    let speech_end = r.t();
    r.pump(Duration::from_secs(15), |r| !r.delegations.is_empty())
        .await?;
    let Some((dlg, dlg_at, _)) = r.delegations.first().cloned() else {
        emit(merge(
            json!({"scenario": "delegation", "model": model, "run": run, "delegated": false,
                   "heard": r.inp_between(0.0, f64::MAX), "said": r.out_between(0.0, f64::MAX)}),
            r.common(),
        ));
        r.live.close().await;
        return Ok(());
    };
    // The representative's first progress update: 12 s after the delegation, once GPT-Live has
    // been quiet for 1.5 s.
    let still_checking = Duration::from_secs(12);
    let start = r.started;
    r.pump(Duration::from_secs(30), |r| {
        start.elapsed().as_millis() as f64 >= dlg_at + still_checking.as_millis() as f64
            && r.quiet_for() >= Duration::from_millis(1500)
    })
    .await?;
    let request = r.inp_between(speech_start, f64::MAX);
    let update = progress_update(0, &[request.trim().to_owned()]);
    let update_at = r.t();
    r.live
        .append("commentary", &update, Some(&dlg), Some("msg_update"))
        .await?;
    r.pump(Duration::from_secs(25), |r| {
        start.elapsed().as_millis() as f64 >= dlg_at + 22_000.0
            && r.quiet_for() >= Duration::from_millis(1500)
    })
    .await?;
    let answer_at = r.t();
    r.live
        .append("commentary", ANSWER, Some(&dlg), Some("msg_answer"))
        .await?;
    r.pump(Duration::from_secs(12), |_| false).await?;
    let ack = |id: &str| r.acks.iter().find(|(a, _)| a == id).map(|(_, t)| *t);
    let answer_said = r.out_between(answer_at, f64::MAX);
    emit(merge(
        json!({
            "scenario": "delegation", "model": model, "run": run, "delegated": true,
            "connect_ms": ms(connect),
            "heard": live::spoken(&request),
            "heard_wer": wer("Hi, could you check whether my order for the blue standing desk has shipped yet?", &request),
            "reply_audible_after_speech_ms": r.first_audible_after(speech_end).map(|t| t - speech_end),
            "delegation_after_speech_ms": dlg_at - speech_end,
            "delegations": r.delegations.len(),
            "said_before_update": live::spoken(&r.out_between(speech_start, update_at)),
            "update_ack_ms": ack("msg_update").map(|t| t - update_at),
            "update_audible_ms": r.first_audible_after(update_at).filter(|t| *t < answer_at).map(|t| t - update_at),
            "update_said": live::spoken(&r.out_between(update_at, answer_at)),
            "answer_ack_ms": ack("msg_answer").map(|t| t - answer_at),
            "answer_audible_ms": r.first_audible_after(answer_at).map(|t| t - answer_at),
            "answer_said": live::spoken(&answer_said),
            "answer_has_thursday_ups": answer_said.contains("Thursday") && answer_said.contains("UPS"),
        }),
        r.common(),
    ));
    r.save(&format!("delegation-{model}-{run}"));
    r.live.close().await;
    Ok(())
}

/// Main's default representative: Responses delegation to gpt-6.1-terra with `ask_silicon`.
async fn responses(model: &str, run: usize) -> Result<()> {
    let backend = std::env::var("HARNESS_BACKEND").unwrap_or_else(|_| "gpt-6.1-terra".into());
    let t0 = Instant::now();
    let live = Live::connect(
        &key(),
        VOICE,
        &instructions(&silicon(), CONTEXT, &roster()).hearing,
        Some(&opening_request(START)),
        &super::delegation(Some(&backend), &silicon(), CONTEXT, &roster()),
    )
    .await?;
    let connect = t0.elapsed();
    let mut r = Run::new(live);
    r.opening = Some(Opening::default());
    r.pump(Duration::from_secs(14), |r| r.opening_done.is_some())
        .await?;
    r.pump(Duration::from_millis(800), |_| false).await?;
    let opening = r.opening.take().unwrap();
    let speech_start = r.t();
    r.queue.extend(speech("ask"));
    r.pump(Duration::from_secs(10), |r| r.queue.is_empty())
        .await?;
    let speech_end = r.t();
    r.pump(Duration::from_secs(45), |r| {
        !r.calls.is_empty() || !r.backend_failed.is_empty()
    })
    .await?;
    let call = r.calls.first().cloned();
    let mut answer_at = None;
    if let Some((call_id, _, _, _)) = &call {
        // The silicon's reply, as the representative returns it.
        r.pump(Duration::from_secs(2), |_| false).await?;
        answer_at = Some(r.t());
        r.live.function_output(call_id, ANSWER, None).await?;
        r.live.run_backend().await?;
        r.pump(Duration::from_secs(20), |_| false).await?;
    }
    let answer_said = answer_at
        .map(|a| r.out_between(a, f64::MAX))
        .unwrap_or_default();
    emit(merge(
        json!({
            "scenario": "responses", "model": model, "backend": backend, "run": run,
            "connect_ms": ms(connect),
            "opening_first_audible_ms": r.first_audible,
            "opening_exact": words(&opening.text) == words(START),
            "heard": live::spoken(&r.inp_between(speech_start, f64::MAX)),
            "reply_audible_after_speech_ms": r.first_audible_after(speech_end).map(|t| t - speech_end),
            "said_before_answer": live::spoken(&r.out_between(speech_start, answer_at.unwrap_or(f64::MAX))),
            "function_call": call.as_ref().map(|(_, n, a, t)| json!({"name": n, "arguments": a, "after_speech_ms": t - speech_end})),
            "answer_audible_ms": answer_at.and_then(|a| r.first_audible_after(a).map(|t| t - a)),
            "answer_said": live::spoken(&answer_said),
            "answer_has_thursday_ups": answer_said.contains("Thursday") && answer_said.contains("UPS"),
            "client_delegations": r.delegations.len(),
            "backend_failed": r.backend_failed,
        }),
        r.common(),
    ));
    r.save(&format!("responses-{model}-{run}"));
    r.live.close().await;
    Ok(())
}

const SENTENCES: [(&str, &str); 3] = [
    (
        "t1",
        "I'd like to move my appointment with Doctor Patel from Tuesday morning to Thursday afternoon, if that still works for you.",
    ),
    (
        "t2",
        "The meeting with Anika and Joaquin got pushed back, so please send the slides to Marguerite before lunch.",
    ),
    (
        "t3",
        "Can you remind me which hotel we stayed at in Lisbon last spring? I think it was near the river.",
    ),
];
const SPANISH: &str =
    "Hola, ¿me puedes decir a qué hora sale el tren para Valencia mañana por la mañana?";

async fn transcribe(model: &str, voice: &str) -> Result<()> {
    let live = Live::connect(
        &key(),
        VOICE,
        &instructions(&silicon(), CONTEXT, &roster()).hearing,
        None,
        &client(),
    )
    .await?;
    let mut r = Run::new(live);
    r.pump(Duration::from_secs(1), |_| false).await?;
    let mut clips: Vec<(String, String, Vec<i16>)> = if voice == "es" {
        vec![("es".into(), SPANISH.into(), speech("es"))]
    } else {
        SENTENCES
            .iter()
            .map(|(k, text)| {
                (
                    k.to_string(),
                    text.to_string(),
                    speech(&format!("{k}-{voice}")),
                )
            })
            .collect()
    };
    let mut windows = Vec::new();
    for (key, text, samples) in clips.drain(..) {
        let from = r.t();
        r.queue.extend(samples);
        r.pump(Duration::from_secs(15), |r| r.queue.is_empty())
            .await?;
        r.pump(Duration::from_secs(5), |_| false).await?;
        windows.push((key, text, from, r.t()));
    }
    // Non-speech: white noise, then a hum.
    let noise_from = r.t();
    let mut seed = 0x2545F4914F6CDD1Du64;
    let noise: Vec<i16> = (0..LIVE_RATE as usize * 3 / 2)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed % 6001) as i32 - 3000) as i16
        })
        .collect();
    let hum: Vec<i16> = (0..LIVE_RATE as usize * 3 / 2)
        .map(|i| {
            (4000.0 * (2.0 * std::f64::consts::PI * 220.0 * i as f64 / LIVE_RATE as f64).sin())
                as i16
        })
        .collect();
    r.queue.extend(noise);
    r.queue.extend(vec![0; LIVE_RATE as usize]);
    r.queue.extend(hum);
    r.pump(Duration::from_secs(10), |r| r.queue.is_empty())
        .await?;
    r.pump(Duration::from_secs(4), |_| false).await?;
    for (key, text, from, to) in &windows {
        let heard = r.inp_between(*from, *to);
        emit(json!({
            "scenario": "transcribe", "model": model, "voice": voice, "clip": key, "noise": noise_level(),
            "wer": wer(text, &heard), "heard": heard.trim(),
        }));
    }
    emit(merge(
        json!({
            "scenario": "transcribe-session", "model": model, "voice": voice, "noise": noise_level(),
            "noise_heard": r.inp_between(noise_from, f64::MAX),
            "said": live::spoken(&r.out_between(0.0, f64::MAX)),
            "delegations": r.delegations.len(),
        }),
        r.common(),
    ));
    r.save(&format!("transcribe-{model}-{voice}"));
    r.live.close().await;
    Ok(())
}

static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;
impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        LOG.lock()
            .unwrap()
            .push(String::from_utf8_lossy(buf).into_owned());
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

const READBACKS: [(&str, &str); 3] = [
    (
        "greeting",
        "Hi, you've reached Juniper. I can't take your call right now, but leave a message and I'll get back to you soon.",
    ),
    (
        "booking",
        "Your table for four at Osteria Marconi is confirmed for seven thirty on Friday the twelfth.",
    ),
    (
        "long",
        "Hi Sam, it's Juniper from Oak and Ember. I checked on your order this afternoon. The blue standing desk left our warehouse this morning and the courier expects to deliver it on Thursday between nine and noon. Someone will need to sign for it, so if nobody will be home, reply to the tracking email and they can leave it with a neighbour or hold it at the depot. The matching cable tray is on back order and should follow next week at no extra cost. Call me back if anything changes.",
    ),
];

async fn readback(model: &str, run: usize) -> Result<()> {
    for (key, text) in READBACKS {
        LOG.lock().unwrap().clear();
        let t0 = Instant::now();
        let result = live::synthesize(&super::harness::key(), VOICE, text).await;
        let elapsed = t0.elapsed();
        let log = LOG.lock().unwrap().concat();
        let retries = log.matches("Natural Voice readback failed").count();
        let reasons: Vec<String> = log
            .lines()
            .filter(|l| l.contains("readback failed"))
            .map(|l| {
                l.split("readback failed:")
                    .nth(1)
                    .unwrap_or(l)
                    .trim()
                    .to_owned()
            })
            .collect();
        match result {
            Ok(samples) => {
                let _ = std::fs::write(
                    dir()
                        .join("out")
                        .join(format!("readback-{model}-{key}-{run}.wav")),
                    audio::wav_bytes(&samples, LIVE_RATE),
                );
                emit(json!({
                    "scenario": "readback", "model": model, "run": run, "text": key, "ok": true,
                    "elapsed_ms": ms(elapsed), "audio_ms": samples.len() as u64 * 1000 / LIVE_RATE as u64,
                    "failed_attempts": retries, "reasons": reasons,
                }))
            }
            Err(e) => emit(json!({
                "scenario": "readback", "model": model, "run": run, "text": key, "ok": false,
                "elapsed_ms": ms(elapsed), "error": format!("{e:#}"),
                "failed_attempts": retries, "reasons": reasons,
            })),
        }
    }
    Ok(())
}

/// Raw `session.start` with or without standby settings over the WebSocket transport.
async fn probe(model: &str, standby: bool) -> Result<()> {
    let mut request = "wss://api.openai.com/v1/live/sessions".into_client_request()?;
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {}", key()).parse()?);
    let (mut socket, _) = connect_async(request).await?;
    let mut session = json!({
        "model": model,
        "instructions": "You are a friendly assistant on a phone call. Greet whoever speaks.",
        "audio": {"format": {"type": "audio/pcm", "rate": LIVE_RATE}, "output": {"voice": VOICE}},
        "delegation": {"type": "client"},
    });
    if standby {
        session["wake_policy"] = json!({"type": "speech", "vad_threshold": 0.5});
        if std::env::var("PROBE_WAKE_ONLY").is_err() {
            session["idle_timeout_s"] = json!(10);
        }
    }
    socket
        .send(Message::Text(
            json!({"type": "session.start", "session": session})
                .to_string()
                .into(),
        ))
        .await?;
    let started = Instant::now();
    let mut types: Vec<(f64, String)> = Vec::new();
    let mut first: Option<Value> = None;
    let mut audio_events = 0u32;
    let mut audio_gap = Duration::ZERO;
    let mut last_audio = Instant::now();
    let mut sent = 0u64;
    let mut tick = audio::tick_interval();
    let ask = speech("ask");
    let mut said_at: Option<u64> = None;
    loop {
        if started.elapsed() > Duration::from_secs(40) {
            break;
        }
        tokio::select! {
            _ = tick.tick() => {
                if first.as_ref().is_some_and(|f| f["type"] == "session.started") {
                    let due = (started.elapsed().as_nanos() * LIVE_RATE as u128 / 1_000_000_000) as u64;
                    let n = due.saturating_sub(sent) as usize;
                    // Speech at 22 s (after any idle timeout), silence otherwise.
                    let speech_at = LIVE_RATE as u64 * 22;
                    let chunk: Vec<i16> = (0..n as u64).map(|k| {
                        let i = sent + k;
                        if i >= speech_at && ((i - speech_at) as usize) < ask.len() {
                            said_at.get_or_insert(i);
                            ask[(i - speech_at) as usize]
                        } else { 0 }
                    }).collect();
                    sent += n as u64;
                    if n > 0 {
                        let audio = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, audio::pcm_bytes(&chunk));
                        socket.send(Message::Text(json!({"type": "session.input_audio.append", "audio": audio}).to_string().into())).await?;
                    }
                }
            }
            message = socket.next() => {
                let Some(message) = message else { break };
                let Message::Text(text) = message? else { continue };
                let event: Value = serde_json::from_str(&text)?;
                let kind = event["type"].as_str().unwrap_or_default().to_owned();
                if first.is_none() {
                    let mut shown = event.clone();
                    if let Some(s) = shown.get_mut("session") && s.get("instructions").is_some() {
                        s["instructions"] = json!("…");
                    }
                    first = Some(shown);
                }
                if kind == "session.output_audio.delta" {
                    audio_events += 1;
                    audio_gap = audio_gap.max(last_audio.elapsed());
                    last_audio = Instant::now();
                } else {
                    types.push((ms(started.elapsed()), kind.clone()));
                }
                if kind == "error" && first.as_ref().is_some_and(|f| f["type"] == "error") {
                    break;
                }
            }
        }
    }
    let _ = socket
        .send(Message::Text(
            json!({"type": "session.close"}).to_string().into(),
        ))
        .await;
    let mut log: Vec<(f64, String)> = types
        .into_iter()
        .filter(|(_, k)| !k.ends_with("transcript.delta"))
        .collect();
    log.dedup_by(|a, b| a.1 == b.1);
    emit(json!({
        "scenario": "probe", "model": model, "standby": standby,
        "first_event": first,
        "events": log,
        "output_audio_events": audio_events,
        "max_output_audio_gap_ms": ms(audio_gap),
        "speech_sent_at_s": said_at.map(|s| s as f64 / LIVE_RATE as f64),
    }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "talks to the real GPT-Live API"]
async fn harness() {
    let _ = tracing_subscriber::fmt()
        .with_writer(|| Capture)
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .try_init();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let scenario = std::env::var("HARNESS_SCENARIO").expect("HARNESS_SCENARIO");
    let models = models();
    let mut failures = Vec::new();
    match scenario.as_str() {
        "probe" => {
            let mut tasks = Vec::new();
            for model in &probe_models() {
                for standby in [false, true] {
                    let model = model.clone();
                    tasks.push(tokio::spawn(async move {
                        (model.clone(), probe(&model, standby).await)
                    }));
                }
            }
            for task in tasks {
                let (model, result) = task.await.unwrap();
                if let Err(e) = result {
                    failures.push(format!("{model}: {e:#}"));
                }
            }
        }
        "transcribe" => {
            for voice in ["samantha", "daniel", "rishi", "karen", "moira", "es"] {
                let mut tasks = Vec::new();
                for model in &models {
                    let model = model.clone();
                    tasks.push(tokio::spawn(async move {
                        (model.clone(), transcribe(&model, voice).await)
                    }));
                }
                for task in tasks {
                    let (model, result) = task.await.unwrap();
                    if let Err(e) = result {
                        failures.push(format!("{model} {voice}: {e:#}"));
                    }
                }
            }
        }
        "readback" => {
            // Sequential, so the warning log belongs to one synthesis.
            for run in 0..runs() {
                for model in &models {
                    if let Err(e) = readback(model, run).await {
                        failures.push(format!("{model}: {e:#}"));
                    }
                }
            }
        }
        _ => {
            for run in 0..runs() {
                let mut tasks = Vec::new();
                for model in &models {
                    let (model, scenario) = (model.clone(), scenario.clone());
                    tasks.push(tokio::spawn(async move {
                        let result = match scenario.as_str() {
                            "opening" => opening(&model, run).await,
                            "delegation" => client_delegation_run(&model, run).await,
                            "responses" => responses(&model, run).await,
                            other => Err(anyhow!("unknown scenario {other}")),
                        };
                        (model, result)
                    }));
                }
                for task in tasks {
                    let (model, result) = task.await.unwrap();
                    if let Err(e) = result {
                        failures.push(format!("{model} run {run}: {e:#}"));
                    }
                }
            }
        }
    }
    for f in &failures {
        println!("FAILURE {f}");
        emit(json!({"scenario": scenario, "failure": f}));
    }
}
