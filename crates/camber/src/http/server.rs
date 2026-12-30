use super::BufferConfig;
use super::EffectivePolicies;
use super::ServerPolicy;
use super::policy_report::PolicyReport;
use super::router::{Router, RouterEnvelope, ServerDispatch};
use super::server_lifecycle::{
    ServerContextSnapshot, ServerSupervisor, StopAuthority, SupervisorJoin, poll_supervisor_join,
};
use crate::task::spawn_async;
use crate::{RuntimeError, net, runtime};
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

/// Armed lifecycle owner for a background HTTP server.
///
/// [`shutdown`](Self::shutdown) requests graceful shutdown, while
/// [`cancel`](Self::cancel) requests forced cancellation. Both commit their
/// control fact before they return, so the outcome is fixed by the call rather
/// than chosen later by whichever future the executor polls first. `Drop`
/// commits the same forced phase before releasing control, so discarding an
/// unfinished owner forces shutdown while the independently running supervisor
/// continues to join its work. `Drop` records an owner that went away, not a
/// caller that asked, so unlike `cancel` it keeps the aggregate's remaining
/// time.
///
/// Awaiting this handle is equivalent to [`join`](Self::join) and returns one
/// flat `Result<(), RuntimeError>`. A successful join proves that every owned
/// accepted transport, connection permit, and registered WebSocket bridge has
/// completed. It does not prove termination of non-yielding async execution.
/// It is not proof that a non-cooperative callback has released its callback-held
/// `Request`, handler captures, or `WsConn`. It also does not prove runtime
/// teardown after the signal watcher is gone.
///
/// Under plain Tokio, only per-server methods trigger shutdown and standalone
/// timeout defaults apply. Under Camber, runtime shutdown and active signal
/// watcher notifications can also request graceful shutdown.
///
/// The owner is one stage of the join future's own lifetime, so it holds one
/// rather than restating its fields: control, `Drop`, and the flattened join
/// have a single definition, and `join` is the move that hands them over.
pub struct ServerHandle(ServerHandleFuture);

impl ServerHandle {
    /// The exact policy report validated before this server began accepting.
    pub fn effective_policies(&self) -> &EffectivePolicies {
        self.0.effective_policies()
    }

    /// Request graceful shutdown without consuming the owner.
    ///
    /// The graceful phase is committed before this call returns. Admission
    /// stops, active HTTP work receives graceful protocol shutdown, and the
    /// aggregate grace deadline starts once. Repeating it is a no-op, and it
    /// does nothing at all once cancellation, the deadline, or settlement has
    /// committed. Call [`join`](Self::join) or await the handle to observe
    /// completion.
    pub fn shutdown(&self) {
        self.0.shutdown();
    }

    /// Transfer lifecycle authority into the concrete join future.
    ///
    /// This does not initiate shutdown. The returned future retains
    /// [`shutdown`](ServerHandleFuture::shutdown) and
    /// [`cancel`](ServerHandleFuture::cancel) authority.
    pub fn join(self) -> ServerHandleFuture {
        self.0
    }

    /// Request graceful shutdown and transfer authority into the join future.
    pub fn shutdown_and_join(self) -> ServerHandleFuture {
        self.shutdown();
        self.join()
    }

    /// Request forced cancellation of the background server.
    ///
    /// Forced cancellation is committed before this call returns, and it is the
    /// one permitted escalation from a graceful shutdown. The eventual result is
    /// `RuntimeError::Cancelled` whenever that commit lands before the server's
    /// terminal result does; a deadline or a settlement that committed first
    /// keeps its own result, and this call is then a no-op. Cancellation is
    /// idempotent. Awaiting still waits for cooperatively abortable owned
    /// transports to be joined.
    pub fn cancel(&self) {
        self.0.cancel();
    }
}

impl IntoFuture for ServerHandle {
    type Output = Result<(), RuntimeError>;
    type IntoFuture = ServerHandleFuture;

