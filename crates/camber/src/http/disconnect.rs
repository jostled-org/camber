//! Per-response disconnect signalling.
//!
//! Each in-flight request owns a response lifetime. The handler observes it
//! through [`Request::on_disconnect`](super::Request::on_disconnect), which
//! hands back a [`DisconnectSignal`] whose clones all resolve once, to the
//! same [`DisconnectCause`].
//!
//! For every body Camber produces, the producer side is a single armed guard
//! per response. The per-request service future holds it while the handler
//! runs; when a response is produced, ownership moves into that response's
//! body, so only the final holder can resolve. Hyper drops the per-request
//! future on peer close and on `RST_STREAM`, which is what makes the drop
//! observable before headers are written and per HTTP/2 stream.
//!
//! A gRPC response is not an exception: tonic produces its frames, but they
//! pass through a Camber body, and that body's guard resolves `Completed`.
//!
//! One handoff hands the body away instead of producing it, and it resolves
//! `Completed` through `DisconnectSignal::complete` rather than through the
//! guard: a successful `101`, whose response lifetime ends when `ws_proxy`
//! passes the upgraded transport to the WebSocket subsystem. It still carries a
//! guard. That guard resolves nothing, because the terminal cause is already
//! set by the time it drops.

use super::completion::{ConnectionEnd, OperationFinalizer};
use super::server_lifecycle::ServerControl;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// Why a response lifetime ended.
///
/// `Completed` means the response body was fully produced to Hyper, not that
/// the last byte reached the peer: Hyper exposes frame production, not
/// transport delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DisconnectCause {
    /// The peer closed the connection, or the transport failed.
    ///
    /// Read EOF is what marks a connection terminating, and a client that
    /// half-closes with `shutdown(WR)` after sending its request produces that
    /// same EOF while it still waits for the response. A completed response
    /// wins the cause table, so the reach of this is one still-pending
    /// handler: it observes `PeerDisconnect` while a live client is still
    /// waiting for the answer. The transport offers no clean way to tell a
    /// half-close from a full one, so this is a documented limit of the
    /// signal rather than a case the table tries to discriminate.
    PeerDisconnect,
    /// This request ended early while its connection stayed live. An HTTP/2
    /// `RST_STREAM` on this stream alone is the canonical source.
    ///
    /// It is also the residual row of the cause table: the connection is not
    /// terminating, the server is not shutting down, and no completion was
    /// recorded. Any per-request future that ends without producing its
    /// response over a still-live connection resolves here, on either protocol
    /// version. Two cases reach it beyond `RST_STREAM`. A panicking handler is
    /// one: the connection service catches the unwind, so the guard drops on
    /// the live connection, and Hyper then closes that HTTP/1 connection or
    /// resets that HTTP/2 stream without an answer. The other is a
    /// connection Hyper fails for a protocol reason — a malformed HTTP/2 frame,
    /// an oversized header on a later keep-alive request — because Hyper drops
    /// the per-request futures inside its own poll and only then reports the
    /// error: no read EOF and no write error occurred, so nothing marked the
    /// connection terminating while the guards were still alive.
    StreamReset,
    /// The server or runtime began shutting down.
    ServerShutdown,
    /// The response body finished being produced to Hyper.
    Completed,
}

/// Shared terminal state behind every clone of one response's signal.
#[derive(Debug)]
struct DisconnectState {
    cause: OnceLock<DisconnectCause>,
    notify: tokio::sync::Notify,
}

impl DisconnectState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cause: OnceLock::new(),
            notify: tokio::sync::Notify::new(),
        })
    }

    /// Record the terminal cause. The first transition wins; later ones are
    /// no-ops, which is row 1 of the cause table.
    fn resolve(&self, cause: DisconnectCause) {
        match self.cause.set(cause) {
            Ok(()) => self.notify.notify_waiters(),
            Err(_) => {}
        }
    }

    /// Wait for the terminal cause.
    ///
    /// Registration precedes the read of the set-once cell, so a resolution
    /// landing in the check/register gap still wakes this waiter.
    async fn cancelled(&self) -> DisconnectCause {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.cause.get() {
                Some(cause) => return *cause,
                None => notified.await,
            }
        }
    }
}

