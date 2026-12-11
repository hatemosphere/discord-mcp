//! Keeps a gateway session open, as the web app does while it's open: zlib
//! transport compression, the web app's capabilities, heartbeats, resume
//! after drops, and a fresh identify when Discord ends the session. It
//! connects on the first tool call and stays until `discord_disconnect`, a
//! token change, or exit. Events feed [`crate::live::Live`].
//! <https://docs.discord.food/gateway/using-gateway>

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use flate2::{Decompress, FlushDecompress};
use rsa::rand_core::{OsRng, RngCore};
use serde_json::{Value, json};
use tokio::{sync::watch, time::Instant};
use wreq::ws::{
    WebSocket,
    message::{CloseCode, CloseFrame, Message},
};

use crate::{discord::Discord, token};

const GATEWAY: &str = "wss://gateway.discord.gg";
const QUERY: &str = "/?encoding=json&v=9&compress=zlib-stream";
/// Capability flags the web client identifies with (as yapfast and
/// mautrix-discord use them).
const CAPABILITIES: u64 = 1_734_653;
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_mins(1);
/// The web client's quality-of-service heartbeat version.
const QOS_VERSION: u64 = 31;
const TIME_SPENT_INTERVAL: Duration = Duration::from_mins(30);

mod op {
    pub(super) const DISPATCH: u64 = 0;
    pub(super) const HEARTBEAT: u64 = 1;
    pub(super) const IDENTIFY: u64 = 2;
    pub(super) const RESUME: u64 = 6;
    pub(super) const RECONNECT: u64 = 7;
    pub(super) const INVALID_SESSION: u64 = 9;
    pub(super) const HELLO: u64 = 10;
    pub(super) const HEARTBEAT_ACK: u64 = 11;
    pub(super) const QOS_HEARTBEAT: u64 = 40;
    pub(super) const UPDATE_TIME_SPENT_SESSION_ID: u64 = 41;
}

mod close {
    pub(super) const NOT_AUTHENTICATED: u16 = 4003;
    pub(super) const AUTHENTICATION_FAILED: u16 = 4004;
    pub(super) const INVALID_SEQ: u16 = 4007;
    pub(super) const RATE_LIMITED: u16 = 4008;
    pub(super) const SESSION_TIMED_OUT: u16 = 4009;
    pub(super) const TOO_MANY_SESSIONS: u16 = 4015;
}

/// What lets a closed connection be resumed.
#[derive(Default)]
struct Session {
    id: Option<String>,
    resume_url: Option<String>,
    seq: Option<u64>,
}

/// What the user wants: a token, and whether to be connected.
struct Wants {
    token: watch::Receiver<Option<String>>,
    online: watch::Receiver<bool>,
}

