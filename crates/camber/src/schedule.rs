use crate::RuntimeError;
use crate::runtime_state::LifecycleSignals;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Handle to a scheduled task. Call `cancel()` to stop it, `trigger()` to
/// wake it immediately.
#[derive(Debug, Clone)]
pub struct ScheduleHandle {
    cancelled: Arc<AtomicBool>,
    trigger: Arc<tokio::sync::Notify>,
}

impl ScheduleHandle {
    /// Stop the scheduled task from firing again.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.trigger.notify_one();
    }

    /// Wake the loop immediately, running the callback without waiting
    /// for the next interval tick.
    pub fn trigger(&self) {
        self.trigger.notify_one();
    }

    /// A fresh handle over `trigger`, and the cancel flag its loop observes.
    ///
    /// Both schedule constructors mint the pair the same way, so the handle
    /// can never watch a flag the loop does not read.
    fn paired(trigger: &Arc<tokio::sync::Notify>) -> (Self, Arc<AtomicBool>) {
        let cancelled = Arc::new(AtomicBool::new(false));
        let handle = Self {
            cancelled: Arc::clone(&cancelled),
            trigger: Arc::clone(trigger),
        };
        (handle, cancelled)
    }
}

/// Schedule a closure to run repeatedly at `interval`.
///
/// The closure runs as a root-scope child, so runtime teardown awaits it.
/// The first invocation fires after one `interval` has elapsed. Respects
/// graceful shutdown — no new invocations fire after shutdown is requested
/// or the root scope closes.
///
/// Returns a `ScheduleHandle` that can cancel or trigger the task.
///
/// The closure is synchronous and runs inline on a Tokio worker. It has no
/// await point, so it cannot observe the root scope closing: a slow closure
/// holds its worker until it returns, and a closure still running at the
/// `shutdown_timeout` escalation boundary makes `runtime::run` return a
/// `RuntimeError::Lifecycle` that holds a root-scope
/// `LifecycleFailureKind::ScopeDrainTimeout`.
///
/// # Errors
///
/// Returns `RuntimeError::InvalidArgument` if `interval` is zero,
/// `RuntimeError::NoRuntime` if no runtime context is established — the
/// schedule is refused before any loop is built, never returned as an
/// inert handle — or `RuntimeError::ScopeClosed` if the root scope has
/// already closed to admission.
pub fn every<F>(interval: Duration, f: F) -> Result<ScheduleHandle, RuntimeError>
where
    F: Fn() + Send + 'static,
{
    every_async(interval, move || {
        f();
        std::future::ready(())
    })
}

/// Schedule an async closure to run repeatedly at `interval`.
///
/// The first invocation fires after one `interval` has elapsed. Respects
/// graceful shutdown — no new invocations fire after shutdown is requested or
/// the root scope closes.
///
/// Returns a `ScheduleHandle` that can cancel or trigger the task.
///
/// `every_async` does not make the body stoppable. Only the *wait* between
/// invocations is raced against the lifecycle signals; the callback itself is
/// awaited unguarded, so an invocation already under way runs to completion
/// during a cooperative drain. What differs is only what happens to the body at
/// the escalation boundary: an async body is a Tokio task the drain can abort,
/// so it is dropped mid-await rather than left running. `runtime::run` returns
/// a [`RuntimeError::Lifecycle`] that holds a root-scope
/// [`LifecycleFailureKind::ScopeDrainTimeout`](crate::LifecycleFailureKind::ScopeDrainTimeout)
/// either way — being outstanding at the boundary is what produces that result,
/// not being unstoppable. Keep the body short in either form.
///
/// # Errors
///
/// Returns `RuntimeError::InvalidArgument` if `interval` is zero,
/// `RuntimeError::NoRuntime` if no runtime context is established — the
/// schedule is refused before any loop is built, never returned as an
/// inert handle — or `RuntimeError::ScopeClosed` if the root scope has
/// already closed to admission.
pub fn every_async<F, Fut>(interval: Duration, f: F) -> Result<ScheduleHandle, RuntimeError>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    every_async_notified(interval, Arc::new(tokio::sync::Notify::new()), f)
}

