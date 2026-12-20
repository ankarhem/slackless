//! Background websocket driver: dial, read/write loop, keepalive, and reconnect backoff.

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use futures_util::stream::FuturesUnordered;
use futures_util::{SinkExt, StreamExt};
use slackless_types::endpoints::WEB_ORIGIN;
use slackless_types::{SlackEvent, UserId};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{COOKIE, ORIGIN, USER_AGENT};
use tokio_tungstenite::tungstenite::http::{self, HeaderValue, Request, StatusCode};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::config::{ConnectionState, RtmConfig, RtmEvent};
use crate::frame::{Outgoing, parse_frame};
use crate::url::connect_url_on;

/// Socket error code meaning "socket URL has expired" (drop the stored `reconnect_url`).
const ERROR_URL_EXPIRED: i64 = 1;
/// Socket error code meaning invalid auth (do not reconnect).
const ERROR_INVALID_AUTH: i64 = 401;
/// RFC 8305 Happy Eyeballs stagger delay before launching the next resolved IP in parallel.
const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);
/// Maximum time to wait for a post-wake liveness pong before declaring the socket dead.
const WAKE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Duplicate OS wake notifications arriving within this window (e.g. macOS firing both
/// `NSWorkspaceDidWakeNotification` and `NSWorkspaceScreensDidWakeNotification`) are ignored so
/// they cannot abort a fresh post-wake dial or reset an active wake probe.
const WAKE_DEBOUNCE: Duration = Duration::from_secs(2);

pub(crate) enum Command {
    Send(Outgoing),
    /// Explicit reconnect request: interrupt backoff/dial/session and redial with reset backoff.
    ReconnectNow,
    /// Host woke from sleep: interrupt backoff/dial with reset backoff, or probe an open session.
    Wake,
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Send(o) => f.debug_tuple("Send").field(o).finish(),
            Self::ReconnectNow => f.write_str("ReconnectNow"),
            Self::Wake => f.write_str("Wake"),
        }
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How a dial attempt or a live session ended.
enum End {
    /// Retry after backoff.
    Lost(String),
    /// Retry immediately with backoff reset (explicit reconnect or wake).
    RetryNow,
    /// Stop for good.
    Stop(String),
}

enum WaitOutcome {
    Elapsed,
    ResetBackoff,
}

pub(crate) struct Driver {
    pub(crate) config: RtmConfig,
    pub(crate) tls: Connector,
    pub(crate) commands: mpsc::Receiver<Command>,
    pub(crate) close: watch::Receiver<bool>,
    pub(crate) events: mpsc::Sender<RtmEvent>,
    /// Parsed events the receiver has no room for yet, oldest first. While any wait, the session
    /// reads no further frames, so they never outnumber one frame's events.
    pub(crate) pending: VecDeque<RtmEvent>,
    pub(crate) next_id: u64,
    pub(crate) reconnect_url: Option<String>,
    pub(crate) presence_sub: Option<Vec<UserId>>,
}

async fn wait_for_close(close: &mut watch::Receiver<bool>) {
    if *close.borrow_and_update() {
        return;
    }
    loop {
        if close.changed().await.is_err() || *close.borrow_and_update() {
            return;
        }
    }
}

/// Keeps the latest `presence_sub` frame so it is replayed after the next `hello`.
fn remember(presence_sub: &mut Option<Vec<UserId>>, frame: &Outgoing) {
    if let Outgoing::PresenceSub(ids) = frame {
        *presence_sub = Some(ids.clone());
    }
}

/// Returns the write timeout for outgoing frames: during a post-wake liveness probe, cap to
/// `period.min(WAKE_PROBE_TIMEOUT)` so a dead half-open socket never stalls for the full 15s write
/// timeout before reconnecting.
fn effective_write_timeout(
    write_timeout: Duration,
    period: Duration,
    wake_probing: bool,
) -> Duration {
    if wake_probing {
        write_timeout.min(period.min(WAKE_PROBE_TIMEOUT))
    } else {
        write_timeout
    }
}

/// Returns `true` for a fresh wake notification and records its timestamp; returns `false` for a
/// duplicate OS wake arriving within [`WAKE_DEBOUNCE`].
fn accept_wake(last_wake: &mut Option<Instant>) -> bool {
    if last_wake.is_some_and(|t| t.elapsed() < WAKE_DEBOUNCE) {
        return false;
    }
    *last_wake = Some(Instant::now());
    true
}

impl Driver {
    /// True once `RtmClient::close()` has been called OR all `RtmClient` handles were dropped.
    fn is_client_closed(&mut self) -> bool {
        *self.close.borrow_and_update() || self.close.has_changed().is_err()
    }

    pub(crate) async fn run(mut self) {
        let mut attempt: u32 = 0;
        let mut last_wake: Option<Instant> = None;
        loop {
            if self.is_client_closed() {
                self.emit_terminal("closed by client".into()).await;
                return;
            }
            if !self
                .emit(RtmEvent::State(ConnectionState::Connecting))
                .await
            {
                if self.is_client_closed() {
                    self.emit_terminal("closed by client".into()).await;
                }
                return;
            }
            let (reason, healthy) = match self.dial(&mut last_wake).await {
                Ok((socket, used_reconnect_url)) => {
                    self.session(socket, used_reconnect_url, &mut last_wake)
                        .await
                }
                Err(end) => (end, false),
            };
            let reason = match reason {
                End::Lost(reason) => reason,
                End::RetryNow => {
                    attempt = 0;
                    continue;
                }
                End::Stop(reason) => {
                    tracing::warn!(reason = %reason, "rtm connection stopped");
                    self.emit_terminal(reason).await;
                    return;
                }
            };
            if healthy {
                attempt = 0;
            }
            let delay = self.config.backoff.delay(attempt, &mut rand::rng());
            attempt = attempt.saturating_add(1);
            tracing::warn!(
                attempt,
                delay_ms = delay.as_millis() as u64,
                reason = %reason,
                "rtm disconnected; scheduling reconnect"
            );
            let state = ConnectionState::Reconnecting {
                attempt,
                delay,
                reason,
            };
            if !self.emit(RtmEvent::State(state)).await {
                if self.is_client_closed() {
                    self.emit_terminal("closed by client".into()).await;
                }
                return;
            }
            match self.wait(delay, &mut last_wake).await {
                Ok(WaitOutcome::Elapsed) => {}
                Ok(WaitOutcome::ResetBackoff) => attempt = 0,
                Err(End::Stop(reason)) => {
                    self.emit_terminal(reason).await;
                    return;
                }
                Err(End::RetryNow) => attempt = 0,
                Err(End::Lost(_)) => {}
            }
        }
    }

    /// Sleeps for the backoff delay while still honoring `close`, immediate reconnect/wake, and
    /// dropped receivers. Outgoing sends are dropped (`presence_sub` is remembered for next hello).
    async fn wait(
        &mut self,
        delay: Duration,
        last_wake: &mut Option<Instant>,
    ) -> Result<WaitOutcome, End> {
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                () = &mut sleep => return Ok(WaitOutcome::Elapsed),
                () = wait_for_close(&mut self.close) => {
                    return Err(End::Stop("closed by client".into()));
                }
                () = self.events.closed() => {
                    return Err(End::Stop("event receiver dropped".into()));
                }
                cmd = self.commands.recv() => match cmd {
                    None => return Err(End::Stop("closed by client".into())),
                    Some(Command::Send(frame)) => remember(&mut self.presence_sub, &frame),
                    Some(Command::ReconnectNow) => {
                        tracing::info!("rtm backoff interrupted for immediate reconnect");
                        self.reconnect_url = None;
                        return Ok(WaitOutcome::ResetBackoff);
                    }
                    Some(Command::Wake) => {
                        if !accept_wake(last_wake) {
                            tracing::debug!("ignoring duplicate wake during backoff");
                            continue;
                        }
                        tracing::info!("rtm backoff interrupted after wake");
                        self.reconnect_url = None;
                        return Ok(WaitOutcome::ResetBackoff);
                    }
                },
            }
        }
    }

    async fn dial(&mut self, last_wake: &mut Option<Instant>) -> Result<(Socket, bool), End> {
        // A server-provided reconnect URL is tried once; a failure or untrusted host falls back to a fresh URL.
        let (url, used_reconnect_url) = match self.reconnect_url.take() {
            Some(url) if is_trusted_cookie_host(&self.config.base_url, &url) => (url, true),
            Some(url) => {
                let redacted = slackless_types::net::redact_url(&url);
                tracing::warn!(
                    url = %redacted,
                    "rejecting untrusted reconnect_url; falling back to base_url"
                );
                let fresh: String = connect_url_on(&self.config.base_url, &self.config.params)
                    .map_err(|e| End::Stop(format!("invalid connect url: {e}")))?
                    .into();
                (fresh, false)
            }
            None => {
                let fresh: String = connect_url_on(&self.config.base_url, &self.config.params)
                    .map_err(|e| End::Stop(format!("invalid connect url: {e}")))?
                    .into();
                (fresh, false)
            }
        };
        let request = match self.request(&url) {
            Ok(req) => req,
            Err(e) if used_reconnect_url => {
                return Err(End::Lost(format!("invalid reconnect_url request: {e}")));
            }
            Err(e) => return Err(End::Stop(format!("invalid handshake request: {e}"))),
        };
        let tls = self.tls.clone();
        let mut dial_fut = Box::pin(tokio::time::timeout(
            self.config.dial_timeout,
            connect_ws_happy_eyeballs(request, tls),
        ));
        let result = loop {
            tokio::select! {
                res = &mut dial_fut => match res {
                    Ok(inner) => break inner,
                    Err(_) => return Err(End::Lost("websocket handshake timed out".into())),
                },
                () = wait_for_close(&mut self.close) => {
                    return Err(End::Stop("closed during dial".into()));
                }
                () = self.events.closed() => {
                    return Err(End::Stop("event receiver dropped".into()));
                }
                cmd = self.commands.recv() => match cmd {
                    None => return Err(End::Stop("closed during dial".into())),
                    Some(Command::Send(frame)) => remember(&mut self.presence_sub, &frame),
                    Some(Command::ReconnectNow) => {
                        tracing::info!("rtm in-flight dial cancelled for immediate reconnect");
                        self.reconnect_url = None;
                        return Err(End::RetryNow);
                    }
                    Some(Command::Wake) => {
                        if !accept_wake(last_wake) {
                            tracing::debug!("ignoring duplicate wake during in-flight dial");
                            continue;
                        }
                        tracing::info!("rtm in-flight dial cancelled after wake");
                        self.reconnect_url = None;
                        return Err(End::RetryNow);
                    }
                },
            }
        };
        match result {
            Ok((socket, _response)) => Ok((socket, used_reconnect_url)),
            Err(tungstenite::Error::Http(response))
                if matches!(
                    response.status(),
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
                ) =>
            {
                let msg = format!("handshake rejected: {}", response.status());
                if used_reconnect_url {
                    // Single-use reconnect_url expired (e.g. after laptop sleep): fall back to base_url.
                    Err(End::Lost(msg))
                } else {
                    Err(End::Stop(msg))
                }
            }
            Err(e @ tungstenite::Error::Url(_)) => {
                if used_reconnect_url {
                    Err(End::Lost(e.to_string()))
                } else {
                    Err(End::Stop(e.to_string()))
                }
            }
            Err(e) => Err(End::Lost(e.to_string())),
        }
    }

    pub(crate) fn request(&self, url: &str) -> Result<Request<()>, tungstenite::Error> {
        let mut request = url.into_client_request()?;
        let headers = request.headers_mut();
        headers.insert(ORIGIN, HeaderValue::from_static(WEB_ORIGIN));
        if let Some(d) = &self.config.d_cookie
            && is_trusted_cookie_host(&self.config.base_url, url)
        {
            let encoded = slackless_types::net::encode_cookie(d);
            let value =
                HeaderValue::from_str(&format!("d={encoded}")).map_err(http::Error::from)?;
            headers.insert(COOKIE, value);
        }
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&self.config.user_agent).map_err(http::Error::from)?,
        );
        Ok(request)
    }

    async fn session(
        &mut self,
        socket: Socket,
        used_reconnect_url: bool,
        last_wake: &mut Option<Instant>,
    ) -> (End, bool) {
        let (mut sink, mut stream) = socket.split();
        let period = self.config.ping_interval.max(Duration::from_millis(1));
        let max_missed_pongs = self.config.max_missed_pongs.max(1);
        let hello_timeout = self.config.hello_timeout.max(Duration::from_millis(1));
        let max_pending_sends = self.config.command_buffer.max(1);
        let mut ping = tokio::time::interval_at(Instant::now() + period, period);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let hello_deadline = tokio::time::sleep(hello_timeout);
        tokio::pin!(hello_deadline);
        let mut unanswered: u32 = 0;
        let mut hello_at: Option<Instant> = None;
        let mut last_rx: Option<Instant> = None;
        let mut wake_probing = false;
        let mut wake_probe_id: Option<u64> = None;
        let mut pending_sends: VecDeque<Outgoing> = VecDeque::new();

        let healthy_after = self.config.healthy_after;
        let is_healthy = |hello_at: Option<Instant>, last_rx: Option<Instant>, unanswered: u32| {
            hello_at.is_some_and(|h| {
                // Exclude dead-air missed-pong waits so blackholed sockets cannot reset backoff.
                let active_end = if unanswered > 0 {
                    last_rx.unwrap_or(h)
                } else {
                    Instant::now()
                };
                active_end.saturating_duration_since(h) >= healthy_after
            })
        };

        let lost_is_healthy = |wake_probing: bool,
                               hello_at: Option<Instant>,
                               last_rx: Option<Instant>,
                               unanswered: u32| {
            wake_probing || is_healthy(hello_at, last_rx, unanswered)
        };

        loop {
            let outgoing = tokio::select! {
                () = std::future::ready(()), if !pending_sends.is_empty() => {
                    let Some(frame) = pending_sends.pop_front() else {
                        continue;
                    };
                    frame
                }
                // A frame is read only once the last one's events reached the receiver, so a
                // receiver that falls behind pauses the socket, not this loop: pings, sends and
                // close keep flowing. Pongs left unread count as missed, so a receiver stalled for
                // `max_missed_pongs` pings gets the socket reconnected.
                frame = stream.next(), if self.pending.is_empty() => {
                    let text = match frame {
                        None => {
                            return (
                                End::Lost("socket closed".into()),
                                lost_is_healthy(wake_probing, hello_at, last_rx, unanswered),
                            );
                        }
                        Some(Err(e)) => {
                            return (
                                End::Lost(e.to_string()),
                                lost_is_healthy(wake_probing, hello_at, last_rx, unanswered),
                            );
                        }
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Close(close))) => {
                            let msg = match close {
                                Some(c) => format!("closed by server: {} {}", c.code, c.reason),
                                None => "closed by server".into(),
                            };
                            return (
                                End::Lost(msg),
                                lost_is_healthy(wake_probing, hello_at, last_rx, unanswered),
                            );
                        }
                        // Websocket-level pings are answered by tungstenite itself while reading.
                        Some(Ok(_)) => continue,
                    };
                    let event = match parse_frame(text.as_str()) {
                        Ok(event) => event,
                        Err(err) => {
                            tracing::debug!(error = %err, "ignoring unparseable RTM frame");
                            continue;
                        }
                    };
                    let mut end = None;
                    let mut resubscribe = None;
                    match &event {
                        SlackEvent::Hello(hello) => {
                            let now = Instant::now();
                            hello_at = Some(now);
                            last_rx = Some(now);
                            unanswered = 0;
                            ping.reset();
                            tracing::info!(
                                fast_reconnect = hello.fast_reconnect,
                                used_reconnect_url,
                                "rtm connected"
                            );
                            let state = ConnectionState::Connected { fast_reconnect: hello.fast_reconnect };
                            self.pending.push_back(RtmEvent::State(state));
                            resubscribe = self.presence_sub.clone().map(Outgoing::PresenceSub);
                        }
                        SlackEvent::Pong(pong) => {
                            if wake_probe_id.is_some_and(|expected| pong.reply_to != Some(expected))
                            {
                                tracing::debug!(
                                    reply_to = ?pong.reply_to,
                                    expected = ?wake_probe_id,
                                    "ignoring stale pong during post-wake liveness probe"
                                );
                            } else {
                                unanswered = 0;
                                last_rx = Some(Instant::now());
                                if wake_probing {
                                    wake_probing = false;
                                    wake_probe_id = None;
                                    ping = tokio::time::interval_at(Instant::now() + period, period);
                                    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
                                }
                            }
                        }
                        SlackEvent::ReconnectUrl(r) => {
                            if is_trusted_cookie_host(&self.config.base_url, &r.url) {
                                self.reconnect_url = Some(r.url.clone());
                            } else {
                                let redacted = slackless_types::net::redact_url(&r.url);
                                tracing::warn!(
                                    url = %redacted,
                                    "ignoring untrusted reconnect_url from server"
                                );
                            }
                        }
                        SlackEvent::Goodbye(_) => end = Some(End::Lost("server said goodbye".into())),
                        SlackEvent::Error(e) => match e.error.code {
                            Some(ERROR_URL_EXPIRED) => self.reconnect_url = None,
                            Some(ERROR_INVALID_AUTH) => {
                                let msg = format!("invalid auth: {}", e.error.msg.as_deref().unwrap_or_default());
                                if used_reconnect_url && hello_at.is_none() {
                                    // Expired single-use reconnect_url rejected in-band: fall back to base_url.
                                    end = Some(End::Lost(msg));
                                } else {
                                    end = Some(End::Stop(msg));
                                }
                            }
                            _ => {}
                        },
                        _ => {}
                    }
                    if unanswered == 0 && !matches!(event, SlackEvent::Hello(_) | SlackEvent::Pong(_)) {
                        last_rx = Some(Instant::now());
                    }
                    self.pending.push_back(RtmEvent::Event(event));
                    if let Some(end) = end {
                        let healthy = matches!(end, End::Lost(_))
                            && (lost_is_healthy(wake_probing, hello_at, last_rx, unanswered));
                        return (end, healthy);
                    }
                    match resubscribe {
                        Some(frame) => frame,
                        None => continue,
                    }
                }
                reserved = self.events.reserve(), if !self.pending.is_empty() => {
                    let (Ok(permit), Some(event)) = (reserved, self.pending.pop_front()) else {
                        return (End::Stop("event receiver dropped".into()), false);
                    };
                    permit.send(event);
                    continue;
                }
                () = self.events.closed(), if self.pending.is_empty() => {
                    let close_timeout = self.config.write_timeout.min(Duration::from_secs(2));
                    let _ = tokio::time::timeout(close_timeout, sink.send(Message::Close(None))).await;
                    return (End::Stop("event receiver dropped".into()), false);
                }
                () = &mut hello_deadline, if hello_at.is_none() => {
                    tracing::warn!(
                        timeout_ms = hello_timeout.as_millis() as u64,
                        "rtm hello timed out; reconnecting"
                    );
                    return (
                        End::Lost("hello timed out".into()),
                        lost_is_healthy(wake_probing, hello_at, last_rx, unanswered),
                    );
                }
                _ = ping.tick(), if hello_at.is_some() => {
                    if unanswered >= max_missed_pongs {
                        let reason = if wake_probing {
                            "no pong after system wake".into()
                        } else {
                            format!("{unanswered} pings unanswered")
                        };
                        return (
                            End::Lost(reason),
                            lost_is_healthy(wake_probing, hello_at, last_rx, unanswered),
                        );
                    }
                    unanswered += 1;
                    Outgoing::Ping
                }
                () = wait_for_close(&mut self.close) => {
                    let close_timeout = self.config.write_timeout.min(Duration::from_secs(2));
                    let _ = tokio::time::timeout(close_timeout, sink.send(Message::Close(None))).await;
                    return (End::Stop("closed by client".into()), false);
                }
                cmd = self.commands.recv() => match cmd {
                    None => {
                        let close_timeout = self.config.write_timeout.min(Duration::from_secs(2));
                        let _ = tokio::time::timeout(close_timeout, sink.send(Message::Close(None))).await;
                        return (End::Stop("closed by client".into()), false);
                    }
                    Some(Command::Send(frame)) => {
                        remember(&mut self.presence_sub, &frame);
                        if hello_at.is_none() {
                            continue;
                        }
                        if !pending_sends.is_empty() {
                            if pending_sends.len() >= max_pending_sends {
                                pending_sends.pop_front();
                            }
                            pending_sends.push_back(frame);
                            continue;
                        }
                        frame
                    }
                    Some(Command::ReconnectNow) => {
                        tracing::info!("rtm dropping active session for immediate reconnect");
                        self.reconnect_url = None;
                        let close_timeout = self.config.write_timeout.min(Duration::from_secs(1));
                        let _ = tokio::time::timeout(close_timeout, sink.send(Message::Close(None))).await;
                        return (End::RetryNow, true);
                    }
                    Some(Command::Wake) => {
                        if wake_probing || !accept_wake(last_wake) {
                            tracing::debug!(
                                "ignoring duplicate wake while liveness probe or debounce is active"
                            );
                            continue;
                        }
                        self.reconnect_url = None;
                        if hello_at.is_none() {
                            tracing::info!("rtm woke before hello; reconnecting immediately");
                            return (End::RetryNow, true);
                        }
                        tracing::info!("rtm woke while connected; sending liveness probe");
                        wake_probing = true;
                        wake_probe_id = Some(self.next_id);
                        unanswered = max_missed_pongs;
                        let probe_timeout = period.min(WAKE_PROBE_TIMEOUT);
                        ping = tokio::time::interval_at(Instant::now() + probe_timeout, probe_timeout);
                        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
                        Outgoing::Ping
                    }
                },
            };
            let id = self.next_id;
            self.next_id += 1;
            let write_timeout =
                effective_write_timeout(self.config.write_timeout, period, wake_probing);
            let write_fut =
                tokio::time::timeout(write_timeout, sink.send(Message::text(outgoing.encode(id))));
            tokio::pin!(write_fut);
            let send_res = loop {
                tokio::select! {
                    res = &mut write_fut => break res,
                    () = &mut hello_deadline, if hello_at.is_none() => {
                        tracing::warn!(
                            timeout_ms = hello_timeout.as_millis() as u64,
                            "rtm hello timed out during write; reconnecting"
                        );
                        return (
                            End::Lost("hello timed out".into()),
                            lost_is_healthy(wake_probing, hello_at, last_rx, unanswered),
                        );
                    }
                    () = wait_for_close(&mut self.close) => {
                        return (End::Stop("closed by client".into()), false);
                    }
                    () = self.events.closed() => {
                        return (End::Stop("event receiver dropped".into()), false);
                    }
                    cmd = self.commands.recv() => match cmd {
                        None => return (End::Stop("closed by client".into()), false),
                        Some(Command::Send(frame)) => {
                            remember(&mut self.presence_sub, &frame);
                            if hello_at.is_some() {
                                if pending_sends.len() >= max_pending_sends {
                                    pending_sends.pop_front();
                                }
                                pending_sends.push_back(frame);
                            }
                        }
                        Some(Command::ReconnectNow) => {
                            tracing::info!("rtm in-flight write cancelled for immediate reconnect");
                            self.reconnect_url = None;
                            return (End::RetryNow, true);
                        }
                        Some(Command::Wake) => {
                            if wake_probing || !accept_wake(last_wake) {
                                tracing::debug!(
                                    "ignoring duplicate wake during in-flight write"
                                );
                                continue;
                            }
                            tracing::info!(
                                "rtm in-flight write cancelled after wake; reconnecting immediately"
                            );
                            self.reconnect_url = None;
                            return (End::RetryNow, true);
                        }
                    },
                }
            };
            match send_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return (
                        End::Lost(e.to_string()),
                        lost_is_healthy(wake_probing, hello_at, last_rx, unanswered),
                    );
                }
                Err(_) => {
                    return (
                        End::Lost("websocket write timed out".into()),
                        lost_is_healthy(wake_probing, hello_at, last_rx, unanswered),
                    );
                }
            }
        }
    }

    /// Forwards `event` to the caller after the events the last session left pending; `false`
    /// when the receiver is gone or the client closed while blocked on a full channel.
    async fn emit(&mut self, event: RtmEvent) -> bool {
        while !self.pending.is_empty() {
            tokio::select! {
                res = self.events.reserve() => match res {
                    Ok(permit) => {
                        if let Some(pending) = self.pending.pop_front() {
                            permit.send(pending);
                        }
                    }
                    Err(_) => return false,
                },
                () = wait_for_close(&mut self.close) => return false,
            }
        }
        tokio::select! {
            res = self.events.send(event) => res.is_ok(),
            () = wait_for_close(&mut self.close) => false,
        }
    }

    /// Bounded terminal `Disconnected` emit: delivers pending events + `Disconnected` when the
    /// caller drains `rx`, without ever deadlocking shutdown if `rx` is permanently stalled.
    async fn emit_terminal(&mut self, reason: String) {
        let _ = tokio::time::timeout(Duration::from_millis(200), async {
            while let Some(pending) = self.pending.pop_front() {
                if self.events.send(pending).await.is_err() {
                    return;
                }
            }
            let _ = self
                .events
                .send(RtmEvent::State(ConnectionState::Disconnected { reason }))
                .await;
        })
        .await;
    }
}

