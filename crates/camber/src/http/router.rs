use super::body_admission::{
    BodyAdmission, BodyAdmissionContext, BodyPolicy, ConfiguredCeiling, shared_policy,
};
use super::method::Method;
use super::middleware::MiddlewareFn;
use super::multipart::{MultipartLimits, MultipartStream};
use super::policy_report::PolicyReport;
use super::policy_sources::PolicyLayer;
use super::proxy_policy::ProxyPolicy;
use super::proxy_upstream::{ProxyClients, ProxyUpstream};
use super::rejection::{Rejection, RejectionContext, RejectionMapper, shared_mapper};
use super::response::HandlerOutcome;
use super::response::IntoResponse;
use super::response_commitment::ResponseOrigin;
use super::route_budgets::RouteBudgets;
use super::sse::{AsyncSseWriter, SseWriter};
use super::static_files::{DEFAULT_STATIC_FILE_LIMIT, frozen_static_file_limit};
use super::stream::IntoStreamResponse;
use super::trie::{
    CANONICAL_METHODS, MultipartRegistration, RouteHandler, SseFeed, SseProducer, TrieNode,
    TruncatedPattern,
};
#[cfg(feature = "ws")]
use super::websocket::{WsCloseCause, WsConn, WsInvocation, WsMessage, WsPolicy, WsSession};
use super::{Request, Response};
use crate::RuntimeError;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::BufferConfig;

// Re-export dispatch types so existing `super::router::*` imports keep working.
#[cfg(feature = "grpc")]
pub use super::dispatch::GrpcRouter;
#[cfg(feature = "ws")]
pub(super) use super::dispatch::WsLauncher;
pub(super) use super::dispatch::{
    DispatchResult, FrozenRouter, GateCheck, Handler, RouteReportBase, RouterEnvelope,
    ServerDispatch, SseHandler,
};

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router")
            .field("middleware_count", &self.middleware.len())
            .field("buffers", &self.buffers)
            .field(
                "skip_middleware_for_internal",
                &self.skip_middleware_for_internal,
            )
            .field("has_rejection_mapper", &self.mapper.is_some())
            .field("body_ceiling", &self.body_ceiling)
            .field("has_body_admission", &self.body_policy.is_some())
            .finish()
    }
}

/// Maps HTTP method + path pairs to handler functions.
///
/// Routes are inserted into a trie during registration, then frozen
/// via `freeze()` before serving. Static segments take priority over
/// parameterized segments (`:name`), and both over a wildcard (`*name`),
/// which captures the rest of the path. A wildcard must be a pattern's last
/// segment: the serve terminal refuses a pattern with a segment after it (see
/// [route refusals](super::ServerBuilder#route-refusals)).
pub struct Router {
    root: TrieNode,
    /// The first pattern registration refused, reported when a server starts.
    truncated: Option<TruncatedPattern>,
    middleware: Vec<MiddlewareFn>,
    buffers: BufferConfig,
    skip_middleware_for_internal: bool,
    mapper: Option<Arc<RejectionMapper>>,
    body_ceiling: ConfiguredCeiling,
    body_policy: Option<Arc<BodyPolicy>>,
    budgets: RouteBudgets,
    /// The upstream owners this graph's proxy registrations were frozen with.
    proxy_clients: ProxyClients,
    #[cfg(feature = "grpc")]
    grpc_router: Option<super::dispatch::GrpcRouter>,
}

impl Default for Router {
    fn default() -> Self {
        Self {
            root: TrieNode::new(),
            truncated: None,
            middleware: Vec::new(),
            buffers: BufferConfig::default(),
            skip_middleware_for_internal: false,
            mapper: None,
            body_ceiling: ConfiguredCeiling::default(),
            body_policy: None,
            budgets: RouteBudgets::default(),
            proxy_clients: ProxyClients::default(),
            #[cfg(feature = "grpc")]
            grpc_router: None,
        }
    }
}

impl Router {
    /// Create an empty router with default buffer settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the deadlines every request this router admits runs under.
    ///
    /// This budget sets both request dimensions explicitly, including an
    /// unbounded one. Per dimension, an explicit server, runtime, or
    /// [`HostRouter`](super::HostRouter) value still contains it, and the
    /// narrower value applies. A default at those layers never narrows it.
    #[must_use]
    pub fn request_budget(mut self, budget: super::RequestBudget) -> Self {
        self.budgets = self.budgets.with_request(budget);
        self
    }

    /// Set the budget for streaming uploads this router admits.
    ///
    /// Route-aware body admission counts request payload bytes for multipart
    /// and streaming proxy routes. On those routes this budget applies its
    /// deadlines only.
    #[must_use]
    pub fn upload_budget(mut self, budget: super::TransferBudget) -> Self {
        self.budgets = self.budgets.with_upload(budget);
        self
    }

    /// Set the budget for streaming downloads this router produces.
    #[must_use]
    pub fn download_budget(mut self, budget: super::TransferBudget) -> Self {
        self.budgets = self.budgets.with_download(budget);
        self
    }

    /// Set the requested maximum body size in bytes; zero admits empty bodies only.
    ///
    /// This is a ceiling, not a target. A body-admission policy may select a
    /// smaller maximum for one request; it can never select a larger one.
    /// Under a [`HostRouter`](super::HostRouter) with its own ceiling, the
    /// narrower one applies. The resolved [`ServerPolicy`](super::ServerPolicy)
    /// hard cap always contains it, even at the cap's 256 MiB default.
    #[must_use]
    pub fn max_request_body(mut self, bytes: usize) -> Self {
        self.body_ceiling = ConfiguredCeiling::configured(bytes);
        self
    }

