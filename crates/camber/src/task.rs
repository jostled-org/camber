use crate::RuntimeError;
use crate::runtime_state::{
    self as runtime, CallerThread, LifecycleSignals, RuntimeInner, ScopeSlot,
};
use futures_util::FutureExt;
use result::{TaskResult, TaskResultSender};
use std::future::{Future, IntoFuture};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

mod result;

/// Future that completes when the runtime begins shutting down.
///
/// Spawned tasks can race against shutdown without needing a
/// `CancellationToken` threaded through every function signature.
/// If shutdown has already been requested, the future completes immediately.
/// With no runtime established the observer never completes: nothing exists
/// that could request shutdown.
pub async fn on_shutdown() {
    match runtime::try_current_runtime() {
        Some(runtime) => observe_shutdown(runtime).await,
        // Nothing exists that could request shutdown, so the observer parks
        // rather than allocating a latch no owner could ever fire.
        None => std::future::pending().await,
    }
}

/// Await the runtime's shutdown signal, pausing at the seam's registration
/// checkpoint on each registration.
async fn observe_shutdown(runtime: Arc<RuntimeInner>) {
    runtime
        .shutdown_signal()
        .wait_observed(|| {
            runtime.pause_test_schedule(
                crate::runtime_test_support::RuntimeCheckpoint::ShutdownWaitRegistered,
            );
            std::future::ready(())
        })
        .await;
}

impl<T> std::fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinHandle")
            .field("refused", &matches!(self.source, JoinSource::Refused(_)))
            .finish()
    }
}

/// Where a blocking task handle gets its result: a live task channel with the
/// cancellation state that task observes, or an already-terminal outcome for a
/// spawn the scope refused.
///
/// A refused spawn has no task to cancel, so it carries no cancellation state
/// at all — the variant is what says so.
enum JoinSource<T> {
    Task {
        rx: TaskResult<Result<T, RuntimeError>>,
        cancel: Arc<AtomicBool>,
        cancel_tx: crossbeam_channel::Sender<()>,
    },
    Refused(RuntimeError),
}

/// Handle to a blocking task. Await its result, or call `join()` synchronously.
pub struct JoinHandle<T> {
    source: JoinSource<T>,
}

/// The result a task whose channel closed delivers.
///
/// A task that was aborted or forcibly stopped drops its sender without ever
/// sending, and every delivery site reports that one condition the same way.
/// The wording is the documented forced-abort contract, so it is written once
/// rather than spelled out per site.
fn channel_closed() -> RuntimeError {
    RuntimeError::TaskPanicked("task channel closed".into())
}

/// Record a task result that had nowhere left to go.
///
/// A caller that releases its handle drops the receiver with it, so the send
/// fails and the value is discarded. Debug level: releasing a handle is
/// allowed, and this line exists only to explain a result that vanished. The
/// blocking and async deliveries differ in nothing but the flavor they name, so
/// the record is written once — generic over the send error, which each sender
/// type words differently and neither report reads.
fn report_dropped_result<E>(sent: Result<(), E>, flavor: &'static str) {
    match sent {
        Ok(()) => {}
        Err(_) => tracing::debug!(flavor, "task result dropped: handle was released"),
    }
}

/// Deliver a blocking task's result, mapping a dropped sender to a panic.
fn recv_task_result<T>(rx: TaskResult<Result<T, RuntimeError>>) -> Result<T, RuntimeError> {
    match rx.recv() {
        Ok(result) => result,
        Err(_) => Err(channel_closed()),
    }
}

/// Run a synchronous body, mapping an unwind to `TaskPanicked`.
///
/// Every synchronous entry point catches here — the handle-carrying spawn, the
/// handle-less per-response producer, and the WebSocket callback factory — so
/// "a panic becomes `TaskPanicked`" has one definition on the synchronous side
/// and only the destination of that error differs. `catch_panic_async` is the
/// same definition for a future.
pub(crate) fn catch_panic<F, T>(f: F) -> Result<T, RuntimeError>
where
    F: FnOnce() -> T,
{
    std::panic::catch_unwind(AssertUnwindSafe(f)).map_err(panic_to_error)
}

/// Run a future to completion, mapping an unwind to `TaskPanicked`.
///
/// The async sibling of `catch_panic`. A user-owned `spawn_async` body, a
/// Camber-owned scope child, the external cancellation watcher, an integration
/// operation's work, a DNS-01 provider call, a WebSocket callback future, and
/// an HTTP request's handler all unwind the same way and all must report it as
/// the same error, so the `AssertUnwindSafe`/`catch_unwind`/`panic_to_error`
/// sequence has one definition here instead of one per await site.
///
/// A combinator, not an `async fn`. An `async fn` keeps its argument slot and
/// the wrapper it moves that argument into side by side, so it would double the
/// size of every future it wraps. An HTTP request's handler is wrapped once per
/// request, and it is the largest future the server runs.
pub(crate) fn catch_panic_async<F>(f: F) -> impl Future<Output = Result<F::Output, RuntimeError>>
where
    F: Future,
{
    AssertUnwindSafe(f)
        .catch_unwind()
        .map(|caught| caught.map_err(panic_to_error))
}