/// Returns whether `target_url` is a trusted host for forwarding the `d` session cookie.
///
/// Allows `wss://slack.com` / `wss://*.slack.com`, or a WebSocket URL matching `base_url`'s
/// host without downgrading `wss` to `ws` (preserving local mock WebSocket tests on
/// `127.0.0.1`/`localhost`).
pub(crate) fn is_trusted_cookie_host(base_url: &str, target_url: &str) -> bool {
    let Ok(target) = url::Url::parse(target_url) else {
        return false;
    };
    let Some(target_host) = target.host_str() else {
        return false;
    };
    let target_scheme = target.scheme();
    if !matches!(target_scheme, "ws" | "wss") {
        return false;
    }

    if target_scheme == "wss"
        && !target_host.starts_with('.')
        && slackless_types::net::is_trusted_slack_host(target_host)
    {
        return true;
    }

    let Ok(base) = url::Url::parse(base_url) else {
        return false;
    };
    let Some(base_host) = base.host_str() else {
        return false;
    };
    let scheme_ok = target_scheme == "wss" || base.scheme() == target_scheme;
    scheme_ok && target_host.eq_ignore_ascii_case(base_host)
}

/// Interleaves IPv6 and IPv4 addresses (RFC 8305 Happy Eyeballs), preserving relative order within
/// each address family and starting with the family of the first resolved address.
pub(crate) fn interleave_addrs(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let first_is_v6 = addrs.first().is_some_and(SocketAddr::is_ipv6);
    let (mut primary, mut secondary): (VecDeque<_>, VecDeque<_>) = addrs
        .into_iter()
        .partition(|addr| addr.is_ipv6() == first_is_v6);
    let mut out = Vec::with_capacity(primary.len() + secondary.len());
    while !primary.is_empty() || !secondary.is_empty() {
        if let Some(addr) = primary.pop_front() {
            out.push(addr);
        }
        if let Some(addr) = secondary.pop_front() {
            out.push(addr);
        }
    }
    out
}