    /// Decide each body-consuming request's admission before its body is read.
    ///
    /// The policy runs once per matched body-consuming route — buffered
    /// routes, async SSE routes, multipart routes, and buffered and streaming
    /// proxy routes alike — before Camber polls a single payload
    /// frame. It is synchronous: it sees what the request head established and
    /// answers with the maximum it selects, plus an optional permit Camber
    /// holds and releases exactly once, at the point its mode names. A buffered
    /// route releases the permit when the request holding it is released; a
    /// streaming proxy route releases it when the upload ends.
    ///
    /// Returning `Err` refuses the request as `BodyAdmission` — `503` by
    /// default, with the error kept as a private diagnostic. A panic becomes a
    /// redacted `500`. Neither re-enters the policy, and neither reads a body
    /// byte or reaches the handler.
    ///
    /// Routes that consume no body never reach it: blocking SSE routes
    /// ([`get_sse`](Self::get_sse) and its `_with_budget` form), WebSocket
    /// upgrades, a proxy route asked to upgrade, gRPC, internal routes, and
    /// routing terminals. An async SSE route ([`get_sse_async`](Self::get_sse_async),
    /// [`post_sse`](Self::post_sse), and their `_with_budget` forms) reads its
    /// body before the feed starts, so the policy runs for it.
    ///
    /// ```rust
    /// use camber::http::{BodyAdmission, BodyAdmissionContext, Router};
    /// use camber::RuntimeError;
    ///
    /// let router = Router::new().body_admission(|context: &BodyAdmissionContext<'_>| {
    ///     match context.header("x-upload-token") {
    ///         Some(_) => Ok(BodyAdmission::new(64 * 1024)),
    ///         None => Err(RuntimeError::InvalidArgument("upload token required".into())),
    ///     }
    /// });
    /// ```
    #[must_use]
    pub fn body_admission<F>(mut self, policy: F) -> Self
    where
        F: Fn(&BodyAdmissionContext<'_>) -> Result<BodyAdmission, RuntimeError>
            + Send
            + Sync
            + 'static,
    {
        self.body_policy = Some(shared_policy(policy));
        self
    }

    /// Set the channel buffer size for SSE connections.
    ///
    /// Controls how many events can be queued before backpressure applies.
    /// Default: 32.
    #[must_use]
    pub fn sse_buffer_size(mut self, size: usize) -> Self {
        self.buffers = self.buffers.with_sse_buffer_size(size);
        self
    }

    /// Set the channel buffer size for WebSocket connections.
    ///
    /// Controls how many messages can be queued in each direction before
    /// backpressure applies. Default: 32.
    #[cfg(feature = "ws")]
    #[must_use]
    pub fn ws_buffer_size(mut self, size: usize) -> Self {
        self.buffers = self.buffers.with_ws_buffer_size(size);
        self
    }

    pub(super) fn buffer_config(&self) -> BufferConfig {
        self.buffers
    }

    /// Whether a route registered at exactly this static path claims it.
    pub(super) fn claims_static_path(&self, path: &str) -> bool {
        self.root.claims_static(path)
    }

    /// Register one route, or keep the first pattern the trie refused.
    ///
    /// Registration methods return nothing, so a refused pattern is held here
    /// and reported by the serve terminal, where the routes are first checked
    /// as a whole.
    fn insert_route(&mut self, method: Method, path: &str, handler: RouteHandler) {
        match (
            self.root.insert_route(method, path, handler),
            &self.truncated,
        ) {
            (Err(refused), None) => self.truncated = Some(refused),
            (Err(_), Some(_)) | (Ok(()), _) => {}
        }
    }

    /// Refuse this router if any registration named a segment after its
    /// wildcard.
    ///
    /// # Errors
    ///
    /// Returns `RuntimeError::InvalidArgument` naming the first such pattern.
    pub(super) fn refuse_truncated_patterns(&self) -> Result<(), RuntimeError> {
        match &self.truncated {
            Some(refused) => Err(refused.refusal()),
            None => Ok(()),
        }
    }

    /// Skip middleware for internal routes (`/health`, `/metrics`, `/debug/pprof/cpu`).
    ///
    /// Default: `false` (middleware applies to all routes including internal ones).
    /// Set to `true` to restore the pre-v3 behavior where internal routes bypass middleware,
    /// useful when health probes (Kubernetes, load balancers) cannot send auth headers.
    #[must_use]
    pub fn skip_middleware_for_internal(mut self, skip: bool) -> Self {
        self.skip_middleware_for_internal = skip;
        self
    }

    /// Set the policy that turns a Camber-controlled refusal into a response.
    ///
    /// The mapper is given the client-safe [`Rejection`] and the
    /// [`RejectionContext`] that names the request. It cannot reach the private
    /// cause, and it runs at most once per refusal. Returning `Err`, panicking,
    /// or answering with an informational status produces the fixed redacted
    /// `500` instead, without calling the mapper again.
    ///
    /// ```rust
    /// use camber::http::{Rejection, RejectionContext, Response, Router};
    ///
    /// let router = Router::new().rejection_mapper(|rejection: &Rejection, _: &RejectionContext| {
    ///     Response::text(rejection.status(), rejection.message())
    /// });
    /// ```
    #[must_use]
    pub fn rejection_mapper<F>(mut self, mapper: F) -> Self
    where
        F: Fn(&Rejection, &RejectionContext) -> Result<Response, RuntimeError>
            + Send
            + Sync
            + 'static,
    {
        self.mapper = Some(shared_mapper(mapper));
        self
    }

    /// Register async middleware that wraps all route handlers.
    ///
    /// Middleware registered first executes outermost (wraps all later
    /// middleware). Each middleware receives the request and a `Next`
    /// handle — call `next.call(req).await` to continue the chain.
    ///
    /// A frame may answer with a `Response` or with
    /// `Result<Response, RuntimeError>`, so a failure it raises reaches the
    /// router's rejection policy instead of becoming a response nothing can
    /// classify.
    ///
    /// ```no_run
    /// let mut router = camber::http::Router::new();
    /// router.use_middleware(|req, next| {
    ///     let response = next.call(req);
    ///     async move {
    ///         let resp = response.await;
    ///         resp.with_header("X-Custom", "value")
    ///     }
    /// });
    /// ```
    pub fn use_middleware<F, Fut, R>(&mut self, mw: F)
    where
        F: Fn(&Request, super::middleware::Next) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        self.middleware.push(Box::new(move |req, next| {
            let entered = mw(req, next);
            Box::pin(async move { entered.await.into_response() })
        }));
    }

