//! Opinionated async Rust for IO-bound services on top of Tokio.
//!
//! Camber is for the common case: HTTP services, background jobs, proxying,
//! and runtime-scoped work where you want Tokio underneath without building
//! your whole application around Tower, extractors, or a custom runtime setup.
//!
//! # Start Here
//!
//! The normal entrypoint is [`http::serve`]:
//!
//! ```rust,no_run
//! use camber::RuntimeError;
//! use camber::http::{self, Response, Router};
//!
//! fn main() -> Result<(), RuntimeError> {
//!     let mut router = Router::new();
//!     router.get("/hello", |_req| async {
//!         Response::text(200, "Hello, world!")
//!     });
//!     http::serve("0.0.0.0:8080", router)
//! }
//! ```
//!
//! Use [`runtime::builder`] when you need runtime configuration around that
//! service, such as worker counts, shutdown timeouts, connection limits, or
//! registered resources:
//!
//! ```rust,no_run
//! use camber::{RuntimeError, runtime};
//! use std::time::Duration;
//!
//! fn main() -> Result<(), RuntimeError> {
//!     runtime::builder()
//!         .worker_threads(8)
//!         .shutdown_timeout(Duration::from_secs(10))
//!         .run(|| Ok::<(), RuntimeError>(()))?
//! }
//! ```
//!
//! # Core Model
//!
//! Camber keeps the public model small:
//!
//! - [`http::Router`] registers handlers and middleware
//! - [`http::Request`] provides string-based access to params, query, headers,
//!   cookies, and body
//! - [`http::Response`] builds owned HTTP responses
//! - [`spawn`] and [`spawn_async`] run structured background work, and
//!   [`spawn_local`] runs `!Send` work on a [`runtime::local`] runtime
//! - [`Resource`] integrates long-lived dependencies into startup, health
//!   checks, and shutdown
//!
//! Handlers are async closures over `&Request`:
//!
//! ```rust
//! use camber::http::{Request, Response, Router};
//!
//! let mut router = Router::new();
//! router.get("/users/:id", |req: &Request| {
//!     let user_id = match req.param("id") {
//!         Some(id) => id.to_owned(),
//!         None => String::new(),
//!     };
//!     async move {
//!         Response::text(200, &user_id)
//!     }
//! });
//! ```
//!
//! If you need request data after an `.await`, copy owned data out before the
//! `async move`. The returned future must be `Send + 'static`.
//!
//! # Main Modules
//!
//! - [`http`]: servers, router, requests, responses, middleware, client, SSE,
//!   and proxying
//! - [`runtime`]: runtime configuration, shutdown, and lifecycle entrypoints
//! - [`task`]: structured task spawning, cancellation, and shutdown waiting
//! - [`channel`]: bounded sync channels and async MPSC channels
//! - [`resource`]: resource lifecycle integration
//! - [`schedule`]: interval and cron-style scheduled work
//! - [`net`]: low-level listeners, TCP, UDP, and forwarding
//! - [`tls`]: certificate loading, TLS config, and client connections
//! - [`logging`]: tracing subscriber setup helpers
//! - [`config`]: TOML config loading and shared TLS config types
//!
//! # Error Model
//!
//! Camber uses [`RuntimeError`] at the runtime boundary. Most top-level APIs
//! return `Result<_, RuntimeError>`, so library code can use normal `?`
//! propagation without mapping between framework-specific error types.
//!
//! # Feature Flags
//!
//! Optional capabilities are feature-gated:
//!
//! - `ws`: WebSocket routes
//! - `grpc`: native tonic services in the unary, client-streaming,
//!   server-streaming, and bidirectional forms
//! - `otel`: OpenTelemetry tracing and export
//! - `acme`: automatic TLS via ACME
//! - `dns01`: ACME DNS-01 through the built-in Cloudflare provider or a
//!   custom `DnsProvider`
//! - `nats`: async Core NATS connections, with opt-in publishing
//!   acknowledged by an existing JetStream stream
//! - `sqs`: async Amazon SQS clients for Standard queues; no FIFO
//!
//! NATS connections, SQS clients, and DNS-01 orders belong to the runtime
//! that admitted them. Their unread failures stay in a bounded runtime report.
//! `docs/reference/integrations.md` in the repository states what each
//! operation's success means.
//!
//! # Choosing Camber
//!
//! Camber is a good fit when:
//!
//! - your service is IO-bound
//! - you want explicit request and response handling
//! - you want Tokio underneath but not Tokio ceremony everywhere
//! - you prefer a small built-in surface over assembling many crates up front
//!
//! If you need fine-grained executor control, Tower-heavy composition, or a
//! lower-level transport stack, use Tokio and its surrounding ecosystem
//! directly.
//!
// Lets a self-contained source file name public items as `camber::…` both
// here and where a focused test includes it by path.
extern crate self as camber;