/// Schedule an async closure with an external `Notify` as the trigger.
///
/// Both `handle.trigger()` and the external `notify.notify_one()` wake the
/// loop immediately. The first invocation fires after one `interval` elapses.
/// Respects graceful shutdown.
///
/// # Errors
///
/// Returns `RuntimeError::InvalidArgument` if `interval` is zero,
/// `RuntimeError::NoRuntime` if no runtime context is established — the
/// schedule is refused before any loop is built, never returned as an
/// inert handle — or `RuntimeError::ScopeClosed` if the root scope has
/// already closed to admission.
pub fn every_async_notified<F, Fut>(
    interval: Duration,
    trigger: Arc<tokio::sync::Notify>,
    f: F,
) -> Result<ScheduleHandle, RuntimeError>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    validate_interval(interval)?;
    let (handle, cancelled) = ScheduleHandle::paired(&trigger);
    crate::task::admit_signalled_loop(move |signals| {
        run_interval_async(cancelled, signals, trigger, interval, f)
    })?;
    Ok(handle)
}

/// Schedule a closure to run on a cron schedule.
///
/// Accepts 5-field cron expressions (e.g. `"*/5 * * * *"`), which fire at
/// second 0. A 6-field expression leads with a seconds field, and a 7-field
/// one also ends with a year. Times are UTC.
///
/// Weekdays are numbered Quartz-style: 1 is Sunday and 7 is Saturday, and 0 is
/// refused. Names such as `MON` work too. When both the day-of-month and the
/// day-of-week are set, a day must match both.
///
/// The closure runs on the Tokio runtime. Respects graceful shutdown.
/// Note: `trigger()` on the returned handle is a no-op for cron schedules.
///
/// The wall clock decides when an occurrence is due, and each occurrence runs
/// at most once. If the wall clock steps back, the closure waits until the
/// wall clock reaches the occurrence. If it steps forward, the pending
/// occurrence runs late, and the later occurrences that the step passed over
/// do not run.
///
/// The closure is synchronous and runs inline on a Tokio worker. It has no
/// await point, so it cannot observe the root scope closing: a slow closure
/// holds its worker until it returns, and a closure still running at the
/// `shutdown_timeout` escalation boundary makes `runtime::run` return a
/// `RuntimeError::Lifecycle` that holds a root-scope
/// `LifecycleFailureKind::ScopeDrainTimeout`. Keep the body short, or hand
/// long work to something that can stop at an await point.
///
/// # Errors
///
/// Returns `RuntimeError::Schedule` if `expr` is not a valid cron expression,
/// or if it names no occurrence after now — a 7-field form pinned to a past
/// year parses cleanly and can never fire, so it is refused here rather than
/// handed back as a live handle over a dead loop. An expression that is finite
/// but still ahead cannot be caught at construction; the loop warns and stops
/// when it runs out, and the handle stays live.
///
/// Returns `RuntimeError::NoRuntime` if no runtime context is established — the
/// schedule is refused before any loop is built, never returned as an inert
/// handle — or `RuntimeError::ScopeClosed` if the root scope has already closed
/// to admission.
pub fn cron<F>(expr: &str, f: F) -> Result<ScheduleHandle, RuntimeError>
where
    F: Fn() + Send + 'static,
{
    cron_on_clock(expr, SystemTime::now, f)
}

