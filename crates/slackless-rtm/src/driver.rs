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
        let mut ping = tokio::time::interval_at(Instant::now() + period, period);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut unanswered: u32 = 0;
        let mut hello_at: Option<Instant> = None;
        let mut last_rx: Option<Instant> = None;
        let mut wake_probing = false;

        let is_healthy = |hello_at: Option<Instant>, last_rx: Option<Instant>, unanswered: u32| {
            hello_at.is_some_and(|h| {
                // Exclude dead-air missed-pong waits so blackholed sockets cannot reset backoff.
                let active_end = if unanswered > 0 {
                    last_rx.unwrap_or(h)
                } else {
                    Instant::now()
                };
                active_end.saturating_duration_since(h) >= self.config.healthy_after
            })
        };

        loop {
            let outgoing = tokio::select! {
                // A frame is read only once the last one's events reached the receiver, so a
                // receiver that falls behind pauses the socket, not this loop: pings, sends and
                // close keep flowing. Pongs left unread count as missed, so a receiver stalled for
                // `max_missed_pongs` pings gets the socket reconnected.
                frame = stream.next(), if self.pending.is_empty() => {
                    let text = match frame {
                        None => return (End::Lost("socket closed".into()), is_healthy(hello_at, last_rx, unanswered)),
                        Some(Err(e)) => return (End::Lost(e.to_string()), is_healthy(hello_at, last_rx, unanswered)),
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Close(close))) => {
                            let msg = match close {
                                Some(c) => format!("closed by server: {} {}", c.code, c.reason),
                                None => "closed by server".into(),
                            };
                            return (End::Lost(msg), is_healthy(hello_at, last_rx, unanswered));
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
                            tracing::info!(
                                fast_reconnect = hello.fast_reconnect,
                                used_reconnect_url,
                                "rtm connected"
                            );
                            let state = ConnectionState::Connected { fast_reconnect: hello.fast_reconnect };
                            self.pending.push_back(RtmEvent::State(state));
                            resubscribe = self.presence_sub.clone().map(Outgoing::PresenceSub);
                        }
                        SlackEvent::Pong(_) => {
                            unanswered = 0;
                            last_rx = Some(Instant::now());
                            if wake_probing {
                                wake_probing = false;
                                ping = tokio::time::interval_at(Instant::now() + period, period);
                                ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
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
                        return (end, is_healthy(hello_at, last_rx, unanswered));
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
                _ = ping.tick() => {
                    if unanswered >= max_missed_pongs {
                        let reason = if wake_probing {
                            "no pong after system wake".into()
                        } else {
                            format!("{unanswered} pings unanswered")
                        };
                        return (
                            End::Lost(reason),
                            wake_probing || is_healthy(hello_at, last_rx, unanswered),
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
                        if hello_at.is_none() {
                            tracing::info!("rtm woke before hello; reconnecting immediately");
                            self.reconnect_url = None;
                            return (End::RetryNow, true);
                        }
                        tracing::info!("rtm woke while connected; sending liveness probe");
                        wake_probing = true;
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
            let send_res = tokio::select! {
                res = tokio::time::timeout(
                    self.config.write_timeout,
                    sink.send(Message::text(outgoing.encode(id))),
                ) => res,
                () = wait_for_close(&mut self.close) => {
                    return (End::Stop("closed by client".into()), false);
                }
                () = self.events.closed() => {
                    return (End::Stop("event receiver dropped".into()), false);
                }
            };
            match send_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return (
                        End::Lost(e.to_string()),
                        is_healthy(hello_at, last_rx, unanswered),
                    );
                }
                Err(_) => {
                    return (
                        End::Lost("websocket write timed out".into()),
                        is_healthy(hello_at, last_rx, unanswered),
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
    let port = uri
        .port_u16()
        .or_else(|| match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        })
        .ok_or(tungstenite::Error::Url(
            tungstenite::error::UrlError::UnsupportedUrlScheme,
        ))?;
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(tungstenite::Error::Io)?
        .collect();
    let stream = connect_tcp_happy_eyeballs(addrs, HAPPY_EYEBALLS_DELAY)
        .await
        .map_err(tungstenite::Error::Io)?;
    tokio_tungstenite::client_async_tls_with_config(request, stream, None, Some(tls)).await
}
