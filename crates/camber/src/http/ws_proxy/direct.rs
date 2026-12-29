//! The direct WebSocket bridge: two independently polled directions under one
//! coordinator.
//!
//! A WebSocket's two directions have separate backpressure, so they have
//! separate owners. The inbound pump owns the framed source and the receive
//! queue's producer; the outbound pump owns the framed sink and the send
//! queue's consumer; neither waits through the other's queue operation. Above
//! them, one coordinator owns the terminal cause, the server control watch, the
//! transport, and the connection permit — and it is the only thing here that
//! decides when the connection ends.
//!
//! That decision is causal, not ranked. The cause is set once, so whichever
//! owner reaches the commit first fixes the answer both directions read, and
//! the commit is taken inside the server's own causal stop lock so a stop that
//! committed earlier is the earlier fact rather than a notification racing one.

use super::super::Request;
use super::super::body::HyperResponseBody;
use super::super::mock::{
    ConnectionOwnerEdge, LifecycleScript, WebSocketDirectionEdge, WebSocketTerminalEdge,
};
use super::super::router::WsLauncher;
use super::super::server_lifecycle::{ConnectionLifecycle, ConnectionPermit, ServerControl};
use super::super::server_stop::{ServerStopState, StopPhase};
use super::super::websocket::{
    TerminalState, WsCloseCause, WsConn, WsMessage, WsMessageLimit, WsReceiver, WsSender,
};
use super::bridge_input::WsBridgeInput;
use super::callback::{CallbackDeadline, run_beside, settle_callback};
use super::framing::{
    WsError, WsFrameMessage, close_transport, drain_until_close, flush_transport, next_control,
    next_frame, send_close, shutdown_client_transport, until_abort,
};
use super::handoff::{WsHandoffOutcome, WsRefusal, prepare_ws_handoff};
use super::handshake::WsUpgrade;
use super::ownership::{BridgeStart, CallbackContext, ClientWs, open_bridge, spawn_gated_bridge};
use futures_util::stream::{SplitSink, SplitStream};
use std::future::Future;
use std::ops::ControlFlow;
use std::pin::Pin;
use std::sync::Arc;

/// Which of a connection's two directions one pump owns.
///
/// Named rather than a boolean because the two are not opposites of one
/// setting: each owns a different transport half, a different queue end, and a
/// different half of the disposition table.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::http) enum WsDirection {
    Inbound,
    Outbound,
}

/// Build the shared launch a `Router::ws` registration stores.
///
/// Only this closure is erased. The callback factory and the future it returns
/// keep their concrete types inside it and inside the bridge future each launch
/// builds, so the connection receives one concrete `GatedBridge` and no erased
/// callback future.
///
/// The route's byte policy is captured here too, beside the callback it was
/// registered with. The launch is what route and host selection hand a
/// connection, so a connection frames and sends under exactly the policy its
/// own route chose, and a route that chose none keeps the transport defaults.
pub(in crate::http) fn direct_ws_launcher<H, Fut>(
    handler: H,
    policy: super::super::WsPolicy,
    managed: bool,
) -> WsLauncher
where
    H: Fn(&Request, WsConn) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), crate::error::RuntimeError>> + Send + 'static,
{
    let handler = Arc::new(handler);
    let slots = policy
        .connections
        .map(|count| Arc::new(tokio::sync::Semaphore::new(count)));
    let launch = Arc::new(move |input: WsBridgeInput, start: BridgeStart| {
        spawn_gated_bridge(
            start,
            bridge_ws_handler(input, Arc::clone(&handler), policy),
        )
    });
    WsLauncher {
        slots,
        managed,
        launch,
    }
}

/// Admit the client's offer, select its first protocol, launch the registered
/// bridge behind its gate, return 101.
pub(in crate::http) async fn handle_ws_upgrade(
    ws_upgrade: WsUpgrade,
    launch: WsLauncher,
    req: Request,
    buffer_size: usize,
    lifecycle: &ConnectionLifecycle,
) -> Result<hyper::Response<HyperResponseBody>, WsRefusal> {
    let offer = ws_upgrade.admit(&req).map_err(WsRefusal::unnegotiated)?;
    let slot = launch
        .slots
        .map(|slots| slots.try_acquire_owned())
        .transpose()
        .map_err(
            |_| WsRefusal::unnegotiated(super::super::rejection::Rejected::ws_at_capacity()),
        )?;
    if launch.managed && !super::super::WsSession::fits(&req) {
        return Err(WsRefusal::unnegotiated(
            super::super::rejection::Rejected::ws_metadata_too_large(),
        ));
    }
    let selection = offer.protocols().first();
    let prepared = match prepare_ws_handoff(offer, selection, &req, lifecycle) {
        WsHandoffOutcome::Ready(prepared) => prepared,
        WsHandoffOutcome::Refused(refusal) => return Err(refusal),
    };
    // Present when a controller is registered for this server's address, which
    // every serving entry point now carries alike.
    let script = lifecycle.script();
    prepared
        .register(lifecycle, move |on_upgrade, permit, attachment, start| {
            let input = WsBridgeInput {
                on_upgrade,
                req,
                buffer_size,
                attachment,
                slot,
                script,
                permit,
            };
            (launch.launch)(input, start)
        })
        .await
}

