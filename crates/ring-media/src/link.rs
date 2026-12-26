//! The WebSocket to a ring-server copy (`GET /internal/media`): commands in, results out.
//! Results produced while disconnected are queued and delivered after reconnecting, to whichever
//! copy answers then.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use ring_proto::internal::{FromMedia, ToMedia};
use tokio::{sync::mpsc, time::Instant};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use tokio_util::sync::CancellationToken;

use crate::{config::Config, supervisor::Supervisor};

/// Sends results to ring-server. Cloned into every session.
#[derive(Clone)]
pub struct Reporter {
    tx: mpsc::UnboundedSender<FromMedia>,
}

impl Reporter {
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<FromMedia>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    pub fn send(&self, message: FromMedia) {
        let _ = self.tx.send(message);
    }
}

const PING_INTERVAL: Duration = Duration::from_secs(20);
const SILENCE_LIMIT: Duration = Duration::from_secs(60);
/// Bound on results held while ring-server is unreachable.
const MAX_PENDING: usize = 10_000;
/// How long ring-server may take to confirm the last results of a worker that is leaving.
const LAST_WORDS: Duration = Duration::from_secs(5);

/// Results on their way to ring-server, in order. A copy of ring-server can stop at any moment, and
/// what was written to its socket may then never have been read. Each result is therefore followed
/// by a numbered ping. The answer to it means that ring-server is done with everything before it;
/// what has no answer when the connection breaks is sent again.
#[derive(Default)]
struct Outbox {
    pending: VecDeque<FromMedia>,
    unconfirmed: VecDeque<(u64, FromMedia)>,
    number: u64,
}

impl Outbox {
    fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.unconfirmed.is_empty()
    }

    /// Queues a result for later. Interim speech is only useful live, so it is dropped.
    fn hold(&mut self, message: FromMedia) {
        if matches!(message, FromMedia::SpeechPartial { .. }) {
            return;
        }
        if self.pending.len() >= MAX_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back(message);
    }

    /// Notes a result that is being sent, and returns the ping to send after it.
    fn sending(&mut self, message: FromMedia) -> Option<Message> {
        if matches!(message, FromMedia::SpeechPartial { .. }) {
            return None;
        }
        self.number += 1;
        self.unconfirmed.push_back((self.number, message));
        Some(Message::Ping(self.number.to_be_bytes().to_vec().into()))
    }

    /// ring-server answered a ping. Returns the results it confirms.
    fn confirmed(&mut self, pong: &[u8]) -> Vec<FromMedia> {
        // The connection's own pings are empty.
        let Ok(number) = pong.try_into().map(u64::from_be_bytes) else {
            return Vec::new();
        };
        let done = self.unconfirmed.partition_point(|(n, _)| *n <= number);
        self.unconfirmed.drain(..done).map(|(_, m)| m).collect()
    }

    /// The connection broke: what it did not confirm goes first on the next one.
    fn broken(&mut self) {
        while let Some((_, message)) = self.unconfirmed.pop_back() {
            self.pending.push_front(message);
        }
    }
}

/// Runs until `stop` is cancelled and every queued result has been delivered (or delivery
/// became impossible). `connected` says whether ring-server hears this worker, and `told` is
/// cancelled once it knows that this worker is stopping.
pub async fn run(
    config: Arc<Config>,
    supervisor: Arc<Supervisor>,
    mut outgoing: mpsc::UnboundedReceiver<FromMedia>,
    connected: Arc<AtomicBool>,
    told: CancellationToken,
    stop: CancellationToken,
) {
    let mut outbox = Outbox::default();
    let mut failures = 0u32;
    loop {
        let opened = tokio::select! {
            opened = connect(&config) => opened,
            _ = stop.cancelled(), if outbox.is_empty() && outgoing.is_empty() => return,
        };
        match opened {
            Ok(socket) => {
                tracing::info!("connected to ring-server");
                let since = Instant::now();
                connected.store(true, Ordering::Relaxed);
                let served = serve(
                    socket,
                    &supervisor,
                    &mut outgoing,
                    &mut outbox,
                    &told,
                    &stop,
                )
                .await;
                connected.store(false, Ordering::Relaxed);
                outbox.broken();
                match served {
                    Ok(()) => return,
                    Err(e) => tracing::warn!("ring-server connection lost: {e:#}"),
                }
                if since.elapsed() > Duration::from_secs(30) {
                    failures = 0;
                }
            }
            Err(e) => tracing::warn!("cannot reach ring-server: {e:#}"),
        }
        let stopping = stop.is_cancelled();
        if stopping && outbox.is_empty() && outgoing.is_empty() {
            return;
        }
        // While stopping, keep trying briefly to hand over the last results; the caller bounds
        // how long that may take.
        failures += 1;
        let delay = if stopping {
            Duration::from_millis(500)
        } else {
            // Not all workers at the same moment when a copy of ring-server stops.
            Duration::from_millis((500u64 << failures.min(5)).min(10_000))
                .mul_f64(0.5 + jitter() / 2.0)
        };
        let deadline = Instant::now() + delay;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                _ = stop.cancelled(), if !stopping => break,
                message = outgoing.recv() => match message {
                    Some(message) => outbox.hold(message),
                    None => break,
                },
            }
        }
    }
}

