//! Integration and unit tests for the RTM client, driver, TLS setup, and security boundaries.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use slackless_types::endpoints::{BROWSER_USER_AGENT, WEB_ORIGIN};
use slackless_types::{ChannelId, SlackEvent, UserId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::http::header::{COOKIE, ORIGIN, USER_AGENT};
use tokio_tungstenite::tungstenite::{self, Message};

use crate::backoff::Backoff;
use crate::client::RtmClient;
use crate::config::{ConnectionState, RtmConfig, RtmError, RtmEvent};
use crate::driver::{Driver, is_trusted_cookie_host};
use crate::frame::TickleReason;
use crate::tls::tls_connector;
use crate::url::ConnectParams;

async fn next_event(rx: &mut mpsc::Receiver<RtmEvent>) -> RtmEvent {
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for RTM event")
        .expect("RTM event stream ended unexpectedly")
}

#[tokio::test]
async fn hello_replays_presence_sub_ignores_bad_frames_and_reconnects_on_goodbye() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Session 1: accept, send hello + garbage frame, expect presence_sub, send goodbye.
        let (stream1, _) = listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(stream1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        ws1.send(Message::text("not valid json {{{")).await.unwrap();
        let sub1 = ws1.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(sub1.contains("presence_sub"), "got: {sub1}");
        assert!(sub1.contains("U123"), "got: {sub1}");
        ws1.send(Message::text(r#"{"type":"goodbye"}"#))
            .await
            .unwrap();
        let _ = ws1.close(None).await;

        // Session 2: accept reconnect, send hello, verify presence_sub is automatically replayed.
        let (stream2, _) = listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(stream2).await.unwrap();
        ws2.send(Message::text(r#"{"type":"hello","fast_reconnect":true}"#))
            .await
            .unwrap();
        let sub2 = ws2.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(sub2.contains("presence_sub"), "got: {sub2}");
        assert!(sub2.contains("U123"), "got: {sub2}");
        // Keep open briefly until client closes.
        let _ = ws2.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-test"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(50),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    // Queue presence_sub before hello arrives; driver must replay it after hello.
    client.presence_sub(vec![UserId::from("U123")]).unwrap();

    assert_eq!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Connecting)
    );
    assert_eq!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Connected {
            fast_reconnect: false
        })
    );
    // Hello event + Goodbye event + Reconnecting + Connecting + Connected (fast_reconnect: true)
    let mut saw_reconnect = false;
    let mut saw_second_connect = false;
    for _ in 0..8 {
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Reconnecting { .. }) => saw_reconnect = true,
            RtmEvent::State(ConnectionState::Connected {
                fast_reconnect: true,
            }) => {
                saw_second_connect = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_reconnect);
    assert!(saw_second_connect);

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn unauthorized_handshake_stops_without_reconnecting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
            .await;
        let _ = sock.shutdown().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-expired"));
    cfg.base_url = format!("ws://{addr}/link/");
    let (_client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    assert_eq!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Connecting)
    );
    match next_event(&mut rx).await {
        RtmEvent::State(ConnectionState::Disconnected { reason }) => {
            assert!(reason.contains("401"), "got: {reason}");
        }
        other => panic!("expected Disconnected on 401, got {other:?}"),
    }
    tokio::time::timeout(Duration::from_secs(2), drv)
        .await
        .expect("driver should exit promptly on 401")
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn ping_pong_liveness_resets_on_pong_and_reconnects_after_max_missed_pongs() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Session 1: answer 1st ping with pong (resets unanswered counter), ignore subsequent pings.
        let (stream1, _) = listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(stream1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();

        let ping1: serde_json::Value =
            serde_json::from_str(&ws1.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(ping1["type"], "ping");
        let id1 = ping1["id"].as_u64().unwrap();
        ws1.send(Message::text(format!(
            r#"{{"type":"pong","reply_to":{id1}}}"#
        )))
        .await
        .unwrap();

        // Next 2 pings go unanswered (max_missed_pongs = 2); on the 3rd tick client drops.
        let ping2: serde_json::Value =
            serde_json::from_str(&ws1.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(ping2["type"], "ping");
        let ping3: serde_json::Value =
            serde_json::from_str(&ws1.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(ping3["type"], "ping");

        // Session 2 confirms the client reconnected after missing pongs.
        let (stream2, _) = listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(stream2).await.unwrap();
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws2.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-ping"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.ping_interval = Duration::from_millis(25);
    cfg.max_missed_pongs = 2;
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    let mut saw_pong = false;
    let mut saw_missed_reconnect = false;
    let mut connected_count = 0;
    for _ in 0..15 {
        match next_event(&mut rx).await {
            RtmEvent::Event(SlackEvent::Pong(_)) => saw_pong = true,
            RtmEvent::State(ConnectionState::Reconnecting { reason, .. }) => {
                assert!(reason.contains("2 pings unanswered"), "got: {reason}");
                saw_missed_reconnect = true;
            }
            RtmEvent::State(ConnectionState::Connected { .. }) => {
                connected_count += 1;
                if connected_count == 2 {
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(saw_pong);
    assert!(saw_missed_reconnect);
    assert_eq!(connected_count, 2);

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn full_event_channel_keeps_pings_and_close_flowing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (pinged_tx, pinged_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        ws.send(Message::text(r#"{"type":"hello"}"#)).await.unwrap();
        // Nobody reads the events, so `hello` cannot be handed over: pings must still come...
        for _ in 0..2 {
            let ping: serde_json::Value =
                serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                    .unwrap();
            assert_eq!(ping["type"], "ping");
        }
        pinged_tx.send(()).unwrap();
        // ...and so must the close.
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(_))) => {}
                closed => break closed,
            }
        }
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-stalled"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.ping_interval = Duration::from_millis(20);
    // Liveness never ends this session: only a stalled driver can stop the pings.
    cfg.max_missed_pongs = 1_000;
    // `Connecting` alone fills the channel; the receiver reads nothing until the end.
    cfg.event_buffer = 1;
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    tokio::time::timeout(Duration::from_secs(3), pinged_rx)
        .await
        .expect("pings stopped while the event channel was full")
        .unwrap();
    client.close();
    let closed = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("close stalled behind the full event channel")
        .unwrap();
    assert!(
        matches!(closed, Some(Ok(Message::Close(_)))),
        "got: {closed:?}"
    );

    // Once the receiver reads again, every event arrives in order.
    assert_eq!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Connecting)
    );
    assert_eq!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Connected {
            fast_reconnect: false
        })
    );
    assert!(matches!(
        next_event(&mut rx).await,
        RtmEvent::Event(SlackEvent::Hello(_))
    ));
    assert!(matches!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Disconnected { .. })
    ));
    tokio::time::timeout(Duration::from_secs(2), drv)
        .await
        .expect("driver should exit once its events are read")
        .unwrap();
}

#[tokio::test]
async fn reconnect_url_is_single_use_and_falls_back_to_base_url() {
    let base_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_addr = base_listener.local_addr().unwrap();
    let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redir_addr = redir_listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Session 1 on base_url: send reconnect_url pointing to redir_listener, then goodbye.
        let (s1, _) = base_listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        ws1.send(Message::text(format!(
            r#"{{"type":"reconnect_url","url":"ws://{redir_addr}/custom-path"}}"#
        )))
        .await
        .unwrap();
        ws1.send(Message::text(r#"{"type":"goodbye"}"#))
            .await
            .unwrap();
        let _ = ws1.close(None).await;

        // Session 2 MUST dial redir_listener with `/custom-path`.
        let (s2, _) = redir_listener.accept().await.unwrap();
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
        .unwrap();
        assert_eq!(seen_path, "/custom-path");
        ws2.send(Message::text(r#"{"type":"hello","fast_reconnect":true}"#))
            .await
            .unwrap();
        ws2.send(Message::text(r#"{"type":"goodbye"}"#))
            .await
            .unwrap();
        let _ = ws2.close(None).await;

        // Session 3 MUST fall back to base_listener (reconnect_url was single-use).
        let (s3, _) = base_listener.accept().await.unwrap();
        let mut ws3 = tokio_tungstenite::accept_async(s3).await.unwrap();
        ws3.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws3.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-redir"));
    cfg.base_url = format!("ws://{base_addr}/link/");
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    let mut connects = Vec::new();
    for _ in 0..20 {
        if let RtmEvent::State(ConnectionState::Connected { fast_reconnect }) =
            next_event(&mut rx).await
        {
            connects.push(fast_reconnect);
            if connects.len() == 3 {
                break;
            }
        }
    }
    assert_eq!(connects, vec![false, true, false]);

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn error_url_expired_clears_stored_reconnect_url() {
    let base_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_addr = base_listener.local_addr().unwrap();
    let unused_redir = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redir_addr = unused_redir.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (s1, _) = base_listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        ws1.send(Message::text(format!(
            r#"{{"type":"reconnect_url","url":"ws://{redir_addr}/expired"}}"#
        )))
        .await
        .unwrap();
        ws1.send(Message::text(
            r#"{"type":"error","error":{"code":1,"msg":"Socket URL has expired"}}"#,
        ))
        .await
        .unwrap();
        ws1.send(Message::text(r#"{"type":"goodbye"}"#))
            .await
            .unwrap();
        let _ = ws1.close(None).await;

        // Because code 1 cleared reconnect_url, session 2 must hit base_listener directly.
        let (s2, _) = base_listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws2.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-exp"));
    cfg.base_url = format!("ws://{base_addr}/link/");
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    let mut connected = 0;
    for _ in 0..15 {
        if let RtmEvent::State(ConnectionState::Connected { .. }) = next_event(&mut rx).await {
            connected += 1;
            if connected == 2 {
                break;
            }
        }
    }
    assert_eq!(connected, 2);

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn in_band_401_and_http_403_stop_while_502_and_503_retry() {
    // 1. In-band error code 401 -> terminal Disconnected
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            ws.send(Message::text(
                r#"{"type":"error","error":{"code":401,"msg":"bad token"}}"#,
            ))
            .await
            .unwrap();
        });
        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-bad"));
        cfg.base_url = format!("ws://{addr}/link/");
        let (_client, mut rx, driver) = RtmClient::new(cfg).unwrap();
        let drv = tokio::spawn(driver);

        let mut stopped = None;
        for _ in 0..5 {
            if let RtmEvent::State(ConnectionState::Disconnected { reason }) =
                next_event(&mut rx).await
            {
                stopped = Some(reason);
                break;
            }
        }
        assert!(
            stopped
                .as_deref()
                .is_some_and(|r| r.contains("invalid auth")),
            "{stopped:?}"
        );
        tokio::time::timeout(Duration::from_secs(2), drv)
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap();
    }

    // 2. HTTP 403 -> terminal Disconnected
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await;
            let _ = sock.shutdown().await;
        });
        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-403"));
        cfg.base_url = format!("ws://{addr}/link/");
        let (_client, mut rx, driver) = RtmClient::new(cfg).unwrap();
        let drv = tokio::spawn(driver);

        assert_eq!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connecting)
        );
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Disconnected { reason }) => {
                assert!(reason.contains("403"), "got: {reason}");
            }
            other => panic!("expected Disconnected on 403, got {other:?}"),
        }
        tokio::time::timeout(Duration::from_secs(2), drv)
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap();
    }

    // 3. HTTP 502 then 503 then WebSocket success -> retryable reconnects
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for status in ["502 Bad Gateway", "503 Service Unavailable"] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                    .await;
                let _ = sock.shutdown().await;
            }
            let (s, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            ws.send(Message::text(r#"{"type":"hello"}"#)).await.unwrap();
            let _ = ws.next().await;
        });

        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-retry"));
        cfg.base_url = format!("ws://{addr}/link/");
        cfg.backoff = Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(20),
        };
        let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
        let drv = tokio::spawn(driver);

        let mut attempts = Vec::new();
        let mut connected = false;
        for _ in 0..12 {
            match next_event(&mut rx).await {
                RtmEvent::State(ConnectionState::Reconnecting { attempt, .. }) => {
                    attempts.push(attempt);
                }
                RtmEvent::State(ConnectionState::Connected { .. }) => {
                    connected = true;
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(attempts, vec![1, 2]);
        assert!(connected);

        client.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
        server.await.unwrap();
    }
}

#[tokio::test]
async fn handshake_sends_origin_cookie_and_user_agent_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut seen_origin = None;
        let mut seen_cookie = None;
        let mut seen_ua = None;
        #[allow(clippy::result_large_err)]
        let mut ws = tokio_tungstenite::accept_hdr_async(
            s,
            |req: &tungstenite::handshake::server::Request,
             resp: tungstenite::handshake::server::Response| {
                seen_origin = req
                    .headers()
                    .get(ORIGIN)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                seen_cookie = req
                    .headers()
                    .get(COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                seen_ua = req
                    .headers()
                    .get(USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                Ok(resp)
            },
        )
        .await
        .unwrap();
        assert_eq!(seen_origin.as_deref(), Some(WEB_ORIGIN));
        assert_eq!(seen_cookie.as_deref(), Some("d=xoxd-cookie-val"));
        assert_eq!(seen_ua.as_deref(), Some(BROWSER_USER_AGENT));
        ws.send(Message::text(r#"{"type":"hello"}"#)).await.unwrap();
        let _ = ws.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-hdr"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.d_cookie = Some("xoxd-cookie-val".to_owned());
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    for _ in 0..4 {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connected { .. })
        ) {
            break;
        }
    }
    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn close_aborts_backoff_wait_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf).await;
        let _ = sock
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
            .await;
        let _ = sock.shutdown().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-wait"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.backoff = Backoff {
        initial: Duration::from_secs(30),
        max: Duration::from_secs(30),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    assert_eq!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Connecting)
    );
    assert!(matches!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Reconnecting { .. })
    ));

    let started = Instant::now();
    client.close();
    assert!(matches!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Disconnected { .. })
    ));
    tokio::time::timeout(Duration::from_secs(1), drv)
        .await
        .expect("close should abort long backoff immediately")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    server.await.unwrap();
}