/// The two bounded queues one direct connection's application side owns.
struct DirectQueues {
    outbound: tokio::sync::mpsc::Receiver<WsFrameMessage>,
    inbound: tokio::sync::mpsc::Sender<WsMessage>,
    /// Whether this connection still has a send handle, without being one.
    ///
    /// Weak on purpose: a strong clone here would keep the send queue open for
    /// as long as the bridge ran, which is the one thing the last sender
    /// dropping has to be able to say.
    send_owners: tokio::sync::mpsc::WeakSender<WsFrameMessage>,
}

/// Build both application queues at the configured capacity, and the facade the
/// callback is given over them.
///
/// One function for both, because `ws_buffer_size` is one capacity for one
/// connection: two construction sites are two chances for the directions to be
/// bounded differently than the configuration says.
async fn direct_queues(
    buffer_size: usize,
    terminal: &Arc<TerminalState>,
    script: Option<&LifecycleScript>,
) -> (DirectQueues, WsConn) {
    LifecycleScript::pause_at_connection(
        script,
        ConnectionOwnerEdge::WebSocketOutgoingBufferConfigured(buffer_size),
    )
    .await;
    let (outgoing_tx, outgoing_rx) = tokio::sync::mpsc::channel::<WsFrameMessage>(buffer_size);
    // Taken before the sender is handed out, because this is the only moment
    // the bridge holds it.
    let send_owners = outgoing_tx.downgrade();
    LifecycleScript::pause_at_connection(
        script,
        ConnectionOwnerEdge::WebSocketIncomingBufferConfigured(buffer_size),
    )
    .await;
    let (incoming_tx, incoming_rx) = tokio::sync::mpsc::channel::<WsMessage>(buffer_size);
    LifecycleScript::observe_ws_capacities(script, buffer_size, buffer_size);
    let conn = WsConn::new(
        WsSender::new(outgoing_tx, Arc::clone(terminal)),
        WsReceiver::new(incoming_rx, Arc::clone(terminal)),
    );
    let queues = DirectQueues {
        outbound: outgoing_rx,
        inbound: incoming_tx,
        send_owners,
    };
    (queues, conn)
}

async fn bridge_ws_handler<H, Fut>(
    input: WsBridgeInput,
    handler: Arc<H>,
    policy: super::super::WsPolicy,
) where
    H: Fn(&Request, WsConn) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), crate::error::RuntimeError>> + Send + 'static,
{
    let WsBridgeInput {
        on_upgrade,
        req,
        buffer_size,
        attachment,
        script,
        permit,
        slot,
    } = input;
    let limit = policy.limit;
    // Taken before the opening is spent: what a callback may admit is decided
    // by which server owns this connection, and the attachment is what says.
    // The stop state travels for the same reason and is read at one moment
    // only — the endpoint close that fixes the callback's settlement deadline.
    let (opening, callback_context) = attachment.into_parts();
    let CallbackContext {
        runtime: authority,
        stop,
        owner,
    } = callback_context;
    let opened = open_bridge(
        on_upgrade,
        opening,
        limit.map(WsMessageLimit::transport_config),
        "WebSocket client upgrade failed",
    )
    .await;
    let (mut control, stream) = match opened {
        Some(opened) => opened,
        None => {
            release_permit(permit, script.as_deref());
            return;
        }
    };
    let terminal = Arc::new(TerminalState::new(policy, stop.as_ref()));
    let (queues, conn) = direct_queues(buffer_size, &terminal, script.as_deref()).await;
    // Owned here, inline, not spawned. This future is the whole of the
    // callback's place in the owner tree: the bridge task is the connection's
    // upgrade child, so holding the callback on its stack is what puts it
    // beneath that child, and dropping the bridge drops the callback with it.
    let mut callback = std::pin::pin!(Some(run_ws_callback(handler, req, conn, authority)));
    let mut bridge = direct_bridge(
        stream,
        queues,
        &terminal,
        stop.as_deref(),
        owner,
        script.as_deref(),
    );
    let (cause, mut deadline) = run_beside(callback.as_mut(), bridge.run(&mut control)).await;
    let mut callback_control = control.clone();
    // Callback settlement starts before transport cleanup can wait on the peer.
    // Both finish before permit release and upgrade completion.
    tokio::join!(
        bridge.finish(cause, &mut control),
        settle_callback(
            callback,
            &mut deadline,
            stop.as_deref(),
            &mut callback_control,
            script.as_deref(),
        ),
    );
    drop(slot);
    release_permit(permit, script.as_deref());
}