/// Races TCP connects across `addrs` with a `stagger` delay between launches so a single stalled
/// or blackholed IP never burns the full dial timeout before remaining IPs are tried.
pub(crate) async fn connect_tcp_happy_eyeballs(
    addrs: Vec<SocketAddr>,
    stagger: Duration,
) -> io::Result<TcpStream> {
    let mut remaining = VecDeque::from(interleave_addrs(addrs));
    let Some(first) = remaining.pop_front() else {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "DNS lookup returned no addresses",
        ));
    };
    let mut pending = FuturesUnordered::new();
    pending.push(Box::pin(TcpStream::connect(first)));
    let mut last_err = None;

    loop {
        if remaining.is_empty() {
            match pending.next().await {
                Some(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    return Ok(stream);
                }
                Some(Err(err)) => last_err = Some(err),
                None => {
                    return Err(last_err
                        .unwrap_or_else(|| io::Error::other("all TCP connect attempts failed")));
                }
            }
            continue;
        }
        if pending.is_empty() {
            if let Some(next_addr) = remaining.pop_front() {
                pending.push(Box::pin(TcpStream::connect(next_addr)));
            }
            continue;
        }
        let timer = tokio::time::sleep(stagger);
        tokio::pin!(timer);
        tokio::select! {
            res = pending.next() => match res {
                Some(Ok(stream)) => {
                    let _ = stream.set_nodelay(true);
                    return Ok(stream);
                }
                Some(Err(err)) => {
                    last_err = Some(err);
                    // Launch the next candidate immediately instead of waiting out the stagger.
                    if let Some(next_addr) = remaining.pop_front() {
                        pending.push(Box::pin(TcpStream::connect(next_addr)));
                    }
                }
                None => {}
            },
            () = &mut timer => {
                if let Some(next_addr) = remaining.pop_front() {
                    pending.push(Box::pin(TcpStream::connect(next_addr)));
                }
            }
        }
    }
}