/// The message an unwind carried, when it carried one std panics can name.
///
/// `panic!` produces a `&'static str` for a literal and a `String` for a
/// formatted message; anything else is a payload only its own thrower can read,
/// and there is nothing safe to say about it.
///
/// Borrowed rather than owned, so a caller that only wants to record the text
/// pays nothing for it. `panic_to_error` is the one caller that needs an owned
/// copy, and it makes that copy itself.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> Option<&str> {
    match payload.downcast_ref::<&'static str>() {
        Some(text) => Some(text),
        None => payload.downcast_ref::<String>().map(String::as_str),
    }
}

/// The message this unwind is reported to a joining caller under.
pub(crate) fn panic_to_error(payload: Box<dyn std::any::Any + Send>) -> RuntimeError {
    let message = panic_message(payload.as_ref()).unwrap_or("unknown panic");
    RuntimeError::TaskPanicked(message.into())
}

impl<T> JoinHandle<T> {
    /// Request cancellation. Nothing preempts the task: it observes
    /// `Err(Cancelled)` only when it reaches a cancellation point. These are
    /// `channel::Sender::send` (checked before it blocks), `Receiver::recv`,
    /// `select!`, and the first poll of an outbound HTTP client call.
    /// `Receiver::iter` ends at the same point. Cancelling a completed task is
    /// a no-op.
    pub fn cancel(&self) {
        match &self.source {
            JoinSource::Task {
                cancel, cancel_tx, ..
            } => {
                cancel.store(true, Ordering::Release);
                // Signal the cancel channel to unblock any select!-based waits.
                let _ = cancel_tx.try_send(());
            }
            JoinSource::Refused(_) => {}
        }
    }

    /// Wait for the task to complete and return its result.
    ///
    /// Blocks the calling thread. In async code, `.await` the handle instead.
    ///
    /// Returns `Err(TaskPanicked)` if the task panicked, `Err(ScopeClosed)` if
    /// the root scope refused the spawn, or `Err(NoRuntime)` if no runtime
    /// context was established when `spawn` was called — a refusal carries
    /// which of the two it was, so a caller can tell "too late" from "no
    /// runtime at all".
    pub fn join(self) -> Result<T, RuntimeError> {
        match self.source {
            JoinSource::Refused(error) => Err(error),
            JoinSource::Task { rx, .. } => recv_task_result(rx),
        }
    }

    /// A handle for a spawn the scope refused: no task ran, and the caller
    /// observes the refusal through the handle's existing result channel.
    fn refused(error: RuntimeError) -> Self {
        Self {
            source: JoinSource::Refused(error),
        }
    }
}

/// What an awaited task future still has to deliver.
///
/// A future delivers its task result or refusal once, then holds `Spent`.
/// Polling a future after it returned `Ready` is a caller mistake. Both task
/// futures answer it by parking. A spent tokio oneshot receiver would panic
/// instead, with a message that names nothing in Camber. Only a future reaches
/// `Spent`; a handle always holds a task or a refusal.
enum Delivery<R> {
    Task(R),
    Refused(RuntimeError),
    Spent,
}

impl<R> Delivery<R> {
    /// Describe a task future the way its handle describes itself.
    fn describe(&self, name: &str, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(name)
            .field("refused", &matches!(self, Self::Refused(_)))
            .field("spent", &matches!(self, Self::Spent))
            .finish()
    }
}

/// Deliver a future's outcome once, polling a live task through `poll_task`.
///
/// Delivery leaves `Spent` behind. A task that is still pending goes back in
/// place, so the next poll reaches it again.
fn poll_delivery<R, T>(
    delivery: &mut Delivery<R>,
    cx: &mut Context<'_>,
    poll_task: fn(&mut R, &mut Context<'_>) -> Poll<Result<T, RuntimeError>>,
) -> Poll<Result<T, RuntimeError>> {
    match std::mem::replace(delivery, Delivery::Spent) {
        Delivery::Task(mut task) => {
            let outcome = poll_task(&mut task, cx);
            restore_pending_task(delivery, task, outcome)
        }
        Delivery::Refused(error) => Poll::Ready(Err(error)),
        Delivery::Spent => Poll::Pending,
    }
}

/// Put a pending task back for its next poll; drop a task that delivered.
fn restore_pending_task<R, T>(
    delivery: &mut Delivery<R>,
    task: R,
    outcome: Poll<Result<T, RuntimeError>>,
) -> Poll<Result<T, RuntimeError>> {
    match outcome {
        Poll::Pending => {
            *delivery = Delivery::Task(task);
            Poll::Pending
        }
        ready => ready,
    }
}

/// Future returned when a blocking [`JoinHandle`] is awaited.
///
/// Dropping this future discards the result. The closure continues in its runtime
/// scope; blocking work cannot be preempted. Call the handle's `cancel()` before
/// conversion to request cancellation at a cooperating Camber IO boundary.
pub struct JoinFuture<T> {
    delivery: Delivery<TaskResult<Result<T, RuntimeError>>>,
}

impl<T> std::fmt::Debug for JoinFuture<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.delivery.describe("JoinFuture", f)
    }
}