/// Shut down the transport a direct bridge put back together.
///
/// Halves that would not reunite were never one pair, which is a bridge defect
/// rather than a peer event, so it is reported. Dropping both halves with the
/// error still closes the socket the shutdown would have.
async fn shutdown_bridged_transport(transport: Result<ClientWs, ClientWsReuniteError>) {
    match transport {
        Ok(mut stream) => shutdown_client_transport(&mut stream).await,
        Err(error) => tracing::error!(%error, "WebSocket transport halves did not reunite"),
    }
}

/// The halves [`DirectBridge::into_transport`] could not put back together.
type ClientWsReuniteError = futures_util::stream::ReuniteError<ClientWs, WsFrameMessage>;

/// Give this connection's slot back, then say that it is back.
///
/// Dropping the permit is what returns the slot, so the observation follows the
/// drop. A live-server test uses a second handshake as the authoritative release
/// barrier because a waiter on another runtime worker can acquire the permit
/// before this following observation is visible. Every way this bridge ends
/// leaves through here, including an upgrade that never opened, so the release
/// is published exactly once.
fn release_permit(permit: Arc<ConnectionPermit>, script: Option<&LifecycleScript>) {
    drop(permit);
    LifecycleScript::observe_ws_permit_released(script);
}

/// Run one `Router::ws` callback under the runtime authority its serving
/// connection captured.
///
/// The factory is called and its future polled inside that carried context,
/// which follows the future across workers and suspensions rather than staying
/// on whichever thread first polled it. The callback is not admitted to that
/// runtime's root scope — it is given the authority to admit work, not made
/// work itself, which is what keeps server completion from claiming a callback
/// has exited. The request and the factory are released once the future
/// exists; what the future needs from them it has already taken.
///
/// A panic is reported here, from the factory or from any poll, rather than
/// carried out. The bridge drives this future to learn that application code
/// stopped, not why, and a callback that unwound has already stopped — so it
/// completes as the return it is, and the fault is recorded where it happened.
async fn run_ws_callback<H, Fut>(
    handler: Arc<H>,
    req: Request,
    conn: WsConn,
    authority: Option<Arc<crate::runtime_state::RuntimeInner>>,
) where
    H: Fn(&Request, WsConn) -> Fut,
    Fut: Future<Output = Result<(), crate::error::RuntimeError>>,
{
    crate::runtime_state::carry_runtime(authority, async move {
        let started = crate::task::catch_panic(|| handler(&req, conn));
        drop((req, handler));
        let outcome = match started {
            Ok(callback) => crate::task::catch_panic_async(callback).await,
            Err(panic) => Err(panic),
        };
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(error)) => report_callback_error(&error),
            Err(error) => tracing::error!(%error, "WebSocket handler panicked"),
        }
    })
    .await;
}

/// Record one callback's returned error at the level that error deserves.
///
/// A handler written the documented way propagates the end of its own
/// connection: a send past the close answers with this connection's cause, and
/// a peer that went away answers through the transport. Both are what every
/// disconnect looks like, so both are ordinary events rather than faults — a
/// server holding many connections would otherwise warn once per client
/// leaving, and a real handler fault would read the same as all of them.
fn report_callback_error(error: &crate::error::RuntimeError) {
    match error {
        crate::error::RuntimeError::WebSocketClosed(cause) => {
            tracing::debug!(%cause, "WebSocket handler stopped on a closed connection");
        }
        _ if crate::error::is_benign_io_error(error) => {
            tracing::debug!(%error, "WebSocket handler stopped on a closed transport");
        }
        _ => tracing::warn!(%error, "WebSocket handler returned error"),
    }
}

/// Build the two pumps under their shared terminal owner.
fn direct_bridge<'a>(
    stream: ClientWs,
    queues: DirectQueues,
    terminal: &'a TerminalState,
    stop: Option<&'a ServerStopState>,
    owner: super::super::server_lifecycle::UpgradeIdentity,
    script: Option<&'a LifecycleScript>,
) -> DirectBridge<'a> {
    use futures_util::StreamExt;
    let (sink, source) = stream.split();
    DirectBridge {
        inbound: InboundPump {
            terminal,
            source,
            frames: Some(queues.inbound.clone()),
            script,
        },
        outbound: OutboundPump {
            sink,
            frames: queues.outbound,
            pending: None,
            script,
        },
        receive_owner: Some(queues.inbound),
        send_owners: queues.send_owners,
        terminal,
        stop,
        owner,
        script,
    }
}