    fn into_future(self) -> Self::IntoFuture {
        self.join()
    }
}

/// Armed concrete future for controlling and joining a background HTTP server.
///
/// `ServerHandleFuture` has the same flat `Result<(), RuntimeError>` output
/// whether produced by [`ServerHandle::join`],
/// [`ServerHandle::shutdown_and_join`], `ServerHandle::into_future`, or a
/// `serve_async*` call. Polling a ready result disarms Drop before returning
/// it.
///
/// A future from a [`ServerHandle`] holds the server's stop authority.
/// Dropping it while it is pending commits the forced phase as an owner that
/// went away, and leaves the supervisor running to own and join its tasks.
/// Unlike [`cancel`](Self::cancel), that drop keeps the aggregate's remaining
/// time.
///
/// A future from a `serve_async*` call holds no stop authority, and its
/// [`shutdown`](Self::shutdown) and [`cancel`](Self::cancel) do nothing. The
/// server runs inside this future rather than in a task of its own, so
/// dropping the future drops the server. Each owned connection task is
/// aborted. No forced phase is committed, and nothing is joined.
///
/// Successful join proves completion of each owned accepted transport,
/// connection permit, and registered WebSocket bridge. It does not prove
/// termination of non-yielding async execution. It is not proof that a
/// non-cooperative callback has released its callback-held `Request`, handler
/// captures, or `WsConn`, nor does it prove runtime teardown after the signal
/// watcher is gone.
pub struct ServerHandleFuture {
    /// Everything a caller's stop needs, or nothing when this future carries no
    /// authority over the server it joins.
    stop: Option<StopAuthority>,
    join: SupervisorJoin,
    policies: EffectivePolicies,
}

impl ServerHandleFuture {
    /// The join authority is held by value: it exists for as long as this
    /// future does, so there is no absent case to invent a result for.
    fn new(stop: Option<StopAuthority>, join: SupervisorJoin, policies: EffectivePolicies) -> Self {
        Self {
            stop,
            join,
            policies,
        }
    }

    pub(super) fn from_join(join: SupervisorJoin, policies: EffectivePolicies) -> Self {
        Self::new(None, join, policies)
    }

    /// The frozen policy report, retained across handle conversion.
    pub fn effective_policies(&self) -> &EffectivePolicies {
        &self.policies
    }

    /// Request graceful shutdown while retaining this join future.
    ///
    /// The graceful phase is committed and the one aggregate deadline minted
    /// before the transition reaches any participant, so a connection that
    /// observes the shutdown in the very next turn reads the instant this call
    /// fixed rather than finding none.
    pub fn shutdown(&self) {
        if let Some(stop) = self.stop.as_ref() {
            stop.request_graceful();
        }
    }

    /// Request forced cancellation while retaining this join future.
    ///
    /// No fresh grace period is started: this server enters forced termination
    /// under the fixed forced-join window, whatever the aggregate shutdown had
    /// left. The forced phase is committed BEFORE the transition is published,
    /// so the supervisor reading that transition finds a decision it cannot
    /// change, and it already knows a caller asked for it rather than inferring
    /// that from an abort an abandoned handle also sends.
    pub fn cancel(&self) {
        if let Some(stop) = self.stop.as_ref() {
            stop.request_cancel();
        }
    }
}

impl Future for ServerHandleFuture {
    type Output = Result<(), RuntimeError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = poll_supervisor_join(&mut self.join, cx);
        match result {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                self.stop.take();
                Poll::Ready(result)
            }
        }
    }
}

impl Drop for ServerHandleFuture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.abandon();
        }
    }
}

/// The largest connection limit the admission semaphore below can hold.
///
/// The ceiling belongs to the owner that enforces it, so the policy setter
/// that validates a limit and the semaphore that carries it read one value.
pub(super) const MAX_CONNECTION_LIMIT: usize = tokio::sync::Semaphore::MAX_PERMITS;