enum End {
    /// Connect again after a backoff, resuming if the session allows.
    Reconnect,
    /// Discord asked to reconnect: do it right away, unless reconnects are
    /// already piling up.
    ReconnectNow,
    /// Retrying soon won't help: wait the longest backoff.
    Throttled(&'static str),
    /// The token changed or the user went offline: close without backoff.
    Stopped,
    /// Discord rejected the token.
    AuthFailed,
}

#[derive(Debug, thiserror::Error)]
#[error("gateway closed with code {0}")]
struct Closed(u16);

pub(crate) fn spawn(discord: Arc<Discord>) {
    tokio::spawn(run(discord));
}

async fn run(discord: Arc<Discord>) {
    let mut wants = Wants {
        token: discord.subscribe_token(),
        online: discord.subscribe_online(),
    };
    let mut session = Session::default();
    let mut backoff = MIN_BACKOFF;
    loop {
        let token = wants.token.borrow_and_update().clone();
        let Some(token) = token.filter(|_| *wants.online.borrow_and_update()) else {
            session = Session::default();
            let changed = tokio::select! {
                changed = wants.token.changed() => changed,
                changed = wants.online.changed() => changed,
            };
            if changed.is_err() {
                return;
            }
            continue;
        };

        let started = Instant::now();
        let mut now = false;
        match connect(&discord, token.clone(), &mut session, &mut wants).await {
            Ok(End::Reconnect) => tracing::debug!("gateway reconnecting"),
            Ok(End::ReconnectNow) => now = true,
            Ok(End::Throttled(why)) => {
                tracing::warn!("{why}; reconnecting in a minute");
                backoff = MAX_BACKOFF;
            }
            Ok(End::Stopped) => {
                session = Session::default();
                discord.live.reset();
                continue;
            }
            Ok(End::AuthFailed) => {
                tracing::warn!("gateway rejected the token; log in again");
                session = Session::default();
                discord.live.reset();
                discord.forget_token(&token);
                continue;
            }
            Err(e) => tracing::warn!("gateway connection failed: {e:#}"),
        }
        // A connection that lasted resets the backoff; quick failures, even
        // ones Discord asked for, grow it, so a loop of them can't turn into
        // a burst of logins.
        if started.elapsed() > MAX_BACKOFF {
            backoff = MIN_BACKOFF;
        }
        if !(now && backoff == MIN_BACKOFF) {
            tokio::time::sleep(backoff.mul_f64(0.5 + jitter())).await;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn connect(
    discord: &Discord,
    token: String,
    session: &mut Session,
    wants: &mut Wants,
) -> Result<End> {
    let base = match (&session.id, &session.resume_url) {
        (Some(_), Some(url)) => url.as_str(),
        _ => GATEWAY,
    };
    let mut connection = Connection {
        ws: discord.websocket(&format!("{base}{QUERY}")).await?,
        inflater: Inflater::new(),
        discord,
        token,
    };
    let interval = connection.hello().await?;
    connection.identify_or_resume(session).await?;
    connection.run(session, wants, interval).await
}

struct Connection<'a> {
    ws: WebSocket,
    inflater: Inflater,
    discord: &'a Discord,
    token: String,
}

impl Connection<'_> {
    /// Waits for HELLO and returns the heartbeat interval.
    async fn hello(&mut self) -> Result<Duration> {
        let hello = loop {
            if let Some(payload) = self.read().await? {
                break payload;
            }
        };
        if hello["op"] != op::HELLO {
            bail!("gateway sent op {} before HELLO", hello["op"]);
        }
        let interval_ms = hello["d"]["heartbeat_interval"].as_u64().unwrap_or(41_250);
        Ok(Duration::from_millis(interval_ms))
    }

    async fn identify_or_resume(&mut self, session: &mut Session) -> Result<()> {
        if let (Some(id), Some(seq)) = (&session.id, session.seq) {
            let resume = json!({ "token": self.token, "session_id": id, "seq": seq });
            return self.send(op::RESUME, resume).await;
        }
        *session = Session::default();
        let identify = json!({
            "token": self.token,
            "capabilities": CAPABILITIES,
            "properties": self.discord.gateway_properties().await,
            // "unknown" lets Discord apply the user's saved status.
            "presence": { "status": "unknown", "since": 0, "activities": [], "afk": false },
            "compress": false,
            "client_state": { "guild_versions": {} },
        });
        self.send(op::IDENTIFY, identify).await
    }

    async fn run(
        &mut self,
        session: &mut Session,
        wants: &mut Wants,
        interval: Duration,
    ) -> Result<End> {
        let mut commands = self.discord.live.command_rx.lock().await;
        let mut next_heartbeat = Instant::now() + interval.mul_f64(jitter());
        let mut time_spent =
            tokio::time::interval_at(Instant::now() + TIME_SPENT_INTERVAL, TIME_SPENT_INTERVAL);
        let mut acked = true;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(next_heartbeat) => {
                    if !acked {
                        return Ok(End::Reconnect); // zombie connection
                    }
                    self.heartbeat(session).await?;
                    acked = false;
                    next_heartbeat = Instant::now() + interval;
                }
                _ = time_spent.tick(), if session.id.is_some() => {
                    self.update_time_spent(session).await?;
                }
                changed = wants.token.changed() => {
                    if changed.is_err() || wants.token.borrow().as_deref() != Some(self.token.as_str()) {
                        return Ok(self.stop().await);
                    }
                }
                changed = wants.online.changed() => {
                    if changed.is_err() || !*wants.online.borrow() {
                        return Ok(self.stop().await);
                    }
                }
                Some(command) = commands.recv(), if self.discord.live.is_ready() => {
                    self.ws.send(Message::text(command.to_string())).await?;
                }
                payload = self.read() => {
                    let payload = match payload {
                        Ok(Some(payload)) => payload,
                        Ok(None) => continue,
                        Err(e) => return closed(&e, session).ok_or(e),
                    };
                    if payload["op"] == op::HEARTBEAT_ACK {
                        acked = true;
                    } else if let Some(end) = self.on_payload(&payload, session).await? {
                        return Ok(end);
                    }
                }
            }
        }
    }