/// The one owner of a direct connection's two pumps and its terminal answer.
struct DirectBridge<'a> {
    inbound: InboundPump<'a>,
    outbound: OutboundPump<'a>,
    /// A second producer for the receive queue, held only to be watched.
    ///
    /// The inbound pump can be parked on the transport for as long as the peer
    /// is quiet, and a receive owner that goes away in that time still ends the
    /// connection. This clone is what makes that event visible to the
    /// coordinator without asking the pump.
    ///
    /// Optional because the endpoint close releases it: this and the pump's own
    /// producer are the receive queue's only two, and letting both go is the
    /// whole of what wakes a receive owner parked on this connection.
    receive_owner: Option<tokio::sync::mpsc::Sender<WsMessage>>,
    /// Whether this connection still has a send handle.
    ///
    /// Read only where the receive owner's departure is weighed, and never
    /// upgraded into a held sender: what it answers is whether the application
    /// let go of one half or of the whole connection.
    send_owners: tokio::sync::mpsc::WeakSender<WsFrameMessage>,
    terminal: &'a TerminalState,
    /// The causal stop state this bridge's cause is committed against, and the
    /// callback's settlement deadline is fixed from.
    ///
    /// Read at two moments and never written: the commit that fixes this
    /// connection's cause, and the endpoint close that fixes the settlement
    /// deadline.
    /// A bridge with no supervisor over it carries `None` and reads it as a
    /// server that has asked for nothing.
    stop: Option<&'a ServerStopState>,
    /// The connection and upgrade this bridge's callback belongs to.
    ///
    /// Carried down from the attachment so the deadline record names the child
    /// its connection transferred. Read-only here: nothing this bridge does
    /// changes where it sits in the tree.
    owner: super::super::server_lifecycle::UpgradeIdentity,
    script: Option<&'a LifecycleScript>,
}