#[tokio::test]
async fn presence_sub_during_backoff_replays_server_close_reconnects_healthy_resets_and_ids_monotonic()
 {
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Session 1: short-lived, receives typing (id=1) & tickle (id=2), closes with CloseFrame.
        let (s1, _) = listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let f1: serde_json::Value =
            serde_json::from_str(&ws1.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        let f2: serde_json::Value =
            serde_json::from_str(&ws1.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(f1["id"], 1);
        assert_eq!(f2["id"], 2);
        ws1.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Restart,
            reason: "restarting".into(),
        })))
        .await
        .unwrap();

        // Session 2: stays alive >= healthy_after (80ms), verifies presence_sub queued during
        // backoff replays with id=3, then closes with goodbye.
        let (s2, _) = listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let sub: serde_json::Value =
            serde_json::from_str(&ws2.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(sub["type"], "presence_sub");
        assert_eq!(sub["ids"], serde_json::json!(["U999"]));
        assert_eq!(sub["id"], 3);

        tokio::time::sleep(Duration::from_millis(90)).await;
        ws2.send(Message::text(r#"{"type":"goodbye"}"#))
            .await
            .unwrap();
        let _ = ws2.close(None).await;

        // Session 3: receives replayed presence_sub with id=4 (monotonic across reconnects).
        let (s3, _) = listener.accept().await.unwrap();
        let mut ws3 = tokio_tungstenite::accept_async(s3).await.unwrap();
        ws3.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let sub2: serde_json::Value =
            serde_json::from_str(&ws3.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(sub2["type"], "presence_sub");
        assert_eq!(sub2["id"], 4);
        let _ = ws3.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-lifecycle"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.healthy_after = Duration::from_millis(70);
    cfg.backoff = Backoff {
        initial: Duration::from_millis(40),
        max: Duration::from_millis(80),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    // Wait for Connected #1, send 2 frames (ids 1, 2).
    for _ in 0..4 {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connected { .. })
        ) {
            break;
        }
    }
    client.user_typing(ChannelId::from("C1"), None).unwrap();
    client.tickle(TickleReason::Focus).unwrap();

    // Wait for Reconnecting #1 (from Message::Close), then queue presence_sub during backoff wait.
    let mut attempts = Vec::new();
    let mut saw_server_close = false;
    let mut connected = 1;
    for _ in 0..20 {
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Reconnecting {
                attempt, reason, ..
            }) => {
                attempts.push(attempt);
                if attempts.len() == 1 {
                    saw_server_close = reason.contains("closed by server");
                    client.presence_sub(vec![UserId::from("U999")]).unwrap();
                }
            }
            RtmEvent::State(ConnectionState::Connected { .. }) => {
                connected += 1;
                if connected == 3 {
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(saw_server_close);
    // Attempt 1 after short session 1; after healthy session 2 (>= 70ms), attempt resets to 1!
    assert_eq!(attempts, vec![1, 1]);
    assert_eq!(connected, 3);

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[test]
fn debug_redacts_token_and_d_cookie() {
    let params = ConnectParams::new("xoxc-super-secret-token");
    let params_dbg = format!("{params:?}");
    assert!(
        !params_dbg.contains("xoxc-super-secret-token"),
        "{params_dbg}"
    );
    assert!(params_dbg.contains("<redacted>"), "{params_dbg}");

    let mut cfg = RtmConfig::new(params);
    cfg.d_cookie = Some("xoxd-super-secret-cookie".to_owned());
    let cfg_dbg = format!("{cfg:?}");
    assert!(!cfg_dbg.contains("xoxc-super-secret-token"), "{cfg_dbg}");
    assert!(!cfg_dbg.contains("xoxd-super-secret-cookie"), "{cfg_dbg}");
    assert!(cfg_dbg.contains("<redacted>"), "{cfg_dbg}");
}

#[test]
fn is_trusted_cookie_host_allows_slack_and_base_host_and_rejects_foreign_hosts() {
    let prod = "wss://wss-primary.slack.com/";
    assert!(is_trusted_cookie_host(prod, "wss://slack.com/link"));
    assert!(is_trusted_cookie_host(
        prod,
        "wss://wss-secondary.slack.com/link"
    ));
    assert!(is_trusted_cookie_host(
        prod,
        "wss://a.b.slack.com/link?foo=1"
    ));
    assert!(is_trusted_cookie_host(
        prod,
        "wss://WSS-SECONDARY.SLACK.COM/link"
    ));

    // Reject plaintext downgrade, non-ws schemes, lookalike domains, userinfo tricks, and foreign hosts.
    assert!(!is_trusted_cookie_host(prod, "ws://slack.com/link"));
    assert!(!is_trusted_cookie_host(
        prod,
        "ws://wss-primary.slack.com/link"
    ));
    assert!(!is_trusted_cookie_host(prod, "https://slack.com/link"));
    assert!(!is_trusted_cookie_host(prod, "wss://evilslack.com/link"));
    assert!(!is_trusted_cookie_host(
        prod,
        "wss://slack.com.attacker.com/link"
    ));
    assert!(!is_trusted_cookie_host(prod, "wss://attacker.com/link"));
    assert!(!is_trusted_cookie_host(
        prod,
        "wss://slack.com@attacker.com/link"
    ));
    assert!(!is_trusted_cookie_host(prod, "not a valid url"));

    // Local mock WebSocket base hosts: allow same host (even across ephemeral ports), reject others.
    let local_ip = "ws://127.0.0.1:41234/link/";
    assert!(is_trusted_cookie_host(
        local_ip,
        "ws://127.0.0.1:54321/custom-path"
    ));
    assert!(is_trusted_cookie_host(
        local_ip,
        "wss://127.0.0.1:54321/custom-path"
    ));
    assert!(is_trusted_cookie_host(
        local_ip,
        "wss://wss-secondary.slack.com/link"
    ));
    assert!(!is_trusted_cookie_host(
        local_ip,
        "ws://localhost:54321/custom-path"
    ));
    assert!(!is_trusted_cookie_host(
        local_ip,
        "ws://127.0.0.2:54321/custom-path"
    ));
    assert!(!is_trusted_cookie_host(local_ip, "ws://attacker.com/steal"));

    let local_name = "ws://localhost:41234/link/";
    assert!(is_trusted_cookie_host(
        local_name,
        "ws://localhost:54321/custom-path"
    ));
    assert!(!is_trusted_cookie_host(
        local_name,
        "ws://127.0.0.1:54321/custom-path"
    ));
}

#[tokio::test]
async fn handshake_encodes_raw_d_cookie_and_preserves_already_encoded_cookie() {
    for (input_cookie, expected_header) in [
        (
            "xoxd-raw/val+with=chars ",
            "d=xoxd-raw%2Fval%2Bwith%3Dchars+",
        ),
        (
            "xoxd-enc%2Fval%2Bwith%3Dchars",
            "d=xoxd-enc%2Fval%2Bwith%3Dchars",
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut seen_cookie = None;
            #[allow(clippy::result_large_err)]
            let mut ws = tokio_tungstenite::accept_hdr_async(
                s,
                |req: &tungstenite::handshake::server::Request,
                 resp: tungstenite::handshake::server::Response| {
                    seen_cookie = req
                        .headers()
                        .get(COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            assert_eq!(seen_cookie.as_deref(), Some(expected_header));
            ws.send(Message::text(r#"{"type":"hello"}"#)).await.unwrap();
            let _ = ws.next().await;
        });

        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-cookie"));
        cfg.base_url = format!("ws://{addr}/link/");
        cfg.d_cookie = Some(input_cookie.to_owned());
        let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
        let drv = tokio::spawn(driver);

        for _ in 0..4 {
            if matches!(
                next_event(&mut rx).await,
                RtmEvent::State(ConnectionState::Connected { .. })
            ) {
                break;
            }
        }
        client.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
        server.await.unwrap();
    }
}

#[tokio::test]
async fn untrusted_reconnect_url_is_rejected_and_never_receives_d_cookie() {
    // Defense-in-depth check on Driver::request directly: foreign host never receives Cookie.
    {
        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-test"));
        cfg.d_cookie = Some("xoxd-secret/val=".to_owned());
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let (_close_tx, close_rx) = watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(4);
        let driver = Driver {
            tls: tls_connector().unwrap(),
            config: cfg,
            commands: cmd_rx,
            close: close_rx,
            events: event_tx,
            pending: Default::default(),
            next_id: 1,
            reconnect_url: None,
            presence_sub: None,
        };
        let foreign_req = driver.request("wss://attacker.com/steal").unwrap();
        assert!(
            foreign_req.headers().get(COOKIE).is_none(),
            "d cookie must never be sent to an untrusted host"
        );
        let trusted_req = driver
            .request("wss://wss-secondary.slack.com/link")
            .unwrap();
        assert_eq!(
            trusted_req.headers().get(COOKIE).unwrap(),
            "d=xoxd-secret%2Fval%3D"
        );
    }

    // End-to-end mock WS check: base_url uses 127.0.0.1, untrusted reconnect_url points to a
    // different host (`localhost` on a separate listener). The client must reject it, never
    // dial the untrusted listener, and fall back to base_url with the d cookie.
    let base_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_addr = base_listener.local_addr().unwrap();
    let evil_listener = TcpListener::bind("localhost:0").await.unwrap();
    let evil_port = evil_listener.local_addr().unwrap().port();
    let evil_contacted = Arc::new(AtomicBool::new(false));
    let evil_flag = evil_contacted.clone();

    let evil_task = tokio::spawn(async move {
        if evil_listener.accept().await.is_ok() {
            evil_flag.store(true, Ordering::SeqCst);
        }
    });

    let server = tokio::spawn(async move {
        // Session 1 on base_listener: send untrusted reconnect_url, then goodbye.
        let (s1, _) = base_listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        ws1.send(Message::text(format!(
            r#"{{"type":"reconnect_url","url":"ws://localhost:{evil_port}/steal"}}"#
        )))
        .await
        .unwrap();
        ws1.send(Message::text(r#"{"type":"goodbye"}"#))
            .await
            .unwrap();
        let _ = ws1.close(None).await;

        // Session 2 MUST fall back to base_listener (ignoring untrusted reconnect_url) and
        // send the encoded d cookie.
        let (s2, _) = base_listener.accept().await.unwrap();
        let mut seen_cookie = None;
        #[allow(clippy::result_large_err)]
        let mut ws2 = tokio_tungstenite::accept_hdr_async(
            s2,
            |req: &tungstenite::handshake::server::Request,
             resp: tungstenite::handshake::server::Response| {
                seen_cookie = req
                    .headers()
                    .get(COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                Ok(resp)
            },
        )
        .await
        .unwrap();
        assert_eq!(seen_cookie.as_deref(), Some("d=xoxd-secret%2Fcookie%3D"));
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws2.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-sec"));
    cfg.base_url = format!("ws://{base_addr}/link/");
    cfg.d_cookie = Some("xoxd-secret/cookie=".to_owned());
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    let mut connected = 0;
    for _ in 0..15 {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connected { .. })
        ) {
            connected += 1;
            if connected == 2 {
                break;
            }
        }
    }
    assert_eq!(connected, 2);

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
    evil_task.abort();
    assert!(
        !evil_contacted.load(Ordering::SeqCst),
        "untrusted reconnect_url host must never be dialed"
    );
}

/// The dial checks a stored reconnect URL itself: one that got past the check on arrival is still
/// never dialed, and the driver connects to `base_url` instead.
#[tokio::test]
async fn a_stored_untrusted_reconnect_url_is_never_dialed() {
    let base_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_addr = base_listener.local_addr().unwrap();
    let evil_listener = TcpListener::bind("localhost:0").await.unwrap();
    let evil_port = evil_listener.local_addr().unwrap().port();
    let evil_contacted = Arc::new(AtomicBool::new(false));
    let evil_flag = evil_contacted.clone();
    let evil_task = tokio::spawn(async move {
        if evil_listener.accept().await.is_ok() {
            evil_flag.store(true, Ordering::SeqCst);
        }
    });
    let server = tokio::spawn(async move {
        let (s, _) = base_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
        ws.send(Message::text(r#"{"type":"hello"}"#)).await.unwrap();
        let _ = ws.next().await;
    });

    let mut config = RtmConfig::new(ConnectParams::new("xoxc-sec"));
    config.base_url = format!("ws://{base_addr}/link/");
    config.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (_cmd_tx, commands) = mpsc::channel(4);
    let (close_tx, close) = watch::channel(false);
    let (events, mut rx) = mpsc::channel(16);
    let driver = Driver {
        tls: tls_connector().unwrap(),
        config,
        commands,
        close,
        events,
        pending: Default::default(),
        next_id: 1,
        reconnect_url: Some(format!("ws://localhost:{evil_port}/steal")),
        presence_sub: None,
    };
    let drv = tokio::spawn(driver.run());
    let mut connected = false;
    for _ in 0..15 {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connected { .. })
        ) {
            connected = true;
            break;
        }
    }
    assert!(connected, "driver never connected to base_url");

    close_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.abort();
    evil_task.abort();
    assert!(
        !evil_contacted.load(Ordering::SeqCst),
        "a stored untrusted reconnect_url must never be dialed"
    );
}

/// A trusted reconnect URL that cannot become a handshake request costs one attempt, not the
/// connection: the driver falls back to a fresh URL and connects.
#[tokio::test]
async fn a_malformed_reconnect_url_falls_back_to_a_fresh_url() {
    let base_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_addr = base_listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (s, _) = base_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
        ws.send(Message::text(r#"{"type":"hello"}"#)).await.unwrap();
        let _ = ws.next().await;
    });

    let mut config = RtmConfig::new(ConnectParams::new("xoxc-sec"));
    config.base_url = format!("ws://{base_addr}/link/");
    config.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (_cmd_tx, commands) = mpsc::channel(4);
    let (close_tx, close) = watch::channel(false);
    let (events, mut rx) = mpsc::channel(16);
    let driver = Driver {
        tls: tls_connector().unwrap(),
        config,
        commands,
        close,
        events,
        pending: Default::default(),
        next_id: 1,
        reconnect_url: Some(format!("ws://{base_addr}/bad path")),
        presence_sub: None,
    };
    let drv = tokio::spawn(driver.run());
    let mut connected = false;
    for _ in 0..15 {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connected { .. })
        ) {
            connected = true;
            break;
        }
    }
    assert!(
        connected,
        "driver never connected after the malformed reconnect_url"
    );

    close_tx.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.abort();
}

#[tokio::test]
async fn bounded_command_channel_returns_queue_full_and_close_still_succeeds() {
    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-bounded"));
    cfg.command_buffer = 2;
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();

    // Driver is not spawned yet, so queue fills at capacity 2 and returns QueueFull.
    assert!(client.tickle(TickleReason::Focus).is_ok());
    assert!(client.tickle(TickleReason::Focus).is_ok());
    assert!(matches!(
        client.tickle(TickleReason::Focus),
        Err(RtmError::QueueFull)
    ));

    // Closing must still take effect immediately even though the command queue is full.
    client.close();
    let drv = tokio::spawn(driver);
    assert!(matches!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Disconnected { .. })
    ));
    tokio::time::timeout(Duration::from_secs(2), drv)
        .await
        .expect("driver should exit promptly on close")
        .unwrap();
}

#[tokio::test]
async fn blackholed_socket_missed_pongs_do_not_reset_backoff() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Accept two WS upgrades, send `hello` so `hello_at.is_some()`, then blackhole all pings
    // (even sending unparseable text frames that must NOT advance `last_rx` past `healthy_after`).
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (s, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            ws.send(Message::text(r#"{"type":"hello"}"#)).await.unwrap();
            while let Some(Ok(_)) = ws.next().await {
                // Send unparseable garbage while pings go unanswered; must never reset backoff.
                let _ = ws.send(Message::text("not-valid-json")).await;
            }
        }
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-blackhole"));
    cfg.base_url = format!("ws://{addr}/link/");
    // Default ratio: healthy_after == ping_interval * (max_missed_pongs + 1) so wall time alone
    // would exceed healthy_after unless dead-air missed-pong waits are excluded.
    cfg.ping_interval = Duration::from_millis(20);
    cfg.max_missed_pongs = 2;
    cfg.healthy_after = Duration::from_millis(50);
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(40),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    let mut attempts = Vec::new();
    while attempts.len() < 2 {
        if let RtmEvent::State(ConnectionState::Reconnecting { attempt, .. }) =
            next_event(&mut rx).await
        {
            attempts.push(attempt);
        }
    }
    assert_eq!(
        attempts,
        vec![1, 2],
        "backoff attempt counter must increment instead of resetting to 1 on blackholed sockets"
    );

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.abort();
}

#[tokio::test]
async fn expired_reconnect_url_401_falls_back_to_base_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // 1. Initial connection delivers a reconnect_url on the same trusted host, then closes.
        let (s1, _) = listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        ws1.send(Message::text(format!(
            r#"{{"type":"reconnect_url","url":"ws://{addr}/expired"}}"#
        )))
        .await
        .unwrap();
        ws1.send(Message::text(r#"{"type":"goodbye"}"#))
            .await
            .unwrap();
        drop(ws1);

        // 2. Dial to /expired gets HTTP 401 Unauthorized (expired single-use token).
        let (mut s2, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let n = s2.read(&mut buf).await.unwrap();
        let req_line = String::from_utf8_lossy(&buf[..n]);
        assert!(
            req_line.contains("/expired"),
            "expected reconnect_url dial, got: {req_line}"
        );
        s2.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let _ = s2.shutdown().await;

        // 3. Driver must fall back to base_url (/link/) and connect cleanly!
        let (s3, _) = listener.accept().await.unwrap();
        let mut ws3 = tokio_tungstenite::accept_async(s3).await.unwrap();
        ws3.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws3.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-reconn"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    let mut connected = 0;
    for _ in 0..20 {
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Connected { .. }) => {
                connected += 1;
                if connected == 2 {
                    break;
                }
            }
            RtmEvent::State(ConnectionState::Disconnected { reason }) => {
                panic!("expired reconnect_url must fall back to base_url, not stop: {reason}");
            }
            _ => {}
        }
    }
    assert_eq!(connected, 2);

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn close_unblocks_driver_when_event_channel_is_full_during_emit() {
    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-full"));
    cfg.event_buffer = 1;
    // Unreachable port so after Connecting fills the 1-slot channel, Reconnecting blocks in emit().
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    cfg.base_url = format!("ws://{addr}/link/");
    let (client, _rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    // Give the driver a moment to push `Connecting` (filling buffer=1) and block on `Reconnecting`.
    tokio::time::sleep(Duration::from_millis(60)).await;
    client.close();
    tokio::time::timeout(Duration::from_secs(2), drv)
        .await
        .expect("close() must unblock Driver::emit even when event_rx is full and not dropped")
        .unwrap();
}

#[tokio::test]
async fn dropping_all_client_handles_before_spawn_exits_with_disconnected_and_zero_dials() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-drop-pre"));
    cfg.base_url = format!("ws://{addr}/link/");
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    // Drop the only handle without calling `close()`.
    drop(client);
    let drv = tokio::spawn(driver);

    assert!(matches!(
        next_event(&mut rx).await,
        RtmEvent::State(ConnectionState::Disconnected { .. })
    ));
    tokio::time::timeout(Duration::from_secs(2), drv)
        .await
        .expect("driver exits immediately when handles were already dropped")
        .unwrap();
    // No TCP connection should ever have been dialed.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn dropping_event_rx_stops_driver_promptly_in_dial_wait_and_idle_session() {
    // 1. Hung dial (TCP accepts and never answers HTTP upgrade).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _accept_hung = tokio::spawn(async move {
        let (_s, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-drop-dial"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.dial_timeout = Duration::from_secs(10);
    let (_client, rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);
    tokio::time::sleep(Duration::from_millis(40)).await;
    drop(rx);
    tokio::time::timeout(Duration::from_millis(500), drv)
        .await
        .expect("dropping event_rx must abort hung dial promptly")
        .unwrap();

    // 2. Long backoff `wait()` after failed dial.
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-drop-wait"));
    cfg.base_url = format!("ws://{closed_addr}/link/");
    cfg.backoff = Backoff {
        initial: Duration::from_secs(30),
        max: Duration::from_secs(30),
    };
    let (_client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);
    // Wait until Reconnecting is emitted (driver is now inside `wait(30s)`).
    loop {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Reconnecting { .. })
        ) {
            break;
        }
    }
    drop(rx);
    tokio::time::timeout(Duration::from_millis(500), drv)
        .await
        .expect("dropping event_rx must exit long backoff wait promptly")
        .unwrap();

    // 3. Idle `session()` with `pending.is_empty()` and long ping interval.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _idle_server = tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
        ws.send(Message::text(r#"{"type":"hello"}"#)).await.unwrap();
        while ws.next().await.is_some() {}
    });
    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-drop-sess"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.ping_interval = Duration::from_secs(30);
    let (_client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);
    loop {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::Event(SlackEvent::Hello(_))
        ) {
            break;
        }
    }
    drop(rx);
    tokio::time::timeout(Duration::from_millis(500), drv)
        .await
        .expect("dropping event_rx must exit idle session promptly")
        .unwrap();
}

#[tokio::test]
async fn dial_timeout_triggers_reconnect_and_pre_hello_presence_sub_sends_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // 1. First connection stalls handshake past dial_timeout.
        let (stalled, _) = listener.accept().await.unwrap();
        // Keep socket open until second connection succeeds.
        let (s2, _) = listener.accept().await.unwrap();
        drop(stalled);
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        // Delay `hello` slightly so client's `presence_sub` arrives in `session()` pre-hello.
        tokio::time::sleep(Duration::from_millis(60)).await;
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        // Collect frames sent by client for 120ms and verify presence_sub is sent exactly once.
        let mut presence_frames = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(120);
        while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(deadline, ws2.next()).await {
            if let Message::Text(txt) = msg
                && txt.contains("\"presence_sub\"")
            {
                presence_frames += 1;
            }
        }
        presence_frames
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-dial-to"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.dial_timeout = Duration::from_millis(50);
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    let mut saw_timeout_reason = false;
    let mut connected = false;
    for _ in 0..10 {
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Reconnecting { reason, .. }) => {
                if reason.contains("handshake timed out") {
                    saw_timeout_reason = true;
                    // Queue presence_sub right as the second dial/session starts.
                    client.presence_sub(vec![UserId::from("U1")]).unwrap();
                }
            }
            RtmEvent::State(ConnectionState::Connected { .. }) => {
                connected = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_timeout_reason, "expected handshake timeout reason");
    assert!(connected, "expected recovery after dial timeout");

    let count = server.await.unwrap();
    assert_eq!(
        count, 1,
        "pre-hello presence_sub must be sent exactly once (after hello), not duplicated"
    );
    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
}

#[tokio::test]
async fn inband_401_on_reconnect_url_falls_back_to_base_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // 1. Initial connection delivers reconnect_url then goodbye.
        let (s1, _) = listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        ws1.send(Message::text(format!(
            r#"{{"type":"reconnect_url","url":"ws://{addr}/inband401"}}"#
        )))
        .await
        .unwrap();
        ws1.send(Message::text(r#"{"type":"goodbye"}"#))
            .await
            .unwrap();
        drop(ws1);

        // 2. reconnect_url upgrades WS then sends in-band 401 before hello.
        let (s2, _) = listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        ws2.send(Message::text(
            r#"{"type":"error","error":{"code":401,"msg":"expired reconnect url"}}"#,
        ))
        .await
        .unwrap();
        drop(ws2);

        // 3. Fallback dial to base_url succeeds!
        let (s3, _) = listener.accept().await.unwrap();
        let mut ws3 = tokio_tungstenite::accept_async(s3).await.unwrap();
        ws3.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws3.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-inband401"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    let mut connected = 0;
    for _ in 0..20 {
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Connected { .. }) => {
                connected += 1;
                if connected == 2 {
                    break;
                }
            }
            RtmEvent::State(ConnectionState::Disconnected { reason }) => {
                panic!(
                    "in-band 401 on reconnect_url must fall back to base_url, not stop: {reason}"
                );
            }
            _ => {}
        }
    }
    assert_eq!(connected, 2);
    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[test]
fn is_trusted_cookie_host_rejects_leading_dot_and_scheme_downgrades() {
    use crate::driver::is_trusted_cookie_host;

    let base = "wss://wss-primary.slack.com/";
    assert!(is_trusted_cookie_host(
        base,
        "wss://wss-backup.slack.com/link"
    ));
    assert!(!is_trusted_cookie_host(base, "wss://.slack.com/link"));
    assert!(!is_trusted_cookie_host(base, "wss://.acme.slack.com/link"));
    assert!(!is_trusted_cookie_host(
        base,
        "ws://wss-primary.slack.com/link"
    ));
    assert!(!is_trusted_cookie_host(
        base,
        "https://wss-primary.slack.com/link"
    ));
    assert!(!is_trusted_cookie_host(base, "wss://evil.com/link"));
    // Local mock server on ws:// matches same host without downgrade.
    assert!(is_trusted_cookie_host(
        "ws://127.0.0.1:9000/link",
        "ws://127.0.0.1:9001/reconnect"
    ));
    assert!(!is_trusted_cookie_host(
        "ws://127.0.0.1:9000/link",
        "ws://localhost:9001/reconnect"
    ));
}

#[test]
fn interleave_addrs_alternates_families_preserving_order() {
    use crate::driver::interleave_addrs;
    use std::net::SocketAddr;

    let v6_1: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
    let v6_2: SocketAddr = "[2001:db8::2]:443".parse().unwrap();
    let v4_1: SocketAddr = "1.1.1.1:443".parse().unwrap();
    let v4_2: SocketAddr = "1.1.1.2:443".parse().unwrap();
    let v4_3: SocketAddr = "1.1.1.3:443".parse().unwrap();

    assert_eq!(
        interleave_addrs(vec![v6_1, v6_2, v4_1, v4_2, v4_3]),
        vec![v6_1, v4_1, v6_2, v4_2, v4_3]
    );
    assert_eq!(interleave_addrs(vec![v4_1, v4_2]), vec![v4_1, v4_2]);
    assert!(interleave_addrs(Vec::new()).is_empty());
}

#[tokio::test]
async fn happy_eyeballs_connects_around_unreachable_address() {
    use crate::driver::connect_tcp_happy_eyeballs;

    // Bind a closed ephemeral port (immediately refuses connections) and a live listener.
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead.local_addr().unwrap();
    drop(dead);

    let live = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live_addr = live.local_addr().unwrap();
    let accept = tokio::spawn(async move { live.accept().await.unwrap() });

    let stream = connect_tcp_happy_eyeballs(vec![dead_addr, live_addr], Duration::from_millis(200))
        .await
        .expect("should fall through to the healthy listener");
    assert_eq!(stream.peer_addr().unwrap(), live_addr);
    assert!(stream.nodelay().unwrap());
    let _ = accept.await.unwrap();
}

#[tokio::test]
async fn reconnect_now_interrupts_backoff_wait_and_resets_attempt() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Session 1: accept and drop immediately so the driver enters a long backoff wait.
        let (s1, _) = listener.accept().await.unwrap();
        let ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        drop(ws1);

        // Session 2: accept after reconnect_now wakes the 30s backoff wait.
        let (s2, _) = listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws2.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-reconn-now"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.backoff = Backoff {
        initial: Duration::from_secs(30),
        max: Duration::from_secs(60),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    // Wait until the driver enters the 30s backoff wait on attempt 1.
    loop {
        if let RtmEvent::State(ConnectionState::Reconnecting { attempt, .. }) =
            next_event(&mut rx).await
        {
            assert_eq!(attempt, 1);
            break;
        }
    }

    // Trigger immediate reconnect: must connect well before the 30s backoff.
    client.reconnect_now().unwrap();
    let connected = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                next_event(&mut rx).await,
                RtmEvent::State(ConnectionState::Connected { .. })
            ) {
                return true;
            }
        }
    })
    .await
    .expect("reconnect_now must interrupt 30s backoff wait");
    assert!(connected);

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn system_wake_probes_live_session_and_drops_silent_socket_fast() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Session 1: send hello, then ignore the wake probe ping (simulating a half-open post-sleep socket).
        let (s1, _) = listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let probe = ws1.next().await.expect("wake probe ping").unwrap();
        assert!(probe.to_text().unwrap().contains(r#""type":"ping""#));
        // Hold ws1 open without answering pong until session 2 connects.

        // Session 2: fresh connection after wake probe times out.
        let (s2, _) = listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws2.next().await;
        drop(ws1);
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-wake-probe"));
    cfg.base_url = format!("ws://{addr}/link/");
    // Normal missed-pong timeout would take 3 * 120ms = 360ms; wake probe drops on a single miss.
    cfg.ping_interval = Duration::from_millis(120);
    cfg.max_missed_pongs = 3;
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    loop {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connected { .. })
        ) {
            break;
        }
    }

    client.on_system_wake().unwrap();
    let mut saw_wake_reason = false;
    let mut reconnected = false;
    for _ in 0..10 {
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Reconnecting {
                attempt, reason, ..
            }) => {
                assert_eq!(attempt, 1, "wake probe drop must reset backoff attempt");
                assert!(reason.contains("wake"), "unexpected reason: {reason}");
                saw_wake_reason = true;
            }
            RtmEvent::State(ConnectionState::Connected { .. }) => {
                reconnected = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_wake_reason);
    assert!(reconnected);

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn happy_eyeballs_fallback_and_wake_before_hello_and_reconnect_now_work() {
    use crate::driver::connect_tcp_happy_eyeballs;

    // 1. Happy Eyeballs: empty addrs errors; closed port followed by live port falls back immediately.
    assert!(
        connect_tcp_happy_eyeballs(Vec::new(), Duration::from_millis(50))
            .await
            .is_err()
    );
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead.local_addr().unwrap();
    drop(dead);
    let live = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live_addr = live.local_addr().unwrap();
    let accept_task = tokio::spawn(async move { live.accept().await.unwrap() });
    let stream = connect_tcp_happy_eyeballs(vec![dead_addr, live_addr], Duration::from_secs(5))
        .await
        .expect("happy eyeballs must fall back to live addr");
    assert_eq!(stream.peer_addr().unwrap(), live_addr);
    drop(stream);
    let _ = accept_task.await.unwrap();
    assert!(
        connect_tcp_happy_eyeballs(vec![dead_addr], Duration::from_millis(50))
            .await
            .is_err()
    );

    // 2. Wake BEFORE hello drops stalled handshake immediately; ReconnectNow while connected
    //    drops active session and reconnects cleanly.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (s1_accepted_tx, s1_accepted_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        // Session 1: accept WS but stall before sending hello.
        let (s1, _) = listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        let _ = s1_accepted_tx.send(());

        // Session 2: send hello, wait for close from ReconnectNow.
        let (s2, _) = listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws2.next().await;

        // Session 3: send hello after ReconnectNow.
        let (s3, _) = listener.accept().await.unwrap();
        let mut ws3 = tokio_tungstenite::accept_async(s3).await.unwrap();
        ws3.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws3.next().await;
        let _ = ws1.close(None).await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-wake-prehello"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    // Wait until session 1 is accepted (before hello), then send Wake -> must reconnect to session 2!
    s1_accepted_rx.await.unwrap();
    client.on_system_wake().unwrap();

    loop {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connected { .. })
        ) {
            break;
        }
    }

    // Now trigger ReconnectNow while connected -> must reconnect to session 3!
    client.reconnect_now().unwrap();
    loop {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connected { .. })
        ) {
            break;
        }
    }

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn untrusted_reconnect_url_and_expired_reconnect_url_401_fall_back_to_base_url() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let trusted_reconnect = format!("ws://{addr}/reconnect-expired");

    let server = tokio::spawn(async move {
        // 1. First session sends an untrusted reconnect_url (different host) then closes.
        let (s1, _) = listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        ws1.send(Message::text(
            r#"{"type":"reconnect_url","url":"wss://evil.example.com/hijack"}"#,
        ))
        .await
        .unwrap();
        let _ = ws1.close(None).await;

        // 2. Client must fall back to base_url (not evil.example.com); send a trusted reconnect_url.
        let (s2, _) = listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        ws2.send(Message::text(format!(
            r#"{{"type":"reconnect_url","url":"{trusted_reconnect}"}}"#
        )))
        .await
        .unwrap();
        let _ = ws2.close(None).await;

        // 3. Client tries the trusted reconnect_url; reject with HTTP 401 -> must NOT stop, must
        //    fall back to base_url on the next attempt.
        let (mut s3, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let n = s3.read(&mut buf).await.unwrap();
        let req_str = String::from_utf8_lossy(&buf[..n]);
        assert!(
            req_str.starts_with("GET /reconnect-expired "),
            "expected reconnect_url dial, got: {req_str}"
        );
        s3.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        drop(s3);

        // 4. Client falls back to base_url; accept, say hello, then close.
        let (s4, _) = listener.accept().await.unwrap();
        let mut ws4 = tokio_tungstenite::accept_async(s4).await.unwrap();
        ws4.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws4.next().await;
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-reconnect-test"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.backoff = Backoff {
        initial: Duration::from_millis(5),
        max: Duration::from_millis(10),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    let mut connected_count = 0usize;
    let mut saw_401_reconnecting = false;
    for _ in 0..30 {
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Connected { .. }) => {
                connected_count += 1;
                if connected_count == 3 {
                    break;
                }
            }
            RtmEvent::State(ConnectionState::Reconnecting { reason, .. })
                if reason.contains("401") =>
            {
                saw_401_reconnecting = true;
            }
            RtmEvent::State(ConnectionState::Disconnected { reason }) => {
                panic!("driver must not stop on expired reconnect_url 401: {reason}");
            }
            _ => {}
        }
    }
    assert_eq!(connected_count, 3);
    assert!(saw_401_reconnecting);

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn invalid_handshake_request_stops_on_base_url_but_recovers_on_reconnect_url() {
    // 1. An invalid handshake request built from base_url (e.g. control chars in user_agent)
    //    is fatal: the driver emits Disconnected and stops without reconnecting.
    {
        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-bad-ua"));
        cfg.base_url = "ws://127.0.0.1:9/link/".to_owned();
        cfg.user_agent = "bad\r\nagent".to_owned();
        let (_client, mut rx, driver) = RtmClient::new(cfg).unwrap();
        let drv = tokio::spawn(driver);

        assert_eq!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connecting)
        );
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Disconnected { reason }) => {
                assert!(
                    reason.contains("invalid handshake request"),
                    "unexpected stop reason: {reason}"
                );
            }
            other => panic!("expected Disconnected on invalid base_url request, got {other:?}"),
        }
        tokio::time::timeout(Duration::from_secs(2), drv)
            .await
            .expect("driver should exit promptly on invalid base_url request")
            .unwrap();
    }

    // 2. A server-supplied reconnect_url on a trusted host that fails HTTP URI construction
    //    (e.g. unencoded space in path) is treated as transient loss, falling back to base_url.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let malformed_trusted_reconnect = format!("ws://{addr}/bad path");

        let server = tokio::spawn(async move {
            let (s1, _) = listener.accept().await.unwrap();
            let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
            ws1.send(Message::text(r#"{"type":"hello"}"#))
                .await
                .unwrap();
            ws1.send(Message::text(format!(
                r#"{{"type":"reconnect_url","url":"{malformed_trusted_reconnect}"}}"#
            )))
            .await
            .unwrap();
            ws1.send(Message::text(r#"{"type":"goodbye"}"#))
                .await
                .unwrap();
            let _ = ws1.close(None).await;

            // After rejecting the malformed reconnect_url as transient, client falls back to base_url.
            let (s2, _) = listener.accept().await.unwrap();
            let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
            ws2.send(Message::text(r#"{"type":"hello"}"#))
                .await
                .unwrap();
            let _ = ws2.next().await;
        });

        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-malformed-redir"));
        cfg.base_url = format!("ws://{addr}/link/");
        cfg.backoff = Backoff {
            initial: Duration::from_millis(5),
            max: Duration::from_millis(10),
        };
        let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
        let drv = tokio::spawn(driver);

        let mut connected = 0usize;
        let mut saw_invalid_reconnect = false;
        for _ in 0..20 {
            match next_event(&mut rx).await {
                RtmEvent::State(ConnectionState::Connected { .. }) => {
                    connected += 1;
                    if connected == 2 {
                        break;
                    }
                }
                RtmEvent::State(ConnectionState::Reconnecting { reason, .. })
                    if reason.contains("invalid reconnect_url request") =>
                {
                    saw_invalid_reconnect = true;
                }
                RtmEvent::State(ConnectionState::Disconnected { reason }) => {
                    panic!("driver must not stop on malformed reconnect_url: {reason}");
                }
                _ => {}
            }
        }
        assert_eq!(connected, 2);
        assert!(saw_invalid_reconnect);

        client.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
        server.await.unwrap();
    }
}

#[tokio::test]
async fn duplicate_wake_during_probe_is_ignored_and_does_not_extend_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        // Session 1: accept, send hello, count all pings received until disconnect, ignore pongs.
        let (s1, _) = listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        ws1.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();

        let mut pings_on_s1 = 0usize;
        // Read frames on s1 concurrently with accepting s2 so we capture any duplicate pings
        // without blocking session 2's handshake.
        let s1_reader = tokio::spawn(async move {
            while let Some(Ok(msg)) = ws1.next().await {
                if let Ok(text) = msg.to_text()
                    && text.contains(r#""type":"ping""#)
                {
                    pings_on_s1 += 1;
                }
            }
            pings_on_s1
        });

        // Session 2: fresh connection after the single wake probe times out.
        let (s2, _) = listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws2.next().await;
        s1_reader.await.unwrap()
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-dup-wake"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.ping_interval = Duration::from_millis(200);
    cfg.max_missed_pongs = 3;
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    loop {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connected { .. })
        ) {
            break;
        }
    }

    // Send an initial wake followed by rapid duplicate macOS wake notifications while the first
    // liveness probe is still awaiting its 200ms deadline.
    let wake_started = Instant::now();
    client.on_system_wake().unwrap();
    let dup_sender = client.clone();
    let dup_task = tokio::spawn(async move {
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = dup_sender.on_system_wake();
        }
    });

    let mut saw_wake_reason = false;
    let mut reconnected = false;
    let mut drop_elapsed = None;
    for _ in 0..10 {
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Reconnecting {
                attempt, reason, ..
            }) => {
                dup_task.abort();
                assert_eq!(attempt, 1);
                assert!(reason.contains("wake"), "unexpected reason: {reason}");
                drop_elapsed = Some(wake_started.elapsed());
                saw_wake_reason = true;
            }
            RtmEvent::State(ConnectionState::Connected { .. }) => {
                reconnected = true;
                break;
            }
            _ => {}
        }
    }
    let _ = dup_task.await;
    assert!(saw_wake_reason);
    assert!(reconnected);
    // If duplicate wakes pushed the 200ms deadline forward at 120ms, drop would happen >= 320ms.
    assert!(
        drop_elapsed.is_some_and(|d| d < Duration::from_millis(300)),
        "duplicate wake must not extend the probe deadline: {drop_elapsed:?}"
    );

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    let pings_on_s1 = server.await.unwrap();
    assert_eq!(
        pings_on_s1, 1,
        "duplicate wakes during an active probe must not send extra pings"
    );
}