/// Resolves the TCP port for a WebSocket URI, defaulting to 443 for `wss` and 80 for `ws`.
fn resolve_ws_port(uri: &http::Uri) -> Result<u16, tungstenite::Error> {
    uri.port_u16()
        .or_else(|| match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        })
        .ok_or(tungstenite::Error::Url(
            tungstenite::error::UrlError::UnsupportedUrlScheme,
        ))
}

/// Resolves the WebSocket target, connects TCP via Happy Eyeballs across all resolved IPs, and
/// upgrades to TLS + WebSocket.
async fn connect_ws_happy_eyeballs(
    request: Request<()>,
    tls: Connector,
) -> Result<(Socket, tungstenite::handshake::client::Response), tungstenite::Error> {
    let uri = request.uri();
    let host = uri
        .host()
        .ok_or(tungstenite::Error::Url(
            tungstenite::error::UrlError::NoHostName,
        ))?
        // Strip IPv6 brackets if present (`[::1]` -> `::1`) for `lookup_host`.
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = resolve_ws_port(uri)?;
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(tungstenite::Error::Io)?
        .collect();
    let stream = connect_tcp_happy_eyeballs(addrs, HAPPY_EYEBALLS_DELAY)
        .await
        .map_err(tungstenite::Error::Io)?;
    tokio_tungstenite::client_async_tls_with_config(request, stream, None, Some(tls)).await
}