/// A random number from 0 to 1.
fn jitter() -> f64 {
    f64::from(uuid::Uuid::new_v4().as_fields().0) / f64::from(u32::MAX)
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(config: &Config) -> Result<Socket> {
    let mut request = config.server_url.as_str().into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", config.media_secret)
            .parse()
            .context("RING_MEDIA_SECRET is not a valid header value")?,
    );
    let (socket, _) = tokio::time::timeout(Duration::from_secs(10), connect_async(request))
        .await
        .context("timed out")?
        .map_err(|e| anyhow!("{e}"))?;
    Ok(socket)
}

async fn serve(
    socket: Socket,
    supervisor: &Arc<Supervisor>,
    outgoing: &mut mpsc::UnboundedReceiver<FromMedia>,
    outbox: &mut Outbox,
    told: &CancellationToken,
    stop: &CancellationToken,
) -> Result<()> {
    let (mut sink, mut stream) = socket.split();
    let draining = supervisor.draining.is_cancelled();
    let hello = FromMedia::Hello {
        version: crate::VERSION.into(),
        worker_id: supervisor.worker_id.clone(),
        draining,
        active_rings: supervisor.active_rings(),
        silicon_video: crate::live::can_see(),
        stores_opus: true,
    };
    sink.send(encode(&hello)?).await?;
    // Results from the previous connection, then anything produced since.
    while let Some(message) = outbox.pending.pop_front() {
        send(&mut sink, outbox, message).await?;
    }
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.reset();
    let mut last_heard = Instant::now();
    let mut stopping = false;
    let mut leaving = Instant::now();
    loop {
        tokio::select! {
            message = outgoing.recv() => {
                let Some(message) = message else { break };
                send(&mut sink, outbox, message).await?;
            }
            frame = stream.next() => {
                last_heard = Instant::now();
                match frame {
                    Some(Ok(Message::Text(text))) => match serde_json::from_str::<ToMedia>(&text) {
                        Ok(command) => supervisor.dispatch(command),
                        Err(e) => tracing::warn!("ignoring a message from ring-server: {e}"),
                    },
                    Some(Ok(Message::Pong(pong))) => {
                        let confirmed = outbox.confirmed(&pong);
                        if confirmed.iter().any(|m| matches!(m, FromMedia::Draining)) {
                            told.cancel();
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => bail!("closed by ring-server"),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e.into()),
                }
            }
            _ = ping.tick() => {
                if last_heard.elapsed() > SILENCE_LIMIT {
                    bail!("no traffic from ring-server for {} s", SILENCE_LIMIT.as_secs());
                }
                sink.send(Message::Ping(Default::default())).await?;
            }
            _ = stop.cancelled(), if !stopping => {
                stopping = true;
                leaving = Instant::now() + LAST_WORDS;
            }
            _ = tokio::time::sleep_until(leaving), if stopping => {
                bail!("ring-server did not confirm the last results");
            }
        }
        if stopping {
            // Sessions have all finished; deliver what they reported and leave.
            while let Ok(message) = outgoing.try_recv() {
                send(&mut sink, outbox, message).await?;
            }
            if outbox.is_empty() {
                break;
            }
        }
    }
    let _ = sink.send(Message::Close(None)).await;
    Ok(())
}

async fn send(
    sink: &mut SplitSink<Socket, Message>,
    outbox: &mut Outbox,
    message: FromMedia,
) -> Result<()> {
    let text = encode(&message)?;
    let ping = outbox.sending(message);
    sink.send(text).await?;
    if let Some(ping) = ping {
        sink.send(ping).await?;
    }
    Ok(())
}

fn encode(message: &FromMedia) -> Result<Message> {
    Ok(Message::Text(serde_json::to_string(message)?.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delivered(id: &str) -> FromMedia {
        FromMedia::MessageDelivered {
            ringid: "ring_1".into(),
            message_id: id.into(),
        }
    }

    #[test]
    fn results_without_an_answer_are_sent_again_in_order() {
        let mut outbox = Outbox::default();
        let pings: Vec<Vec<u8>> = ["a", "b", "c"]
            .iter()
            .map(|id| match outbox.sending(delivered(id)) {
                Some(Message::Ping(ping)) => ping.to_vec(),
                other => panic!("{other:?}"),
            })
            .collect();
        outbox.hold(delivered("d"));
        assert_eq!(outbox.confirmed(b""), []);
        // One answer confirms everything before it.
        assert_eq!(
            outbox.confirmed(&pings[1]),
            [delivered("a"), delivered("b")]
        );
        outbox.broken();
        assert_eq!(outbox.pending, [delivered("c"), delivered("d")]);
        assert!(outbox.unconfirmed.is_empty());
        // An answer from the old connection means nothing now.
        assert_eq!(outbox.confirmed(&pings[2]), []);
        assert!(!outbox.is_empty());
    }

    #[test]
    fn interim_speech_is_never_kept() {
        let partial = || FromMedia::SpeechPartial {
            ringid: "ring_1".into(),
            account_uuid: "a".into(),
            segment_id: "s".into(),
            text: "hel".into(),
        };
        let mut outbox = Outbox::default();
        outbox.hold(partial());
        assert!(outbox.sending(partial()).is_none());
        assert!(outbox.is_empty());
    }
}