#[tokio::test]
async fn wake_during_fresh_dial_is_ignored_while_stale_dial_and_reconnect_now_cancel() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (s1_tcp_tx, s1_tcp_rx) = oneshot::channel();
    let (s2_tcp_tx, s2_tcp_rx) = oneshot::channel();
    let (s3_tcp_tx, s3_tcp_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        // 1. Stalled initial dial + first Wake: first Wake cancels TCP #1 immediately and starts
        //    TCP #2; a duplicate Wake arriving right after during TCP #2's dial must be ignored.
        let (s1, _) = listener.accept().await.unwrap();
        let _ = s1_tcp_tx.send(());

        let (s2, _) = listener.accept().await.unwrap();
        let _ = s2_tcp_tx.send(());
        tokio::time::sleep(Duration::from_millis(150)).await;
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        ws2.send(Message::text(r#"{"type":"goodbye"}"#))
            .await
            .unwrap();
        let _ = ws2.close(None).await;
        drop(s1);

        // 2. Fresh post-wake dial + explicit ReconnectNow (still inside 2s wake debounce):
        //    ReconnectNow must still cancel stalled TCP #3 immediately and connect on TCP #4.
        let (s3, _) = listener.accept().await.unwrap();
        let _ = s3_tcp_tx.send(());
        let (s4, _) = listener.accept().await.unwrap();
        let mut ws4 = tokio_tungstenite::accept_async(s4).await.unwrap();
        ws4.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .unwrap();
        let _ = ws4.next().await;
        drop(s3);
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-wake-dial-grace"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.dial_timeout = Duration::from_secs(10);
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).unwrap();
    let drv = tokio::spawn(driver);

    // Part 1: First Wake cancels stalled TCP #1; duplicate Wake during fresh TCP #2 dial is ignored.
    s1_tcp_rx.await.unwrap();
    client.on_system_wake().unwrap();
    s2_tcp_rx.await.unwrap();
    client.on_system_wake().unwrap();
    let mut connecting_before_first_connect = 0usize;
    loop {
        match next_event(&mut rx).await {
            RtmEvent::State(ConnectionState::Connecting) => connecting_before_first_connect += 1,
            RtmEvent::State(ConnectionState::Connected { .. }) => break,
            _ => {}
        }
    }
    assert_eq!(
        connecting_before_first_connect, 2,
        "first Wake must cancel TCP #1, and duplicate Wake during TCP #2 must not trigger a 3rd dial"
    );

    // Part 2: Explicit ReconnectNow cancels stalled TCP #3 immediately even inside the wake debounce.
    s3_tcp_rx.await.unwrap();
    client.reconnect_now().unwrap();
    loop {
        if matches!(
            next_event(&mut rx).await,
            RtmEvent::State(ConnectionState::Connected { .. })
        ) {
            break;
        }
    }

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    server.await.unwrap();
}

#[tokio::test]
async fn hello_timeout_reconnects_even_when_server_sends_non_hello_frames_and_client_defers_pings()
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("local addr");

    let server = tokio::spawn(async move {
        // Session 1: accept, periodically send non-`hello` pong frames while never sending `hello`,
        // and verify the client never sends an unsolicited app-level ping before `hello`.
        let (s1, _) = listener.accept().await.expect("accept s1");
        let mut ws1 = tokio_tungstenite::accept_async(s1)
            .await
            .expect("ws accept s1");
        let s1_task = tokio::spawn(async move {
            let mut pongs_sent = 0usize;
            let mut pings_received = 0usize;
            let mut ticker = tokio::time::interval(Duration::from_millis(25));
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let id = pongs_sent as u64 + 1;
                        if ws1
                            .send(Message::text(format!(
                                r#"{{"type":"pong","reply_to":{id}}}"#
                            )))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        pongs_sent += 1;
                    }
                    incoming = ws1.next() => match incoming {
                        Some(Ok(msg)) => {
                            if let Ok(text) = msg.into_text()
                                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
                                && val["type"] == "ping"
                            {
                                pings_received += 1;
                            }
                        }
                        _ => break,
                    }
                }
            }
            (pongs_sent, pings_received)
        });

        // Session 2: accept reconnect after hello_timeout and complete handshake with `hello`.
        let (s2, _) = listener.accept().await.expect("accept s2");
        let mut ws2 = tokio_tungstenite::accept_async(s2)
            .await
            .expect("ws accept s2");
        ws2.send(Message::text(r#"{"type":"hello"}"#))
            .await
            .expect("send hello s2");
        let _ = ws2.next().await;

        s1_task.await.expect("s1 task join")
    });

    let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-hello-timeout"));
    cfg.base_url = format!("ws://{addr}/link/");
    cfg.ping_interval = Duration::from_millis(25);
    cfg.hello_timeout = Duration::from_millis(200);
    cfg.max_missed_pongs = 2;
    cfg.backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let (client, mut rx, driver) = RtmClient::new(cfg).expect("rtm client");
    let drv = tokio::spawn(driver);

    let mut pongs_seen = 0usize;
    let mut saw_hello_timeout = false;
    let mut connected = false;
    for _ in 0..60 {
        match next_event(&mut rx).await {
            RtmEvent::Event(SlackEvent::Pong(_)) => pongs_seen += 1,
            RtmEvent::State(ConnectionState::Reconnecting { reason, .. }) => {
                assert!(
                    reason.contains("hello timed out"),
                    "expected hello timeout reason, got: {reason}"
                );
                saw_hello_timeout = true;
            }
            RtmEvent::State(ConnectionState::Connected { .. }) => {
                connected = true;
                break;
            }
            _ => {}
        }
    }
    assert!(
        pongs_seen >= 2,
        "expected server pongs before hello timeout, saw {pongs_seen}"
    );
    assert!(saw_hello_timeout, "missing hello must trigger reconnect");
    assert!(connected, "expected reconnect session to complete hello");

    client.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
    let (pongs_sent, pings_received) = server.await.expect("server join");
    assert!(pongs_sent >= 2, "server sent {pongs_sent} pongs");
    assert_eq!(
        pings_received, 0,
        "client must not send keepalive pings before hello"
    );
}

