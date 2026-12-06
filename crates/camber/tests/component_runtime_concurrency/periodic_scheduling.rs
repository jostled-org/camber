use crate::common::{BOUND, reached, wait_child_settled};
use crate::schedule_probes::{
    AsyncProbe, CALLBACK_INTERVAL, SyncCallback, SyncProbe, async_deadline, sync_deadline,
};
use crate::scope_builders::probed_runtime;
use camber::schedule::ScheduleHandle;
use camber::{RuntimeError, runtime};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedReceiver;

const INDEPENDENCE_INTERVAL: Duration = Duration::from_secs(60);
const MULTIPLE_SCHEDULES_MODE: &str = "runtime-multiple-schedules";
const MULTIPLE_SCHEDULES_MARKER: &str = "runtime-multiple-schedules-complete";
const MULTIPLE_SCHEDULES_TEST: &str = "periodic_scheduling::multiple_scheduled_tasks_independent";

/// A 7-field cron expression pinned to a year that has already passed.
///
/// Fields are `sec min hour dom month dow year`. It parses cleanly and names no
/// instant after now, which is the pair of facts `reject_exhausted` exists for.
const EXHAUSTED_CRON: &str = "0 0 0 1 1 * 2000";

/// A 7-field cron expression whose only occurrence is decades out.
///
/// Far enough that a loop which slept to it rather than waking on its trigger
/// would never come back inside any bound this suite is willing to wait.
const DISTANT_CRON: &str = "0 0 0 1 1 * 2099";

/// How far ahead the single-occurrence expression is pinned.
///
/// Not a race window: production sleeps to the occurrence it was given, and
/// this is that occurrence. Short enough to keep the case quick, long enough
/// that the schedule is built and admitted well before it comes due.
const EXHAUSTION_LEAD: Duration = Duration::from_secs(2);

#[camber::test]
async fn every_async_fires_on_interval() {
    let (callback, mut probe) = AsyncProbe::new();
    let handle =
        camber::schedule::every_async(CALLBACK_INTERVAL, move || callback.clone().run()).unwrap();
    let deadline = async_deadline();

    probe.observe_and_release(deadline).await;
    probe.observe_and_release(deadline).await;
    probe.observe(deadline).await;
    handle.cancel();
    probe.release();
    probe.assert_disconnected(deadline).await;
}

#[camber::test]
async fn every_async_trigger_wakes_immediately() {
    let (callback, mut probe) = AsyncProbe::new();
    let handle =
        camber::schedule::every_async(Duration::from_secs(10), move || callback.clone().run())
            .unwrap();
    let deadline = async_deadline();

    handle.trigger();
    probe.observe(deadline).await;
    handle.cancel();
    probe.release();
    probe.assert_disconnected(deadline).await;
}

#[camber::test]
async fn every_async_stops_on_shutdown() {
    let (callback, mut probe) = AsyncProbe::new();
    camber::schedule::every_async(CALLBACK_INTERVAL, move || callback.clone().run()).unwrap();
    let deadline = async_deadline();

    probe.observe_and_release(deadline).await;
    probe.observe(deadline).await;
    runtime::request_shutdown();
    probe.release();
    probe.assert_disconnected(deadline).await;
}

#[camber::test]
async fn external_trigger_wakes_loop() {
    let trigger = Arc::new(tokio::sync::Notify::new());
    let (callback, mut probe) = AsyncProbe::new();
    let handle = camber::schedule::every_async_notified(
        Duration::from_secs(10),
        Arc::clone(&trigger),
        move || callback.clone().run(),
    )
    .unwrap();
    let deadline = async_deadline();

    trigger.notify_one();
    probe.observe(deadline).await;
    handle.cancel();
    probe.release();
    probe.assert_disconnected(deadline).await;
}

#[camber::test]
async fn handle_trigger_also_works() {
    let trigger = Arc::new(tokio::sync::Notify::new());
    let (callback, mut probe) = AsyncProbe::new();
    let handle =
        camber::schedule::every_async_notified(Duration::from_secs(10), trigger, move || {
            callback.clone().run()
        })
        .unwrap();
    let deadline = async_deadline();

    handle.trigger();
    probe.observe(deadline).await;
    handle.cancel();
    probe.release();
    probe.assert_disconnected(deadline).await;
}