impl DirectBridge<'_> {
    /// Commit the terminal cause and close the application endpoints.
    /// Return the callback deadline before waiting on transport cleanup.
    async fn run(
        &mut self,
        control: &mut tokio::sync::watch::Receiver<ServerControl>,
    ) -> (WsCloseCause, CallbackDeadline) {
        let offered = self.first_answer(control).await;
        LifecycleScript::pause_at_ws_terminal(self.script, WebSocketTerminalEdge::BeforeCommit)
            .await;
        let cause = self.commit(offered);
        LifecycleScript::observe_ws_terminal(self.script, cause);
        LifecycleScript::pause_at_ws_terminal(self.script, WebSocketTerminalEdge::AfterCommit)
            .await;
        (cause, self.close_endpoints(cause))
    }

    /// The first terminal answer any of this connection's owners gives.
    ///
    /// A race, not a fold: the first source to answer ends it, and none is
    /// polled again after one has. What a source answers with here is an offer
    /// rather than a decision — [`Self::commit`] is what fixes the cause — so
    /// the order the sources are examined in within one turn ranks nothing.
    ///
    /// An explicit end or expired heartbeat cancels pending writes. Among the
    /// remaining sources, the order is fixed rather than
    /// left to the scheduler so that one turn always means the same thing. The
    /// write side is asked first because a successful send is a promise this
    /// connection already made, and a turn that answered before asking it would
    /// break that promise on whichever frame happened to be admitted. The
    /// peer's own facts follow, then the application's two halves, then server
    /// control last: a control transition is a notification, and the authority
    /// behind it lives in the stop state the commit reads.
    async fn first_answer(
        &mut self,
        control: &mut tokio::sync::watch::Receiver<ServerControl>,
    ) -> WsCloseCause {
        let Self {
            inbound,
            outbound,
            receive_owner,
            send_owners,
            ..
        } = self;
        let heartbeat = self
            .terminal
            .heartbeat
            .run(self.terminal.policy.heartbeat, send_owners);
        let stopped = next_control(control);
        let unreceived = receive_owner_left(receive_owner, send_owners);
        let received = inbound.run(send_owners);
        let written = outbound.run();
        tokio::pin!(stopped, unreceived, received, written);
        tokio::select! {
            biased;
            cause = self.terminal.closed() => cause,
            cause = heartbeat => cause,
            cause = &mut written => cause,
            cause = &mut received => cause,
            () = &mut unreceived => WsCloseCause::ReceiverDropped,
            mode = &mut stopped => control_cause(mode),
        }
    }

    /// Fix this connection's one cause, ordered against its server's own stop
    /// commits.
    ///
    /// The terminal fact is set once, so the first owner to reach it fixes the
    /// answer both directions read and a later offer changes nothing. When a
    /// server is over this bridge the commit is taken inside that server's stop
    /// lock, which is the linearization point for every control fact: a forced
    /// stop either committed before this commit or commits after it, never
    /// inside, so this bridge never has to guess which came first.
    fn commit(&self, offered: WsCloseCause) -> WsCloseCause {
        match self.stop {
            Some(stop) => {
                stop.read(|committed| self.terminal.commit(stopped_or(committed.phase, offered)))
            }
            None => self.terminal.commit(offered),
        }
    }

    /// Close application admission and fix the callback deadline before any
    /// transport wait. The caller starts callback settlement immediately.
    fn close_endpoints(&mut self, cause: WsCloseCause) -> CallbackDeadline {
        self.outbound.close_admission();
        self.close_receive_queue();
        CallbackDeadline::fixed(
            cause,
            self.owner,
            tokio::time::Instant::now(),
            self.stop,
            self.script,
        )
    }

    /// Settle both transport directions while the callback spends its fixed
    /// deadline independently. Server abort still bounds every peer wait.
    async fn finish(
        mut self,
        cause: WsCloseCause,
        control: &mut tokio::sync::watch::Receiver<ServerControl>,
    ) {
        self.outbound
            .apply(outbound_disposition(cause), control)
            .await;
        LifecycleScript::observe_ws_pump_settled(self.script, self.outbound.direction());
        until_abort(control, self.owed_close(cause)).await;
        LifecycleScript::observe_ws_pump_settled(self.script, self.inbound.direction());
        shutdown_bridged_transport(self.into_transport()).await;
    }

    /// Release both producers for the receive queue, and wake whoever is
    /// waiting on it.
    ///
    /// Closing that queue is the only thing that reaches a receive owner parked
    /// in a pending receive: it reads this connection's cause once and then
    /// waits on the queue, so a cause published after the wait is one it cannot
    /// see. Done where send admission closes, rather than after the peer-facing
    /// teardown, because a peer that never answers its close would otherwise
    /// hold an application receive on a connection that has already ended.
    ///
    /// Nothing admits to the queue from here on — the inbound pump's future is
    /// dropped the moment the coordinator answers — so this is the wake and
    /// never a lost frame. What is already queued stays queued: releasing a
    /// producer hands the messages over before the cause, and only a cause that
    /// discards them drops them.
    fn close_receive_queue(&mut self) {
        drop(self.receive_owner.take());
        drop(self.inbound.frames.take());
    }

    /// Give the peer the close this cause owes it.
    ///
    /// A cancelled server owes nothing and a failed transport can carry
    /// nothing. A graceful stop owes the full handshake; a peer that closed
    /// first is owed only the flush that pushes the answer already queued for
    /// it; and a connection whose application halves went away is owed a normal
    /// close it does not wait on.
    async fn owed_close(&mut self, cause: WsCloseCause) {
        match cause {
            WsCloseCause::ServerCancelled
            | WsCloseCause::PeerDisconnected
            | WsCloseCause::Revoked
            | WsCloseCause::Unauthorized
            | WsCloseCause::HandlerExpired
            | WsCloseCause::HandlerFailed
            | WsCloseCause::SlowConsumer
            | WsCloseCause::HeartbeatExpired => {}
            WsCloseCause::ServerShutdown => {
                send_close(&mut self.outbound.sink).await;
                LifecycleScript::pause_at_ws_terminal(
                    self.script,
                    WebSocketTerminalEdge::BeforePeerCloseAwait,
                )
                .await;
                drain_until_close(&mut self.inbound.source).await;
            }
            WsCloseCause::PeerClosed => flush_transport(&mut self.outbound.sink).await,
            WsCloseCause::ReceiverDropped | WsCloseCause::SendersDropped => {
                let close = close_transport(&mut self.outbound.sink);
                observe_pending(close, || {
                    LifecycleScript::observe_ws_transport_pending(self.script, |websocket| {
                        &websocket.outbound_close_pending
                    })
                })
                .await;
            }
        }
    }

    /// Put the two halves of this bridge's transport back together.
    ///
    /// Consuming, because reuniting spends both halves. Both producers for the
    /// receive queue are already gone by here — the endpoint close releases
    /// them where it closes send admission — so nothing a pending application
    /// half waits on is left for this step to do.
    fn into_transport(self) -> Result<ClientWs, ClientWsReuniteError> {
        self.outbound.sink.reunite(self.inbound.source)
    }
}

/// Wait for this connection's receive owner to go away while it can still be
/// sent to.
///
/// A producer already released answers nothing, because there is nothing left
/// to answer for: the coordinator releases both of them at the endpoint close,
/// and by then this connection's cause is fixed and no race is running.
///
/// What the departure ends is [`ReceiveLoss::of`]'s to decide. A whole release
/// stands this source down — the same event, seen from the side that still owes
/// something. Standing down cannot stall the bridge: a send queue with no
/// senders left is exactly what makes that write side answer.
async fn receive_owner_left(
    owner: &Option<tokio::sync::mpsc::Sender<WsMessage>>,
    send_owners: &tokio::sync::mpsc::WeakSender<WsFrameMessage>,
) {
    match owner {
        Some(owner) => owner.closed().await,
        None => return std::future::pending().await,
    }
    match ReceiveLoss::of(send_owners) {
        ReceiveLoss::HalfReleased => {}
        ReceiveLoss::WholeReleased => std::future::pending().await,
    }
}