/// Handle on one response's lifetime, obtained from
/// [`Request::on_disconnect`](super::Request::on_disconnect).
///
/// Cloning is a refcount bump; every clone shares one terminal cause. A
/// request built outside a served connection — through
/// [`Request::builder`](super::Request::builder) — carries a signal that never
/// resolves, because it has no transport to lose.
///
/// Hold the signal somewhere that outlives the handler. Hyper drops the
/// per-request future when the peer goes away — that drop is the observation —
/// so a handler awaiting its own signal is cancelled rather than woken.
///
/// ```rust,no_run
/// use camber::RuntimeError;
/// use camber::http::{DisconnectCause, Request, Response};
///
/// async fn handler(req: &Request) -> Result<Response, RuntimeError> {
///     let disconnect = req.on_disconnect();
///     camber::spawn_async(async move {
///         match disconnect.cancelled().await {
///             DisconnectCause::Completed => {}
///             _ => { /* release subprocesses, cursors, permits */ }
///         }
///     });
///     Response::text(200, "done")
/// }
/// ```
#[derive(Clone, Debug)]
pub struct DisconnectSignal {
    state: Arc<DisconnectState>,
}

impl DisconnectSignal {
    /// A signal with no producer. Nothing can resolve it, which is the correct
    /// contract for a request that was never served over a connection.
    pub(super) fn detached() -> Self {
        Self {
            state: DisconnectState::new(),
        }
    }

    /// Resolve once, to the terminal cause of this response lifetime.
    ///
    /// Every clone of one request's signal resolves to the same cause.
    pub async fn cancelled(&self) -> DisconnectCause {
        self.state.cancelled().await
    }

    /// The terminal cause, if this lifetime has already ended.
    ///
    /// The synchronous read the inbound coordinator collects a whole scheduling
    /// turn with. Awaiting instead would decide the turn on the first source
    /// that resolved, which is exactly the poll-order dependence the declared
    /// precedence exists to remove.
    pub(super) fn observed(&self) -> Option<DisconnectCause> {
        self.state.cause.get().copied()
    }

    /// Establish `Completed` from a handoff Camber cannot observe the body of.
    ///
    /// A successful `101` is that case. Its empty body says nothing about the
    /// response lifetime, which ends when the upgraded transport passes to the
    /// WebSocket subsystem, so `ws_proxy` resolves it at that handoff instead.
    /// A gRPC response body needs no such call: its frames pass through a
    /// Camber body, whose guard completes the signal.
    #[cfg(feature = "ws")]
    pub(super) fn complete(&self) {
        self.state.resolve(DisconnectCause::Completed);
    }
}

/// When one connection's transport ended, against the server's forced
/// cancellation.
///
/// The two are ordered because one can cause the other. The server's `Abort`
/// sends the peer a `GOAWAY`, and the peer's close that follows is the abort's
/// consequence, not a second cause beside it. An end observed before `Abort` was
/// published cannot have been caused by it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TransportEnd {
    /// The transport ended while the server had not published `Abort`, so the
    /// end is the peer's own.
    BeforeAbort,
    /// The transport ended after the server published `Abort`, so the forced
    /// cancellation is the earlier fact.
    AfterAbort,
}

impl TransportEnd {
    /// Order one end by the control state published when it was observed.
    ///
    /// `Graceful` orders nothing: a graceful stop lets every admitted request
    /// finish, so a peer that leaves during it leaves on its own account.
    const fn ordered_against(control: ServerControl) -> Self {
        match control {
            ServerControl::Abort => Self::AfterAbort,
            ServerControl::Running | ServerControl::Graceful => Self::BeforeAbort,
        }
    }
}