/// Build a semaphore from an optional connection limit.
///
/// Every listener-wide limit — synchronous and owned alike — is turned into a
/// semaphore here, so the two entry-point families cannot disagree about what
/// an absent limit means.
pub(super) fn make_conn_limit(limit: Option<usize>) -> Option<Arc<tokio::sync::Semaphore>> {
    limit.map(|n| Arc::new(tokio::sync::Semaphore::new(n)))
}

/// The routes one server serves, before they are frozen.
///
/// A builder holds its router by value until a terminal `serve*` call, so the
/// two router kinds travel through one type and freeze at the same instant.
enum ServerRoutes {
    /// Keep routing graphs behind one pointer while the builder moves.
    Single(Box<Router>),
    Host(Box<super::host_router::HostRouter>),
}

impl ServerRoutes {
    fn buffer_config(&self) -> BufferConfig {
        match self {
            Self::Single(router) => router.buffer_config(),
            Self::Host(host_router) => host_router.buffer_config(),
        }
    }

    /// Freeze the routes inside the server's resolved policy, and report them.
    fn freeze(self, report: &mut PolicyReport) -> ServerDispatch {
        let budgets = report.server().route_budgets();
        let cap = report.server().request_body_hard_cap();
        match self {
            Self::Single(router) => ServerDispatch::Single(router.freeze(
                &RouterEnvelope {
                    budgets,
                    host_ceiling: None,
                    cap,
                    host: None,
                },
                report,
            )),
            Self::Host(host_router) => {
                ServerDispatch::Host(host_router.freeze(budgets, cap, report))
            }
        }
    }

    /// Refuse what registration accepted but no server can serve: a host no
    /// request can select or one added more than once, and a route pattern
    /// with a segment after its wildcard.
    fn refuse_unservable_routes(&self) -> Result<(), RuntimeError> {
        match self {
            Self::Single(router) => router.refuse_truncated_patterns(),
            Self::Host(host_router) => {
                host_router.refuse_unservable_hosts()?;
                host_router.refuse_truncated_patterns()
            }
        }
    }

    fn claims_static_path(&self, path: &str) -> bool {
        match self {
            Self::Single(router) => router.claims_static_path(path),
            Self::Host(host_router) => host_router.claims_static_path(path),
        }
    }

    /// Refuse a route that one of Camber's internal routes would shadow.
    ///
    /// Internal routes are matched from the path before any router is
    /// consulted, so a registration at the same exact path would never answer.
    /// It is refused here, where the routes and the serving context first meet,
    /// rather than served unreachable with no error.
    fn refuse_shadowed(&self, snapshot: &ServerContextSnapshot) -> Result<(), RuntimeError> {
        match snapshot
            .internal_paths()
            .find(|path| self.claims_static_path(path))
        {
            Some(path) => Err(RuntimeError::InvalidArgument(
                format!(
                    "router route {path} is shadowed by a Camber internal route on this server; \
                     register it at another path, or move or disable Camber's health route \
                     with ServerPolicy::health_route"
                )
                .into_boxed_str(),
            )),
            None => Ok(()),
        }
    }
}

