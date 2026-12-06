use crate::common;

use camber::circuit_breaker::{self, CircuitBreaker};
use camber::http::ClientResponse;
use camber::http::{self, Router};
use camber::{Resource, RuntimeError, runtime};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Duration;

const TRANSITION_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Shared state for observing mock resource behavior from tests.
struct MockState {
    check_count: AtomicU32,
    healthy: AtomicBool,
    shutdown_called: AtomicBool,
}

impl MockState {
    fn new(healthy: bool) -> Arc<Self> {
        Arc::new(Self {
            check_count: AtomicU32::new(0),
            healthy: AtomicBool::new(healthy),
            shutdown_called: AtomicBool::new(false),
        })
    }

    fn calls(&self) -> u32 {
        self.check_count.load(Ordering::Acquire)
    }

    fn set_healthy(&self, v: bool) {
        self.healthy.store(v, Ordering::Release);
    }
}

/// Mock resource that delegates to shared state for test observability.
struct MockResource {
    label: &'static str,
    state: Arc<MockState>,
}

impl MockResource {
    fn new(label: &'static str, state: &Arc<MockState>) -> Self {
        Self {
            label,
            state: Arc::clone(state),
        }
    }
}

impl Resource for MockResource {
    fn name(&self) -> &str {
        self.label
    }

    fn health_check(&self) -> Result<(), RuntimeError> {
        self.state.check_count.fetch_add(1, Ordering::AcqRel);
        match self.state.healthy.load(Ordering::Acquire) {
            true => Ok(()),
            false => Err(RuntimeError::InvalidArgument("unhealthy".into())),
        }
    }

    fn shutdown(&self) -> Result<(), RuntimeError> {
        self.state.shutdown_called.store(true, Ordering::Release);
        Ok(())
    }
}

/// Inner call that the breaker makes as its half-open probe after
/// `PROBE_THRESHOLD` failures open the circuit.
const PROBE_CALL: u32 = PROBE_THRESHOLD + 1;
const PROBE_THRESHOLD: u32 = 3;

/// Holds the half-open probe so the state is observable through the circuit
/// breaker's public `Debug` implementation. The probe reads its outcome from
/// `MockState::healthy` after the release.
struct ControlledProbeResource {
    state: Arc<MockState>,
    entered: SyncSender<()>,
    release: Mutex<Receiver<()>>,
}

impl ControlledProbeResource {
    fn hold_probe(&self) {
        self.entered.send(()).unwrap();
        self.release
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .recv_timeout(TRANSITION_TIMEOUT)
            .unwrap();
    }
}

impl Resource for ControlledProbeResource {
    fn name(&self) -> &str {
        "recovering-db"
    }

    fn health_check(&self) -> Result<(), RuntimeError> {
        let call = self.state.check_count.fetch_add(1, Ordering::AcqRel) + 1;
        if call == PROBE_CALL {
            self.hold_probe();
        }
        match self.state.healthy.load(Ordering::Acquire) {
            true => Ok(()),
            false => Err(RuntimeError::InvalidArgument("unhealthy".into())),
        }
    }

    fn shutdown(&self) -> Result<(), RuntimeError> {
        Ok(())
    }
}

#[test]
fn circuit_breaker_stays_closed_when_healthy() {
    let state = MockState::new(true);
    let cb = circuit_breaker::wrap(MockResource::new("healthy-db", &state))
        .failure_threshold(3)
        .build();

    for _ in 0..10 {
        assert!(cb.health_check().is_ok());
    }
    assert_eq!(state.calls(), 10, "all checks should delegate to inner");
}

#[test]
fn circuit_breaker_opens_after_threshold_failures() {
    let state = MockState::new(false);
    let cb = circuit_breaker::wrap(MockResource::new("failing-db", &state))
        .failure_threshold(3)
        .cooldown(Duration::from_secs(60))
        .build();

    // First 3 calls delegate to inner (all fail, reaching threshold)
    for i in 0..3 {
        assert!(cb.health_check().is_err(), "call {i} should fail");
    }
    assert_eq!(state.calls(), 3);

    // Next 2 calls: circuit is open, inner is NOT called
    for i in 0..2 {
        assert!(cb.health_check().is_err(), "open call {i} should fail");
    }
    assert_eq!(state.calls(), 3, "open circuit should not call inner");
}