/// What the application let go of, once its receive owner is gone.
///
/// The one decision every place that finds the receive queue closed reads.
/// Two places find it: the coordinator's watch on the queue, and the inbound
/// pump when a peer frame cannot be placed. A decision spelled at only one of
/// them lets the other end the connection for a release it did not weigh.
enum ReceiveLoss {
    /// A send handle is still live. The application let go of the receive half
    /// alone, which ends the connection as `ReceiverDropped`.
    HalfReleased,
    /// No send handle is left. The application let the whole connection go, and
    /// what it is owed is the drain its admitted frames were promised. The
    /// write side answers that, as `SendersDropped`, once it has written them.
    WholeReleased,
}

impl ReceiveLoss {
    /// Weigh a receive owner's departure against the send handles still live.
    fn of(send_owners: &tokio::sync::mpsc::WeakSender<WsFrameMessage>) -> Self {
        match send_owners.upgrade() {
            Some(_) => Self::HalfReleased,
            None => Self::WholeReleased,
        }
    }
}

/// The cause a server that has already ended its connections leaves this
/// bridge, whatever the bridge was about to offer.
///
/// A forced phase is the server ending what it owns, and it committed before
/// anything this bridge went on to notice — so it is the earlier fact and the
/// bridge reports it. A graceful phase is not: it closes admission and lets
/// open connections finish, so a connection that ends during the drain ends for
/// its own reason, and only one that ends for nothing else reports the stop.
/// Every arm is named, so a phase added later has to be decided rather than
/// inheriting an answer.
pub(in crate::http) fn stopped_or(phase: StopPhase, offered: WsCloseCause) -> WsCloseCause {
    match phase {
        StopPhase::Cancelled | StopPhase::TimedOut => WsCloseCause::ServerCancelled,
        StopPhase::Running | StopPhase::Graceful | StopPhase::Finished => offered,
    }
}

/// The cause one server control transition fixes.
///
/// `Running` reaching a bridge means the control sender is gone: the server it
/// belonged to is no longer there to ask for anything, which is the same answer
/// as being cancelled by one.
fn control_cause(mode: ServerControl) -> WsCloseCause {
    match mode {
        ServerControl::Graceful => WsCloseCause::ServerShutdown,
        ServerControl::Abort | ServerControl::Running => WsCloseCause::ServerCancelled,
    }
}

/// What one cause does with the frames a successful send already admitted.
enum OutboundDisposition {
    /// Write them, in the order they were admitted.
    Drain,
    /// Drop them without writing.
    Cancel,
}

/// Which of the two a cause chooses.
///
/// Only an orderly end drains. A graceful stop is the server keeping the
/// promise a successful send was given, and a last sender dropping is the
/// application saying it has produced everything it means to. Every other cause
/// is a connection that cannot carry those frames or a peer that will not read
/// them.
fn outbound_disposition(cause: WsCloseCause) -> OutboundDisposition {
    match cause {
        WsCloseCause::ServerShutdown | WsCloseCause::SendersDropped => OutboundDisposition::Drain,
        WsCloseCause::ServerCancelled
        | WsCloseCause::PeerClosed
        | WsCloseCause::PeerDisconnected
        | WsCloseCause::ReceiverDropped
        | WsCloseCause::Revoked
        | WsCloseCause::Unauthorized
        | WsCloseCause::HandlerExpired
        | WsCloseCause::HandlerFailed
        | WsCloseCause::SlowConsumer
        | WsCloseCause::HeartbeatExpired => OutboundDisposition::Cancel,
    }
}

/// The direction that owns the framed source and the receive queue's producer.
struct InboundPump<'a> {
    terminal: &'a TerminalState,
    source: SplitStream<ClientWs>,
    /// This direction's producer for the receive queue.
    ///
    /// Optional because the coordinator releases it at settlement, together
    /// with its own second producer, to wake a parked receive owner.
    frames: Option<tokio::sync::mpsc::Sender<WsMessage>>,
    script: Option<&'a LifecycleScript>,
}