/// The canonical owned server: routes, policy, and transport, frozen at one
/// terminal call.
///
/// Every serving entry point in Camber — blocking, listener-bound, async, and
/// background; single-router and host-router; plain and TLS — assembles this
/// builder and hands it to one supervisor. There is no second accept loop and
/// no second configuration path.
///
/// Each terminal captures the current Camber runtime, or its absence, before it
/// returns. A returned [`ServerHandleFuture`] moved to another executor
/// therefore keeps the authority its constructor saw, and ambient context that
/// changes afterwards cannot reach the server.
///
/// # Route refusals
///
/// Every terminal refuses routes that could never answer as registered, with
/// `RuntimeError::InvalidArgument` naming the route:
///
/// - a [`HostRouter`](super::HostRouter) host added more than once, or one no
///   request can select (not a valid authority, or with a port);
/// - a route pattern with a segment after its wildcard, such as
///   `/files/*path/meta`, including a proxy or static-files prefix that holds a
///   wildcard;
/// - a router route at the exact path of an internal route this server answers.
///   Camber matches its internal routes (the resource health report,
///   `/metrics`, `/debug/pprof/cpu`) before the router.
///   [`HealthRoute`](super::HealthRoute) moves or disables the health report.
///
/// [`serve`](Self::serve) refuses the first two before a runtime is minted or
/// its address is bound.
///
/// ```rust,no_run
/// use camber::RuntimeError;
/// use camber::http::{self, Response, Router, ServerPolicy};
/// use std::time::Duration;
///
/// fn main() -> Result<(), RuntimeError> {
///     let mut router = Router::new();
///     router.get("/hello", |_req| async { Response::text(200, "hi") });
///
///     http::server(router)
///         .policy(
///             ServerPolicy::default()
///                 .header_timeout(Duration::from_secs(10))?
///                 .connection_limit(1024)?,
///         )
///         .serve("0.0.0.0:8080")
/// }
/// ```
pub struct ServerBuilder {
    routes: ServerRoutes,
    policy: ServerPolicy,
    tls: Option<Arc<rustls::ServerConfig>>,
    policy_observer: Option<Box<PolicyObserver>>,
    runtime_origin: RuntimeOrigin,
}

/// Whether the caller configured the runtime a server is captured under.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RuntimeOrigin {
    /// The runtime that was current at the terminal call, which the caller built.
    Ambient,
    /// The runtime `serve` built from this server's own policy. It is no policy
    /// layer of its own, so the server resolves as a standalone one.
    Minted,
}

/// The callback that validates the frozen report once, before serving.
type PolicyObserver = dyn FnOnce(&EffectivePolicies) -> Result<(), RuntimeError> + Send + Sync;

/// Start building an owned server for one router.
#[must_use]
pub fn server(router: Router) -> ServerBuilder {
    ServerBuilder::new(ServerRoutes::Single(Box::new(router)))
}

/// Start building an owned server that dispatches by Host header.
///
/// A host that `host_router` added more than once, or that no request can
/// select (not a valid authority, or with a port), is refused by the terminal
/// `serve*` call with `RuntimeError::InvalidArgument` naming the host.
#[must_use]
pub fn server_hosts(host_router: super::host_router::HostRouter) -> ServerBuilder {
    ServerBuilder::new(ServerRoutes::Host(Box::new(host_router)))
}

impl ServerBuilder {
    fn new(routes: ServerRoutes) -> Self {
        Self {
            routes,
            policy: ServerPolicy::default(),
            tls: None,
            policy_observer: None,
            runtime_origin: RuntimeOrigin::Ambient,
        }
    }