impl<T> Future for JoinFuture<T> {
    type Output = Result<T, RuntimeError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        poll_delivery(&mut self.get_mut().delivery, cx, poll_blocking_result)
    }
}

/// Map the blocking task channel's outcome, treating a closed channel as a
/// panic.
fn poll_blocking_result<T>(
    rx: &mut TaskResult<Result<T, RuntimeError>>,
    cx: &mut Context<'_>,
) -> Poll<Result<T, RuntimeError>> {
    rx.poll(cx)
        .map(|received| received.unwrap_or_else(|_| Err(channel_closed())))
}

impl<T> IntoFuture for JoinHandle<T> {
    type Output = Result<T, RuntimeError>;
    type IntoFuture = JoinFuture<T>;

    /// Keep only the result. The future has no `cancel()`, so it drops the
    /// cancel half; a cancellation requested earlier stays recorded.
    fn into_future(self) -> Self::IntoFuture {
        let delivery = match self.source {
            JoinSource::Task { rx, .. } => Delivery::Task(rx),
            JoinSource::Refused(error) => Delivery::Refused(error),
        };
        JoinFuture { delivery }
    }
}

/// Spawn a closure on Tokio's blocking thread pool.
///
/// The task is admitted to the runtime's root scope, and the runtime entry
/// point that owns that scope waits for it before returning: `runtime::run`,
/// `RuntimeBuilder::run`, or `#[camber::test]`. Once the scope closes, the
/// spawn is refused and the handle yields `RuntimeError::ScopeClosed`; with no
/// runtime context established it yields `RuntimeError::NoRuntime`.
///
/// In async code, `.await` the handle so the runtime worker stays available:
///
/// ```rust
/// # fn main() -> Result<(), camber::RuntimeError> {
/// let count = camber::runtime::run(|| {
///     camber::runtime::block_on(async {
///         camber::spawn(|| "one two three".split_whitespace().count()).await
///     })
/// })??;
/// assert_eq!(count, 3);
/// # Ok(())
/// # }
/// ```
pub fn spawn<F, T>(f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match admit_blocking_child() {
        Ok((rt, slot)) => spawn_admitted(f, rt, slot),
        Err(error) => JoinHandle::refused(error),
    }
}

/// Claim one blocking slot in the current runtime's root scope, or report why
/// the spawn is refused: no runtime context, or admission already closed.
fn admit_blocking_child() -> Result<(Arc<RuntimeInner>, ScopeSlot), RuntimeError> {
    let rt = runtime::runtime_context()?;
    let slot = rt.admit_blocking()?;
    Ok((rt, slot))
}

fn spawn_admitted<F, T>(f: F, rt: Arc<RuntimeInner>, slot: ScopeSlot) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = result::channel::<Result<T, RuntimeError>>();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_child = Arc::clone(&cancel);

    // Create a cancel channel for instant cancellation of blocking channel ops.
    let (cancel_tx, cancel_rx) = crossbeam_channel::bounded::<()>(1);

    let launched = launch_on_admitting_executor(rt, slot, move || {
        deliver_task_result(f, tx, cancel_child, cancel_rx)
    });
    match launched {
        Ok(()) => JoinHandle {
            source: JoinSource::Task {
                rx,
                cancel,
                cancel_tx,
            },
        },
        // The body never ran, so its sender is dropped with it and the result
        // channel could only ever report a closed channel. The refusal names
        // the actual cause instead.
        Err(error) => JoinHandle::refused(error),
    }
}

/// Run one admitted body on the blocking pool of the runtime that admitted it,
/// under that runtime's context.
///
/// The ambient pool is never asked for — `RuntimeInner::executor` states why,
/// and every launch site resolves through it. A runtime that admitted a child
/// and then has no executor to run it on reports `NoRuntime`, which each caller
/// disposes of the way its own ownership requires — the handle-carrying spawn
/// returns it, the handle-less producer logs it. Either way the slot travels
/// with the body, so the claim admission took is released when the body returns
/// and when there is nowhere to run it alike.
fn launch_on_admitting_executor<F>(
    rt: Arc<RuntimeInner>,
    slot: ScopeSlot,
    body: F,
) -> Result<(), RuntimeError>
where
    F: FnOnce() + Send + 'static,
{
    let executor = rt.executor()?.clone();
    drop(executor.spawn_blocking(move || run_in_spawner_context(rt, slot, body)));
    Ok(())
}