/// `cron`, with the wall clock it reads supplied.
///
/// `cron` passes `SystemTime::now`. The doc-hidden test seam passes a clock it
/// can step, which is the only way a test can move the wall clock under a live
/// loop. The parse, the exhaustion check, the admission, and the loop are the
/// same for both.
pub(crate) fn cron_on_clock<C, F>(
    expr: &str,
    clock: C,
    f: F,
) -> Result<ScheduleHandle, RuntimeError>
where
    C: Fn() -> SystemTime + Send + Sync + 'static,
    F: Fn() + Send + 'static,
{
    let schedule = CronSchedule::parse(expr)?;
    reject_exhausted(&schedule, clock())?;

    let trigger = Arc::new(tokio::sync::Notify::new());
    let (handle, cancelled) = ScheduleHandle::paired(&trigger);
    crate::task::admit_signalled_loop(move |signals| {
        run_cron(cancelled, signals, trigger, schedule, clock, f)
    })?;
    Ok(handle)
}

fn should_stop(cancel: &AtomicBool, signals: &LifecycleSignals) -> bool {
    cancel.load(Ordering::Acquire) || signals.is_fired()
}

/// Why a schedule loop woke: its own due time, or an explicit `trigger()`.
///
/// Both loops decide whether to stop the same way, so the wake source is
/// carried out of `next_wake` instead of duplicating the stop check — and
/// then the resume in each arm — once per arm.
enum Wake {
    Due,
    Triggered,
}

/// Wait for the next wake, or `None` once this loop must stop.
///
/// `select!` is unbiased, so a wake completing in the same poll as a stop
/// request can win the race. Checking after the select — once, for every wake
/// source — makes the decision independent of that ordering.
///
/// The re-check is affordable HERE because a wake carries nothing: losing the
/// race costs one skipped invocation the caller never observed.
/// `LifecycleSignals::tick` re-checks for the same reason;
/// `LifecycleSignals::guard` deliberately does not, because a `work` arm that
/// won holds a completed `Fut::Output` that discarding would throw away.
///
/// Both schedule loops race the same three sources and stop on the same
/// predicate; only the due future and what follows a surviving wake differ. One
/// definition means the stop decision is made in one place and a second loop
/// cannot drift on what a wake means.
async fn next_wake(
    due: impl Future<Output = ()>,
    trigger: &tokio::sync::Notify,
    cancel: &AtomicBool,
    signals: &LifecycleSignals,
) -> Option<Wake> {
    let wake = tokio::select! {
        () = due => Wake::Due,
        () = trigger.notified() => Wake::Triggered,
        () = signals.wait() => return None,
    };
    match should_stop(cancel, signals) {
        true => None,
        false => Some(wake),
    }
}

/// The interval's own due time as a bare completion, so both loops hand
/// `next_wake` the same future shape.
async fn tick_due(tick: &mut tokio::time::Interval) {
    tick.tick().await;
}

async fn run_interval_async<F, Fut>(
    cancel: Arc<AtomicBool>,
    signals: LifecycleSignals,
    trigger: Arc<tokio::sync::Notify>,
    interval: Duration,
    f: F,
) where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut tick = tokio::time::interval(interval);
    // Delay, not the default Burst: a callback slower than `interval` would
    // otherwise make every missed period come due at once and fire the callback
    // back-to-back with no gap until it caught up. Every other perpetual Camber
    // loop is sleep-based and so already spaces its wakes by a full interval;
    // this is the one that had to ask for it.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await; // skip immediate first tick

    loop {
        let wake = match next_wake(tick_due(&mut tick), &trigger, &cancel, &signals).await {
            None => break,
            Some(wake) => wake,
        };
        // Unguarded on purpose. The wait above breaks on the lifecycle signals,
        // but an invocation that has already started runs to completion and the
        // drain waits for it: racing it here would drop a user callback halfway
        // through on every shutdown, including the clean ones. A body still
        // running at the escalation boundary is force-aborted there instead.
        f().await;
        // An early run replaces this period, so the next tick is one full
        // interval away rather than whatever was left of the current one.
        match wake {
            Wake::Triggered => tick.reset(),
            Wake::Due => {}
        }
    }
}