#[cfg(test)]
mod wake_probe_tests {
    use tokio::net::TcpListener;

    use crate::backoff::Backoff;
    use crate::client::RtmClient;
    use crate::url::ConnectParams;

    use super::*;

    async fn next_ev(rx: &mut mpsc::Receiver<RtmEvent>) -> RtmEvent {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for RTM event")
            .expect("RTM event stream ended unexpectedly")
    }

    #[tokio::test]
    async fn wake_probe_ignores_stale_pong_and_clears_only_on_matching_reply_to() {
        // Part 1: stale pong (wrong reply_to and missing reply_to) must NOT clear wake probe.
        {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            let server = tokio::spawn(async move {
                let (s1, _) = listener.accept().await.expect("accept s1");
                let mut ws1 = tokio_tungstenite::accept_async(s1)
                    .await
                    .expect("ws accept s1");
                ws1.send(Message::text(r#"{"type":"hello"}"#))
                    .await
                    .expect("send hello");

                // Receive wake probe ping, reply with stale reply_to and missing reply_to only.
                let text = ws1
                    .next()
                    .await
                    .expect("ping frame")
                    .expect("ping ok")
                    .into_text()
                    .expect("ping text");
                let ping: serde_json::Value = serde_json::from_str(&text).expect("parse ping");
                assert_eq!(ping["type"], "ping");
                let wake_id = ping["id"].as_u64().expect("ping id");
                let stale_id = wake_id.saturating_sub(1);
                ws1.send(Message::text(format!(
                    r#"{{"type":"pong","reply_to":{stale_id}}}"#
                )))
                .await
                .expect("send stale pong");
                ws1.send(Message::text(r#"{"type":"pong"}"#))
                    .await
                    .expect("send untagged pong");

                // Because neither pong matched wake_id, driver must drop s1 and dial s2.
                let (s2, _) = listener.accept().await.expect("accept s2");
                let mut ws2 = tokio_tungstenite::accept_async(s2)
                    .await
                    .expect("ws accept s2");
                ws2.send(Message::text(r#"{"type":"hello"}"#))
                    .await
                    .expect("send hello s2");
                let _ = ws2.next().await;
            });

            let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-wake-stale"));
            cfg.base_url = format!("ws://{addr}/link/");
            cfg.ping_interval = Duration::from_millis(120);
            cfg.max_missed_pongs = 2;
            cfg.backoff = Backoff {
                initial: Duration::from_millis(10),
                max: Duration::from_millis(20),
            };
            let (client, mut rx, driver) = RtmClient::new(cfg).expect("rtm client");
            let drv = tokio::spawn(driver);

            loop {
                if matches!(
                    next_ev(&mut rx).await,
                    RtmEvent::State(ConnectionState::Connected { .. })
                ) {
                    break;
                }
            }
            client.on_system_wake().expect("send wake");

            let mut saw_wake_timeout = false;
            let mut reconnected = false;
            for _ in 0..12 {
                match next_ev(&mut rx).await {
                    RtmEvent::State(ConnectionState::Reconnecting { reason, .. }) => {
                        assert!(reason.contains("wake"), "unexpected reason: {reason}");
                        saw_wake_timeout = true;
                    }
                    RtmEvent::State(ConnectionState::Connected { .. }) => {
                        reconnected = true;
                        break;
                    }
                    _ => {}
                }
            }
            assert!(saw_wake_timeout, "stale pong must not satisfy wake probe");
            assert!(reconnected);

            client.close();
            let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
            server.await.expect("server join");
        }

        // Part 2: stale pong followed by matching reply_to clears the wake probe and stays live.
        {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            let server = tokio::spawn(async move {
                let (s1, _) = listener.accept().await.expect("accept s1");
                let mut ws1 = tokio_tungstenite::accept_async(s1)
                    .await
                    .expect("ws accept s1");
                ws1.send(Message::text(r#"{"type":"hello"}"#))
                    .await
                    .expect("send hello");

                let text = ws1
                    .next()
                    .await
                    .expect("wake ping")
                    .expect("wake ping ok")
                    .into_text()
                    .expect("wake ping text");
                let ping: serde_json::Value = serde_json::from_str(&text).expect("parse ping");
                let wake_id = ping["id"].as_u64().expect("ping id");
                // Send a stale pong, then the matching pong.
                ws1.send(Message::text(format!(
                    r#"{{"type":"pong","reply_to":{}}}"#,
                    wake_id + 99
                )))
                .await
                .expect("send stale pong");
                ws1.send(Message::text(format!(
                    r#"{{"type":"pong","reply_to":{wake_id}}}"#
                )))
                .await
                .expect("send matching pong");

                // Answer subsequent normal pings until client closes.
                while let Some(Ok(msg)) = ws1.next().await {
                    if let Ok(t) = msg.into_text()
                        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&t)
                        && v["type"] == "ping"
                        && let Some(id) = v["id"].as_u64()
                    {
                        let _ = ws1
                            .send(Message::text(format!(
                                r#"{{"type":"pong","reply_to":{id}}}"#
                            )))
                            .await;
                    }
                }
            });

            let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-wake-match"));
            cfg.base_url = format!("ws://{addr}/link/");
            cfg.ping_interval = Duration::from_millis(80);
            cfg.max_missed_pongs = 2;
            let (client, mut rx, driver) = RtmClient::new(cfg).expect("rtm client");
            let drv = tokio::spawn(driver);

            loop {
                if matches!(
                    next_ev(&mut rx).await,
                    RtmEvent::State(ConnectionState::Connected { .. })
                ) {
                    break;
                }
            }
            client.on_system_wake().expect("send wake");

            // Drain events for > 2x ping_interval; connection must stay alive without reconnecting.
            let deadline = Instant::now() + Duration::from_millis(220);
            let mut matching_pongs = 0usize;
            while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
                match tokio::time::timeout(rem, rx.recv()).await {
                    Ok(Some(RtmEvent::Event(SlackEvent::Pong(_)))) => matching_pongs += 1,
                    Ok(Some(RtmEvent::State(ConnectionState::Reconnecting { reason, .. }))) => {
                        panic!("matching wake pong should have kept session alive: {reason}");
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => panic!("event stream closed unexpectedly"),
                    Err(_) => break,
                }
            }
            assert!(matching_pongs >= 2, "expected stale + matching pong events");

            client.close();
            let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
            server.await.expect("server join");
        }
    }

    #[tokio::test]
    async fn post_hello_wake_clears_stale_reconnect_url_and_caps_wake_write_timeout() {
        // 1. Unit check: write timeout is capped to period.min(WAKE_PROBE_TIMEOUT) during wake probe.
        assert_eq!(
            effective_write_timeout(Duration::from_secs(15), Duration::from_secs(30), true),
            WAKE_PROBE_TIMEOUT
        );
        assert_eq!(
            effective_write_timeout(Duration::from_secs(15), Duration::from_millis(200), true),
            Duration::from_millis(200)
        );
        assert_eq!(
            effective_write_timeout(Duration::from_secs(15), Duration::from_secs(30), false),
            Duration::from_secs(15)
        );

        // 2. End-to-end: after receiving a reconnect_url post-hello, Command::Wake clears it so
        //    the subsequent reconnect dials base_url (`/link/`) rather than `/stale-reconnect`,
        //    and resets backoff attempt to 1 even when `healthy_after` has not elapsed.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let stale_reconnect = format!("ws://{addr}/stale-reconnect");

        let server = tokio::spawn(async move {
            // Session 1: drop immediately before hello so backoff attempt increments to 1.
            let (s0, _) = listener.accept().await.expect("accept s0");
            let mut ws0 = tokio_tungstenite::accept_async(s0)
                .await
                .expect("ws accept s0");
            let _ = ws0.close(None).await;

            // Session 2: send hello + reconnect_url, then ignore the wake probe ping.
            let (s1, _) = listener.accept().await.expect("accept s1");
            let mut ws1 = tokio_tungstenite::accept_async(s1)
                .await
                .expect("ws accept s1");
            ws1.send(Message::text(r#"{"type":"hello"}"#))
                .await
                .expect("send hello");
            ws1.send(Message::text(format!(
                r#"{{"type":"reconnect_url","url":"{stale_reconnect}"}}"#
            )))
            .await
            .expect("send reconnect_url");
            // Read the wake probe ping and do not answer it.
            let _ = ws1.next().await;

            // Session 3: verify request path is `/link/` (not `/stale-reconnect`).
            let (s2, _) = listener.accept().await.expect("accept s2");
            let mut seen_path = String::new();
            #[allow(clippy::result_large_err)]
            let mut ws2 = tokio_tungstenite::accept_hdr_async(
                s2,
                |req: &tungstenite::handshake::server::Request,
                 resp: tungstenite::handshake::server::Response| {
                    seen_path = req.uri().path().to_owned();
                    Ok(resp)
                },
            )
            .await
            .expect("ws accept s2");
            assert_eq!(
                seen_path, "/link/",
                "post-hello wake must clear stale reconnect_url before reconnecting"
            );
            ws2.send(Message::text(r#"{"type":"hello"}"#))
                .await
                .expect("send hello s2");
            let _ = ws2.next().await;
        });

        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-wake-reconnect-url"));
        cfg.base_url = format!("ws://{addr}/link/");
        cfg.ping_interval = Duration::from_millis(100);
        cfg.healthy_after = Duration::from_secs(60);
        cfg.backoff = Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(20),
        };
        let (client, mut rx, driver) = RtmClient::new(cfg).expect("rtm client");
        let drv = tokio::spawn(driver);

        // Wait until session 2 delivers `ReconnectUrl` so Driver::reconnect_url is definitely set.
        loop {
            if matches!(
                next_ev(&mut rx).await,
                RtmEvent::Event(SlackEvent::ReconnectUrl(_))
            ) {
                break;
            }
        }
        client.on_system_wake().expect("send wake");

        let mut saw_wake_reset = false;
        let mut reconnected = false;
        for _ in 0..12 {
            match next_ev(&mut rx).await {
                RtmEvent::State(ConnectionState::Reconnecting {
                    attempt, reason, ..
                }) if reason.contains("wake") => {
                    assert_eq!(attempt, 1, "wake failure must reset backoff attempt");
                    saw_wake_reset = true;
                }
                RtmEvent::State(ConnectionState::Connected { .. }) => {
                    reconnected = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_wake_reset);
        assert!(reconnected);

        client.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn wake_probe_immediate_eof_or_close_returns_healthy_true() {
        for mode in ["eof", "close", "goodbye"] {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind listener");
            let addr = listener.local_addr().expect("local addr");

            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.expect("accept");
                let mut ws = tokio_tungstenite::accept_async(stream)
                    .await
                    .expect("ws accept");
                ws.send(Message::text(r#"{"type":"hello"}"#))
                    .await
                    .expect("send hello");
                // Wait for the wake probe ping, then immediately terminate the socket.
                let ping = ws
                    .next()
                    .await
                    .expect("wake ping")
                    .expect("wake ping ok")
                    .into_text()
                    .expect("wake ping text");
                assert!(
                    ping.contains(r#""type":"ping""#),
                    "unexpected frame: {ping}"
                );
                match mode {
                    "eof" => drop(ws),
                    "close" => {
                        let _ = ws.close(None).await;
                    }
                    "goodbye" => {
                        ws.send(Message::text(r#"{"type":"goodbye"}"#))
                            .await
                            .expect("send goodbye");
                    }
                    _ => unreachable!(),
                }
            });

            let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-wake-eof"));
            cfg.base_url = format!("ws://{addr}/link/");
            cfg.ping_interval = Duration::from_secs(30);
            cfg.healthy_after = Duration::from_secs(60);

            let (cmd_tx, commands) = mpsc::channel(8);
            let (_close_tx, close) = watch::channel(false);
            let (events, mut rx) = mpsc::channel(16);
            let mut driver = Driver {
                config: cfg,
                tls: crate::tls::tls_connector().expect("tls connector"),
                commands,
                close,
                events,
                pending: VecDeque::new(),
                next_id: 1,
                reconnect_url: None,
                presence_sub: None,
            };

            let mut last_wake = None;
            let Ok((socket, used_reconnect_url)) = driver.dial(&mut last_wake).await else {
                panic!("mode={mode}: dial test server failed");
            };

            let wake_cmd_tx = cmd_tx.clone();
            let wake_trigger = tokio::spawn(async move {
                loop {
                    if matches!(
                        next_ev(&mut rx).await,
                        RtmEvent::State(ConnectionState::Connected { .. })
                    ) {
                        wake_cmd_tx.send(Command::Wake).await.expect("send wake");
                        break;
                    }
                }
                rx
            });

            let (end, healthy) = driver
                .session(socket, used_reconnect_url, &mut last_wake)
                .await;
            assert!(
                matches!(end, End::Lost(_)),
                "mode={mode}: expected End::Lost"
            );
            assert!(
                healthy,
                "mode={mode}: immediate disconnect while wake_probing must return healthy == true"
            );

            drop(cmd_tx);
            let _rx = wake_trigger.await.expect("wake trigger join");
            server.await.expect("server join");
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    use crate::backoff::Backoff;
    use crate::client::RtmClient;
    use crate::url::ConnectParams;

    use super::*;

    async fn next_ev(rx: &mut mpsc::Receiver<RtmEvent>) -> RtmEvent {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for RTM event")
            .expect("RTM event stream ended unexpectedly")
    }

    #[test]
    fn resolve_ws_port_uses_explicit_port_or_scheme_defaults() {
        let explicit_wss: http::Uri = "wss://wss-primary.slack.com:8443/link/"
            .parse()
            .expect("valid explicit wss uri");
        assert_eq!(
            resolve_ws_port(&explicit_wss).expect("explicit wss port"),
            8443
        );

        let explicit_ws: http::Uri = "ws://127.0.0.1:9001/link/"
            .parse()
            .expect("valid explicit ws uri");
        assert_eq!(
            resolve_ws_port(&explicit_ws).expect("explicit ws port"),
            9001
        );

        let default_wss: http::Uri = "wss://wss-primary.slack.com/link/"
            .parse()
            .expect("valid default wss uri");
        assert_eq!(
            resolve_ws_port(&default_wss).expect("default wss port"),
            443
        );

        let default_ws: http::Uri = "ws://example.com/link/"
            .parse()
            .expect("valid default ws uri");
        assert_eq!(resolve_ws_port(&default_ws).expect("default ws port"), 80);

        let http_uri: http::Uri = "http://example.com/link/".parse().expect("valid http uri");
        assert!(matches!(
            resolve_ws_port(&http_uri),
            Err(tungstenite::Error::Url(
                tungstenite::error::UrlError::UnsupportedUrlScheme
            ))
        ));
    }

    #[tokio::test]
    async fn idle_healthy_session_without_extra_frames_resets_backoff() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let (drop_s2_tx, drop_s2_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            // Session 1: drop immediately before hello so backoff attempt increments to 1.
            let (s1, _) = listener.accept().await.expect("accept s1");
            let mut ws1 = tokio_tungstenite::accept_async(s1)
                .await
                .expect("ws accept s1");
            let _ = ws1.close(None).await;
            drop(ws1);

            // Session 2: send only `hello` and no further frames, stay idle past `healthy_after`
            // with zero pings sent (`unanswered == 0`), then drop the socket.
            let (s2, _) = listener.accept().await.expect("accept s2");
            let mut ws2 = tokio_tungstenite::accept_async(s2)
                .await
                .expect("ws accept s2");
            ws2.send(Message::text(r#"{"type":"hello"}"#))
                .await
                .expect("send hello s2");
            let _ = drop_s2_rx.await;
            drop(ws2);

            // Session 3: confirm client reconnects cleanly after backoff reset.
            let (s3, _) = listener.accept().await.expect("accept s3");
            let mut ws3 = tokio_tungstenite::accept_async(s3)
                .await
                .expect("ws accept s3");
            ws3.send(Message::text(r#"{"type":"hello"}"#))
                .await
                .expect("send hello s3");
            let _ = ws3.next().await;
        });

        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-idle-healthy"));
        cfg.base_url = format!("ws://{addr}/link/");
        cfg.healthy_after = Duration::from_millis(50);
        // Keep ping_interval long so no ping is sent during session 2 (`unanswered == 0`).
        cfg.ping_interval = Duration::from_secs(30);
        cfg.backoff = Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(20),
        };
        let (client, mut rx, driver) = RtmClient::new(cfg).expect("rtm client");
        let drv = tokio::spawn(driver);

        // Wait for session 1's unhealthy drop (attempt 1) and session 2's `Connected`.
        let mut attempts = Vec::new();
        for _ in 0..10 {
            match next_ev(&mut rx).await {
                RtmEvent::State(ConnectionState::Reconnecting { attempt, .. }) => {
                    attempts.push(attempt);
                }
                RtmEvent::State(ConnectionState::Connected { .. }) => break,
                _ => {}
            }
        }
        assert_eq!(attempts, vec![1], "session 1 drop must record attempt 1");

        // Stay completely idle past `healthy_after` with no incoming frames and no pings.
        tokio::time::sleep(Duration::from_millis(90)).await;
        drop_s2_tx.send(()).expect("signal server to drop s2");

        // Session 2's drop must classify the idle connection as healthy and reset backoff to attempt 1.
        let mut reconnected = false;
        for _ in 0..10 {
            match next_ev(&mut rx).await {
                RtmEvent::State(ConnectionState::Reconnecting { attempt, .. }) => {
                    attempts.push(attempt);
                }
                RtmEvent::State(ConnectionState::Connected { .. }) => {
                    reconnected = true;
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(
            attempts,
            vec![1, 1],
            "idle session open >= healthy_after with unanswered == 0 must reset backoff attempt"
        );
        assert!(reconnected, "expected reconnect to session 3");

        client.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn ping_does_not_fire_before_hello_and_starts_after_hello() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");

        let ping_interval = Duration::from_millis(30);
        let hello_delay = Duration::from_millis(90);

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("ws accept");

            // Delay `hello` for 3x `ping_interval` and count any unsolicited pre-hello pings.
            let mut pre_hello_pings = 0usize;
            let hello_at = Instant::now() + hello_delay;
            while let Some(rem) = hello_at.checked_duration_since(Instant::now()) {
                match tokio::time::timeout(rem, ws.next()).await {
                    Ok(Some(Ok(msg))) => {
                        if let Ok(text) = msg.into_text()
                            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
                            && val["type"] == "ping"
                        {
                            pre_hello_pings += 1;
                        }
                    }
                    Ok(Some(Err(err))) => panic!("unexpected ws error before hello: {err}"),
                    Ok(None) => panic!("client disconnected before hello"),
                    Err(_) => break,
                }
            }

            // Send `hello` and verify keepalive pings begin firing normally afterward.
            let hello_sent_at = Instant::now();
            ws.send(Message::text(r#"{"type":"hello"}"#))
                .await
                .expect("send hello");

            let mut post_hello_pings = 0usize;
            let mut first_ping_delay = None;
            while post_hello_pings < 2 {
                let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                    .await
                    .expect("timed out waiting for post-hello ping")
                    .expect("client closed before sending post-hello pings")
                    .expect("post-hello frame ok");
                if let Ok(text) = msg.into_text()
                    && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
                    && val["type"] == "ping"
                {
                    if first_ping_delay.is_none() {
                        first_ping_delay = Some(hello_sent_at.elapsed());
                    }
                    let id = val["id"].as_u64().expect("ping id");
                    ws.send(Message::text(format!(
                        r#"{{"type":"pong","reply_to":{id}}}"#
                    )))
                    .await
                    .expect("send pong");
                    post_hello_pings += 1;
                }
            }

            // Drain any trailing text frames until client closes.
            while let Some(Ok(Message::Text(_))) = ws.next().await {}
            (pre_hello_pings, post_hello_pings, first_ping_delay)
        });

        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-no-pre-hello-ping"));
        cfg.base_url = format!("ws://{addr}/link/");
        cfg.ping_interval = ping_interval;
        cfg.hello_timeout = Duration::from_millis(300);
        cfg.max_missed_pongs = 2;
        let (client, mut rx, driver) = RtmClient::new(cfg).expect("rtm client");
        let drv = tokio::spawn(driver);

        let mut connected = false;
        let mut pongs_seen = 0usize;
        for _ in 0..10 {
            match next_ev(&mut rx).await {
                RtmEvent::State(ConnectionState::Connected { .. }) => {
                    connected = true;
                }
                RtmEvent::State(ConnectionState::Reconnecting { reason, .. }) => {
                    panic!("unexpected reconnect during delayed hello: {reason}");
                }
                RtmEvent::Event(SlackEvent::Pong(_)) => {
                    pongs_seen += 1;
                    if connected && pongs_seen >= 2 {
                        break;
                    }
                }
                _ => {}
            }
        }
        assert!(connected, "expected clean transition to Connected");
        assert!(pongs_seen >= 2, "expected normal post-hello ping/pong loop");

        client.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
        let (pre_hello_pings, post_hello_pings, first_ping_delay) =
            server.await.expect("server join");
        assert_eq!(
            pre_hello_pings, 0,
            "client must not send keepalive pings before hello"
        );
        assert_eq!(post_hello_pings, 2);
        let delay = first_ping_delay.expect("first post-hello ping delay");
        assert!(
            delay >= Duration::from_millis(20),
            "first ping should wait ~ping_interval after hello (got {delay:?})"
        );
    }
}
