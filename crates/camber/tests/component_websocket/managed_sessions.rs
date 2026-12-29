use camber::RuntimeError;
use camber::http::{self, Router, WsCloseCause, WsPolicy, WsText};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{Error, Message, client::IntoClientRequest};

async fn serve(router: Router) -> (std::net::SocketAddr, http::ServerHandle) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (addr, http::serve_background(listener, router).unwrap())
}

async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .unwrap()
}

type Peer = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

async fn connect(addr: std::net::SocketAddr, token: &str) -> Result<Peer, Error> {
    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Cookie", format!("token={token}").parse().unwrap());
    req.headers_mut()
        .insert("X-Forwarded-Client-Cert", "spoofed".parse().unwrap());
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    within(tokio_tungstenite::client_async(req, stream))
        .await
        .map(|(ws, _)| ws)
}

#[test]
fn policy_rejects_invalid_bounds_and_replaced_handlers_release_immediately() {
    assert!(WsPolicy::new().message_limit(0).is_err());
    assert!(WsPolicy::new().connection_limit(0).is_err());
    assert!(WsPolicy::new().connection_limit(usize::MAX).is_err());
    assert!(WsPolicy::new().handler_timeout(Duration::ZERO).is_err());
    assert!(
        WsPolicy::new()
            .heartbeat(Duration::MAX, Duration::ZERO)
            .is_err()
    );
    for path in ["/ws", "/users/:id", "/files/*path"] {
        let mut router = Router::new();
        let state = Arc::new(42);
        let captured = Arc::clone(&state);
        router.ws(path, move |_, _| {
            assert_eq!(*captured, 42);
            async { Ok(()) }
        });
        router.ws(path, |_, _| async { Ok(()) });
        assert_eq!(Arc::strong_count(&state), 1);
    }
}

#[tokio::test]
async fn authorization_capacity_scoped_sends_and_revocation() {
    let (opened, mut sessions) = mpsc::unbounded_channel();
    let (departed, mut leaves) = mpsc::unbounded_channel();
    let (retained, mut old) = mpsc::unbounded_channel();
    let mut router = Router::new();
    router.ws_session(
        "/ws",
        WsPolicy::new().connection_limit(1).unwrap(),
        move |session| {
            let allowed = session.cookie("token") == Some("accepted");
            assert_eq!(session.path(), "/ws");
            assert_eq!(session.peer_sha256(), None);
            opened.send(session).unwrap();
            async move {
                tokio::task::yield_now().await;
                Ok(allowed)
            }
        },
        move |ctx, _| {
            let retained = retained.clone();
            async move {
                ctx.try_send_shared_text(WsText::from("answer"))?;
                retained.send(ctx).unwrap();
                Ok(())
            }
        },
        move |session, cause| {
            departed.send((session, cause)).unwrap();
            async {}
        },
    );
    let (addr, handle) = serve(router).await;
    let mut first = connect(addr, "accepted").await.unwrap();
    let current = within(sessions.recv()).await.unwrap();
    assert!(
        matches!(connect(addr,"extra").await,Err(Error::Http(response)) if response.status()==503)
    );
    for _ in 0..2 {
        first.send(Message::text("request")).await.unwrap();
        assert_eq!(
            within(first.next()).await.unwrap().unwrap(),
            Message::text("answer")
        );
    }
    let expired = within(old.recv()).await.unwrap();
    assert!(matches!(
        expired.try_send("late"),
        Err(RuntimeError::ScopeClosed)
    ));
    assert!(current.revoke());
    assert!(!current.revoke());
    let (ended, reason) = within(leaves.recv()).await.unwrap();
    assert!(current.same_connection(&ended));
    assert_eq!(reason, WsCloseCause::Revoked);
    drop(first);
    let denied = within(async {
        loop {
            match connect(addr, "denied").await {
                Err(Error::Http(response)) if response.status() == 503 => {
                    tokio::task::yield_now().await
                }
                result => break result.unwrap(),
            }
        }
    })
    .await;
    let rejected = within(sessions.recv()).await.unwrap();
    assert!(!current.same_connection(&rejected));
    assert_eq!(
        within(leaves.recv()).await.unwrap().1,
        WsCloseCause::Unauthorized
    );
    assert!(old.try_recv().is_ok());
    assert!(old.try_recv().is_err());
    drop(denied);
    within(handle.shutdown_and_join()).await.unwrap();
    assert!(leaves.try_recv().is_err());
}

#[tokio::test]
async fn active_handler_deadline_and_pending_leave_cannot_retain_the_bridge() {
    let (ended, mut departures) = mpsc::unbounded_channel();
    let mut router = Router::new();
    let policy = WsPolicy::new()
        .handler_timeout(Duration::from_millis(100))
        .unwrap();
    router.ws_session(
        "/ws",
        policy,
        |_| async { Ok(true) },
        |_, _| std::future::pending(),
        move |_, cause| {
            ended.send(cause).unwrap();
            std::future::pending()
        },
    );
    let (addr, handle) = serve(router).await;
    let mut peer = connect(addr, "ok").await.unwrap();
    peer.send(Message::text("a")).await.unwrap();
    assert_eq!(
        within(departures.recv()).await.unwrap(),
        WsCloseCause::HandlerExpired
    );
    within(handle.shutdown_and_join()).await.unwrap();
}