/// Run one admitted body on a blocking worker under its spawner's runtime
/// context, releasing the scope claim when the body returns.
///
/// A blocking worker starts with no context of its own, so the runtime `Arc`
/// the spawner already held is re-installed here and restored on return. It
/// constructs nothing, so no path can fill runtime absence with a minted
/// orphan.
fn run_in_spawner_context<F>(rt: Arc<RuntimeInner>, slot: ScopeSlot, body: F)
where
    F: FnOnce(),
{
    let runtime_guard = runtime::install_runtime(rt);
    body();
    drop(slot);
    drop(runtime_guard);
}

/// Run a user closure under its cancellation context and deliver the outcome,
/// mapping a panic to `TaskPanicked` for the handle's holder.
fn deliver_task_result<F, T>(
    f: F,
    tx: TaskResultSender<Result<T, RuntimeError>>,
    cancel: Arc<AtomicBool>,
    cancel_rx: crossbeam_channel::Receiver<()>,
) where
    F: FnOnce() -> T,
{
    let cancel_guard = runtime::install_cancel_context(cancel, cancel_rx);
    let mapped = catch_panic(f);
    report_dropped_result(tx.send(mapped), "blocking");
    drop(cancel_guard);
}

impl<T> std::fmt::Debug for AsyncJoinHandle<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncJoinHandle")
            .field(
                "refused",
                &matches!(self.source, AsyncJoinSource::Refused(_)),
            )
            .finish()
    }
}

/// Where an async task handle gets its result: a live task channel, or an
/// already-terminal outcome for a spawn the scope refused.
enum AsyncJoinSource<T> {
    Task(tokio::sync::oneshot::Receiver<Result<T, RuntimeError>>),
    Refused(RuntimeError),
}

/// Handle to a spawned async task. Use `.await` to retrieve the result.
///
/// `IntoFuture` moves the source out and drops the cancel half, so the two are
/// separate fields here. A refused spawn has no future to cancel and so
/// carries no cancel half at all.
pub struct AsyncJoinHandle<T> {
    source: AsyncJoinSource<T>,
    cancel: Option<CancelRequest>,
}

/// How a handle's `cancel` reaches its task.
enum CancelRequest {
    /// Drop the spawned future.
    Drop(Arc<tokio::sync::Notify>),
    /// Ask a Camber-owned task to stop; it settles what it owns first.
    #[cfg(feature = "dns01")]
    Stop(crate::runtime_state::LatchSignal),
}

impl<T> AsyncJoinHandle<T> {
    /// Request cancellation, and `.await` returns `Err(Cancelled)`.
    ///
    /// A future from [`spawn_async`] is dropped. A Camber-owned operation
    /// that holds external state, such as `AcmeDns01::spawn_renewal` with the `dns01` feature,
    /// stops instead: it settles that state, then resolves.
    pub fn cancel(&self) {
        match &self.cancel {
            Some(CancelRequest::Drop(cancel)) => cancel.notify_one(),
            #[cfg(feature = "dns01")]
            Some(CancelRequest::Stop(stop)) => stop.fire(),
            None => {}
        }
    }

    /// A handle for a spawn the scope refused: no future ran, and the caller
    /// observes the refusal through the handle's existing result channel.
    pub(crate) fn refused(error: RuntimeError) -> Self {
        Self {
            source: AsyncJoinSource::Refused(error),
            cancel: None,
        }
    }
}

/// Future returned by `AsyncJoinHandle::into_future()`.
///
/// Consuming the handle via `.await` (i.e. `IntoFuture`) drops the cancel
/// handle. Cancellation is no longer possible after conversion — call
/// `cancel()` before awaiting if you need cooperative cancellation.
pub struct AsyncJoinFuture<T> {
    delivery: Delivery<tokio::sync::oneshot::Receiver<Result<T, RuntimeError>>>,
}

impl<T> std::fmt::Debug for AsyncJoinFuture<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.delivery.describe("AsyncJoinFuture", f)
    }
}

impl<T> Future for AsyncJoinFuture<T> {
    type Output = Result<T, RuntimeError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        poll_delivery(&mut self.get_mut().delivery, cx, poll_async_result)
    }
}

/// Map the async task channel's outcome, treating a dropped sender — an
/// aborted or forcibly stopped task — as a panic.
fn poll_async_result<T>(
    rx: &mut tokio::sync::oneshot::Receiver<Result<T, RuntimeError>>,
    cx: &mut Context<'_>,
) -> Poll<Result<T, RuntimeError>> {
    match Pin::new(rx).poll(cx) {
        Poll::Ready(Ok(result)) => Poll::Ready(result),
        Poll::Ready(Err(_)) => Poll::Ready(Err(channel_closed())),
        Poll::Pending => Poll::Pending,
    }
}