    async fn on_payload(&mut self, payload: &Value, session: &mut Session) -> Result<Option<End>> {
        if let Some(seq) = payload["s"].as_u64() {
            session.seq = Some(seq);
        }
        match payload["op"].as_u64() {
            Some(op::DISPATCH) => {
                let (event, data) = (payload["t"].as_str().unwrap_or_default(), &payload["d"]);
                if event == "READY" {
                    self.on_ready(data, session);
                    self.update_time_spent(session).await?;
                }
                self.discord.live.handle(event, data);
            }
            Some(op::HEARTBEAT) => self.heartbeat(session).await?,
            Some(op::RECONNECT) => return Ok(Some(End::ReconnectNow)),
            Some(op::INVALID_SESSION) => {
                if payload["d"] != true {
                    *session = Session::default();
                }
                // Discord asks for a 1-5s wait; the backoff adds to it when
                // this keeps happening (e.g. the identify limit).
                tokio::time::sleep(Duration::from_secs_f64(1.0 + 4.0 * jitter())).await;
                return Ok(Some(End::Reconnect));
            }
            _ => {}
        }
        Ok(None)
    }

    fn on_ready(&mut self, ready: &Value, session: &mut Session) {
        session.id = ready["session_id"].as_str().map(str::to_owned);
        session.resume_url = ready["resume_gateway_url"].as_str().map(str::to_owned);
        tracing::info!("gateway ready");
        // Discord may hand out a new token (AUTH_TOKEN_REFRESH capability).
        if let Some(refreshed) = ready["auth_token"].as_str() {
            refreshed.clone_into(&mut self.token);
            if let Err(e) = token::store(&self.token) {
                tracing::warn!("{e:#}");
            }
            self.discord.set_token(Some(self.token.clone()));
        }
    }

    /// A heartbeat as the web client sends it, with its quality-of-service report: an open,
    /// focused window.
    async fn heartbeat(&mut self, session: &Session) -> Result<()> {
        let qos = json!({ "active": true, "ver": QOS_VERSION, "reasons": ["foregrounded"] });
        self.send(op::QOS_HEARTBEAT, json!({ "seq": session.seq, "qos": qos }))
            .await
    }

    /// Reports the analytics session, on connect and every 30 minutes, each
    /// time followed by a heartbeat as the web client does.
    async fn update_time_spent(&mut self, session: &Session) -> Result<()> {
        let payload = self.discord.time_spent_session().await.clone();
        self.send(op::UPDATE_TIME_SPENT_SESSION_ID, payload).await?;
        self.heartbeat(session).await
    }

    /// Closes with 1000, which ends the session so Discord shows the user
    /// offline right away.
    async fn stop(&mut self) -> End {
        let normal = CloseFrame {
            code: CloseCode::from(1000),
            reason: "".into(),
        };
        // Best effort: the socket is being abandoned either way.
        drop(self.ws.send(Message::close(normal)).await);
        End::Stopped
    }

    async fn send(&mut self, op: u64, data: Value) -> Result<()> {
        let payload = json!({ "op": op, "d": data });
        self.ws.send(Message::text(payload.to_string())).await?;
        Ok(())
    }