/// Fire `f` at each occurrence until the schedule is cancelled or a lifecycle
/// signal fires.
///
/// The trigger arm wakes the loop to re-evaluate its stop predicate and does
/// nothing else: `trigger()` is documented as a no-op for cron, so firing the
/// callback there would invent an occurrence the expression never names.
/// Without that arm a cancelled cron schedule would sleep on to its next
/// occurrence — up to a month — while the root scope retained its handle,
/// closure and cancel flag for the whole window.
///
/// The wall clock decides when an occurrence is due; Tokio's monotonic timer
/// only decides when to look again. A wall clock that steps back during a sleep
/// leaves the occurrence still ahead when the sleep ends, so the loop sleeps
/// again for what is left rather than running early (see
/// `wait_for_occurrence`). The lookup after a run starts from the occurrence
/// that ran when the wall clock is behind it, so a step back can never make the
/// loop choose that occurrence again. A step forward makes the pending run
/// late, and the next lookup starts from the new wall clock, so the loop skips
/// each later occurrence that the step passed over.
///
/// A cron expression can name a finite set — a 7-field form pinned to a year is
/// the ordinary case. One already exhausted is refused by `reject_exhausted`
/// before any loop is built; one still ahead of now runs out here instead, and
/// only the loop can see that. Running out is not a stop anyone asked for: the
/// caller still holds a live `ScheduleHandle` for a loop that can never fire
/// again. Falling out silently is indistinguishable from a schedule that is
/// merely idle, so the exhausted source is reported, exactly as
/// `acme::report_event` reports an exhausted renewal stream.
async fn run_cron<C, F>(
    cancel: Arc<AtomicBool>,
    signals: LifecycleSignals,
    trigger: Arc<tokio::sync::Notify>,
    schedule: CronSchedule,
    clock: C,
    f: F,
) where
    C: Fn() -> SystemTime,
    F: Fn() + Send + 'static,
{
    let mut last_run = None;
    loop {
        // One clock read serves both the occurrence lookup and the first delay
        // to it, so that delay counts from the same instant that `next_after`
        // resolved the occurrence against.
        let now = clock();
        let next = match schedule.next_after(lookup_floor(now, last_run)) {
            Some(next) => next,
            None => {
                // The expression is the only thing that says which schedule
                // died: several cron schedules in one process all end here, and
                // every handle stays live afterwards.
                tracing::warn!(
                    expr = schedule.source(),
                    "schedule: cron expression has no further occurrences; \
                     this schedule will never fire again"
                );
                break;
            }
        };

        match wait_for_occurrence(next, now, &clock, &trigger, &cancel, &signals).await {
            None => break,
            Some(Wake::Due) => {
                f();
                last_run = Some(next);
            }
            Some(Wake::Triggered) => {}
        }
    }
}

/// The instant the next occurrence must come strictly after: `now`, or the
/// occurrence that last ran when the wall clock has stepped back behind it.
fn lookup_floor(now: SystemTime, last_run: Option<SystemTime>) -> SystemTime {
    match last_run {
        Some(last_run) => now.max(last_run),
        None => now,
    }
}

/// Sleep until the wall clock reaches `occurrence`, or `None` once the loop
/// must stop.
///
/// Every sleep races the trigger, the cancel flag, and the lifecycle signals
/// through `next_wake`, the first and each later one alike. A due wake reads the
/// wall clock again and returns `Wake::Due` only when the occurrence is reached;
/// while the wall clock is still behind it, the loop sleeps again for the gap
/// that is left.
async fn wait_for_occurrence<C>(
    occurrence: SystemTime,
    now: SystemTime,
    clock: &C,
    trigger: &tokio::sync::Notify,
    cancel: &AtomicBool,
    signals: &LifecycleSignals,
) -> Option<Wake>
where
    C: Fn() -> SystemTime,
{
    let mut gap = wall_gap(occurrence, now);
    loop {
        match next_wake(tokio::time::sleep(gap), trigger, cancel, signals).await {
            Some(Wake::Due) => {}
            other => return other,
        }
        gap = wall_gap(occurrence, clock());
        if gap.is_zero() {
            return Some(Wake::Due);
        }
    }
}