#[tokio::test]
async fn heartbeat_requires_matching_pong_even_during_a_pending_callback() {
    let (ended, mut departures) = mpsc::unbounded_channel();
    let mut router = Router::new();
    let policy = WsPolicy::new()
        .heartbeat(Duration::from_millis(50), Duration::from_millis(250))
        .unwrap();
    router.ws_session(
        "/ws",
        policy,
        |_| async { Ok(true) },
        |_, _| std::future::pending(),
        move |_, cause| {
            ended.send(cause).unwrap();
            async {}
        },
    );
    let (addr, handle) = serve(router).await;
    let mut peer = connect(addr, "ok").await.unwrap();
    peer.send(Message::text("a")).await.unwrap();
    let first = within(peer.next()).await.unwrap().unwrap();
    assert!(first.is_ping());
    peer.flush().await.unwrap();
    let next = within(peer.next()).await.unwrap().unwrap();
    assert!(next.is_ping());
    assert_ne!(first, next);
    // A manual pong replaces tungstenite's queued automatic response.
    peer.send(Message::Pong(first.into_data())).await.unwrap();
    peer.send(Message::text("still here")).await.unwrap();
    assert_eq!(
        within(departures.recv()).await.unwrap(),
        WsCloseCause::HeartbeatExpired
    );
    within(handle.shutdown_and_join()).await.unwrap();
}

#[tokio::test]
async fn evicting_one_saturated_queue_keeps_another_connection_live() {
    let mut router = Router::new().ws_buffer_size(1);
    let (out, mut results) = mpsc::unbounded_channel();
    let text = WsText::from("shared");
    router.ws_with_policy(
        "/ws",
        WsPolicy::new().evict_slow_consumers(true),
        move |req, mut conn| {
            let blocked = req.cookie("token") == Some("slow");
            let sender = conn.sender();
            sender.try_send_shared_text(text.clone()).unwrap();
            if blocked {
                out.send(sender.try_send("overflow")).unwrap();
            }
            async move {
                conn.recv().await;
                Ok(())
            }
        },
    );
    let (addr, handle) = serve(router).await;
    let mut fast = connect(addr, "fast").await.unwrap();
    let slow = connect(addr, "slow").await.unwrap();
    assert!(matches!(
        within(results.recv()).await.unwrap(),
        Err(RuntimeError::WebSocketClosed(WsCloseCause::SlowConsumer))
    ));
    assert_eq!(
        within(fast.next()).await.unwrap().unwrap(),
        Message::text("shared")
    );
    drop((fast, slow));
    within(handle.shutdown_and_join()).await.unwrap();
}

#[tokio::test]
async fn shutdown_drops_pending_authorization_before_observing_departure() {
    let mut router = Router::new();
    let (started, mut waiting) = mpsc::unbounded_channel();
    let (left, mut leaves) = mpsc::unbounded_channel();
    let (unexpected, mut dispatched) = mpsc::unbounded_channel();
    router.ws_session(
        "/ws",
        WsPolicy::new(),
        move |session| {
            let owned = Arc::new(());
            started.send((session, Arc::downgrade(&owned))).unwrap();
            async move {
                let granted = std::future::pending().await;
                drop(owned);
                granted
            }
        },
        move |_, _| {
            unexpected.send(()).unwrap();
            async { Ok(()) }
        },
        move |session, cause| {
            left.send((session, cause)).unwrap();
            async {}
        },
    );
    let (addr, handle) = serve(router).await;
    let mut peer = connect(addr, "ok").await.unwrap();
    let (session, guard) = within(waiting.recv()).await.unwrap();
    peer.send(Message::text("queued")).await.unwrap();
    handle.shutdown();
    let (other, cause) = within(leaves.recv()).await.unwrap();
    assert_eq!(cause, WsCloseCause::ServerShutdown);
    assert!(session.same_connection(&other));
    assert!(guard.upgrade().is_none());
    assert!(within(peer.next()).await.unwrap().unwrap().is_close());
    peer.flush().await.unwrap();
    within(handle.join()).await.unwrap();
    assert!(leaves.try_recv().is_err());
    assert!(dispatched.try_recv().is_err());
}

