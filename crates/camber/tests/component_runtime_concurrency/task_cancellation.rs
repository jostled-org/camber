use camber::http::ClientResponse;
use camber::{RuntimeError, channel, runtime, spawn};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn cancel_stops_task_at_next_io_boundary() {
    runtime::run(|| {
        let (tx, rx) = channel::bounded::<i32>(1);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
        let handle = spawn(move || -> Result<(), RuntimeError> {
            assert_eq!(rx.recv()?, 1);
            ready_tx.send(()).unwrap();
            assert!(matches!(rx.recv(), Err(RuntimeError::Cancelled)));
            Ok(())
        });

        tx.send(1).unwrap();
        ready_rx.recv().unwrap();
        handle.cancel();
        assert!(matches!(handle.join(), Ok(Ok(()))));
    })
    .unwrap();
}

#[test]
fn cancel_before_task_starts_io() {
    runtime::run(|| {
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        let handle = spawn(move || -> Result<(), RuntimeError> {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            tokio::task::block_in_place(|| -> Result<ClientResponse, RuntimeError> {
                tokio::runtime::Handle::current().block_on(camber::http::get("http://127.0.0.1:1"))
            })?;
            Ok(())
        });

        started_rx.recv().unwrap();
        handle.cancel();
        release_tx.send(()).unwrap();
        assert!(matches!(handle.join(), Ok(Err(RuntimeError::Cancelled))));
    })
    .unwrap();
}

#[test]
fn join_after_cancel_returns_result() {
    runtime::run(|| {
        assert_eq!(spawn(|| 42).join().unwrap(), 42);
    })
    .unwrap();

    runtime::run(|| {
        let (completed_tx, completed_rx) = std::sync::mpsc::sync_channel(0);
        let handle = spawn(move || {
            completed_tx.send(()).unwrap();
            42
        });
        completed_rx.recv().unwrap();
        handle.cancel();
        assert_eq!(handle.join().unwrap(), 42);
    })
    .unwrap();
}

#[test]
fn channel_iter_respects_cancellation() {
    runtime::run(|| {
        let (tx, rx) = channel::bounded::<i32>(10);
        let count = Arc::new(AtomicUsize::new(0));
        let task_count = Arc::clone(&count);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        let handle = spawn(move || {
            started_tx.send(()).unwrap();
            rx.iter().for_each(|_| {
                task_count.fetch_add(1, Ordering::SeqCst);
            });
        });

        started_rx.recv().unwrap();
        handle.cancel();
        drop(tx.send(99));
        assert!(handle.join().is_ok());
        assert!(count.load(Ordering::SeqCst) <= 1);
    })
    .unwrap();
}

#[test]
fn cancel_detected_after_io_completes() {
    runtime::run(|| {
        let (tx, rx) = channel::bounded::<i32>(1);
        let (first_complete_tx, first_complete_rx) = std::sync::mpsc::sync_channel(0);
        let handle = spawn(move || -> Result<i32, RuntimeError> {
            let value = rx.recv()?;
            first_complete_tx.send(()).unwrap();
            let second = rx.recv()?;
            Ok(value + second)
        });

        tx.send(10).unwrap();
        first_complete_rx.recv().unwrap();
        handle.cancel();
        assert!(matches!(handle.join(), Ok(Err(RuntimeError::Cancelled))));
    })
    .unwrap();
}

#[test]
fn select_unparks_when_task_is_cancelled() {
    runtime::run(|| {
        let (sender, receiver) = channel::bounded::<i32>(1);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        let handle = spawn(move || -> Result<i32, RuntimeError> {
            started_tx.send(()).unwrap();
            camber::select! {
                value = receiver => value,
            }
        });

        started_rx.recv().unwrap();
        handle.cancel();
        assert!(matches!(handle.join(), Ok(Err(RuntimeError::Cancelled))));
        drop(sender);
    })
    .unwrap();
}

#[test]
fn select_with_cancellation_before_entry_leaves_value_queued() {
    runtime::run(|| {
        let (value_tx, value_rx) = channel::bounded::<i32>(1);
        let (cancelled_tx, cancelled_rx) = std::sync::mpsc::sync_channel(0);
        let task_rx = value_rx.clone();
        let handle = spawn(move || {
            cancelled_rx.recv().unwrap();
            let selected = camber::select! {
                value = task_rx => value,
            };
            (selected, task_rx.recv())
        });

        value_tx.send(SENT_VALUE).unwrap();
        handle.cancel();
        cancelled_tx.send(()).unwrap();

        // `recv` checks the sticky flag before it reads, so `select!` must too.
        let (selected, next) = handle.join().unwrap();
        assert!(matches!(selected, Err(RuntimeError::Cancelled)));
        assert!(matches!(next, Err(RuntimeError::Cancelled)));
        assert_eq!(queued_value(&value_rx), Some(SENT_VALUE));
    })
    .unwrap();
}

#[test]
fn select_delivers_value_received_after_cancellation_in_first_arm() {
    assert_select_keeps_received_value(|value_rx, idle_rx, hook| {
        let selected = camber::select! {
            value = value_rx => value,
            value = hook.cancel_then(idle_rx) => value,
        };
        (Some(selected), Some(idle_rx.recv()))
    });
}