impl<T> AsyncJoinFuture<T> {
    pub(crate) fn closed() -> Self {
        Self {
            delivery: Delivery::Refused(channel_closed()),
        }
    }
}

impl<T> IntoFuture for AsyncJoinHandle<T> {
    type Output = Result<T, RuntimeError>;
    type IntoFuture = AsyncJoinFuture<T>;

    fn into_future(self) -> Self::IntoFuture {
        let delivery = match self.source {
            AsyncJoinSource::Task(rx) => Delivery::Task(rx),
            AsyncJoinSource::Refused(error) => Delivery::Refused(error),
        };
        AsyncJoinFuture { delivery }
    }
}

/// Spawn an async future on the Tokio runtime.
///
/// The task participates in structured concurrency — the runtime waits
/// for it before returning. Cancel via the returned handle. Once the scope
/// closes the spawn is refused with `RuntimeError::ScopeClosed`; with no
/// runtime context established it yields `RuntimeError::NoRuntime`.
pub fn spawn_async<F, T>(future: F) -> AsyncJoinHandle<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    // Context first, the way `spawn` resolves admission before it allocates:
    // with no runtime there is nothing to admit to, and refusing here spends
    // neither the result channel, the notifier, nor the body future on a
    // caller who cannot use them. The `ScopeClosed` refusal below cannot move
    // up with it — admission is the atomic step inside `admit_async`, and that
    // step takes the body.
    let rt = match runtime::runtime_context() {
        Ok(rt) => rt,
        Err(error) => return AsyncJoinHandle::refused(error),
    };
    let (body, result, cancel) = user_task(future);

    // A refused admission drops `body` unpolled, so the caller's future never
    // runs and the refusal arrives on the handle. The caller holds that handle,
    // so this child's panic is delivered there and leaves the runtime result
    // untouched.
    user_handle(rt.admit_async(None, body), result, cancel)
}

/// Spawn a `!Send` future on the local runtime's own thread.
///
/// The future may hold `Rc`, `RefCell`, and other state that is not `Send`
/// across `.await`. Like [`spawn_async`], the task is a child of the runtime's
/// root scope: the runtime waits for it before `run` returns, a panic reaches
/// only this handle, and `cancel()` drops the future.
///
/// The handle yields `RuntimeError::NoRuntime` with no runtime context,
/// `RuntimeError::NoLocalRuntime` on a multi-thread runtime or on a thread
/// other than the local runtime's own, such as a [`spawn`] blocking child, and
/// `RuntimeError::ScopeClosed` once the scope closes. A refused spawn never
/// polls the future.
///
/// A local task that blocks its thread stops every other task, timer, and
/// connection of the runtime until it returns.
pub fn spawn_local<F, T>(future: F) -> AsyncJoinHandle<T>
where
    F: Future<Output = T> + 'static,
    T: 'static,
{
    // Context first, for the reason `spawn_async` gives.
    let rt = match runtime::runtime_context() {
        Ok(rt) => rt,
        Err(error) => return AsyncJoinHandle::refused(error),
    };
    let (body, result, cancel) = user_task(future);
    user_handle(rt.admit_local(body), result, cancel)
}

/// Build one user-owned task: the body to admit, the channel its handle reads,
/// and the cancellation its handle fires.
///
/// The body is `Send` exactly when `future` and its output are, so both spawn
/// forms build their task here.
fn user_task<F, T>(
    future: F,
) -> (
    impl Future<Output = ()> + use<F, T>,
    tokio::sync::oneshot::Receiver<Result<T, RuntimeError>>,
    CancelRequest,
)
where
    F: Future<Output = T>,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let cancel = Arc::new(tokio::sync::Notify::new());
    let body = run_async_task(future, tx, Arc::clone(&cancel));
    (body, rx, CancelRequest::Drop(cancel))
}

/// The handle for one user-owned child: it reads `result` and reaches the task
/// through `cancel`, or it carries the refusal `admission` returned.
fn user_handle<T>(
    admission: Result<(), RuntimeError>,
    result: tokio::sync::oneshot::Receiver<Result<T, RuntimeError>>,
    cancel: CancelRequest,
) -> AsyncJoinHandle<T> {
    match admission {
        Ok(()) => AsyncJoinHandle {
            source: AsyncJoinSource::Task(result),
            cancel: Some(cancel),
        },
        Err(error) => AsyncJoinHandle::refused(error),
    }
}

/// Spawn the future `build` makes as a user-owned child of `runtime`, whose
/// handle's `cancel` fires the latch `build` receives instead of dropping it.
///
/// For a task that owns external state it must settle before it ends: the
/// future reads the latch as a stop request and answers through the handle on
/// its own terms. A refused admission drops the future unpolled.
#[cfg(feature = "dns01")]
pub(crate) fn spawn_async_stoppable_on<B, Fut, T>(
    runtime: &Arc<RuntimeInner>,
    build: B,
) -> AsyncJoinHandle<T>
where
    B: FnOnce(crate::runtime_state::LatchSignal) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let stop = crate::runtime_state::LatchSignal::new();
    let future = build(stop.clone());
    let body = async move {
        report_dropped_result(tx.send(catch_panic_async(future).await), "async");
    };
    user_handle(
        runtime.admit_async(None, body),
        rx,
        CancelRequest::Stop(stop),
    )
}