/// How much wall-clock time is left from `now` to `occurrence`: zero once the
/// occurrence is due.
fn wall_gap(occurrence: SystemTime, now: SystemTime) -> Duration {
    match occurrence.duration_since(now) {
        Ok(gap) => gap,
        // `now` is already past the occurrence, so nothing is left to wait.
        Err(_) => Duration::ZERO,
    }
}

/// Refuse a cron expression that has already run out of occurrences.
///
/// The check is one lookup and the answer is available before anything is
/// built. Without it a past-pinned expression parses, claims a scope child, and
/// hands back a live handle for a loop whose first iteration finds nothing and
/// stops — the same shape `validate_interval` refuses for a zero interval.
fn reject_exhausted(schedule: &CronSchedule, now: SystemTime) -> Result<(), RuntimeError> {
    match schedule.next_after(now) {
        Some(_) => Ok(()),
        None => Err(RuntimeError::Schedule(
            format!(
                "cron expression `{}` has no future occurrences",
                schedule.source()
            )
            .into(),
        )),
    }
}

fn validate_interval(interval: Duration) -> Result<(), RuntimeError> {
    match interval.is_zero() {
        true => Err(RuntimeError::InvalidArgument(
            "schedule interval must be non-zero".into(),
        )),
        false => Ok(()),
    }
}

/// One parsed cron expression, and the lookup every cron path reads it by.
///
/// `schedule::cron`, its loop, and the semantics contract all go through this
/// type, so the time library and the parser stay behind it: the rest of the
/// module reads only `SystemTime`.
pub(crate) struct CronSchedule {
    source: Box<str>,
    schedule: croner::Cron,
}

impl CronSchedule {
    /// Parse `expr`. A 5-field expression fires at second 0; a 6-field one
    /// leads with seconds, and a 7-field one also ends with the year.
    ///
    /// Weekdays are numbered Quartz-style, 1 for Sunday to 7 for Saturday, and
    /// a day-of-month and a day-of-week both set must both match.
    pub(crate) fn parse(expr: &str) -> Result<Self, RuntimeError> {
        let schedule = croner::parser::CronParser::builder()
            .alternative_weekdays(true)
            .dom_and_dow(true)
            .build()
            .parse(expr)
            .map_err(|error| RuntimeError::Schedule(error.to_string().into()))?;
        Ok(Self {
            source: expr.into(),
            schedule,
        })
    }

    /// The expression as the caller wrote it.
    pub(crate) fn source(&self) -> &str {
        &self.source
    }

    /// The first occurrence strictly after `after`, or `None` when the
    /// expression names no later instant.
    ///
    /// The lookup runs in UTC. Every failure of a parsed expression's lookup
    /// means no reachable occurrence: croner reports running out as
    /// `TimeSearchLimitExceeded`.
    pub(crate) fn next_after(&self, after: SystemTime) -> Option<SystemTime> {
        let after = jiff::Timestamp::try_from(after)
            .ok()?
            .to_zoned_datetime(jiff::tz::TimeZone::UTC);
        let next = self.schedule.find_next_occurrence(&after, false).ok()?;
        SystemTime::try_from(next.timestamp()).ok()
    }
}

/// The occurrence `schedule::cron(expr, ..)` waits for after
/// `after_unix_secs`, in seconds since the Unix epoch.
///
/// The same parse and lookup a live schedule runs, with the clock supplied.
/// Semver-unsupported.
#[doc(hidden)]
pub fn cron_next_after(expr: &str, after_unix_secs: u64) -> Result<Option<u64>, RuntimeError> {
    let schedule = CronSchedule::parse(expr)?;
    let after = UNIX_EPOCH + Duration::from_secs(after_unix_secs);
    Ok(schedule.next_after(after).map(|next| {
        next.duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    }))
}