/// Per-connection state the cause table reads: whether the transport is dying
/// and whether the server is shutting down.
///
/// Created where the stream is accepted — never on the per-server connection
/// context, which every connection shares.
///
/// It is only ever reachable through an `Arc`: the stream wrapper and every
/// response guard hold one, and both entry points below take one. The
/// constructors hand back the `Arc` rather than the bare value so that
/// invariant is structural, and no caller has to remember to wrap.
pub(super) struct ConnectionLiveness {
    /// When this connection's transport ended, fixed by the first read or
    /// write that ended it.
    ///
    /// Set once and never rewritten: a later EOF or failure on a transport
    /// that already ended is the same end, and re-reading the control state
    /// then would date it by a stop that came after it.
    ended: OnceLock<TransportEnd>,
    /// Whether a concrete read or write on this transport returned an error.
    ///
    /// Held beside `ended` rather than folded into it, because the two
    /// answer different questions. Both mark a connection over, and only this
    /// one tells a peer that closed cleanly from a transport that broke — which
    /// is the difference between [`ConnectionEnd::PeerDisconnected`] and
    /// [`ConnectionEnd::TransportFailed`].
    failed: AtomicBool,
    /// The server's control watch — row 3 of the cause table. Read
    /// synchronously, so a shutdown request is visible to every guard that
    /// drops after it, and to the read that fixes `ended`. Every connection now
    /// has one: one supervisor owns every accepted transport, so there is no
    /// second shutdown source to abstract over.
    shutdown: tokio::sync::watch::Receiver<ServerControl>,
}

impl ConnectionLiveness {
    /// Liveness for a connection driven by an owned server's control watch.
    ///
    /// The receiver is not optional: a connection with no shutdown authority
    /// could only be given an inert flag nothing sets, which would read as
    /// "not shutting down" for the whole of a shutdown and resolve every guard
    /// on it as `PeerDisconnect` or `StreamReset`. The owned path resolves the
    /// receiver once per connection instead, before it serves anything.
    pub(super) fn controlled(control: tokio::sync::watch::Receiver<ServerControl>) -> Arc<Self> {
        Arc::new(Self {
            ended: OnceLock::new(),
            failed: AtomicBool::new(false),
            shutdown: control,
        })
    }

    /// Wrap the raw stream so read EOF, read error, and write error mark this
    /// connection terminating before Hyper observes the same condition.
    ///
    /// The wrapper holds the connection's own handle, the same way the guards
    /// do: liveness only exists behind an `Arc`, so reaching `ended`
    /// through it costs one refcount rather than a second allocation for a
    /// field the outer handle already owns.
    pub(super) fn wrap<S>(self: &Arc<Self>, stream: S) -> LivenessStream<S> {
        LivenessStream {
            inner: stream,
            connection: Arc::clone(self),
        }
    }

    /// Whether this connection's transport has reached EOF or failed.
    pub(super) fn is_terminating(&self) -> bool {
        self.ended.get().is_some()
    }

    /// When this connection's transport ended, or `None` while it is live.
    ///
    /// The stream wrapper fixes the end before Hyper observes the same read or
    /// write result. An admitted operation can therefore answer with the fact
    /// that caused the end rather than the source error Hyper derives from it.
    pub(super) fn transport_end(&self) -> Option<TransportEnd> {
        self.ended.get().copied()
    }

    /// Fix this transport's end, ordered against the server's forced
    /// cancellation.
    ///
    /// The control state is read when the end is observed, and that read is
    /// the order: the watch publishes `Abort` once and never takes it back, so
    /// an end that reads `Running` or `Graceful` happened before any `Abort`,
    /// and an end that reads `Abort` happened after it.
    fn end(&self) {
        self.ended
            .get_or_init(|| TransportEnd::ordered_against(*self.shutdown.borrow()));
    }