/// Admit one Camber-owned perpetual loop to a NAMED runtime's root scope,
/// built from that same runtime's lifecycle signals.
///
/// Every Camber-owned background loop enters the scope through here, so runtime
/// teardown owns its completion instead of reaping it at the final Tokio
/// window. No user handle exists to carry a panic, so the scope records it and
/// `run` reports it.
///
/// This is the form that ENFORCES the invariant the ambient form below only
/// states: the signals the loop stops on cannot name a different runtime from
/// the scope that owns its completion, because one `&Arc` supplies both. Every
/// named subsystem reaches it through `admit_signalled_subsystem_on`; only a
/// caller with no `Arc` in hand resolves one from the ambient context.
///
/// `subsystem` is the name the loop is admitted under, and is `None` for a loop
/// that carries no name of its own. The name travels with the admission, so it
/// belongs to this child rather than to whichever child the scope admitted
/// nearest in time.
pub(crate) fn admit_signalled_on<B, Fut>(
    runtime: &Arc<RuntimeInner>,
    subsystem: Option<&str>,
    build: B,
) -> Result<(), RuntimeError>
where
    B: FnOnce(LifecycleSignals) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let signals = LifecycleSignals::from_runtime(runtime);
    runtime.admit_internal_async(subsystem, build(signals))
}

/// Admit one Camber-owned perpetual loop to the ambient runtime's root scope,
/// built from that runtime's lifecycle signals.
///
/// The runtime is resolved once and both halves come from that one lookup, so
/// the signals the loop stops on cannot name a different runtime from the
/// scope that owns its completion. Absence is refused before `build` runs, so
/// no loop is constructed for a runtime that does not exist.
pub(crate) fn admit_signalled_loop<B, Fut>(build: B) -> Result<(), RuntimeError>
where
    B: FnOnce(LifecycleSignals) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    admit_signalled_on(&runtime::runtime_context()?, None, build)
}

/// Admit one Camber-owned perpetual loop as a named background subsystem of a
/// runtime the caller already holds.
///
/// The runtime's own setup holds the `Arc` it just established, so it names it
/// instead of re-reading a task-local that resolves to the same runtime only by
/// coincidence. Every subsystem that setup owns — the signal watcher, ACME and
/// DNS-01 renewal, and the one resource health coordinator — is admitted
/// through here.
///
/// The doc-hidden test seams enter here too. A seam drives a runtime it did not
/// build, but it can still NAME one: it resolves the ambient context itself and
/// hands the `Arc` over, so the subsystems that most need the invariant proven
/// are admitted through the form that proves it rather than around it.
pub(crate) fn admit_signalled_subsystem_on<B, Fut>(
    runtime: &Arc<RuntimeInner>,
    subsystem: &str,
    build: B,
) -> Result<(), RuntimeError>
where
    B: FnOnce(LifecycleSignals) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    report_subsystem_outcome(
        subsystem,
        admit_signalled_on(runtime, Some(subsystem), build),
    )
}

/// Log a subsystem admission that was refused, and hand the outcome back.
///
/// The runtime's own setup has no result to propagate a refusal through — it
/// runs inside the block that yields the user closure's value — so it discards
/// the outcome and relies on this log; the test seam returns it to the test.
/// Both need the same record, so the record is written once.
fn report_subsystem_outcome(
    subsystem: &str,
    outcome: Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    if let Err(error) = outcome.as_ref() {
        record_subsystem_refusal(subsystem, error);
    }
    outcome
}

/// Record a Camber-owned background subsystem the root scope refused.
///
/// Error level: the subsystem's loop is now unowned and nothing will run it,
/// and the name is the only thing that says which one was lost.
fn record_subsystem_refusal(subsystem: &str, error: &RuntimeError) {
    tracing::error!(
        subsystem,
        %error,
        "root scope refused a Camber-owned background subsystem"
    );
}