#[cfg(all(feature = "jemalloc", feature = "mimalloc"))]
compile_error!("Features \"jemalloc\" and \"mimalloc\" are mutually exclusive. Enable only one.");

#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc_crate::MiMalloc = mimalloc_crate::MiMalloc;

#[cfg(feature = "acme")]
/// Automatic TLS via ACME.
pub mod acme;
/// Sync and async channel primitives.
pub mod channel;
/// Circuit breaker wrapper for managed resources.
pub mod circuit_breaker;
/// Shared config parsing and TLS config types.
pub mod config;
#[cfg(feature = "dns01")]
/// ACME DNS-01 support for automatic TLS.
pub mod dns01;
/// Common runtime error type.
pub mod error;
pub mod http;
pub(crate) mod integration_lifecycle;
pub(crate) mod lifecycle;
/// Tracing subscriber setup helpers.
pub mod logging;
#[cfg(any(feature = "nats", feature = "sqs"))]
/// Async message queue integrations: NATS and Amazon SQS Standard queues.
pub mod mq;
/// Low-level networking APIs.
pub mod net;
pub(crate) mod prng;
/// Resource lifecycle integration.
pub mod resource;
pub(crate) mod resource_lifecycle;
/// Runtime configuration and shutdown control.
pub mod runtime;
pub(crate) mod runtime_state;
/// Runtime-instance scheduling support for external integration tests.
#[doc(hidden)]
pub mod runtime_test_support;
/// Interval and cron-style scheduling.
pub mod schedule;
/// Secret loading helpers.
pub mod secret;
mod select;
/// OS signal helpers.
pub mod signals;
/// Structured task spawning and coordination.
pub mod task;
/// Timeout helpers.
pub mod time;
/// TLS certificate and connection helpers.
pub mod tls;
mod turn;

#[cfg(feature = "acme")]
pub use acme::AcmeConfig;
pub use camber_macros::test;
pub use error::{
    CleanupItem, IntegrationError, IntegrationFailure, IntegrationKind, IntegrationOperation,
    Retryability, RuntimeError,
};
pub use lifecycle::{
    LifecycleFailure, LifecycleFailureKind, LifecycleFailures, LifecycleParticipant,
    LifecyclePhase, ResourceBudget, ResourceFailure, ResourceFailureKind, ResourcePhase,
};
pub use resource::Resource;
pub use runtime::RuntimeBuilder;
pub use runtime::on_cancel;
pub use task::{
    AsyncJoinHandle, JoinHandle, on_shutdown, race, race_all, spawn, spawn_async, spawn_local,
};
pub use time::timeout;
pub use tls::CertStore;
pub use tracing;
pub use turn::{Turn, TurnGuard, TurnRefused};

/// Internal re-exports. Not part of the public API.
///
/// The module has two jobs. It re-exports `crossbeam_channel` for macro
/// hygiene, so `select!` needs no direct dependency in the user's crate. It
/// also re-exports exact production decisions and controlled edge inputs for
/// tests.
#[doc(hidden)]
pub mod __private;