    /// Register a GET handler for `path`.
    ///
    /// Path segments beginning with `:` are captured as named parameters.
    pub fn get<F, Fut, R>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        self.add(Method::Get, path, handler);
    }

    /// Register a POST handler for `path`.
    pub fn post<F, Fut, R>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        self.add(Method::Post, path, handler);
    }

    /// Register a PUT handler for `path`.
    pub fn put<F, Fut, R>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        self.add(Method::Put, path, handler);
    }

    /// Register a DELETE handler for `path`.
    pub fn delete<F, Fut, R>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        self.add(Method::Delete, path, handler);
    }

    /// Register a PATCH handler for `path`.
    pub fn patch<F, Fut, R>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        self.add(Method::Patch, path, handler);
    }

    /// Register a HEAD handler for `path`.
    ///
    /// If you do not register one, Camber can still answer HEAD requests for
    /// matching GET routes by stripping the response body automatically.
    pub fn head<F, Fut, R>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        self.add(Method::Head, path, handler);
    }

    /// Register an OPTIONS handler for `path`.
    pub fn options<F, Fut, R>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        self.add(Method::Options, path, handler);
    }

    /// Register a streaming multipart handler for `path` under `method`.
    ///
    /// The handler is given the metadata-only request — method, path, headers,
    /// route parameters, peer identity, TLS state, request id, and
    /// [`Request::on_disconnect`](super::Request::on_disconnect) — and one
    /// [`MultipartStream`], which is the whole body-access capability. Fields
    /// arrive in wire order, one at a time, under `limits`; each chunk is at
    /// most `max_chunk_bytes` and owns its own allocation.
    ///
    /// The total a peer may send is not configured here.
    /// [`Router::max_request_body`], [`HostRouter::max_request_body`](super::HostRouter::max_request_body),
    /// and [`Router::body_admission`] already resolve one effective maximum
    /// before the first payload frame is polled, and `limits` bounds the
    /// structure inside it.
    ///
    /// A `GET` registration does not also answer `HEAD`. Every other route kind
    /// answers a `HEAD` from its `GET` handler; this one reads a payload a
    /// `HEAD` request never sends, so the route names `GET` alone in its
    /// `Allow` value and refuses `HEAD` with `405 Method Not Allowed` instead
    /// of opening a session over an empty body.
    ///
    /// Admission and this router's middleware both run before any payload is
    /// read, and a missing or malformed request boundary is refused before the
    /// handler is reached. A handler must read to the end — until `next_field`
    /// answers `None` — for its response to be committed; dropping a field
    /// before its data ends is refused as an incomplete multipart body, and
    /// [`MultipartField::discard`](super::MultipartField::discard) is the one
    /// skip that succeeds.
    ///
    /// ```rust
    /// use camber::http::{Method, MultipartLimits, MultipartStream, Request, Response, Router};
    ///
    /// let mut router = Router::new();
    /// router.multipart(
    ///     Method::Post,
    ///     "/uploads/:id",
    ///     MultipartLimits::default(),
    ///     |request: &Request, mut stream: MultipartStream| {
    ///         let id: Box<str> = request.param("id").unwrap_or_default().into();
    ///         async move {
    ///             let mut received = 0;
    ///             while let Some(mut field) = stream.next_field().await? {
    ///                 while let Some(chunk) = field.next_chunk().await? {
    ///                     received += chunk.len();
    ///                 }
    ///             }
    ///             Response::text(200, &format!("{id} received {received} bytes"))
    ///         }
    ///     },
    /// );
    /// ```
    pub fn multipart<F, Fut, R>(
        &mut self,
        method: Method,
        path: &str,
        limits: MultipartLimits,
        handler: F,
    ) where
        F: Fn(&Request, MultipartStream) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        let registration = MultipartRegistration::new(
            Box::new(move |req: &Request, stream: MultipartStream| {
                let entered = handler(req, stream);
                Box::pin(async move { entered.await.into_response() })
                    as Pin<Box<dyn Future<Output = HandlerOutcome> + Send>>
            }),
            limits,
        );
        self.insert_route(
            method,
            path,
            RouteHandler::Multipart(Arc::new(registration)),
        );
    }

    /// Register an async streaming handler for GET requests.
    ///
    /// Return a `Response`, `StreamResponse`, or either wrapped in `Result`.
    /// Use `StreamResponse::new()` to get both a response and its sender.
    /// Convert a buffered `Response` with `into()` when one handler uses both forms.
    ///
    /// Middleware runs as a gate before the handler. Camber calls the handler
    /// only after the gate passes, so a refusing gate stops it before any of
    /// its code runs, and the gate reads the whole body before the handler can
    /// take it with [`Request::take_body`].
    pub fn get_stream<F, Fut, R>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoStreamResponse,
    {
        self.add_stream(Method::Get, path, handler);
    }

    /// Register an async streaming handler for POST requests.
    /// Accepts the same buffered, streamed, and fallible answers as [`Self::get_stream`],
    /// and runs the handler after its middleware gate in the same way.
    pub fn post_stream<F, Fut, R>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoStreamResponse,
    {
        self.add_stream(Method::Post, path, handler);
    }

    /// Register an SSE streaming handler for GET requests.
    ///
    /// The handler receives the request and an `SseWriter` for sending events.
    /// The connection stays open until the handler returns or the client disconnects.
    ///
    /// The event stream is bounded by the download policy this router, its host,
    /// its server, or the runtime selected. An SSE registration that names none
    /// of its own states [`TransferBudget::unbounded`](super::TransferBudget::unbounded):
    /// a long-lived feed has no payload maximum and no lifetime of its own, and
    /// its memory stays bounded by the configured event-channel depth.
    /// [`Self::get_sse_with_budget`] is how one feed names its own bounds.
    pub fn get_sse(
        &mut self,
        path: &str,
        handler: impl Fn(&Request, &mut SseWriter) -> Result<(), RuntimeError> + Send + Sync + 'static,
    ) {
        self.add_sse(
            Method::Get,
            path,
            None,
            SseProducer::Blocking(Arc::new(handler)),
        );
    }

    /// Register an SSE streaming handler under the transfer policy it names.
    ///
    /// `budget` is the payload maximum, quiet interval between events, and feed
    /// lifetime this stream is bounded by. It is applied under whatever the
    /// router, host, server, or runtime already selected: an unbounded dimension
    /// here inherits the outer bound rather than removing it, and two finite
    /// values resolve to the smaller.
    ///
    /// The bounds are enforced on the event body, after the `200` has committed,
    /// so a crossing ends the stream rather than replacing its status.
    pub fn get_sse_with_budget(
        &mut self,
        path: &str,
        budget: super::TransferBudget,
        handler: impl Fn(&Request, &mut SseWriter) -> Result<(), RuntimeError> + Send + Sync + 'static,
    ) {
        self.add_sse(
            Method::Get,
            path,
            Some(budget),
            SseProducer::Blocking(Arc::new(handler)),
        );
    }

    /// Register an async SSE handler for GET requests.
    ///
    /// The request body is read in full, under the route's upload policy,
    /// before the handler runs, as for [`Self::post_sse`].
    ///
    /// The handler receives the request and an [`AsyncSseWriter`], and returns
    /// the future that writes the feed. It may read the request before it
    /// returns; anything the future needs across an `.await` must be moved
    /// into it as owned state. The feed ends when the future ends, and the
    /// future is dropped when the client disconnects or the server shuts down.
    ///
    /// The feed is bounded the way [`Self::get_sse`]'s is.
    /// [`Self::get_sse_async_with_budget`] is how one feed names its own bounds.
    pub fn get_sse_async<F, Fut>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request, AsyncSseWriter) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), RuntimeError>> + Send + 'static,
    {
        self.add_sse(Method::Get, path, None, async_sse_producer(handler));
    }

    /// Register an async SSE handler for GET requests under the transfer
    /// policy it names.
    ///
    /// `budget` is applied the way [`Self::get_sse_with_budget`] applies it.
    pub fn get_sse_async_with_budget<F, Fut>(
        &mut self,
        path: &str,
        budget: super::TransferBudget,
        handler: F,
    ) where
        F: Fn(&Request, AsyncSseWriter) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), RuntimeError>> + Send + 'static,
    {
        self.add_sse(Method::Get, path, Some(budget), async_sse_producer(handler));
    }

    /// Register an async SSE handler for POST requests.
    ///
    /// The request body is read in full, under the route's upload policy,
    /// before the handler runs, so a body the route refuses gets its refusal
    /// and no feed. The handler then works as [`Self::get_sse_async`]'s does,
    /// and reads the body through [`Request::body`].
    ///
    /// ```
    /// let mut router = camber::http::Router::new();
    /// router.post_sse("/jobs", |req, sse| {
    ///     let job: Box<str> = req.body().into();
    ///     async move {
    ///         sse.event("queued", &job).await?;
    ///         sse.data("done").await
    ///     }
    /// });
    /// ```
    pub fn post_sse<F, Fut>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request, AsyncSseWriter) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), RuntimeError>> + Send + 'static,
    {
        self.add_sse(Method::Post, path, None, async_sse_producer(handler));
    }

    /// Register an async SSE handler for POST requests under the transfer
    /// policy it names.
    ///
    /// `budget` is applied the way [`Self::get_sse_with_budget`] applies it.
    pub fn post_sse_with_budget<F, Fut>(
        &mut self,
        path: &str,
        budget: super::TransferBudget,
        handler: F,
    ) where
        F: Fn(&Request, AsyncSseWriter) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), RuntimeError>> + Send + 'static,
    {
        self.add_sse(
            Method::Post,
            path,
            Some(budget),
            async_sse_producer(handler),
        );
    }

    /// Insert one SSE registration under the policy its caller selected.
    fn add_sse(
        &mut self,
        method: Method,
        path: &str,
        budget: Option<super::TransferBudget>,
        producer: SseProducer,
    ) {
        self.insert_route(
            method,
            path,
            RouteHandler::Sse(Arc::new(super::trie::SseRegistration::new(
                producer, budget,
            ))),
        );
    }

    /// Register a WebSocket handler for the given path.
    ///
    /// The handler is an async callback factory. It receives the upgrade
    /// request and a [`WsConn`], the convenience facade over the connection's
    /// two real owners, and returns the future that serves the connection. The
    /// factory may read the request before it returns; anything the future
    /// needs across an `.await` must be moved into it as owned state. The future
    /// must be `Send`, but need not be `Sync` or `Unpin`.
    ///
    /// ```rust,no_run
    /// # use camber::http::Router;
    /// let mut router = Router::new();
    /// router.ws("/echo", |_req, mut conn| async move {
    ///     while let Some(text) = conn.recv().await {
    ///         conn.send(&text).await?;
    ///     }
    ///     Ok(())
    /// });
    /// ```
    ///
    /// # Ownership
    ///
    /// The connection's upgrade task owns the callback future and polls it
    /// beside the transport, so a pending callback stops neither the transport
    /// nor another connection. [`WsConn::sender`] hands out a
    /// `Clone + Send + Sync` send handle without giving up the receive owner;
    /// [`WsConn::split`] gives up the facade for both. Both halves keep the
    /// connection live, so a handler that moves them into owned application work
    /// may return without ending it. A handler that drops the connection, or the
    /// last of its halves, ends it.
    ///
    /// Once the connection ends, the callback has a fixed grace to finish. A
    /// callback still pending at that deadline is dropped before the upgrade
    /// settles. Callback code must cooperate: Camber cannot preempt a poll, a
    /// factory call, or a destructor that blocks the thread.
    ///
    /// # Waiting
    ///
    /// Sends and receives are futures that suspend the calling task. They make
    /// progress on current-thread and multi-thread Tokio runtimes alike, and
    /// the untimed ones need no runtime clock. Dropping a pending send admits
    /// nothing; dropping a pending typed receive consumes nothing.
    ///
    /// [`WsReceiver::recv_timeout`](crate::http::WsReceiver::recv_timeout) fixes
    /// one Tokio deadline when first polled. A receive that has to wait with no
    /// runtime entered reports
    /// [`RuntimeError::NoRuntime`](crate::RuntimeError::NoRuntime), and an
    /// expired deadline reports
    /// [`RuntimeError::Timeout`](crate::RuntimeError::Timeout) without ending
    /// the connection.
    ///
    /// A successful send means the frame entered the connection's bounded
    /// outbound queue, not that its bytes reached the peer. Once the connection
    /// ends, every send reports
    /// [`RuntimeError::WebSocketClosed`](crate::RuntimeError::WebSocketClosed)
    /// with the one cause both halves read — through the facade, that cause
    /// stays the broken pipe it has always been.
    ///
    /// # Runtime authority
    ///
    /// A handler served under a Camber runtime may admit work with
    /// [`camber::spawn`](crate::spawn) from its factory or its future, across
    /// any suspension; that child belongs to runtime completion, and a spawn
    /// issued after root admission closes is refused with
    /// [`RuntimeError::ScopeClosed`]. Synchronous serving is such a path — it
    /// carries the runtime its terminal call captured — as is an owned server
    /// started inside a Camber runtime. Only a bare-Tokio owned server refuses
    /// with [`RuntimeError::NoRuntime`], and a refused closure never runs. The
    /// handler itself is never a root-scope child. Server completion means its
    /// callback future has completed or been dropped. Only a callback that
    /// blocks its thread inside a poll, the factory call, or a destructor can
    /// hold completion until it yields.
    #[cfg(feature = "ws")]
    pub fn ws<F, Fut>(&mut self, path: &str, handler: F)
    where
        F: Fn(&Request, WsConn) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), RuntimeError>> + Send + 'static,
    {
        self.ws_with_policy(path, WsPolicy::new(), handler);
    }

    /// Register a direct WebSocket handler whose messages are limited to
    /// `max_message_bytes` in each direction.
    ///
    /// Takes the same callback [`Router::ws`] does, under the same ownership,
    /// waiting, and runtime contract. Only the byte policy differs, and only
    /// for connections this route opens: ordinary routes and proxied
    /// WebSockets keep their own.
    ///
    /// Incoming, the limit bounds one whole message, in payload bytes, however
    /// it is fragmented. One frame carries at most the limit or 16 MiB,
    /// whichever is smaller. A frame or message past either is refused from
    /// its header or before the crossing fragment is retained, and the
    /// connection ends with
    /// [`WsCloseCause::PeerDisconnected`](crate::http::WsCloseCause::PeerDisconnected).
    /// Control frames keep the protocol's own 125-byte bound.
    ///
    /// Outgoing, every [`WsSender`](crate::http::WsSender) and
    /// [`WsConn`] send refuses a message past the limit, in UTF-8 or payload
    /// bytes, with [`RuntimeError::WebSocketMessageTooLarge`]. The refusal
    /// copies and queues nothing, and the connection stays open.
    ///
    /// The route layer imposes no minimum beyond one byte.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidArgument`] when `max_message_bytes` is
    /// zero, or so large that one message and its framing overflow a `usize`.
    /// The route is not registered, and a route already on `path` is kept.
    #[cfg(feature = "ws")]
    pub fn ws_with_limit<F, Fut>(
        &mut self,
        path: &str,
        max_message_bytes: usize,
        handler: F,
    ) -> Result<(), RuntimeError>
    where
        F: Fn(&Request, WsConn) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), RuntimeError>> + Send + 'static,
    {
        let policy = WsPolicy::new().message_limit(max_message_bytes)?;
        self.ws_with_policy(path, policy, handler);
        Ok(())
    }

    /// Register one direct WebSocket route under the byte policy it selected.
    ///
    /// All direct registrations use the same bridge, so the route itself
    /// is stated once.
    #[cfg(feature = "ws")]
    fn insert_direct_ws<F, Fut>(&mut self, path: &str, handler: F, policy: WsPolicy, managed: bool)
    where
        F: Fn(&Request, WsConn) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), RuntimeError>> + Send + 'static,
    {
        self.insert_route(
            Method::Get,
            path,
            RouteHandler::WebSocket(super::ws_proxy::direct_ws_launcher(
                handler, policy, managed,
            )),
        );
    }

    /// Register a gRPC service (generated by `camber-build`).
    ///
    /// Requests with `content-type: application/grpc` are forwarded to the
    /// tonic service. All other requests go through normal HTTP routing.
    #[cfg(feature = "grpc")]
    pub fn grpc(&mut self, grpc_router: super::dispatch::GrpcRouter) {
        self.grpc_router = Some(grpc_router);
    }

    /// Register a reverse proxy that forwards requests under `prefix` to `backend`.
    ///
    /// The prefix is stripped from the request path before forwarding.
    /// All HTTP methods are handled. The full upstream response is buffered,
    /// so middleware can inspect and modify the response body.
    /// If the backend fails, the default answer is 504 when a phase deadline of
    /// the route's [`ProxyPolicy`] expired (connect, request, or upstream
    /// idle), and 502 for every other failure, such as a refused connection
    /// or an answer above the buffered maximum. A
    /// [`rejection_mapper`](Self::rejection_mapper) can replace either answer.
    ///
    /// The route buffers under [`ProxyPolicy`]'s default maximum of eight MiB.
    /// Use [`Router::proxy_with_policy`] to name another one, or to opt out of
    /// the maximum by name.
    pub fn proxy(&mut self, prefix: &str, backend: &str) {
        self.proxy_with_policy(prefix, backend, ProxyPolicy::default());
    }

    /// Register a buffered reverse proxy under the policy `policy` names.
    ///
    /// The buffered maximum is frozen with the route, so two routes to one
    /// backend keep the maximum each of them chose. An upstream answer above
    /// that maximum is refused as a bad gateway: the crossing data frame is
    /// never retained, no part of the upstream payload reaches the peer, and
    /// the bound that was crossed is recorded for the operator.
    pub fn proxy_with_policy(&mut self, prefix: &str, backend: &str, policy: ProxyPolicy) {
        let registration = self.buffered_registration(policy);
        self.insert_proxy_routes(prefix, backend, None, registration);
    }

    /// Register a health-checked reverse proxy.
    ///
    /// Behaves like `proxy()` but checks the `healthy` flag before forwarding.
    /// When `healthy` is `false`, returns 503 immediately.
    pub fn proxy_checked(&mut self, prefix: &str, backend: &str, healthy: Arc<AtomicBool>) {
        self.proxy_checked_with_policy(prefix, backend, healthy, ProxyPolicy::default());
    }

    /// Register a health-checked buffered reverse proxy under `policy`.
    ///
    /// [`Router::proxy_with_policy`]'s health-checked form: the frozen maximum
    /// and its refusal are the same, and an unhealthy backend is refused with
    /// 503 before the upstream is reached at all.
    pub fn proxy_checked_with_policy(
        &mut self,
        prefix: &str,
        backend: &str,
        healthy: Arc<AtomicBool>,
        policy: ProxyPolicy,
    ) {
        let registration = self.buffered_registration(policy);
        self.insert_proxy_routes(prefix, backend, Some(healthy), registration);
    }

    /// Register a streaming reverse proxy under `prefix`.
    ///
    /// Like `proxy()`, but the upstream response body is forwarded chunk-by-chunk
    /// with backpressure instead of being buffered in memory. Middleware acts as
    /// a request gate only — it can reject before the upstream call, but does not
    /// wrap the streamed response.
    ///
    /// The route runs under [`ProxyPolicy`]'s documented defaults. Use
    /// [`Router::proxy_stream_with_policy`] to name the upload and download
    /// budgets and the phase deadlines it forwards under.
    pub fn proxy_stream(&mut self, prefix: &str, backend: &str) {
        self.proxy_stream_with_policy(prefix, backend, ProxyPolicy::default());
    }

    /// Register a streaming reverse proxy under the policy `policy` names.
    ///
    /// The upload and download budgets are frozen with the route, along with the
    /// client its phase deadlines produced. Route-aware body admission remains
    /// this request's payload-byte authority: an upload budget here narrows the
    /// bytes that route admits and never widens them.
    pub fn proxy_stream_with_policy(&mut self, prefix: &str, backend: &str, policy: ProxyPolicy) {
        let registration = self.streaming_registration(policy);
        self.insert_proxy_routes(prefix, backend, None, registration);
    }

    /// Register a health-checked streaming reverse proxy.
    ///
    /// Behaves like `proxy_stream()` but checks the `healthy` flag before forwarding.
    /// When `healthy` is `false`, returns 503 immediately.
    pub fn proxy_checked_stream(&mut self, prefix: &str, backend: &str, healthy: Arc<AtomicBool>) {
        self.proxy_checked_stream_with_policy(prefix, backend, healthy, ProxyPolicy::default());
    }

    /// Register a health-checked streaming reverse proxy under `policy`.
    ///
    /// [`Router::proxy_stream_with_policy`]'s health-checked form: the frozen
    /// budgets and deadlines are the same, and an unhealthy backend is refused
    /// with 503 before the upstream is reached at all.
    pub fn proxy_checked_stream_with_policy(
        &mut self,
        prefix: &str,
        backend: &str,
        healthy: Arc<AtomicBool>,
        policy: ProxyPolicy,
    ) {
        let registration = self.streaming_registration(policy);
        self.insert_proxy_routes(prefix, backend, Some(healthy), registration);
    }

    /// Freeze one buffered registration's upstream owner on this graph.
    fn buffered_registration(&mut self, policy: ProxyPolicy) -> ProxyRegistration {
        ProxyRegistration::Buffered(self.proxy_clients.frozen(policy))
    }

    /// Freeze one streaming registration's upstream owner on this graph.
    fn streaming_registration(&mut self, policy: ProxyPolicy) -> ProxyRegistration {
        ProxyRegistration::Streaming(
            self.proxy_clients.frozen(policy),
            policy.configured_budgets(),
        )
    }

    fn insert_proxy_routes(
        &mut self,
        prefix: &str,
        backend: &str,
        healthy: Option<Arc<AtomicBool>>,
        registration: ProxyRegistration,
    ) {
        let backend: Arc<str> = backend.into();
        let prefix_owned: Arc<str> = prefix.into();
        let patterns = PrefixPatterns::under(prefix, "proxy_path");
        // A proxy forwards the same way under both patterns, so one builder
        // answers for both: the pair differs in what it matches, not in what it
        // does with the match.
        let forward = || {
            registration.route_handler(
                Arc::clone(&backend),
                Arc::clone(&prefix_owned),
                healthy.as_ref().map(Arc::clone),
            )
        };

        for method in CANONICAL_METHODS {
            self.mount_prefix(&patterns, method, forward(), forward());
        }
    }

    /// Register one method under both patterns a prefix claims.
    ///
    /// The pair is the whole rule, and both prefix-mounted features owe it.
    /// What each pattern answers with is theirs: `beneath` answers everything
    /// under the prefix, and `at_prefix` answers the prefix itself.
    fn mount_prefix(
        &mut self,
        patterns: &PrefixPatterns,
        method: Method,
        beneath: RouteHandler,
        at_prefix: RouteHandler,
    ) {
        self.insert_route(method, &patterns.wildcard, beneath);
        self.insert_route(method, &patterns.exact, at_prefix);
    }

    /// Serve static files from `dir` under the given URL `prefix`.
    ///
    /// Each file is read under the documented eight-MiB default maximum. A file
    /// past it is refused as an internal service failure carrying
    /// [`ByteBoundary::StaticFile`](super::ByteBoundary::StaticFile), because a
    /// served root holding content the service cannot answer with is the
    /// operator's configuration and not the peer's request.
    pub fn static_files(&mut self, prefix: &str, dir: &str) {
        self.mount_static(prefix, dir, Some(DEFAULT_STATIC_FILE_LIMIT));
    }

    /// Serve static files under a maximum of exactly `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidArgument`] naming `max_bytes` when the
    /// stated maximum is zero. The route is not registered, so no request can
    /// reach the filesystem under a maximum nothing accepted.
    pub fn static_files_with_limit(
        &mut self,
        prefix: &str,
        dir: &str,
        max_bytes: usize,
    ) -> Result<(), RuntimeError> {
        self.mount_static(prefix, dir, frozen_static_file_limit(max_bytes)?);
        Ok(())
    }

    /// Serve static files with no maximum at all.
    ///
    /// The explicit opt-out, and the only routed spelling that removes the
    /// ceiling. Every matched file is retained in memory whatever its size, so
    /// this belongs to a root the operator controls. A root anything untrusted
    /// can write to makes the file's author the author of this process's
    /// memory use.
    pub fn static_files_unbounded(&mut self, prefix: &str, dir: &str) {
        self.mount_static(prefix, dir, None);
    }

    /// Mount one static root under both patterns its prefix claims.
    ///
    /// The three public spellings differ only in the maximum they froze, so the
    /// registration itself is stated once: a second copy is a second place the
    /// index-at-prefix rule and the captured tail can drift.
    fn mount_static(&mut self, prefix: &str, dir: &str, limit: Option<usize>) {
        let base_dir: Arc<std::path::Path> = Arc::from(std::path::PathBuf::from(dir));
        let patterns = PrefixPatterns::under(prefix, "filepath");
        self.mount_prefix(
            &patterns,
            Method::Get,
            static_route_handler(Arc::clone(&base_dir), limit, captured_file_path),
            static_route_handler(base_dir, limit, |_| "index.html"),
        );
    }

    fn add<F, Fut, R>(&mut self, method: Method, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        self.insert_route(
            method,
            path,
            RouteHandler::Async(
                Box::new(move |req: &Request| {
                    let fut = handler(req);
                    Box::pin(async move { fut.await.into_response() })
                        as Pin<Box<dyn Future<Output = HandlerOutcome> + Send>>
                }),
                ResponseOrigin::Application,
            ),
        );
    }

    fn add_stream<F, Fut, R>(&mut self, method: Method, path: &str, handler: F)
    where
        F: Fn(&Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoStreamResponse,
    {
        self.insert_route(
            method,
            path,
            RouteHandler::Stream(Arc::new(move |req| {
                let entered = handler(req);
                Box::pin(async move { entered.await.into_stream_response() })
            })),
        );
    }

    /// Freeze routes into an immutable trie under the policy that contains it.
    ///
    /// Policy resolution and its report run once here, so a request only reads
    /// the resolved budgets and ceiling.
    pub(super) fn freeze(
        self,
        envelope: &RouterEnvelope<'_>,
        report: &mut PolicyReport,
    ) -> FrozenRouter {
        let budgets = self
            .budgets
            .located(PolicyLayer::Router)
            .contained_by(envelope.budgets);
        report.budgets(PolicyLayer::Router, &self.budgets, &budgets);
        let configured = self.body_ceiling.configured_value();
        let ceiling = self
            .body_ceiling
            .resolved(envelope.host_ceiling, envelope.cap);
        report.body_limit(PolicyLayer::Router, configured, ceiling);
        let frozen = FrozenRouter {
            root: self.root.freeze(),
            middleware: self.middleware.into_boxed_slice(),
            skip_middleware_for_internal: self.skip_middleware_for_internal,
            mapper: self.mapper,
            body_ceiling: ceiling.value(),
            body_policy: self.body_policy,
            budgets: budgets.values(),
            #[cfg(feature = "grpc")]
            grpc_router: self.grpc_router,
        };
        frozen.report_routes(
            envelope.host,
            RouteReportBase {
                budgets,
                configured,
                ceiling,
            },
            report,
        );
        frozen
    }
}