impl InboundPump<'_> {
    /// Which direction of its connection this pump owns.
    ///
    /// Named by the pump rather than by the coordinator that reads it, so a
    /// settlement can never be published against the other direction.
    const fn direction(&self) -> WsDirection {
        WsDirection::Inbound
    }

    /// Read peer frames until this direction has a reason to stop.
    ///
    /// `send_owners` is read only to weigh a receive queue found closed.
    async fn run(
        &mut self,
        send_owners: &tokio::sync::mpsc::WeakSender<WsFrameMessage>,
    ) -> WsCloseCause {
        loop {
            match self.step(send_owners).await {
                ControlFlow::Continue(()) => {}
                ControlFlow::Break(cause) => return cause,
            }
        }
    }

    /// Read one peer frame and place it.
    ///
    /// The checkpoint sits on the item this direction took off the transport,
    /// ahead of what that item turns out to be. A message, a close, and a
    /// transport that failed are three answers to the same read, and a
    /// checkpoint that only held the first two would let a case stage one of
    /// them against a second terminal event and not the others.
    async fn step(
        &mut self,
        send_owners: &tokio::sync::mpsc::WeakSender<WsFrameMessage>,
    ) -> ControlFlow<WsCloseCause> {
        use futures_util::StreamExt;
        let arrived = self.source.next().await;
        LifecycleScript::pause_at_direction(
            self.script,
            WebSocketDirectionEdge::InboundFrameArrived,
        )
        .await;
        let frame = match next_frame(arrived, "WebSocket client bridge closed") {
            ControlFlow::Continue(frame) => frame,
            ControlFlow::Break(()) => return ControlFlow::Break(WsCloseCause::PeerDisconnected),
        };
        if let WsFrameMessage::Pong(bytes) = &frame {
            self.terminal.heartbeat.pong(bytes);
        }
        match frame.is_close() {
            true => ControlFlow::Break(WsCloseCause::PeerClosed),
            false => self.admit(frame, send_owners).await,
        }
    }

    /// Hand one application message to the receive owner's bounded queue.
    ///
    /// Control frames never get here as messages: the transport answers a ping
    /// itself and a pong is that answer coming back, so neither is anything the
    /// peer's application sent and neither may take a slot in the bounded
    /// receive queue.
    ///
    /// A frame the queue has not accepted yet is owed to nobody. This wait is
    /// dropped where the coordinator answers, and the message goes with it —
    /// the promise a receive owner holds starts at the queue, not at the wire.
    /// The outbound direction owes the opposite promise, and holds a `pending`
    /// frame to keep it.
    ///
    /// A queue with no receive owner left places nothing, and what that ends is
    /// [`ReceiveLoss::of`]'s to decide, exactly as it is for the coordinator's
    /// own watch on that queue. A receive half let go alone ends the
    /// connection. A whole connection let go does not: the frame is discarded,
    /// and this direction reads on while the write side drains what the
    /// application admitted.
    async fn admit(
        &self,
        frame: WsFrameMessage,
        send_owners: &tokio::sync::mpsc::WeakSender<WsFrameMessage>,
    ) -> ControlFlow<WsCloseCause> {
        let message = match super::super::websocket::from_frame(frame) {
            Some(message) => message,
            None => return ControlFlow::Continue(()),
        };
        let admitted = match &self.frames {
            Some(frames) => frames.send(message).await,
            None => return unplaced(send_owners),
        };
        match admitted {
            Ok(()) => {}
            Err(_) => return unplaced(send_owners),
        }
        LifecycleScript::count_ws_inbound_admitted(self.script);
        LifecycleScript::pause_at_direction(
            self.script,
            WebSocketDirectionEdge::InboundFrameQueued,
        )
        .await;
        ControlFlow::Continue(())
    }
}

/// What a peer frame the receive queue would not take does to its direction.
fn unplaced(
    send_owners: &tokio::sync::mpsc::WeakSender<WsFrameMessage>,
) -> ControlFlow<WsCloseCause> {
    match ReceiveLoss::of(send_owners) {
        ReceiveLoss::HalfReleased => ControlFlow::Break(WsCloseCause::ReceiverDropped),
        ReceiveLoss::WholeReleased => ControlFlow::Continue(()),
    }
}

/// The direction that owns the framed sink and the send queue's consumer.
struct OutboundPump<'a> {
    sink: SplitSink<ClientWs, WsFrameMessage>,
    frames: tokio::sync::mpsc::Receiver<WsFrameMessage>,
    /// One admitted message taken off the queue and not yet written.
    ///
    /// Held on the pump rather than inside its running future, because that
    /// future is dropped the moment the coordinator selects a cause. A frame on
    /// that future's stack would be lost, and what a drain row claims is
    /// exactly that an admitted frame is not.
    ///
    /// It stays here across the wait for sink readiness for the same reason,
    /// and leaves only into a sink that has already agreed to take it.
    pending: Option<WsFrameMessage>,
    script: Option<&'a LifecycleScript>,
}