#[camber::test]
async fn interval_still_fires() {
    let trigger = Arc::new(tokio::sync::Notify::new());
    let (callback, mut probe) = AsyncProbe::new();
    let handle = camber::schedule::every_async_notified(CALLBACK_INTERVAL, trigger, move || {
        callback.clone().run()
    })
    .unwrap();
    let deadline = async_deadline();

    probe.observe_and_release(deadline).await;
    probe.observe_and_release(deadline).await;
    probe.observe(deadline).await;
    handle.cancel();
    probe.release();
    probe.assert_disconnected(deadline).await;
}

#[test]
fn scheduled_task_fires_on_interval() {
    runtime::test(|| {
        let (callback, probe) = SyncProbe::new(());
        let handle = camber::schedule::every(CALLBACK_INTERVAL, move || callback.run()).unwrap();
        let deadline = sync_deadline();

        probe.observe_and_release(deadline);
        probe.observe_and_release(deadline);
        probe.observe(deadline);
        handle.cancel();
        probe.release();
        probe.assert_disconnected(deadline);
    })
    .unwrap();
}

#[test]
fn scheduled_task_stops_on_shutdown() {
    runtime::test(|| {
        let (callback, probe) = SyncProbe::new(());
        camber::schedule::every(CALLBACK_INTERVAL, move || callback.run()).unwrap();
        let deadline = sync_deadline();

        probe.observe_and_release(deadline);
        probe.observe(deadline);
        runtime::request_shutdown();
        probe.release();
        probe.assert_disconnected(deadline);
    })
    .unwrap();
}

#[test]
fn cron_expression_parsing() {
    runtime::test(|| {
        let handle = camber::schedule::cron("*/5 * * * *", || {});
        assert!(handle.is_ok(), "valid cron expression should parse");
        handle.unwrap().cancel();
        runtime::request_shutdown();
    })
    .unwrap();
}

#[test]
fn multiple_scheduled_tasks_independent() {
    crate::common::run_in_child(
        MULTIPLE_SCHEDULES_TEST,
        MULTIPLE_SCHEDULES_MODE,
        MULTIPLE_SCHEDULES_MARKER,
        BOUND,
        assert_multiple_scheduled_tasks_independent,
    );
}

fn assert_multiple_scheduled_tasks_independent() {
    runtime::test(|| {
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let (fast_callback, fast_release) = SyncCallback::new(event_tx.clone(), 100_u16);
        let (slow_callback, slow_release) = SyncCallback::new(event_tx, 200_u16);
        let fast =
            camber::schedule::every(INDEPENDENCE_INTERVAL, move || fast_callback.run()).unwrap();
        let slow =
            camber::schedule::every(INDEPENDENCE_INTERVAL, move || slow_callback.run()).unwrap();
        let deadline = sync_deadline();

        slow.trigger();
        assert_eq!(SyncProbe::receive(&event_rx, deadline), 200);
        fast.trigger();
        assert_eq!(SyncProbe::receive(&event_rx, deadline), 100);
        fast_release.release();
        fast.trigger();
        assert_eq!(SyncProbe::receive(&event_rx, deadline), 100);
        fast_release.release();
        slow_release.release();
        fast.cancel();
        slow.cancel();
        SyncProbe::assert_receiver_disconnected(&event_rx, deadline);
    })
    .unwrap();
}

#[test]
fn cron_parse_error_is_schedule_variant() {
    runtime::test(|| {
        let error = camber::schedule::cron("not a cron", || {}).unwrap_err();
        assert!(matches!(error, RuntimeError::Schedule(_)));
        assert!(error.to_string().contains("schedule"));
        runtime::request_shutdown();
    })
    .unwrap();
}

/// A cron expression that parses but names no future occurrence is refused at
/// construction, rather than handed back as a live handle over a loop whose
/// first lookup finds nothing.
#[test]
fn cron_pinned_to_a_past_year_is_refused_as_exhausted() {
    runtime::test(|| {
        let error = camber::schedule::cron(EXHAUSTED_CRON, || {}).unwrap_err();
        // Pinned to the sentence, not only the variant: a parse failure carries
        // the same variant, and a parse failure is the outcome this case must
        // not be quietly passing on.
        assert!(
            matches!(&error, RuntimeError::Schedule(message)
                if message.contains("no future occurrences")),
            "a past-pinned cron expression was not refused as exhausted: {error:?}"
        );
        runtime::request_shutdown();
    })
    .unwrap();
}