/// Run one Camber-internal blocking producer, admitted to the root scope when
/// a runtime context is established, and detached on Tokio's blocking pool
/// otherwise — bare-Tokio serving carries no context to admit into, and absence
/// is dispositioned here rather than filled with a minted runtime.
///
/// A refusal is reported against the response that lost its producer: the
/// response was already produced, so the refusal has no caller left to return
/// to. Dropping the refused handle drops the unrun closure with it, which is
/// what closes the producer's channel and lets the body end its own stream.
pub(crate) fn spawn_internal_blocking<F>(producer: &'static str, path: &str, f: F)
where
    F: FnOnce() + Send + 'static,
{
    // Admitted directly rather than through `spawn`: this producer returns
    // nothing and no one holds its handle, so `spawn`'s result channel, cancel
    // channel and cancel context would be allocated per response for a reader
    // that never exists — and the dropped result channel made every streaming
    // response log a released-handle debug line. The scope slot is the only
    // part the runtime needs, and it is released when the closure returns,
    // panic included.
    match admit_blocking_child() {
        Ok((rt, slot)) => spawn_admitted_producer(producer, path, rt, slot, f),
        Err(RuntimeError::NoRuntime) => detach_producer(producer, path, f),
        Err(error) => record_producer_refusal(producer, path, &error),
    }
}

/// Run one Camber-internal async producer, admitted to the root scope when a
/// runtime context is established, and detached on the ambient Tokio runtime
/// otherwise.
///
/// The async twin of [`spawn_internal_blocking`], with the same dispositions:
/// a refusal is reported against the response that lost its producer, and
/// dropping the refused future drops its channel sender, which lets the body
/// end its own stream. A panic is reported here rather than recorded against
/// the scope, as a blocking producer's is: the producer belongs to one
/// response, not to the runtime.
pub(crate) fn spawn_internal_async<F>(producer: &'static str, path: &str, body: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let body = run_async_producer(producer, body);
    match runtime::runtime_context() {
        Ok(rt) => record_async_admission(producer, path, rt.admit_internal_async(None, body)),
        Err(RuntimeError::NoRuntime) => detach_async_producer(producer, path, body),
        Err(error) => record_producer_refusal(producer, path, &error),
    }
}

/// Report an async producer the root scope refused.
fn record_async_admission(producer: &'static str, path: &str, admission: Result<(), RuntimeError>) {
    if let Err(error) = admission {
        record_producer_refusal(producer, path, &error);
    }
}

/// Run one unadmitted async producer detached on the ambient Tokio runtime, or
/// report that there is nowhere left to run it.
///
/// The async twin of [`detach_producer`], for the same bare-Tokio case.
fn detach_async_producer<F>(producer: &'static str, path: &str, body: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(executor) => drop(executor.spawn(body)),
        Err(_) => record_producer_refusal(producer, path, &RuntimeError::NoRuntime),
    }
}

/// Run a per-response async producer, reporting a panic that would otherwise
/// vanish.
///
/// The async sibling of [`run_producer`], at the same level for the same
/// reason.
async fn run_async_producer<F>(producer: &'static str, body: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    match catch_panic_async(body).await {
        Ok(()) => {}
        Err(error) => tracing::error!(producer, %error, "per-response producer panicked"),
    }
}

/// Run one unadmitted producer detached on the ambient Tokio pool, or report
/// that there is nowhere left to run it.
///
/// A connection served under no Camber runtime — bare-Tokio serving — carries
/// no context to admit into, so there is no scope here and no refusal to report;
/// the producer inherits that connection's lifetime instead. Since 2026-08-15
/// the synchronous entry points are NOT that case: they spawn through the same
/// supervisor and carry the same captured runtime the owned terminals do. It
/// still runs through `run_producer`: a panic here reaches no handle, so the
/// structured record is the only report there is.
///
/// The ambient pool is NAMED rather than reached through a free
/// `spawn_blocking`, for the reason `launch_on_admitting_executor` states: the
/// free form panics when no Tokio runtime is entered, and this is the path with
/// the weakest guarantee that one is — no Camber runtime exists here at all. An
/// absent ambient runtime is the same loss a refusal is, so it is reported the
/// same way, against the response that lost its producer. Dropping `f` closes
/// the producer's channel, which is what lets the body end its own stream.
fn detach_producer<F>(producer: &'static str, path: &str, f: F)
where
    F: FnOnce() + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(executor) => drop(executor.spawn_blocking(move || run_producer(producer, f))),
        Err(_) => record_producer_refusal(producer, path, &RuntimeError::NoRuntime),
    }
}

/// Run one admitted producer on the blocking pool of the runtime that admitted
/// it.
///
/// A runtime that admits but has no executor leaves this producer with nowhere
/// to run, which is the same loss a refusal is — so it is reported the same
/// way, against the response that lost its producer.
fn spawn_admitted_producer<F>(
    producer: &'static str,
    path: &str,
    rt: Arc<RuntimeInner>,
    slot: ScopeSlot,
    f: F,
) where
    F: FnOnce() + Send + 'static,
{
    if let Err(error) = launch_on_admitting_executor(rt, slot, move || run_producer(producer, f)) {
        record_producer_refusal(producer, path, &error);
    }
}