#[test]
fn select_delivers_value_received_after_cancellation_in_later_arm() {
    assert_select_keeps_received_value(|value_rx, idle_rx, hook| {
        let selected = camber::select! {
            value = idle_rx => value,
            value = hook.cancel_then(value_rx) => value,
        };
        let next = camber::select! {
            value = idle_rx => value,
        };
        (Some(selected), Some(next))
    });
}

#[test]
fn select_with_timeout_delivers_value_received_after_cancellation_in_first_arm() {
    assert_select_keeps_received_value(|value_rx, idle_rx, hook| {
        let selected = camber::select! {
            value = value_rx => Some(value),
            value = hook.cancel_then(idle_rx) => Some(value),
            timeout(SELECT_TIMEOUT) => None,
        };
        let next = camber::select! {
            value = idle_rx => Some(value),
            timeout(SELECT_TIMEOUT) => None,
        };
        (selected, next)
    });
}

#[test]
fn select_with_timeout_delivers_value_received_after_cancellation_in_later_arm() {
    assert_select_keeps_received_value(|value_rx, idle_rx, hook| {
        let selected = camber::select! {
            value = idle_rx => Some(value),
            value = hook.cancel_then(value_rx) => Some(value),
            timeout(SELECT_TIMEOUT) => None,
        };
        (selected, Some(idle_rx.recv()))
    });
}

const SENT_VALUE: i32 = 7;
const SELECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Each run lets Crossbeam choose between the ready value and the cancel
/// signal. Over this many runs the value arm wins at least once unless the
/// shuffle is broken (a miss chance near 2^-32).
const SELECT_RUNS: usize = 32;

type SelectOutcome = Option<Result<i32, RuntimeError>>;
/// One case: a cancelled select, then the task's next receive.
type SelectOnce = fn(
    &channel::Receiver<i32>,
    &channel::Receiver<i32>,
    &CancelAfterEntry,
) -> (SelectOutcome, SelectOutcome);

/// Cancels the running task from inside a receive arm's expression.
///
/// `select!` evaluates a later arm's receiver expression after its entry check
/// for the sticky flag, and before Crossbeam reads any channel. Cancelling
/// there sets the flag inside the window where a received value must survive.
struct CancelAfterEntry {
    request: std::sync::mpsc::SyncSender<()>,
    acknowledged: std::sync::mpsc::Receiver<()>,
    fired: std::cell::Cell<bool>,
}

impl CancelAfterEntry {
    fn cancel_then<'a, T>(&self, receiver: &'a channel::Receiver<T>) -> &'a channel::Receiver<T> {
        match self.fired.replace(true) {
            true => {}
            false => {
                self.request.send(()).unwrap();
                self.acknowledged.recv().unwrap();
            }
        }
        receiver
    }
}

fn queued_value(receiver: &channel::Receiver<i32>) -> Option<i32> {
    camber::select! {
        value = receiver => value.ok(),
        timeout(std::time::Duration::ZERO) => None,
    }
}

/// Runs `select_once` in a blocking task that is cancelled after the macro's
/// entry check. A value is never lost: either an arm receives `Ok(value)`, or
/// the value stays queued. The task's next receive always reports `Cancelled`.
fn assert_select_keeps_received_value(select_once: SelectOnce) {
    runtime::run(move || {
        let delivered = (0..SELECT_RUNS)
            .filter(|_| select_after_cancel(select_once))
            .count();
        assert!(
            delivered > 0,
            "the value arm never won against the cancel signal in {SELECT_RUNS} runs"
        );
    })
    .unwrap();
}

/// One cancelled select. Returns whether the value arm received the value.
fn select_after_cancel(select_once: SelectOnce) -> bool {
    let (value_tx, value_rx) = channel::bounded::<i32>(1);
    let (idle_tx, idle_rx) = channel::bounded::<i32>(1);
    let (request_tx, request_rx) = std::sync::mpsc::sync_channel(0);
    let (acknowledged_tx, acknowledged_rx) = std::sync::mpsc::sync_channel(0);
    value_tx.send(SENT_VALUE).unwrap();
    let task_value_rx = value_rx.clone();
    let handle = spawn(move || {
        let hook = CancelAfterEntry {
            request: request_tx,
            acknowledged: acknowledged_rx,
            fired: std::cell::Cell::new(false),
        };
        select_once(&task_value_rx, &idle_rx, &hook)
    });

    request_rx.recv().unwrap();
    handle.cancel();
    acknowledged_tx.send(()).unwrap();
    let (selected, next) = handle.join().unwrap();
    drop(idle_tx);

    assert!(
        matches!(next, Some(Err(RuntimeError::Cancelled))),
        "the receive after a cancelled select must report Cancelled, got {next:?}"
    );
    match selected {
        Some(Ok(value)) => {
            assert_eq!(value, SENT_VALUE);
            assert_eq!(queued_value(&value_rx), None);
            true
        }
        Some(Err(RuntimeError::Cancelled)) => {
            assert_eq!(
                queued_value(&value_rx),
                Some(SENT_VALUE),
                "select! received the value and discarded it for Err(Cancelled)"
            );
            false
        }
        other => panic!("unexpected select outcome: {other:?}"),
    }
}