/// A cron expression still ahead of now at construction, but finite, runs out
/// inside its own loop: the loop stops itself and leaves the root scope while
/// the scope is still open, with nobody having cancelled it.
///
/// `reject_exhausted` cannot see this one — the occurrence is genuinely in the
/// future when the schedule is built — so the in-loop arm is the only thing
/// that ends it.
#[test]
fn cron_that_runs_out_mid_loop_stops_itself_and_leaves_the_scope() {
    let expr = single_occurrence_cron(EXHAUSTION_LEAD);
    let (fired_tx, fired_rx) = std::sync::mpsc::channel::<()>();
    let (controller, builder) = probed_runtime(BOUND);

    let handle = builder
        .run(move || {
            let subject = name_next_child(&controller);
            let handle = camber::schedule::cron(&expr, move || {
                let _ = fired_tx.send(());
            })
            .unwrap();
            assert!(
                reached(
                    &subject,
                    camber::runtime_test_support::AdmittedScope::retained
                ),
                "the cron loop was not admitted as a root-scope child"
            );

            fired_rx
                .recv_timeout(BOUND)
                .expect("the pinned cron occurrence never fired");
            // Ordering, not budget: this names the cron loop itself, so its
            // settlement IS the exhaustion break rather than a length the rest
            // of the scope could also have produced.
            assert!(
                wait_child_settled(&subject, BOUND),
                "the exhausted cron loop stayed in the root scope after its last occurrence"
            );
            handle
        })
        .unwrap();

    // Nothing cancelled the loop: it stopped because its expression ran out,
    // and the caller is left holding a live handle over a schedule that can
    // never fire again — the reason that arm warns instead of falling out
    // silently. The handle still accepts this, now as a no-op.
    handle.cancel();
}

/// Cancelling a cron schedule wakes its loop instead of leaving it asleep until
/// its next occurrence.
///
/// That is what `run_cron`'s trigger arm is for: the expression below names an
/// instant decades out, and a loop that slept to it would hold its scope entry
/// — and the closure and cancel flag with it — for the whole window.
#[test]
fn cancelled_cron_wakes_instead_of_sleeping_to_its_next_occurrence() {
    let (controller, builder) = probed_runtime(BOUND);

    builder
        .run(move || {
            let subject = name_next_child(&controller);
            let handle = camber::schedule::cron(DISTANT_CRON, || {}).unwrap();
            assert!(
                reached(
                    &subject,
                    camber::runtime_test_support::AdmittedScope::retained
                ),
                "the cron loop was not admitted as a root-scope child"
            );

            handle.cancel();
            assert!(
                wait_child_settled(&subject, BOUND),
                "the cancelled cron loop slept on toward its next occurrence"
            );
        })
        .unwrap();
}

/// Name the child the root scope admits next.
fn name_next_child(
    controller: &camber::runtime_test_support::RuntimeController,
) -> camber::runtime_test_support::AdmittedScope {
    controller.scope_settlement().name_next_admission()
}

/// A 7-field cron expression naming exactly one occurrence, `lead` from now.
///
/// Every field is fixed to that one instant, the year included, so the
/// expression names that second and nothing after it. `reject_exhausted`
/// accepts it, the loop fires once, and its next lookup finds nothing — which
/// is the arm under proof.
fn single_occurrence_cron(lead: Duration) -> Box<str> {
    let fire = jiff::Timestamp::try_from(std::time::SystemTime::now() + lead)
        .expect("the fire instant is representable")
        .to_zoned_datetime(jiff::tz::TimeZone::UTC);
    format!(
        "{} {} {} {} {} * {}",
        fire.second(),
        fire.minute(),
        fire.hour(),
        fire.day(),
        fire.month(),
        fire.year()
    )
    .into_boxed_str()
}

