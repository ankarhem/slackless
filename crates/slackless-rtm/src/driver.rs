//! Background websocket driver: dial, read/write loop, keepalive, and reconnect backoff.

use std::collections::VecDeque;
use std::time::Duration;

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

pub(crate) enum Command {
    Send(Outgoing),
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Send(o) => f.debug_tuple("Send").field(o).finish(),
        }
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How a dial attempt or a live session ended.
enum End {
    /// Retry after backoff.
    Lost(String),
    /// Stop for good.
    Stop(String),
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

impl Driver {
    /// True once `RtmClient::close()` has been called OR all `RtmClient` handles were dropped.
    fn is_client_closed(&mut self) -> bool {
        *self.close.borrow_and_update() || self.close.has_changed().is_err()
    }

    pub(crate) async fn run(mut self) {
        let mut attempt: u32 = 0;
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
            let (reason, healthy) = match self.dial().await {
                Ok((socket, used_reconnect_url)) => self.session(socket, used_reconnect_url).await,
                Err(end) => (end, false),
            };
            let reason = match reason {
                End::Lost(reason) => reason,
                End::Stop(reason) => {
                    self.emit_terminal(reason).await;
                    return;
                }
            };
            if healthy {
                attempt = 0;
            }
            let delay = self.config.backoff.delay(attempt, &mut rand::rng());
            attempt = attempt.saturating_add(1);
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
            if let Err(End::Stop(reason)) = self.wait(delay).await {
                self.emit_terminal(reason).await;
                return;
            }
        }
    }

    /// Sleeps for the backoff delay while still honoring `close` and dropped receivers. Sends are dropped.
    async fn wait(&mut self, delay: Duration) -> Result<(), End> {
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                () = &mut sleep => return Ok(()),
                () = wait_for_close(&mut self.close) => {
                    return Err(End::Stop("closed by client".into()));
                }
                () = self.events.closed() => {
                    return Err(End::Stop("event receiver dropped".into()));
                }
                cmd = self.commands.recv() => match cmd {
                    None => return Err(End::Stop("closed by client".into())),
                    Some(Command::Send(frame)) => remember(&mut self.presence_sub, &frame),
                },
            }
        }
    }

    async fn dial(&mut self) -> Result<(Socket, bool), End> {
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
        let mut dial_fut = Box::pin(tokio::time::timeout(
            self.config.dial_timeout,
            tokio_tungstenite::connect_async_tls_with_config(
                request,
                None,
                false,
                Some(self.tls.clone()),
            ),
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

    async fn session(&mut self, socket: Socket, used_reconnect_url: bool) -> (End, bool) {
        let (mut sink, mut stream) = socket.split();
        let period = self.config.ping_interval.max(Duration::from_millis(1));
        let max_missed_pongs = self.config.max_missed_pongs.max(1);
        let mut ping = tokio::time::interval_at(Instant::now() + period, period);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut unanswered: u32 = 0;
        let mut hello_at: Option<Instant> = None;
        let mut last_rx: Option<Instant> = None;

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
                            let state = ConnectionState::Connected { fast_reconnect: hello.fast_reconnect };
                            self.pending.push_back(RtmEvent::State(state));
                            resubscribe = self.presence_sub.clone().map(Outgoing::PresenceSub);
                        }
                        SlackEvent::Pong(_) => {
                            unanswered = 0;
                            last_rx = Some(Instant::now());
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
                        return (
                            End::Lost(format!("{unanswered} pings unanswered")),
                            is_healthy(hello_at, last_rx, unanswered),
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