/// Run a per-response producer, reporting a panic that would otherwise vanish.
///
/// Error level, unlike a refusal: no one holds this producer's handle, so an
/// uncaught panic here reaches nobody at all.
fn run_producer<F>(producer: &'static str, f: F)
where
    F: FnOnce() + Send + 'static,
{
    match catch_panic(f) {
        Ok(()) => {}
        Err(error) => tracing::error!(producer, %error, "per-response producer panicked"),
    }
}

/// Record a per-response producer the root scope refused.
///
/// Debug level, not warn: a refusal inside the shutdown window is the defined
/// disposition of a closed scope, not a fault. Naming the producer and the
/// request it belonged to is what keeps it from being silently dropped.
fn record_producer_refusal(producer: &'static str, path: &str, error: &RuntimeError) {
    tracing::debug!(
        producer,
        path,
        %error,
        "root scope refused a per-response producer"
    );
}

/// Run a blocking closure off the async poll path, on whichever runtime flavor
/// is entered — if any.
///
/// `tokio::task::block_in_place` hands the worker's other tasks to a
/// replacement thread, but it PANICS on a current-thread runtime, where there is
/// no worker core to hand off. Outside a runtime tokio runs the closure inline,
/// which is what the fallback below does anyway. A bare call in library source
/// is therefore correct only while every reachable entry point happens to build
/// a multi-thread executor: an invariant held one call away in
/// `runtime::build_executor` and asserted nowhere. Checking the flavor makes the
/// call total. Off a multi-thread worker the closure runs inline — there is no
/// other worker to hand anything to.
///
/// Built for the one feature that calls it: the DNS-01 provisioner's blocking
/// ACME work. A build without it has no blocking closure to hand off, and a
/// function compiled for nobody is one nothing keeps correct.
#[cfg(feature = "dns01")]
pub(crate) fn block_in_place<F, T>(f: F) -> T
where
    F: FnOnce() -> T,
{
    match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// Run one blocking wait under Camber's scheduler-safe policy.
///
/// The whole policy, in one place, for the Tokio-backed blocking waits the
/// crate ships. The crossbeam-backed `channel::sync` halves predate it and wait
/// without it. Off every runtime the wait belongs to the caller's own thread. On a
/// multi-thread runtime it hands the worker to a replacement so the rest of
/// that runtime keeps running. A current-thread runtime has no second thread to
/// hand anything to, so a wait there would stop the only thing that could ever
/// end it: those callers are refused before they wait rather than deadlocked by
/// one. A Camber local runtime is the one current-thread runtime whose threads
/// Camber can tell apart. Its own thread is refused. Its other threads, such as
/// a blocking child, wait in place, because the local thread keeps driving the
/// runtime that ends the wait.
///
/// Held apart from `block_in_place`, which is total and answers "run this off
/// the poll path" — and which only the DNS-01 build compiles.
/// This one can refuse, and refusing is the point.
pub(crate) fn wait_blocking<F, T>(wait: F) -> Result<T, RuntimeError>
where
    F: FnOnce() -> T,
{
    let flavor = tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor());
    match (runtime::caller_thread(), flavor) {
        (CallerThread::LocalOther, _) | (CallerThread::Unconstrained, Err(_)) => Ok(wait()),
        (CallerThread::Unconstrained, Ok(tokio::runtime::RuntimeFlavor::MultiThread)) => {
            Ok(tokio::task::block_in_place(wait))
        }
        (CallerThread::LocalOwner, _) | (CallerThread::Unconstrained, Ok(_)) => {
            Err(RuntimeError::BlockingInAsyncContext)
        }
    }
}

/// Race two futures. Returns the output of whichever completes first;
/// the other is dropped (cancelled). Zero-allocation — no spawn needed.
///
/// If both futures are ready simultaneously, `a` wins (deterministic).
pub async fn race<A, B, T>(a: A, b: B) -> T
where
    A: Future<Output = T>,
    B: Future<Output = T>,
{
    tokio::select! {
        biased;
        result = a => result,
        result = b => result,
    }
}

/// Race N futures. Returns the output of whichever completes first;
/// the rest are dropped. Returns an error if the vec is empty.
pub async fn race_all<F, T>(futures: Vec<F>) -> Result<T, RuntimeError>
where
    F: Future<Output = T> + Send,
{
    match futures.is_empty() {
        true => Err(RuntimeError::InvalidArgument(
            "race_all called with empty futures list".into(),
        )),
        false => {
            let pinned: Vec<Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
            let (result, _, _) = futures_util::future::select_all(pinned).await;
            Ok(result)
        }
    }
}

async fn run_async_task<F, T>(
    future: F,
    tx: tokio::sync::oneshot::Sender<Result<T, RuntimeError>>,
    cancel: Arc<tokio::sync::Notify>,
) where
    F: Future<Output = T>,
{
    let result = tokio::select! {
        biased;
        () = cancel.notified() => Err(RuntimeError::Cancelled),
        outcome = catch_panic_async(future) => outcome,
    };
    report_dropped_result(tx.send(result), "async");
}