#[tokio::test]
async fn oversized_metadata_and_failed_authorization_do_not_run_message_handlers() {
    let mut router = Router::new();
    let (started, mut waiting) = mpsc::unbounded_channel();
    let (left, mut leaves) = mpsc::unbounded_channel();
    let (unexpected, mut dispatched) = mpsc::unbounded_channel();
    router.ws_session(
        "/ws",
        WsPolicy::new()
            .handler_timeout(Duration::from_millis(100))
            .unwrap(),
        move |session| {
            let expired = session.cookie("token") == Some("timeout");
            started.send(()).unwrap();
            async move {
                match expired {
                    true => std::future::pending().await,
                    false => Err(RuntimeError::ScopeClosed),
                }
            }
        },
        move |_, _| {
            unexpected.send(()).unwrap();
            async { Ok(()) }
        },
        move |_, cause| {
            left.send(cause).unwrap();
            async {}
        },
    );
    let (addr, handle) = serve(router).await;
    assert!(
        matches!(connect(addr,&"a".repeat(16384)).await,Err(Error::Http(response)) if response.status()==431)
    );
    assert!(waiting.try_recv().is_err());
    for (token, cause) in [
        ("timeout", WsCloseCause::HandlerExpired),
        ("error", WsCloseCause::Unauthorized),
    ] {
        let mut peer = connect(addr, token).await.unwrap();
        within(waiting.recv()).await.unwrap();
        if token == "timeout" {
            peer.send(Message::text("blocked")).await.unwrap();
        }
        assert_eq!(within(leaves.recv()).await.unwrap(), cause);
    }
    within(handle.shutdown_and_join()).await.unwrap();
    assert!(dispatched.try_recv().is_err());
    assert!(leaves.try_recv().is_err());
}

#[tokio::test]
async fn shared_text_and_json_respect_the_smaller_byte_ceiling() {
    let mut router = Router::new();
    let text = WsText::from(String::from("éé"));
    let copy = text.clone();
    assert_eq!(text.as_ptr(), copy.as_ptr());
    router
        .ws_with_limit("/ws", 4, move |_, conn| {
            let sender = conn.sender();
            let shared = text.clone();
            async move {
                assert!(sender.try_send_shared_text(WsText::from("ééx")).is_err());
                assert!(sender.send_json_with_limit(&"abc", 100).await.is_err());
                assert!(sender.send_json_with_limit(&"é", 3).await.is_err());
                sender.send_shared_text(shared).await?;
                sender.send_json_with_limit(&"é", 4).await?;
                drop(conn);
                Ok(())
            }
        })
        .unwrap();
    let (addr, handle) = serve(router).await;
    let mut first = connect(addr, "first").await.unwrap();
    let mut second = connect(addr, "second").await.unwrap();
    for peer in [&mut first, &mut second] {
        assert_eq!(
            within(peer.next()).await.unwrap().unwrap(),
            Message::text("éé")
        );
        assert_eq!(
            within(peer.next()).await.unwrap().unwrap(),
            Message::text("\"é\"")
        );
    }
    drop((first, second));
    within(handle.shutdown_and_join()).await.unwrap();
}

#[tokio::test]
async fn managed_defaults_limit_each_message_without_enabling_heartbeats() {
    let mut router = Router::new();
    let (left, mut departures) = mpsc::unbounded_channel();
    router.ws_session(
        "/ws",
        WsPolicy::new(),
        |_| async { Ok(true) },
        |ctx, _| async move { ctx.try_send("ok") },
        move |_, cause| {
            left.send(cause).unwrap();
            async {}
        },
    );
    let (addr, handle) = serve(router).await;
    let mut peer = connect(addr, "ok").await.unwrap();
    peer.send(Message::text("a".repeat(65536))).await.unwrap();
    assert_eq!(
        within(peer.next()).await.unwrap().unwrap(),
        Message::text("ok")
    );
    peer.send(Message::text("a".repeat(65537))).await.unwrap();
    assert_eq!(
        within(departures.recv()).await.unwrap(),
        WsCloseCause::PeerDisconnected
    );
    within(handle.shutdown_and_join()).await.unwrap();
}

#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
#[test]
fn shared_utf8_fanout_allocation_does_not_scale_with_payload_length() {
    use crate::common::{FANOUTS, on_ws_executors, shared_payload_row};
    on_ws_executors(|| async {
        for count in FANOUTS {
            shared_payload_row(4, count, measure_text_fanout).await;
        }
    });
}

#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
async fn measure_text_fanout(mut peers: crate::common::SharedPayloadFixture) {
    use crate::common::{LARGE_PAYLOAD, SMALL_PAYLOAD, assert_payload_flat};
    for wait in [false, true] {
        let small = measure_text(&mut peers, SMALL_PAYLOAD, wait).await;
        let large = measure_text(&mut peers, LARGE_PAYLOAD, wait).await;
        assert_payload_flat(&small, &large, "shared text");
    }
}

#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
async fn measure_text(
    peers: &mut crate::common::SharedPayloadFixture,
    length: usize,
    wait: bool,
) -> allocation_counter::AllocationInfo {
    use crate::common::{TEXT, measure_admission, poll_send_once};
    peers.warm_queues_from(0).await;
    let text = WsText::from("a".repeat(length));
    let cost = measure_admission(&peers.senders(), "shared text", |sender| match wait {
        true => poll_send_once(sender.send_shared_text(text.clone())),
        false => std::task::Poll::Ready(sender.try_send_shared_text(text.clone())),
    });
    peers
        .take_opcode_from(0, TEXT, text.as_bytes(), "shared text")
        .await;
    cost
}