/// The two patterns one URL prefix registers.
///
/// Every prefix-mounted feature claims both: the prefix itself and everything
/// beneath it. Proxy registration and static-file serving derived the same pair
/// from the same prefix, differing only in the name they capture the tail
/// under, and two copies of the empty-prefix rule are two places `""` can stop
/// meaning the root.
struct PrefixPatterns {
    /// Everything beneath the prefix, captured under the given name.
    wildcard: Box<str>,
    /// The prefix itself. An empty prefix is the root.
    exact: Box<str>,
}

impl PrefixPatterns {
    fn under(prefix: &str, capture: &str) -> Self {
        Self {
            wildcard: format!("{prefix}/*{capture}").into_boxed_str(),
            exact: match prefix.is_empty() {
                true => "/".into(),
                false => prefix.into(),
            },
        }
    }
}

/// Erase one async SSE handler the way every stored handler is erased.
fn async_sse_producer<F, Fut>(handler: F) -> SseProducer
where
    F: Fn(&Request, AsyncSseWriter) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), RuntimeError>> + Send + 'static,
{
    SseProducer::Async(Box::new(move |req: &Request, writer: AsyncSseWriter| {
        Box::pin(handler(req, writer)) as SseFeed
    }))
}

/// The file one static-files pattern serves, named by `select`.
///
/// The bare prefix is a directory request, which is answered with its
/// `index.html`; everything beneath it names its own file through the captured
/// tail. `select` may borrow from the request: the description copies the path
/// and the range fields it reads, so the read holds no borrow of the request.
fn static_route_handler(
    base_dir: Arc<std::path::Path>,
    limit: Option<usize>,
    select: fn(&Request) -> &str,
) -> RouteHandler {
    RouteHandler::Async(
        Box::new(move |req: &Request| {
            let file = super::static_files::static_file(&base_dir, select(req))
                .under(limit)
                .ranges(req);
            Box::pin(file.serve()) as Pin<Box<dyn Future<Output = HandlerOutcome> + Send>>
        }),
        ResponseOrigin::StaticFile,
    )
}