    /// Whether this connection's transport reported a concrete failure.
    fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Create one request's signal and its armed guard.
    ///
    /// It consumes the per-request handle the service closure already cloned.
    /// One additional connection refcount lets the request operation observe
    /// transport death while the response guard retains the same cause table;
    /// the response signal itself still costs one shared-state allocation.
    pub(super) fn begin_response(
        self: Arc<Self>,
        finalizer: OperationFinalizer,
    ) -> (ResponseLifetime, ResponseGuard) {
        let state = DisconnectState::new();
        let guard = ResponseGuard {
            state: Arc::clone(&state),
            connection: Arc::clone(&self),
            account: Arc::clone(finalizer.account()),
            finalizer: Some(finalizer),
        };
        let lifetime = ResponseLifetime {
            signal: DisconnectSignal { state },
            connection: self,
        };
        (lifetime, guard)
    }
}

/// The two observations an admitted response carries from its connection.
///
/// The public signal resolves when the response guard drops. The connection
/// handle records transport death earlier, before Hyper turns the same event
/// into a body-source failure. Keeping them together prevents request dispatch
/// from pairing one response's signal with another connection's liveness.
pub(super) struct ResponseLifetime {
    signal: DisconnectSignal,
    connection: Arc<ConnectionLiveness>,
}

impl ResponseLifetime {
    pub(super) const fn signal(&self) -> &DisconnectSignal {
        &self.signal
    }

    pub(super) const fn connection(&self) -> &Arc<ConnectionLiveness> {
        &self.connection
    }
}

/// The single armed guard for one response, and its uniquely owned finalizer.
///
/// Ownership moves from the per-request service future into the response body;
/// a Rust move leaves no second holder, so exactly one drop can resolve. On
/// drop it applies the first-wins cause table over preconditions Camber owns,
/// names the connection end that cause implies, and lets its finalizer write
/// the operation's one record.
///
/// The finalizer lives here and nowhere else because this is the response
/// lifetime: whichever way that lifetime ends — a body produced in full, a peer
/// that left mid-stream, or a per-request future Hyper dropped before any exit
/// answered — this drop is the moment it ended, and there is no second one.
///
/// It reads its preconditions through the connection's own handle. The service
/// future held one for this request already, so the guard borrows the whole
/// cause table for what per-field clones cost for one field of it.
pub(super) struct ResponseGuard {
    state: Arc<DisconnectState>,
    connection: Arc<ConnectionLiveness>,
    /// The account every owner of this operation writes its facts into.
    ///
    /// Held beside the finalizer rather than reached for through it. The
    /// finalizer is taken by the drop that records, so an accessor reading the
    /// account off it could only answer "absent" — and a body that met a
    /// download boundary would have had that fact silently dropped instead of
    /// written.
    account: Arc<super::completion::CompletionAccount>,
    /// Taken by the drop that records, so a second record is unrepresentable.
    finalizer: Option<OperationFinalizer>,
}

impl ResponseGuard {
    /// Establish the normal completion point.
    pub(super) fn complete(&self) {
        self.state.resolve(DisconnectCause::Completed);
    }

    /// The account every owner of this operation writes its facts into.
    pub(super) const fn account(&self) -> &Arc<super::completion::CompletionAccount> {
        &self.account
    }

    /// Resolve this response's lifetime now, and answer with what it resolved to.
    ///
    /// The cause table is read once per response and its answer is immutable, so
    /// an owner asking early and the drop below asking later get the same value.
    fn settle(&self) -> DisconnectCause {
        match self.state.cause.get() {
            Some(cause) => *cause,
            None => {
                let proposed = self.cause();
                self.state.resolve(proposed);
                // Read back rather than returned from the table: `resolve` is
                // first-wins, so a completion landing between the check above
                // and this write is the cause this response actually has. The
                // cell is set by then, and the value proposed is what it was
                // set to whenever this call is the one that won.
                self.state.cause.get().copied().unwrap_or(proposed)
            }
        }
    }

    /// Rows 3 through 5: shutdown, then a dying transport, then a stream that
    /// ended early on a connection that is still live.
    fn cause(&self) -> DisconnectCause {
        match (
            !matches!(*self.connection.shutdown.borrow(), ServerControl::Running),
            self.connection.is_terminating(),
        ) {
            (true, _) => DisconnectCause::ServerShutdown,
            (false, true) => DisconnectCause::PeerDisconnect,
            (false, false) => DisconnectCause::StreamReset,
        }
    }
}