/// A breaker over a `ControlledProbeResource`, with the channels that observe
/// and release its held probe.
struct ControlledBreaker {
    cb: CircuitBreaker<ControlledProbeResource>,
    state: Arc<MockState>,
    entered: Receiver<()>,
    release: SyncSender<()>,
}

/// Builds a breaker over an unhealthy resource and opens it with
/// `PROBE_THRESHOLD` failed checks.
fn opened_controlled_breaker() -> ControlledBreaker {
    let state = MockState::new(false);
    let (entered_tx, entered_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    let cb = circuit_breaker::wrap(ControlledProbeResource {
        state: Arc::clone(&state),
        entered: entered_tx,
        release: Mutex::new(release_rx),
    })
    .failure_threshold(PROBE_THRESHOLD)
    // Zero exercises the public lower-bound normalization to one second.
    .cooldown(Duration::ZERO)
    .build();

    for _ in 0..PROBE_THRESHOLD {
        let _ = cb.health_check();
    }
    assert_eq!(state.calls(), PROBE_THRESHOLD);
    ControlledBreaker {
        cb,
        state,
        entered: entered_rx,
        release: release_tx,
    }
}

/// Polls `health_check` until the call that made the half-open probe returns,
/// and gives that call's result.
fn probe_after_cooldown(
    cb: &CircuitBreaker<ControlledProbeResource>,
    state: &MockState,
) -> Result<(), RuntimeError> {
    loop {
        let result = cb.health_check();
        match state.calls() >= PROBE_CALL {
            true => return result,
            false => std::thread::sleep(POLL_INTERVAL),
        }
    }
}

/// Holds the probe that wins the move to half-open and checks the breaker from
/// a second caller meanwhile. Returns the held probe's result after release.
fn probe_with_concurrent_caller(breaker: &ControlledBreaker) -> Result<(), RuntimeError> {
    let ControlledBreaker {
        cb,
        state,
        entered,
        release,
    } = breaker;
    let cooldown_refusal = cb.health_check();
    assert!(matches!(cooldown_refusal, Err(RuntimeError::Http(_))));

    std::thread::scope(|scope| {
        let probe = scope.spawn(|| probe_after_cooldown(cb, state));

        entered.recv_timeout(TRANSITION_TIMEOUT).unwrap();
        assert!(format!("{cb:?}").contains("HalfOpen"));

        let concurrent = cb.health_check();
        assert_eq!(
            format!("{concurrent:?}"),
            format!("{cooldown_refusal:?}"),
            "a caller during the half-open probe gets the open-circuit refusal"
        );
        assert_eq!(
            state.calls(),
            PROBE_CALL,
            "only the half-open winner calls the inner resource"
        );

        release.send(()).unwrap();
        probe.join().unwrap()
    })
}

#[test]
fn half_open_probe_success_refuses_concurrent_caller_then_closes() {
    let breaker = opened_controlled_breaker();
    breaker.state.set_healthy(true);

    assert!(probe_with_concurrent_caller(&breaker).is_ok());
    assert_eq!(breaker.state.calls(), PROBE_CALL);
    assert!(format!("{:?}", breaker.cb).contains("Closed"));

    assert!(breaker.cb.health_check().is_ok());
    assert_eq!(breaker.state.calls(), PROBE_CALL + 1);
}

#[test]
fn half_open_probe_failure_refuses_concurrent_caller_then_reopens() {
    let breaker = opened_controlled_breaker();

    let probe = probe_with_concurrent_caller(&breaker);
    assert!(matches!(probe, Err(RuntimeError::InvalidArgument(_))));
    assert_eq!(breaker.state.calls(), PROBE_CALL);
    assert!(format!("{:?}", breaker.cb).contains("Open"));
    assert!(!format!("{:?}", breaker.cb).contains("HalfOpen"));

    // The failed probe restarts the cooldown, so the next check is refused.
    assert!(matches!(
        breaker.cb.health_check(),
        Err(RuntimeError::Http(_))
    ));
    assert_eq!(breaker.state.calls(), PROBE_CALL);
}

#[test]
fn circuit_breaker_half_opens_after_cooldown() {
    let ControlledBreaker {
        cb,
        state,
        entered: entered_rx,
        release: release_tx,
    } = opened_controlled_breaker();
    assert!(format!("{cb:?}").contains("Open"));

    // The normalized cooldown still prevents an immediate probe.
    assert!(cb.health_check().is_err());
    assert_eq!(state.calls(), PROBE_THRESHOLD);
    state.set_healthy(true);

    std::thread::scope(|scope| {
        let transition = scope.spawn(|| {
            loop {
                match cb.health_check() {
                    Ok(()) => return,
                    Err(_) => std::thread::sleep(POLL_INTERVAL),
                }
            }
        });

        entered_rx.recv_timeout(TRANSITION_TIMEOUT).unwrap();
        assert!(format!("{cb:?}").contains("HalfOpen"));
        release_tx.send(()).unwrap();
        transition.join().unwrap();
    });

    assert_eq!(state.calls(), PROBE_CALL, "half-open should probe inner");
    assert!(format!("{cb:?}").contains("Closed"));

    assert!(cb.health_check().is_ok());
    assert_eq!(state.calls(), PROBE_CALL + 1);
}

#[test]
fn circuit_breaker_delegates_name_and_shutdown() {
    let state = MockState::new(true);
    let cb = circuit_breaker::wrap(MockResource::new("test-db", &state))
        .failure_threshold(3)
        .build();

    assert_eq!(cb.name(), "test-db");
    assert!(cb.shutdown().is_ok());
    assert!(
        state.shutdown_called.load(Ordering::Acquire),
        "shutdown should delegate to inner"
    );
}

#[test]
fn circuit_breaker_composes_with_runtime() {
    let cb = circuit_breaker::wrap(MockResource::new("runtime-db", &MockState::new(true)))
        .failure_threshold(3)
        .build();

    common::test_runtime()
        .resource(cb)
        .run(|| {
            let addr = common::spawn_server(Router::new());
            let resp: ClientResponse =
                common::block_on(http::get(&format!("http://{addr}/health"))).unwrap();
            assert_eq!(resp.status(), 200);
            assert!(
                resp.text()
                    .unwrap()
                    .contains(r#""runtime-db":{"status":"ok"}"#)
            );
            runtime::request_shutdown();
        })
        .unwrap();
}

#[test]
fn failure_threshold_zero_clamped_to_one() {
    let state = MockState::new(false);
    let cb = circuit_breaker::wrap(MockResource::new("clamp-db", &state))
        .failure_threshold(0)
        .cooldown(Duration::from_secs(60))
        .build();

    // A single failure should trip the circuit (threshold clamped to 1)
    assert!(cb.health_check().is_err());
    assert_eq!(state.calls(), 1);

    // Circuit is now open — inner not called
    assert!(cb.health_check().is_err());
    assert_eq!(state.calls(), 1, "open circuit should not call inner");
}

#[test]
fn cooldown_zero_clamped_to_one_second() {
    let state = MockState::new(false);
    let cb = circuit_breaker::wrap(MockResource::new("cooldown-db", &state))
        .failure_threshold(1)
        .cooldown(Duration::ZERO)
        .build();

    // Trip the circuit
    assert!(cb.health_check().is_err());
    assert_eq!(state.calls(), 1);

    // Immediately after: cooldown is 1s, so circuit stays open
    assert!(cb.health_check().is_err());
    assert_eq!(
        state.calls(),
        1,
        "zero cooldown clamped to 1s, circuit stays open"
    );
}

#[test]
fn open_circuit_error_includes_resource_name() {
    let state = MockState::new(false);
    let cb = circuit_breaker::wrap(MockResource::new("named-db", &state))
        .failure_threshold(1)
        .cooldown(Duration::from_secs(60))
        .build();

    // Trip the circuit
    let _ = cb.health_check();

    // Open-circuit error should mention the resource name
    let err = cb.health_check().unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("named-db"),
        "error should contain resource name, got: {msg}"
    );
}
