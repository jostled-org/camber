//! The local runtime: one thread runs every task, so a task may hold `!Send`
//! state across `.await`. Admission, cancellation, panic capture, and the
//! scope drain are the multi-thread runtime's own, and each case here enters
//! through the public builder.

use crate::common::{
    BOUND, SHORT_DRAIN, WedgedHandle, assert_forced_abort, block_on_detached, join_bounded,
};
use crate::lifecycle_kinds;
use camber::http::{self, Response, Router};
use camber::runtime_test_support::wait_scope_closing;
use camber::{RuntimeError, channel, runtime};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The payload the contained local panic carries.
const LOCAL_PANIC: &str = "local task panic";

/// A short timer the local thread must drive for the case to finish.
const TICK: Duration = Duration::from_millis(1);

/// The local runtime every case runs on, with a drain long enough to be only a
/// hang guard.
fn local_runtime() -> runtime::LocalRuntimeBuilder {
    runtime::builder().shutdown_timeout(BOUND).local()
}

#[test]
fn local_tasks_share_rc_state_across_awaits() {
    let order = local_runtime()
        .run(|| async {
            let log = Rc::new(RefCell::new(Vec::new()));
            let (first_tx, first_rx) = tokio::sync::oneshot::channel::<()>();
            let (second_tx, second_rx) = tokio::sync::oneshot::channel::<()>();
            let first_log = Rc::clone(&log);
            let first = camber::spawn_local(async move {
                first_log.borrow_mut().push("first: before await");
                first_tx.send(()).unwrap();
                second_rx.await.unwrap();
                first_log.borrow_mut().push("first: after await");
            });
            let second_log = Rc::clone(&log);
            let second = camber::spawn_local(async move {
                first_rx.await.unwrap();
                second_log.borrow_mut().push("second: between");
                second_tx.send(()).unwrap();
            });
            join_bounded(first, BOUND).await.unwrap();
            join_bounded(second, BOUND).await.unwrap();
            log.borrow().clone()
        })
        .unwrap();

    assert_eq!(
        order,
        [
            "first: before await",
            "second: between",
            "first: after await"
        ]
    );
}

#[test]
fn spawn_local_without_runtime_resolves_no_runtime() {
    let ran = Arc::new(AtomicBool::new(false));
    let body_ran = Arc::clone(&ran);
    let handle = camber::spawn_local(async move { body_ran.store(true, Ordering::SeqCst) });

    let outcome = block_on_detached(join_bounded(handle, BOUND));

    assert!(
        matches!(outcome, Err(RuntimeError::NoRuntime)),
        "spawn_local without a runtime did not resolve NoRuntime: {outcome:?}"
    );
    assert!(
        !ran.load(Ordering::SeqCst),
        "the refused local task ran its body"
    );
}

#[camber::test]
async fn spawn_local_on_a_multi_thread_runtime_resolves_no_local_runtime() {
    let outcome = join_bounded(camber::spawn_local(async { 1 }), BOUND).await;

    assert!(
        matches!(outcome, Err(RuntimeError::NoLocalRuntime)),
        "spawn_local on a multi-thread runtime did not resolve NoLocalRuntime: {outcome:?}"
    );
}

#[test]
fn spawn_local_from_a_blocking_child_resolves_no_local_runtime() {
    let outcome = local_runtime()
        .run(|| async {
            let handle = join_bounded(camber::spawn(|| camber::spawn_local(async { 1 })), BOUND)
                .await
                .unwrap();
            join_bounded(handle, BOUND).await
        })
        .unwrap();

    assert!(
        matches!(outcome, Err(RuntimeError::NoLocalRuntime)),
        "spawn_local off the local thread did not resolve NoLocalRuntime: {outcome:?}"
    );
}

#[test]
fn spawn_local_after_scope_close_resolves_scope_closed() {
    let outcome = local_runtime()
        .run(|| async {
            runtime::request_shutdown();
            join_bounded(camber::spawn_local(async { 1 }), BOUND).await
        })
        .unwrap();

    assert!(
        matches!(outcome, Err(RuntimeError::ScopeClosed)),
        "spawn_local after the scope closed did not resolve ScopeClosed: {outcome:?}"
    );
}

/// The child finishes only after the closure returned and the scope closed, so
/// `run` returning with the flag set proves the drain waited on the one thread
/// that had to run it.
#[test]
fn drain_waits_for_a_local_task_that_outlives_the_closure() {
    let finished = Arc::new(AtomicBool::new(false));
    let task_finished = Arc::clone(&finished);

    local_runtime()
        .run(move || async move {
            camber::spawn_local(async move {
                wait_scope_closing().await;
                tokio::time::sleep(TICK).await;
                task_finished.store(true, Ordering::SeqCst);
            });
        })
        .unwrap();

    assert!(
        finished.load(Ordering::SeqCst),
        "run returned before the drain let the local task finish"
    );
}

#[test]
fn drain_timeout_aborts_a_wedged_local_task() {
    let wedged = WedgedHandle::new();
    let slot = wedged.clone();

    let result = runtime::builder()
        .shutdown_timeout(SHORT_DRAIN)
        .local()
        .run(move || async move {
            slot.record(camber::spawn_local(std::future::pending::<()>()));
        });

    lifecycle_kinds::assert_scope_drain(
        result
            .as_ref()
            .expect_err("the drain reported no outstanding local task"),
        1,
        "the drain did not report the wedged local task",
    );
    let outcome = block_on_detached(join_bounded(wedged.take(), BOUND));
    assert_forced_abort(&outcome);
}

#[test]
fn cancelled_local_task_resolves_cancelled() {
    let outcome = local_runtime()
        .run(|| async {
            let handle = camber::spawn_local(std::future::pending::<i32>());
            handle.cancel();
            join_bounded(handle, BOUND).await
        })
        .unwrap();

    assert!(
        matches!(outcome, Err(RuntimeError::Cancelled)),
        "a cancelled local task did not resolve Cancelled: {outcome:?}"
    );
}