impl Drop for ResponseGuard {
    /// End this response lifetime, name what ended it, and record it once.
    ///
    /// Three steps in one place because they are one moment. The cause table
    /// settles the lifetime, the connection end it implies is this guard's own
    /// fact to write, and only then may the finalizer read a complete account.
    fn drop(&mut self) {
        let settled = self.settle();
        let ended = ConnectionEnd::of(settled, self.connection.has_failed());
        match self.finalizer.take() {
            Some(finalizer) => {
                self.account.record_connection_end(ended);
                finalizer.finalize(settled);
            }
            None => {}
        }
    }
}

/// Raw-stream wrapper that records transport death before returning it upward.
///
/// It sits inside the Hyper IO adapter, at the slot the owned path already
/// uses to interpose its own transport, so the connection's end is fixed
/// before Hyper reacts and drops the per-request futures.
pub(super) struct LivenessStream<S> {
    inner: S,
    connection: Arc<ConnectionLiveness>,
}

impl<S> LivenessStream<S> {
    /// Record a concrete transport failure, which is also a connection ending.
    fn mark_failed(&self) {
        self.connection.failed.store(true, Ordering::Release);
        self.connection.end();
    }

    /// Fix the connection's end for any read outcome that ends this connection.
    ///
    /// A successful zero-length read is EOF only when the buffer had room to
    /// read into: a poll against a buffer with no capacity returns the same
    /// shape with nothing read. The end is set once, so mistaking one for the
    /// other would mis-resolve every later guard on the connection.
    ///
    /// The question arrives already answered, as one value. This is a generic
    /// adapter, and both facts it is derived from belong to a consumer's buffer
    /// that this type does not own; the number of bytes on either side is never
    /// the question.
    ///
    /// One parameter and not two: two adjacent bools of the same type can be
    /// transposed with nothing to catch it, and the transposition inverts this
    /// wrapper. A real EOF has room and fills nothing, so the swapped pair
    /// would never match it, the connection would never be marked terminating
    /// on read EOF, and every HTTP/1 peer close would resolve `StreamReset`
    /// instead of `PeerDisconnect`. No test could catch the swap either: both
    /// values are derived at the one call site from the same buffer.
    fn observe_read(&self, outcome: &std::task::Poll<std::io::Result<()>>, reached_eof: bool) {
        match (outcome, reached_eof) {
            (std::task::Poll::Ready(Err(_)), _) => self.mark_failed(),
            (std::task::Poll::Ready(Ok(())), true) => self.connection.end(),
            _ => {}
        }
    }

    /// Fix the connection's end for any write outcome that ends this connection.
    fn observe_write<T>(&self, outcome: &std::task::Poll<std::io::Result<T>>) {
        match outcome {
            std::task::Poll::Ready(Err(_)) => self.mark_failed(),
            _ => {}
        }
    }
}

impl<S> tokio::io::AsyncRead for LivenessStream<S>
where
    S: tokio::io::AsyncRead + Unpin,
{
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        // Room has to be read before the poll: afterwards a filled buffer and
        // an EOF are the same observation.
        let had_room = buffer.remaining() > 0;
        let outcome = std::pin::Pin::new(&mut this.inner).poll_read(context, buffer);
        let reached_eof = had_room && buffer.filled().len() == before;
        this.observe_read(&outcome, reached_eof);
        outcome
    }
}

impl<S> tokio::io::AsyncWrite for LivenessStream<S>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let outcome = std::pin::Pin::new(&mut this.inner).poll_write(context, buffer);
        this.observe_write(&outcome);
        outcome
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let outcome = std::pin::Pin::new(&mut this.inner).poll_flush(context);
        this.observe_write(&outcome);
        outcome
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let outcome = std::pin::Pin::new(&mut this.inner).poll_shutdown(context);
        this.observe_write(&outcome);
        outcome
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffers: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let outcome = std::pin::Pin::new(&mut this.inner).poll_write_vectored(context, buffers);
        this.observe_write(&outcome);
        outcome
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}