    /// Set the bounds this server serves under.
    ///
    /// Inside a Camber runtime the runtime's own policy contains this one, per
    /// dimension. When both set a dimension explicitly, the narrower value
    /// applies. A default on either side yields to an explicit value on the
    /// other. The runtime shutdown deadline always bounds the server drain.
    /// Under bare Tokio this policy is the sole authority.
    #[must_use]
    pub fn policy(mut self, policy: ServerPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Validate the actual frozen policies before the server accepts a connection.
    ///
    /// The callback runs once at the terminal `serve*` call, under the runtime
    /// captured there. Its error prevents serving. A later call replaces it.
    #[must_use]
    pub fn on_policy_resolved<F>(mut self, observer: F) -> Self
    where
        F: FnOnce(&EffectivePolicies) -> Result<(), RuntimeError> + Send + Sync + 'static,
    {
        self.policy_observer = Some(Box::new(observer));
        self
    }

    /// Serve TLS with this configuration.
    ///
    /// A server started inside a runtime that configured TLS inherits that
    /// configuration; this overrides it for this server alone.
    ///
    /// A Unix listener cannot serve it. Naming a certificate for one is refused
    /// by the terminal that would have served it, rather than answered with the
    /// cleartext that listener has always spoken.
    #[must_use]
    pub fn tls(mut self, config: Arc<rustls::ServerConfig>) -> Self {
        self.tls = Some(config);
        self
    }

    /// Bind an address and serve until shutdown.
    ///
    /// # Errors
    ///
    /// Returns `RuntimeError::Io` if `addr` cannot be parsed or bound, and any
    /// error the supervisor propagates. When no runtime context is established
    /// this establishes one rather than refusing, so runtime startup and
    /// teardown failures from `RuntimeBuilder::run` propagate here too — that is
    /// the difference between this terminal and
    /// [`serve_listener`](Self::serve_listener). Returns
    /// `RuntimeError::InvalidArgument` for a
    /// [route refusal](Self#route-refusals).
    pub fn serve(self, addr: &str) -> Result<(), RuntimeError> {
        // Checked before a runtime is minted or `addr` is bound, so a
        // registration error never holds the address. `freeze` checks again
        // for the terminals whose caller bound the listener.
        self.routes.refuse_unservable_routes()?;
        match runtime::has_runtime() {
            true => self.bind_and_serve(addr),
            // The minted runtime carries this builder's own policy, so its
            // shutdown deadline is this server's drain. The caller configured
            // no runtime, so this server resolves as a standalone one: its
            // report names no runtime layer.
            false => {
                let policy = self.policy;
                let minted = Self {
                    runtime_origin: RuntimeOrigin::Minted,
                    ..self
                };
                runtime::builder()
                    .server_policy(policy)
                    .run(move || minted.bind_and_serve(addr))?
            }
        }
    }

    fn bind_and_serve(self, addr: &str) -> Result<(), RuntimeError> {
        let listener = net::listen(addr)?;
        self.serve_listener(listener)
    }

    /// Serve an already bound listener until shutdown. Blocks.
    ///
    /// # Errors
    ///
    /// Returns `RuntimeError::NoRuntime` if no runtime context is established.
    /// This terminal serves on the current runtime rather than creating one, so
    /// absence is refused before the listener is ever polled — use
    /// [`serve`](Self::serve) for the bind-and-run form. Returns
    /// `RuntimeError::Http` when the caller is already inside a current-thread
    /// runtime, which has no worker core to hand off for the blocking wait, and
    /// `RuntimeError::InvalidArgument` when [`tls`](Self::tls) named a
    /// certificate for a Unix listener or for a
    /// [route refusal](Self#route-refusals). Listener and connection failures
    /// propagate as `RuntimeError::Io`, including a failure to remove the Unix
    /// socket path this listener owns.
    pub fn serve_listener(self, listener: net::Listener) -> Result<(), RuntimeError> {
        let (supervisor, stop, _) = self.freeze(listener)?;
        // The executor this server belongs to, named rather than resolved from
        // ambient context: `Handle::current()` panics with none established and
        // would silently run this supervisor on a foreign runtime when a
        // different one is ambient. A runtime with no executor cannot serve,
        // and that absence is the same typed refusal a missing context gets.
        let executor = runtime::runtime_context()?
            .tokio_handle
            .clone()
            .ok_or(RuntimeError::NoRuntime)?;
        refuse_unless_multi_thread()?;
        drop(stop);
        // `block_in_place` so the calling thread hands its worker core back
        // while it waits on the supervisor it owns.
        tokio::task::block_in_place(|| executor.block_on(supervisor.run()))
    }

    /// Serve on a Tokio listener, returning the owned join future.
    ///
    /// The returned future is a concrete owner, not an `async fn`: routing is
    /// frozen and the serving context captured before it exists, so moving it
    /// to another executor cannot change either.
    ///
    /// # Errors
    ///
    /// Returns `RuntimeError::NoRuntime` when no Tokio executor is established
    /// to spawn connection work on, and `RuntimeError::InvalidArgument` for a
    /// [route refusal](Self#route-refusals).
    pub fn serve_async(
        self,
        listener: tokio::net::TcpListener,
    ) -> Result<ServerHandleFuture, RuntimeError> {
        refuse_without_tokio()?;
        let (supervisor, stop, policies) = self.freeze(net::Listener::from_tcp(listener))?;
        drop(stop);
        Ok(ServerHandleFuture::from_join(
            SupervisorJoin::Owned(Box::pin(supervisor.run())),
            policies,
        ))
    }

    /// Spawn the server as a background task and return its lifecycle owner.
    ///
    /// # Errors
    ///
    /// Returns `RuntimeError::NoRuntime` when no Tokio executor is established,
    /// and `RuntimeError::InvalidArgument` for a
    /// [route refusal](Self#route-refusals). Each refusal is
    /// synchronous: there is no owner to hand back for a server that was never
    /// started.
    pub fn serve_background(
        self,
        listener: tokio::net::TcpListener,
    ) -> Result<ServerHandle, RuntimeError> {
        refuse_without_tokio()?;
        let (supervisor, stop, policies) = self.freeze(net::Listener::from_tcp(listener))?;
        let join = match supervisor.is_camber() {
            true => SupervisorJoin::Camber(spawn_async(supervisor.run()).into_future()),
            false => SupervisorJoin::Tokio(tokio::spawn(supervisor.run())),
        };
        Ok(ServerHandle(ServerHandleFuture::new(
            Some(stop),
            join,
            policies,
        )))
    }

    /// Freeze routing and capture this server's context at one instant.
    ///
    /// TLS is resolved from the captured runtime rather than a second lookup,
    /// so the runtime that supplies the policy is the runtime that supplies the
    /// certificate.
    ///
    /// # Errors
    ///
    /// Returns `RuntimeError::InvalidArgument` for a
    /// [route refusal](Self#route-refusals), or for a certificate this builder
    /// named on a listener that cannot wrap one.
    fn freeze(
        self,
        listener: net::Listener,
    ) -> Result<(ServerSupervisor, StopAuthority, EffectivePolicies), RuntimeError> {
        self.routes.refuse_unservable_routes()?;
        let buffers = self.routes.buffer_config();
        let snapshot = ServerContextSnapshot::capture(buffers, self.policy, self.runtime_origin);
        self.routes.refuse_shadowed(&snapshot)?;
        let tls_acceptor =
            wrapped_transport(&listener, self.tls, &snapshot)?.map(tokio_rustls::TlsAcceptor::from);
        // The acceptor, not the configuration: what this server will actually
        // wrap the transport in is the only honest answer to `Request::is_tls`
        // and to the `X-Forwarded-Proto` every proxied hop reads off it.
        let snapshot = snapshot.with_tls(tls_acceptor.is_some());
        let mut report = PolicyReport::new(*snapshot.effective_policy(), &self.policy);
        let dispatch = self.routes.freeze(&mut report);
        let policies = report.finish();
        policies.emit_diagnostics();
        if let Some(observer) = self.policy_observer {
            observer(&policies)?;
        }
        let (supervisor, authority) =
            ServerSupervisor::new(listener, dispatch, tls_acceptor, snapshot);
        Ok((supervisor, authority, policies))
    }
}

/// The certificate this server will wrap its accepted transports in, if any.
///
/// TLS is a TCP concern. A Unix peer is confined by the socket's filesystem
/// permissions, and no accept path has ever wrapped one — so a certificate
/// resolves to `None` there, and a server on a Unix listener cannot mark its
/// cleartext requests as terminated TLS by inheriting its runtime's.
///
/// A certificate this builder named by hand is the one case that refuses
/// instead. The caller asked for TLS on a listener that cannot speak it, and
/// serving cleartext under that request is what silently hands an upstream an
/// `X-Forwarded-Proto: https` no handshake backs.
fn wrapped_transport(
    listener: &net::Listener,
    configured: Option<Arc<rustls::ServerConfig>>,
    snapshot: &ServerContextSnapshot,
) -> Result<Option<Arc<rustls::ServerConfig>>, RuntimeError> {
    match (listener.is_unix(), configured) {
        (true, Some(_)) => Err(RuntimeError::InvalidArgument(
            "tls was configured for a unix listener, which serves cleartext".into(),
        )),
        (true, None) => Ok(None),
        (false, configured) => Ok(configured.or_else(|| snapshot.runtime_tls())),
    }
}

/// Refuse an owned server with no executor to run on.
///
/// Both owned terminals ask before they freeze anything, so a caller with no
/// Tokio runtime is told immediately rather than being handed an owner whose
/// only possible answer is the same refusal.
fn refuse_without_tokio() -> Result<(), RuntimeError> {
    match tokio::runtime::Handle::try_current() {
        Ok(_) => Ok(()),
        Err(_) => Err(RuntimeError::NoRuntime),
    }
}

/// Serve HTTP on a Tokio TCP listener without Camber's runtime.
///
/// Shorthand for [`server(router).serve_async(listener)`](ServerBuilder::serve_async).
/// The returned owner is built before this call returns, so the runtime context
/// it serves under is the one current here.
///
/// # Errors
///
/// Returns `RuntimeError::NoRuntime` when no Tokio executor is established,
/// and `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals).
pub fn serve_async(
    listener: tokio::net::TcpListener,
    router: Router,
) -> Result<ServerHandleFuture, RuntimeError> {
    server(router).serve_async(listener)
}

/// Serve HTTPS on a Tokio TCP listener without Camber's runtime.
///
/// # Errors
///
/// Returns `RuntimeError::NoRuntime` when no Tokio executor is established,
/// and `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals).
pub fn serve_async_tls(
    listener: tokio::net::TcpListener,
    router: Router,
    tls_config: Arc<rustls::ServerConfig>,
) -> Result<ServerHandleFuture, RuntimeError> {
    server(router).tls(tls_config).serve_async(listener)
}

/// Serve HTTP with host-based routing on a Tokio TCP listener.
///
/// Unmatched hosts fall through to the default router, if one is set.
///
/// # Errors
///
/// Returns `RuntimeError::NoRuntime` when no Tokio executor is established,
/// and `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals).
pub fn serve_async_hosts(
    listener: tokio::net::TcpListener,
    host_router: super::host_router::HostRouter,
) -> Result<ServerHandleFuture, RuntimeError> {
    server_hosts(host_router).serve_async(listener)
}

/// Serve HTTPS with host-based routing on a Tokio TCP listener.
///
/// # Errors
///
/// Returns `RuntimeError::NoRuntime` when no Tokio executor is established,
/// and `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals).
pub fn serve_async_hosts_tls(
    listener: tokio::net::TcpListener,
    host_router: super::host_router::HostRouter,
    tls_config: Arc<rustls::ServerConfig>,
) -> Result<ServerHandleFuture, RuntimeError> {
    server_hosts(host_router)
        .tls(tls_config)
        .serve_async(listener)
}

/// Spawn an HTTP server as a background async task.
///
/// Returns a [`ServerHandle`] for lifecycle control. Participates in Camber's
/// structured concurrency, and awaiting the handle returns one flat
/// `Result<(), RuntimeError>`.
///
/// # Errors
///
/// Returns `RuntimeError::NoRuntime` when no Tokio executor is established,
/// and `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals).
pub fn serve_background(
    listener: tokio::net::TcpListener,
    router: Router,
) -> Result<ServerHandle, RuntimeError> {
    server(router).serve_background(listener)
}

/// Spawn an HTTPS server as a background async task.
///
/// # Errors
///
/// Returns `RuntimeError::NoRuntime` when no Tokio executor is established,
/// and `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals).
pub fn serve_background_tls(
    listener: tokio::net::TcpListener,
    router: Router,
    tls_config: Arc<rustls::ServerConfig>,
) -> Result<ServerHandle, RuntimeError> {
    server(router).tls(tls_config).serve_background(listener)
}

/// Spawn an HTTP server with host-based routing as a background async task.
///
/// # Errors
///
/// Returns `RuntimeError::NoRuntime` when no Tokio executor is established,
/// and `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals).
pub fn serve_background_hosts(
    listener: tokio::net::TcpListener,
    host_router: super::host_router::HostRouter,
) -> Result<ServerHandle, RuntimeError> {
    server_hosts(host_router).serve_background(listener)
}

/// Spawn an HTTPS server with host-based routing as a background async task.
///
/// # Errors
///
/// Returns `RuntimeError::NoRuntime` when no Tokio executor is established,
/// and `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals).
pub fn serve_background_hosts_tls(
    listener: tokio::net::TcpListener,
    host_router: super::host_router::HostRouter,
    tls_config: Arc<rustls::ServerConfig>,
) -> Result<ServerHandle, RuntimeError> {
    server_hosts(host_router)
        .tls(tls_config)
        .serve_background(listener)
}

/// Bind an HTTP server and route requests until shutdown.
///
/// Shorthand for [`server(router).serve(addr)`](ServerBuilder::serve).
///
/// # Errors
///
/// Returns `RuntimeError::Io` if `addr` cannot be parsed or bound, and any
/// error the supervisor propagates. When no runtime context is established this
/// establishes one, so runtime startup and teardown failures propagate here
/// too — that is the difference between this entry point and
/// [`serve_listener`]. Returns `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals).
pub fn serve(addr: &str, router: Router) -> Result<(), RuntimeError> {
    server(router).serve(addr)
}

/// Serve HTTP on an existing listener. Blocks until shutdown.
///
/// # Errors
///
/// Returns `RuntimeError::NoRuntime` if no runtime context is established, and
/// `RuntimeError::Http` when the caller is already inside a current-thread
/// runtime, and `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals). Listener and connection
/// failures propagate as `RuntimeError::Io`.
pub fn serve_listener(listener: net::Listener, router: Router) -> Result<(), RuntimeError> {
    server(router).serve_listener(listener)
}

/// Serve HTTP with host-based routing on an existing listener. Blocks until shutdown.
///
/// # Errors
///
/// Returns `RuntimeError::NoRuntime` if no runtime context is established, and
/// `RuntimeError::Http` when the caller is already inside a current-thread
/// runtime, and `RuntimeError::InvalidArgument` for a
/// [route refusal](ServerBuilder#route-refusals). Listener and connection failures propagate as
/// `RuntimeError::Io`.
pub fn serve_hosts(
    listener: net::Listener,
    host_router: super::host_router::HostRouter,
) -> Result<(), RuntimeError> {
    server_hosts(host_router).serve_listener(listener)
}

/// Refuse a runtime flavor this accept loop cannot be driven from.
///
/// `Handle::block_on` aborts when the calling thread is already inside a
/// runtime, and `block_in_place` is what leaves it first — but only a
/// multi-thread worker has a core to hand to a replacement thread. A
/// current-thread caller has no way out of its own poll, so it is told that in
/// the error its signature already promises rather than aborted. No ambient
/// handle at all is not a refusal: the thread has not entered a runtime, so
/// tokio runs the closure inline and the bridge is legal.
fn refuse_unless_multi_thread() -> Result<(), RuntimeError> {
    match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) | Err(_) => Ok(()),
        Ok(_) => Err(RuntimeError::Http(
            "serving on an existing listener requires a multi-thread runtime".into(),
        )),
    }
}