#[test]
fn local_task_panic_is_contained_and_siblings_continue() {
    let (panicked, sibling) = local_runtime()
        .run(|| async {
            let panicked = camber::spawn_local(async { panic!("{LOCAL_PANIC}") });
            let sibling = camber::spawn_local(async { 7 });
            (
                join_bounded(panicked, BOUND).await,
                join_bounded(sibling, BOUND).await,
            )
        })
        .unwrap();

    assert!(
        matches!(&panicked, Err(RuntimeError::TaskPanicked(message)) if &**message == LOCAL_PANIC),
        "the local panic did not reach its own handle: {panicked:?}"
    );
    assert_eq!(sibling.unwrap(), 7);
}

#[test]
fn local_task_awaits_a_blocking_spawn() {
    let outcome = local_runtime()
        .run(|| async {
            let task = camber::spawn_local(async { camber::spawn(|| 2 + 2).await });
            join_bounded(task, BOUND).await
        })
        .unwrap();

    assert_eq!(outcome.unwrap().unwrap(), 4);
}

#[test]
fn local_task_drives_tokio_and_camber_timers() {
    let outcome = local_runtime()
        .run(|| async {
            let task = camber::spawn_local(async {
                tokio::time::sleep(TICK).await;
                camber::time::timeout(TICK, std::future::pending::<()>()).await
            });
            join_bounded(task, BOUND).await
        })
        .unwrap();

    assert!(
        matches!(outcome, Ok(Err(RuntimeError::Timeout))),
        "the local timers did not fire: {outcome:?}"
    );
}

/// Capacity one makes the second `send_async` wait for the consumer, so the
/// two local tasks must interleave for either to finish.
#[test]
fn local_tasks_exchange_through_send_async_and_blocking_send_is_refused() {
    let (refused, produced, received) = local_runtime()
        .run(|| async {
            let (tx, mut rx) = channel::mpsc::<u32>(1).unwrap();
            let refused = tx.send(0);
            let producer = camber::spawn_local(async move {
                tx.send_async(1).await?;
                tx.send_async(2).await
            });
            let consumer = camber::spawn_local(async move {
                let mut received = Vec::new();
                while let Some(value) = rx.recv().await {
                    received.push(value);
                }
                received
            });
            (
                refused,
                join_bounded(producer, BOUND).await,
                join_bounded(consumer, BOUND).await,
            )
        })
        .unwrap();

    assert!(
        matches!(refused, Err(RuntimeError::BlockingInAsyncContext)),
        "a blocking send on the local thread was not refused: {refused:?}"
    );
    assert!(
        matches!(produced, Ok(Ok(()))),
        "the producer failed: {produced:?}"
    );
    assert_eq!(received.unwrap(), [1, 2]);
}

/// A blocking child is not the local thread, so its blocking send waits there
/// while the local thread receives.
#[test]
fn blocking_child_sends_to_a_local_receiver() {
    let (sent, received) = local_runtime()
        .run(|| async {
            let (tx, mut rx) = channel::mpsc::<u32>(1).unwrap();
            let sender = camber::spawn(move || {
                tx.send(1)?;
                tx.send(2)
            });
            let mut received = Vec::new();
            while let Some(value) = rx.recv().await {
                received.push(value);
            }
            (join_bounded(sender, BOUND).await, received)
        })
        .unwrap();

    assert!(
        matches!(sent, Ok(Ok(()))),
        "the blocking child's send failed: {sent:?}"
    );
    assert_eq!(received, [1, 2]);
}

#[test]
fn worker_threads_with_a_local_runtime_is_refused() {
    let refused = runtime::builder()
        .worker_threads(2)
        .local()
        .run(|| async {});

    assert!(
        matches!(&refused, Err(RuntimeError::InvalidArgument(message)) if message.contains("worker_threads")),
        "worker_threads on a local runtime was not refused: {refused:?}"
    );
}

#[test]
fn local_runtime_serves_a_background_server() {
    let response = local_runtime()
        .run(|| async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut router = Router::new();
            router.get("/local", |_req| async {
                Response::text(200, "served locally")
            });
            let server = http::serve_background(listener, router).unwrap();

            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(b"GET /local HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut response = Vec::new();
            tokio::time::timeout(BOUND, stream.read_to_end(&mut response))
                .await
                .unwrap()
                .unwrap();

            join_bounded(server.shutdown_and_join(), BOUND)
                .await
                .unwrap();
            String::from_utf8(response).unwrap()
        })
        .unwrap();

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "the local server did not answer 200: {response}"
    );
    assert!(
        response.ends_with("served locally"),
        "the local server did not answer the route body: {response}"
    );
}

/// The blocking child's timer is driven by the local thread, which waits on the
/// child's handle meanwhile.
#[test]
fn block_on_from_a_blocking_child_runs_on_the_local_runtime() {
    let outcome = local_runtime()
        .run(|| async {
            let child = camber::spawn(|| {
                runtime::block_on(async {
                    tokio::time::sleep(TICK).await;
                    5
                })
            });
            join_bounded(child, BOUND).await
        })
        .unwrap();

    assert_eq!(outcome.unwrap(), 5);
}

#[test]
fn block_on_on_the_local_thread_panics_and_names_await() {
    let payload = local_runtime()
        .run(|| async {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime::block_on(async { 1 })
            }))
            .expect_err("block_on on the local thread did not panic")
        })
        .unwrap();

    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .expect("the block_on panic carried no message");
    assert!(
        message.contains(".await"),
        "the block_on panic did not tell the caller to await: {message}"
    );
}