impl OutboundPump<'_> {
    /// Which direction of its connection this pump owns.
    const fn direction(&self) -> WsDirection {
        WsDirection::Outbound
    }

    /// Do what one terminal disposition decides for the frames still admitted.
    ///
    /// Only the drain is bounded by the server's control watch: writing an
    /// admitted frame is a wait on a peer that may never read it, while
    /// dropping one is this pump's alone to do and finishes either way.
    async fn apply(
        &mut self,
        disposition: OutboundDisposition,
        control: &mut tokio::sync::watch::Receiver<ServerControl>,
    ) {
        match disposition {
            OutboundDisposition::Drain => until_abort(control, self.drain()).await,
            OutboundDisposition::Cancel => self.cancel(),
        }
    }

    /// Write admitted messages until this direction has a reason to stop.
    async fn run(&mut self) -> WsCloseCause {
        loop {
            match self.frames.recv().await {
                Some(message) => self.pending = Some(message),
                None => return WsCloseCause::SendersDropped,
            }
            match self.write_pending().await {
                ControlFlow::Continue(()) => {}
                ControlFlow::Break(cause) => return cause,
            }
        }
    }

    /// Write whatever this pump is holding.
    ///
    /// Holding nothing is answered before the sink is asked for anything: a
    /// drain reads its next admitted message through this same answer, and a
    /// readiness wait taken with no frame to write would park it on a peer it
    /// has nothing to say to.
    async fn write_pending(&mut self) -> ControlFlow<WsCloseCause> {
        LifecycleScript::pause_at_direction(
            self.script,
            WebSocketDirectionEdge::BeforeOutboundWrite,
        )
        .await;
        match self.pending.is_some() {
            true => write_outcome(self.write_held().await),
            false => ControlFlow::Continue(()),
        }
    }

    /// Wait until the sink will take a frame, then give it the held one.
    ///
    /// The frame stays in `pending` across that wait, which is this write's
    /// only production cancellation point: a sink that is not ready parks here,
    /// and a coordinator that answers meanwhile drops this future — a frame
    /// already taken out of `pending` would go with it, and a successful send
    /// has already promised the application it would not. Past the wait,
    /// [`Self::hand_over`] builds the frame and the sink takes it in one turn;
    /// only a listener controller holds those two apart. A flush cut short
    /// leaves it there, where the close this settlement still owes the peer
    /// writes it.
    async fn write_held(&mut self) -> Result<(), WsError> {
        use futures_util::{Sink, SinkExt};
        std::future::poll_fn(|cx| Pin::new(&mut self.sink).poll_ready(cx)).await?;
        match self.pending.take() {
            Some(message) => self.hand_over(message).await?,
            None => {}
        }
        observe_pending(self.sink.flush(), || {
            LifecycleScript::observe_ws_transport_pending(self.script, |websocket| {
                &websocket.outbound_write_pending
            })
        })
        .await
    }

    /// Build one admitted message's transport frame and give it to the sink.
    ///
    /// The conversion moves the message's own storage: a binary payload reaches
    /// the frame as the same buffer the caller admitted, and nothing here
    /// copies it. The checkpoint between the two exposes exactly that boundary
    /// — the frame is built and this future alone owns it, and the sink has not
    /// taken it yet — and does nothing at all with no listener controller
    /// registered.
    ///
    /// Held on this future's own stack rather than in `pending` for the length
    /// of that pause, which is the one moment a cancelling coordinator drops
    /// the converted frame instead of the settlement cancelling it. A case that
    /// wants the frame written under a graceful stop stages the checkpoint's
    /// release before it wakes server control, so the coordinator's same turn
    /// advances this future into the sink.
    async fn hand_over(&mut self, frame: WsFrameMessage) -> Result<(), WsError> {
        use futures_util::Sink;
        LifecycleScript::pause_at_direction(
            self.script,
            WebSocketDirectionEdge::OutboundFrameBuilt,
        )
        .await;
        Pin::new(&mut self.sink).start_send(frame)
    }

    /// Refuse every further send on this connection, and wake the ones waiting.
    fn close_admission(&mut self) {
        self.frames.close();
    }

    /// Write everything already admitted, in the order it was admitted.
    async fn drain(&mut self) {
        loop {
            match self.write_pending().await {
                ControlFlow::Continue(()) => {}
                ControlFlow::Break(_) => return,
            }
            match self.frames.recv().await {
                Some(message) => self.pending = Some(message),
                None => return,
            }
        }
    }

    /// Drop every admitted frame this connection's cause cancels.
    fn cancel(&mut self) {
        let mut cancelled = usize::from(self.pending.take().is_some());
        while self.frames.try_recv().is_ok() {
            cancelled += 1;
        }
        LifecycleScript::count_ws_outbound_cancelled(self.script, cancelled);
    }
}

/// One write attempt's result, as this direction's control flow.
///
/// A transport that could not take a frame carries nothing further either, so
/// every way a write fails is the same answer: this peer is gone.
fn write_outcome(result: Result<(), WsError>) -> ControlFlow<WsCloseCause> {
    match result {
        Ok(()) => ControlFlow::Continue(()),
        Err(error) => {
            tracing::debug!(%error, "WebSocket client send failed");
            ControlFlow::Break(WsCloseCause::PeerDisconnected)
        }
    }
}

/// Observe real Pending polls without replacing the transport's answer or wake.
async fn observe_pending<F: Future>(future: F, pending: impl Fn()) -> F::Output {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        let polled = future.as_mut().poll(cx);
        if polled.is_pending() {
            pending();
        }
        polled
    })
    .await
}