/// Second 0 of every minute. Fields are `sec min hour dom month dow`.
const EVERY_MINUTE_CRON: &str = "0 * * * * *";

/// The gap between two occurrences of [`EVERY_MINUTE_CRON`].
const CRON_PERIOD: Duration = Duration::from_secs(60);

/// An occurrence of [`EVERY_MINUTE_CRON`]: a whole number of minutes after the
/// Unix epoch.
const FIRST_OCCURRENCE_UNIX_SECS: u64 = 1_700_000_040;

/// How far the wall clock starts before the first occurrence, and so the
/// length of the loop's first sleep.
const CRON_LEAD: Duration = Duration::from_secs(10);

/// When a case steps the wall clock back, in Tokio time: inside the first
/// sleep.
const CRON_STEP_AT: Duration = Duration::from_secs(5);

/// How far a case steps the wall clock back. More than the first sleep, so that
/// sleep ends with the wall clock still before the occurrence, and less than
/// one period, so the occurrence after the wall clock is still the same one.
const CRON_STEP_BACK: Duration = Duration::from_secs(25);

/// How much Tokio time a case lets pass before it decides the loop is stuck.
///
/// Paused time jumps straight to each timer, so this costs no real time. It
/// only turns a loop that never fires into a failure instead of a hang.
const CRON_VIRTUAL_BOUND: Duration = Duration::from_secs(3600);

/// A wall clock that runs at the rate of the paused Tokio clock, and that a
/// case can step back.
///
/// The loop reads it first at Tokio time zero: paused time advances only when
/// every task is idle, and the admitted loop is runnable until it sleeps. A
/// case that sleeps to [`CRON_STEP_AT`] before it steps therefore steps inside
/// the loop's first sleep.
#[derive(Clone)]
struct SteppedWallClock {
    origin: tokio::time::Instant,
    start: SystemTime,
    stepped_back: Arc<Mutex<Duration>>,
}

impl SteppedWallClock {
    /// A clock that reads `start` now.
    fn starting_at(start: SystemTime) -> Self {
        Self {
            origin: tokio::time::Instant::now(),
            start,
            stepped_back: Arc::new(Mutex::new(Duration::ZERO)),
        }
    }

    fn now(&self) -> SystemTime {
        self.start + self.origin.elapsed() - *self.stepped_back.lock().unwrap()
    }

    fn step_back(&self, by: Duration) {
        *self.stepped_back.lock().unwrap() += by;
    }
}

fn first_cron_occurrence() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(FIRST_OCCURRENCE_UNIX_SECS)
}

/// Admit [`EVERY_MINUTE_CRON`] on `clock`, with a callback that reports the
/// wall clock it ran at.
///
/// The first run then steps the clock back by `first_run_step_back`, as a
/// clock step that lands while a callback runs. The callback owns the only
/// sender, so the receiver ends when the loop ends.
fn admit_recording_cron(
    clock: &SteppedWallClock,
    first_run_step_back: Duration,
) -> (ScheduleHandle, UnboundedReceiver<SystemTime>) {
    let (ran_tx, ran_rx) = tokio::sync::mpsc::unbounded_channel();
    let read = clock.clone();
    let stepped = clock.clone();
    let first_run = AtomicBool::new(true);
    let handle = camber::runtime_test_support::admit_cron_for_test(
        EVERY_MINUTE_CRON,
        move || read.now(),
        move || {
            ran_tx
                .send(stepped.now())
                .expect("the case still reads callback runs");
            if first_run.swap(false, Ordering::Relaxed) {
                stepped.step_back(first_run_step_back);
            }
        },
    )
    .unwrap();
    (handle, ran_rx)
}

/// The wall clock of the next callback run, or `None` once the loop has ended.
async fn next_cron_run(runs: &mut UnboundedReceiver<SystemTime>) -> Option<SystemTime> {
    tokio::time::timeout(CRON_VIRTUAL_BOUND, runs.recv())
        .await
        .expect("the cron loop neither ran its callback nor ended")
}