/// The URL path a static wildcard route captured beneath its prefix.
///
/// The route always captures its tail, so an absent capture is the empty path,
/// which names the root directory and answers 404.
fn captured_file_path(req: &Request) -> &str {
    req.param("filepath").unwrap_or_default()
}

/// How one registered proxy route carries its answer back.
///
/// Both kinds carry the upstream owner their policy froze; they differ in what
/// they do with the answer. Stated as the two kinds rather than as a flag, so a
/// registration that collects an answer and one that streams it are told apart
/// by the type the caller built.
enum ProxyRegistration {
    /// Buffered, under the maximum this route's owner froze.
    Buffered(Arc<ProxyUpstream>),
    /// Streamed to the peer with backpressure, under the transfer budgets this
    /// registration configured. They stay with the registration because an
    /// upstream owner is shared by every registration with equal bounds.
    Streaming(Arc<ProxyUpstream>, RouteBudgets),
}

impl ProxyRegistration {
    /// The route this registration mounts under one pattern.
    fn route_handler(
        &self,
        backend: Arc<str>,
        prefix: Arc<str>,
        healthy: Option<Arc<AtomicBool>>,
    ) -> RouteHandler {
        match self {
            Self::Buffered(upstream) => RouteHandler::Proxy {
                backend,
                prefix,
                healthy,
                upstream: Arc::clone(upstream),
            },
            Self::Streaming(upstream, budgets) => RouteHandler::ProxyStream {
                backend,
                prefix,
                healthy,
                upstream: Arc::clone(upstream),
                budgets: *budgets,
            },
        }
    }
}