#[tokio::test]
async fn wake_and_reconnect_now_cancel_stalled_sink_send_without_waiting_for_write_timeout() {
    for mode in ["wake", "reconnect_now"] {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");

        let server = tokio::spawn(async move {
            // Session 1: accept, send hello, then stop reading so kernel TCP buffers fill and
            // stall the client's `sink.send(...)`.
            let (s1, _) = listener.accept().await.expect("accept s1");
            let mut ws1 = tokio_tungstenite::accept_async(s1)
                .await
                .expect("ws accept s1");
            ws1.send(Message::text(r#"{"type":"hello"}"#))
                .await
                .expect("send hello s1");

            // Session 2 must arrive promptly once Wake / ReconnectNow cancels the stalled write.
            let (s2, _) = listener.accept().await.expect("accept s2");
            let mut ws2 = tokio_tungstenite::accept_async(s2)
                .await
                .expect("ws accept s2");
            ws2.send(Message::text(r#"{"type":"hello"}"#))
                .await
                .expect("send hello s2");
            let _ = ws2.next().await;
            drop(ws1);
        });

        let mut cfg = RtmConfig::new(ConnectParams::new("xoxc-stalled-write"));
        cfg.base_url = format!("ws://{addr}/link/");
        cfg.write_timeout = Duration::from_secs(10);
        cfg.ping_interval = Duration::from_secs(60);
        cfg.backoff = Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(20),
        };
        let (client, mut rx, driver) = RtmClient::new(cfg).expect("rtm client");
        let drv = tokio::spawn(driver);

        loop {
            if matches!(
                next_event(&mut rx).await,
                RtmEvent::State(ConnectionState::Connected { .. })
            ) {
                break;
            }
        }

        // Push ~16 MiB of typing frames while the peer is not reading to saturate TCP buffers.
        let big_channel = ChannelId::from("C".repeat(128 * 1024));
        for _ in 0..128 {
            let _ = client.user_typing(big_channel.clone(), None);
        }
        tokio::time::sleep(Duration::from_millis(80)).await;

        let started = Instant::now();
        match mode {
            "wake" => client.on_system_wake().expect("send wake"),
            "reconnect_now" => client.reconnect_now().expect("send reconnect_now"),
            _ => unreachable!(),
        }

        let mut reconnected = false;
        for _ in 0..10 {
            if matches!(
                next_event(&mut rx).await,
                RtmEvent::State(ConnectionState::Connected { .. })
            ) {
                reconnected = true;
                break;
            }
        }
        assert!(reconnected, "mode={mode}: expected reconnect to session 2");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "mode={mode}: stalled sink.send was not cancelled promptly ({:?})",
            started.elapsed()
        );

        client.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), drv).await;
        server.await.expect("server join");
    }
}