/// A wall clock that steps back while the loop sleeps toward an occurrence does
/// not make the callback run early, and the occurrence still runs once.
///
/// The loop sleeps on Tokio's monotonic timer, so the sleep ends with the wall
/// clock still before the occurrence. The callback must wait until the wall
/// clock reaches it, and the next run must belong to the next occurrence.
#[tokio::test(start_paused = true)]
async fn cron_waits_out_a_backward_clock_step_and_runs_the_occurrence_once() {
    let _context = camber::runtime_test_support::install_runtime_context();
    let occurrence = first_cron_occurrence();
    let clock = SteppedWallClock::starting_at(occurrence - CRON_LEAD);
    let (handle, mut runs) = admit_recording_cron(&clock, Duration::ZERO);

    tokio::time::sleep(CRON_STEP_AT).await;
    clock.step_back(CRON_STEP_BACK);

    let first = next_cron_run(&mut runs)
        .await
        .expect("the cron loop ended before its occurrence");
    assert!(
        first >= occurrence,
        "the callback ran {:?} before its occurrence by the wall clock",
        occurrence.duration_since(first).unwrap()
    );
    let second = next_cron_run(&mut runs)
        .await
        .expect("the cron loop ended after its first occurrence");
    assert!(
        second >= occurrence + CRON_PERIOD,
        "the occurrence ran a second time, {:?} after it was due",
        second.duration_since(occurrence).unwrap()
    );
    handle.cancel();
}

/// A wall clock that steps back while the callback runs does not make the loop
/// choose the occurrence that just ran a second time.
#[tokio::test(start_paused = true)]
async fn cron_backward_clock_step_during_a_run_does_not_repeat_the_occurrence() {
    let _context = camber::runtime_test_support::install_runtime_context();
    let occurrence = first_cron_occurrence();
    let clock = SteppedWallClock::starting_at(occurrence - CRON_LEAD);
    let (handle, mut runs) = admit_recording_cron(&clock, CRON_STEP_BACK);

    let first = next_cron_run(&mut runs)
        .await
        .expect("the cron loop ended before its occurrence");
    assert!(first >= occurrence && first < occurrence + CRON_PERIOD);
    // The clock is now behind the occurrence that ran, so the next run reads
    // the wall clock one period less the step after it.
    let second = next_cron_run(&mut runs)
        .await
        .expect("the cron loop ended after its first occurrence");
    assert!(
        second >= occurrence + CRON_PERIOD - CRON_STEP_BACK,
        "the occurrence ran a second time, at {second:?}"
    );
    handle.cancel();
}

/// A cancel that arrives while the loop sleeps again toward an occurrence the
/// wall clock has not reached still stops it, with no callback run.
#[tokio::test(start_paused = true)]
async fn cron_cancelled_while_waiting_out_a_backward_clock_step_never_runs() {
    let _context = camber::runtime_test_support::install_runtime_context();
    let occurrence = first_cron_occurrence();
    let clock = SteppedWallClock::starting_at(occurrence - CRON_LEAD);
    let (handle, mut runs) = admit_recording_cron(&clock, Duration::ZERO);

    tokio::time::sleep(CRON_STEP_AT).await;
    clock.step_back(CRON_STEP_BACK);
    // Past the end of the first sleep, and short of the wall clock reaching the
    // occurrence after the step.
    tokio::time::sleep(CRON_LEAD).await;
    handle.cancel();

    assert_eq!(
        next_cron_run(&mut runs).await,
        None,
        "the cron callback ran, or the loop slept on, after the cancel"
    );
}

/// With a steady wall clock each occurrence runs once, in order, at or after
/// its own instant and before the next one.
#[tokio::test(start_paused = true)]
async fn cron_runs_each_occurrence_once_in_order() {
    let _context = camber::runtime_test_support::install_runtime_context();
    let occurrence = first_cron_occurrence();
    let clock = SteppedWallClock::starting_at(occurrence - CRON_LEAD);
    let (handle, mut runs) = admit_recording_cron(&clock, Duration::ZERO);

    for due in [0_u32, 1, 2].map(|index| occurrence + CRON_PERIOD * index) {
        let ran = next_cron_run(&mut runs)
            .await
            .expect("the cron loop ended before its occurrence");
        assert!(
            ran >= due && ran < due + CRON_PERIOD,
            "the run at {ran:?} does not belong to the occurrence at {due:?}"
        );
    }
    handle.cancel();
}