/// The upstream owner each of one router's proxy registrations froze.
///
/// A test seam, not API, on the same footing as the frozen-ceiling accessors:
/// the value is the identity of the owner itself, which is what tells a shared
/// owner from a second one holding equal configuration.
#[doc(hidden)]
pub fn frozen_proxy_client_identities(router: &Router) -> Box<[usize]> {
    router.proxy_clients.identities()
}

#[cfg(feature = "ws")]
impl Router {
    /// Register a direct route under its own transport policy.
    pub fn ws_with_policy<F, Fut>(&mut self, path: &str, policy: WsPolicy, handler: F)
    where
        F: Fn(&Request, WsConn) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), RuntimeError>> + Send + 'static,
    {
        self.insert_direct_ws(path, handler, policy, false);
    }

    /// Register a managed direct route. Capacity and the 16 KiB handshake
    /// snapshot limit are checked before upgrade. Unset limits default to 1,024
    /// sessions and 64 KiB per message. After upgrade only an
    /// explicit `Ok(true)` allows message dispatch. To deny the HTTP upgrade
    /// itself, use the route's middleware gate.
    ///
    /// Message callbacks run one at a time. Each reply capability expires on
    /// return, cancellation or timeout. The departure callback gets no reply
    /// capability and shares the bridge's remaining shutdown budget.
    pub fn ws_session<A, AF, M, MF, L, LF>(
        &mut self,
        path: &str,
        policy: WsPolicy,
        authorize: A,
        message: M,
        leave: L,
    ) where
        A: Fn(WsSession) -> AF + Send + Sync + 'static,
        AF: Future<Output = Result<bool, RuntimeError>> + Send + 'static,
        M: Fn(WsInvocation, WsMessage) -> MF + Send + Sync + 'static,
        MF: Future<Output = Result<(), RuntimeError>> + Send + 'static,
        L: Fn(WsSession, WsCloseCause) -> LF + Send + Sync + 'static,
        LF: Future<Output = ()> + Send + 'static,
    {
        let hooks = Arc::new((authorize, message, leave));
        self.insert_direct_ws(
            path,
            move |req, conn| super::websocket::serve_session(req, conn, Arc::clone(&hooks)),
            policy.managed(),
            true,
        );
    }
}