    /// The next payload, or `None` while a compressed one is still arriving.
    async fn read(&mut self) -> Result<Option<Value>> {
        match self.ws.recv().await {
            Some(Ok(Message::Binary(bytes))) => match self.inflater.push(&bytes)? {
                Some(json) => Ok(Some(serde_json::from_slice(&json)?)),
                None => Ok(None),
            },
            Some(Ok(Message::Text(text))) => Ok(Some(serde_json::from_str(text.as_str())?)),
            Some(Ok(Message::Close(frame))) => {
                Err(Closed(frame.map_or(1005, |f| f.code.into())).into())
            }
            Some(Ok(_)) => Ok(None),
            Some(Err(e)) => Err(e).context("gateway read failed"),
            None => Err(Closed(1006).into()),
        }
    }
}

/// How a close by Discord ends the connection; `None` if `error` isn't one.
fn closed(error: &anyhow::Error, session: &mut Session) -> Option<End> {
    let Closed(code) = error.downcast_ref::<Closed>()?;
    Some(match *code {
        close::AUTHENTICATION_FAILED => End::AuthFailed,
        close::NOT_AUTHENTICATED | close::INVALID_SEQ | close::SESSION_TIMED_OUT => {
            *session = Session::default();
            End::Reconnect
        }
        close::RATE_LIMITED => End::Throttled("Discord rate limited the gateway"),
        close::TOO_MANY_SESSIONS => {
            End::Throttled("too many Discord sessions are open; close some clients")
        }
        _ => End::Reconnect,
    })
}

/// zlib-stream transport compression: one zlib context for the whole
/// connection; each payload ends with a sync flush marker.
struct Inflater {
    zlib: Decompress,
    pending: Vec<u8>,
}

impl Inflater {
    const SYNC_FLUSH: [u8; 4] = [0, 0, 0xff, 0xff];

    fn new() -> Self {
        Self {
            zlib: Decompress::new(true),
            pending: Vec::new(),
        }
    }

    fn push(&mut self, frame: &[u8]) -> Result<Option<Vec<u8>>> {
        self.pending.extend_from_slice(frame);
        if !self.pending.ends_with(&Self::SYNC_FLUSH) {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(self.pending.len() * 4);
        let mut input = self.pending.as_slice();
        loop {
            if out.capacity() - out.len() < 4096 {
                out.reserve(out.capacity().max(4096));
            }
            let before = self.zlib.total_in();
            self.zlib
                .decompress_vec(input, &mut out, FlushDecompress::Sync)?;
            let consumed = usize::try_from(self.zlib.total_in() - before)?;
            input = &input[consumed..];
            if input.is_empty() && out.len() < out.capacity() {
                break;
            }
        }
        self.pending.clear();
        Ok(Some(out))
    }
}

/// Uniform in [0, 1).
fn jitter() -> f64 {
    f64::from(OsRng.next_u32()) / (f64::from(u32::MAX) + 1.0)
}

#[cfg(test)]
mod tests {
    use flate2::{Compress, Compression, FlushCompress};

    use super::Inflater;

    /// Payloads share one zlib context and may arrive split across frames.
    #[test]
    fn inflates_zlib_stream_across_frames() {
        let mut zlib = Compress::new(Compression::default(), true);
        let mut frame = |payload: &str| {
            let mut out = Vec::with_capacity(payload.len() + 64);
            zlib.compress_vec(payload.as_bytes(), &mut out, FlushCompress::Sync)
                .unwrap();
            out
        };
        let (hello, ack) = (frame(r#"{"op":10}"#), frame(r#"{"op":11}"#));
        let mut inflater = Inflater::new();
        assert_eq!(inflater.push(&hello).unwrap().unwrap(), br#"{"op":10}"#);
        let (first, second) = ack.split_at(ack.len() / 2);
        assert!(inflater.push(first).unwrap().is_none());
        assert_eq!(inflater.push(second).unwrap().unwrap(), br#"{"op":11}"#);
    }
}
