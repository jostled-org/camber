# HTTP Reference

Camber's HTTP API centers on `Router`, `Request`, `Response`, and the `http::*` serve functions.

## Router

Create a router with `Router::new()`, then register routes by HTTP method:

```rust
use camber::http::{self, Request, Response, Router};

let mut router = Router::new();
router.get("/hello", |_req: &Request| async { Response::text(200, "ok") });
router.post("/users", create_user);
router.put("/users/:id", update_user);
router.delete("/users/:id", delete_user);
```

Supported registration methods include:

- `get`, `post`, `put`, `patch`, `delete`, `head`, `options`
- `get_stream`
- `get_sse` and `get_sse_with_budget`
- `get_sse_async`, `post_sse`, and their `_with_budget` forms
- `ws` with the `ws` feature
- `proxy`, `proxy_stream`, and health-checked variants
- `static_files`, `static_files_with_limit`, and `static_files_unbounded`

### Route Patterns

A pattern is a list of segments separated by `/`:

| Segment | Matches | Read with |
| --- | --- | --- |
| `users` | exactly that segment | — |
| `:id` | one segment | `req.param("id")` |
| `*path` | the rest of the path, slashes included | `req.param("path")` |

At each position the router tries a static segment first, then a parameter, then a
wildcard, and falls back to the next when a branch cannot finish the match. A
wildcard captures everything after it, so it must be the last segment. A pattern
with a segment after its wildcard, such as `/files/*path/meta`, is refused when the
server starts: every serve terminal returns `RuntimeError::InvalidArgument` naming
the pattern, and `serve` returns it before it binds its address. This includes a
`proxy` or `static_files` prefix that holds a wildcard, because the router mounts a
wildcard beneath every prefix.

### Request Body Admission

`Router::max_request_body` and `HostRouter::max_request_body` set a ceiling in
bytes. The default is eight MiB and the default hard cap is 256 MiB. A child that
configures no ceiling inherits the host's. If the host and the child both configure
one, the narrower applies. If only the child configures one, the child's applies: the
host's eight MiB default never narrows it.

`ServerPolicy::request_body_hard_cap(bytes)?` selects a nonzero finite cap. An
explicit server cap replaces the runtime's default cap, and an explicit runtime cap
contains it. The cap always contains host and router ceilings, even at its default.
To admit requests above 256 MiB, raise the cap and a router ceiling. Raising the cap
alone leaves the default request limit at eight MiB. A router ceiling above the cap
resolves to the cap, and startup reports a diagnostic that names the cap. A router
ceiling of zero still admits empty bodies only.

The startup report exposes `server().request_body_hard_cap()` and each route's
`configured_request_body_limit()` and `request_body_limit()`. The effective
limit includes tied limiting sources. Bodyless registrations return `None` for
the effective body limit; admission callbacks can narrow it for each request.

`Router::body_admission` decides each body-consuming request — buffered routes
and streaming proxy and multipart routes alike — before Camber polls a single payload frame:

```rust
use camber::RuntimeError;
use camber::http::{BodyAdmission, BodyAdmissionContext, RequestBodyMode, Router};

let router = Router::new()
    .max_request_body(64 * 1024)
    .body_admission(|context: &BodyAdmissionContext<'_>| {
        match (context.mode(), context.declared_length()) {
            (RequestBodyMode::Buffered, Some(declared)) if declared > 4096 => {
                Err(RuntimeError::InvalidArgument("upload too large for this tenant".into()))
            }
            _ => Ok(BodyAdmission::new(4096)),
        }
    });
```

The policy is synchronous. `BodyAdmissionContext` is a borrowed view of what the
request head established: `request_id`, `method`, `raw_path`, `route`, `mode`,
`declared_length`, and `header`. `header` follows `Request::header` exactly —
case-insensitive, first value, `None` for an absent or non-UTF-8 value. Nothing
it lends out escapes the call, and it exposes no body.

`BodyAdmission::new(max_bytes)` admits under a selected maximum.
`BodyAdmission::with_permit(max_bytes, permit)` also hands Camber a value to
hold; Camber drops it exactly once on every terminal path — completion,
refusal, disconnect, or cancellation alike — at the release point the route's
mode names. A buffered route releases the permit when the request holding it is
released. A streaming proxy route releases it when the upload ends, drained or
stopped or refused, which is before the upstream answers and before the response
finishes streaming. The selected maximum can only narrow the configured
ceilings, never raise them.

A buffered handler can return its place before the request ends. Call
`req.take_body()` and drop the returned `AdmittedBody`, or call `into_bytes()` on
it to keep the bytes. The take works once. Request end then releases nothing a
second time. See [Taking the body](#taking-the-body).

Returning `Err` refuses the request as `BodyAdmission` — `503` by default, with
the error kept as a private diagnostic no mapper or peer sees. A panic is a
different category: `InternalService`, answered with the fixed redacted `500`.
Neither reads a body byte or reaches the handler, and neither re-enters the
policy.

Routes that consume no body never reach the policy: WebSocket upgrades on a
direct or proxied route, blocking SSE (`get_sse` and `get_sse_with_budget`),
gRPC, internal routes, and routing terminals. They acquire no body permit and
read no payload byte through body admission. Async SSE routes (`get_sse_async`,
`post_sse`, and their `_with_budget` forms) collect their body under the
buffered admission limit, so the policy decides them in `Buffered` mode.

#### Route Modes

`RequestBodyMode::Buffered` is a route whose payload is read into the owned
`Request` before the handler runs. `RequestBodyMode::Streaming` covers streaming
proxy and multipart routes. A proxy forwards payload frames upstream; a
multipart session feeds its bounded parser. Both modes use the same effective
request limit.

#### Effective Limit Precedence

A request may retain or forward the narrowest applicable bound:

| Source | Effect |
|---|---|
| Runtime/server `request_body_hard_cap` | Always contains every ceiling; defaults to 256 MiB |
| `HostRouter::max_request_body` | Contains a child that configures a ceiling; a child that configures none inherits it |
| `Router::max_request_body` | Applies when set; the narrower of host and router applies when both are set |
| A proxy registration's upload maximum | Narrows its request payload further |
| `BodyAdmission::max_bytes` | Narrows the request the policy just admitted |

A resolved child router uses its own policy and its own ceiling. A default
ceiling never narrows an explicit one, and nothing raises a limit past the cap.

#### Framing and Declared Length

A declaration above the effective limit is refused as `BodyLimit` before the
first payload poll, even when the peer withholds the body. Declarations are
compared at their own `u64` width, so a length no machine could hold is never
narrowed into a small admitted number. A body with no usable declaration —
chunked, or an HTTP/2 stream that stated no size — stops at the first frame that
would cross the limit; that frame is neither retained by a buffered `Request` nor
forwarded to an upstream. Framing Hyper itself refuses never reaches Camber, so
it raises no policy call, request identity, or mapped rejection.

#### Mapper and Transport Disposition

`BodyLimit`, `BodyAdmission`, `BodyUnreadable`, `BodyTimeout`, and `MalformedBody`
are answered by the mapper the same route classification selected, under the same
request identity, and each is mapped at most once.

Every refusal that leaves payload unread ends an HTTP/1 connection: the response
carries `Connection: close`, because the next request would otherwise be framed
out of bytes nobody read. The same applies when a streaming proxy's upstream
answers before the upload finishes — the upload is stopped, and the answer goes
out over a closing connection. On HTTP/2 nothing is closed but the refused
stream; the connection carries later streams normally.

## Requests

`Request` exposes string-based accessors:

- `req.method()`
- `req.path()`
- `req.param("id")`
- `req.query("key")`
- `req.query_all("tag")`
- `req.query_pairs()`
- `req.raw_query()`
- `req.header("host")`
- `req.peer_certificates()` — the immediate TLS peer's certificate chain, when available
- `req.cookie("session")`
- `req.body()`
- `req.body_bytes()` — borrow the buffered bytes
- `req.body_shared()` — share the buffered bytes without copying their payload
- `req.take_body()` — take the buffered bytes and their admission place, once
- `req.json::<T>()`
- `req.multipart()`
- `req.request_id()` — the identity Camber minted for this request, not the `X-Request-Id` header the peer sent
- `req.on_disconnect()` — see [Observing Disconnect](#observing-disconnect)

### Client certificate identity

Configure the server's `rustls::ServerConfig` with a client certificate
verifier and pass it to `ServerBuilder::tls`. Both `Request` and
`BodyAdmissionContext` expose `peer_certificates()`. With X.509, the first
certificate is the leaf. The chain has Rustls ordering and shares one backing
allocation across HTTP/1.1 requests and concurrent HTTP/2 streams.

```rust
fn peer_id(request: &camber::http::Request) -> Option<[u8; 32]> {
    request.peer_certificates()?.first().map(camber::tls::certificate_sha256)
}
```

Use the same lookup in a body admission policy to reject a revoked identity
before reading the upload. Recheck permissions for each request. Cleartext,
Unix sockets, synthetic requests and connections without peer certificates
return `None`. A forwarded certificate header cannot supply this identity.
Behind a TLS terminator, the immediate peer is the terminator.

Stream handlers receive the same view. For a WebSocket, refuse unauthorized
upgrades in the middleware gate before the HTTP 101 response. In the direct
callback factory, compute an owned identifier such as `peer_id(request)` and
move it into the future. Camber drops the upgrade request before polling the
future. The application decides when to recheck permissions. On a
[managed route](#route-capacity-and-session-control), use
`WsSession::peer_sha256()` to read the fingerprint and `WsSession::revoke()`
to end an open session.

### Query Views

`query` and `query_all` look values up by decoded key. `query_pairs` iterates every decoded pair in wire order. `raw_query` returns the query exactly as the peer sent it, without the leading `?`.

```rust
router.get("/search", |req| {
    // For "/search?q=a%2Bb&tag=x&tag=y":
    let raw = req.raw_query().unwrap_or("").to_owned();  // "q=a%2Bb&tag=x&tag=y"
    let keys = req                                        // "q,tag,tag"
        .query_pairs()
        .map(|(key, _)| key)
        .collect::<Vec<_>>()
        .join(",");
    async move { Response::text(200, &format!("{raw}|{keys}")) }
});
```

Raw and decoded answer different questions:

| Target | `raw_query()` | `query_pairs()` |
|---|---|---|
| `/items` | `None` | empty |
| `/items?` | `Some("")` | empty |
| `/items?a=1&a=2` | `Some("a=1&a=2")` | `("a", "1")`, `("a", "2")` |
| `/items?=blank&bare&x=` | `Some("=blank&bare&x=")` | `("", "blank")`, `("bare", "")`, `("x", "")` |
| `/items?a=1%262` | `Some("a=1%262")` | `("a", "1&2")` |

Pairs split before they decode, so `%26` and `%3D` cannot open a new pair or key boundary. An empty segment — from an empty query, or from a leading, consecutive, or trailing `&` — yields no pair.

Decoding is permissive and never fails:

- A valid `%HH` escape decodes one byte. Hexadecimal digits are case-insensitive.
- `+` and `%20` both decode to a space. `%2B` decodes to a literal plus.
- A malformed or incomplete escape stays literal text. The pair survives.
- Invalid UTF-8 becomes the Unicode replacement character.

Use `raw_query` when you must distinguish malformed escapes, validate UTF-8 strictly, or sign the request. It gives you the representation the URI parser accepted, and you apply your own policy to it.

An empty lookup name is absent from `query` and `query_all` even though `query_pairs` exposes blank keys. Form fields keep their own rule: `form` never sees a blank field name.

The URI owns the raw query, so `raw_query` borrows it and allocates nothing. The first call to `query`, `query_all`, or `query_pairs` decodes the whole query once into a cache the request owns. Every later call borrows from that one sequence.

### Handler Ownership Rule

Handlers receive `&Request`, but the future returned by the handler must be `Send + 'static`.

Capture owned request data before entering `async move`. Use `body_shared()` to share the body instead of copying its payload.

```rust
router.get("/users/:id", |req| {
    let user_id = req.param("id").unwrap_or("").to_owned();
    async move {
        let user = load_user(&user_id).await?;
        Response::json(200, &user)
    }
});
```

If you only need request data before `.await`, reading directly from `req` is fine.

Move a shared body into blocking work when parsing or processing would occupy a runtime worker:

```rust
use camber::http::{Request, Response, Router};

let mut router = Router::new();
router.post("/checksum", |req: &Request| {
    let body = req.body_shared();
    let request_id = req.request_id();
    async move {
        let checksum = camber::spawn(move || {
            body.iter().map(|byte| u64::from(*byte)).sum::<u64>()
        }).await?;
        camber::tracing::debug!(?request_id, checksum, "body processed");
        Response::json(200, &checksum)
    }
});
```

The shared bytes remain valid after the request is released. They retain neither its
body-admission permit nor its disconnect owner. Buffered admission still releases its
permit when the request ends. Retaining a body does not delay `on_disconnect()`.
Applications must budget payloads retained beyond request completion separately.
Dropping the handler's wait does not stop blocking work already admitted to the runtime.

### Taking the body

`req.take_body()` moves the buffered bytes and the request's admission permit into
one owned `AdmittedBody`. Use it when a handler has parsed its body and then does
slow work: waiting for a turn, a long computation, or collecting a reply.

```rust,no_run
use camber::http::{Request, Response, Router};

let mut router = Router::new();
router.post("/import", |req: &Request| {
    let body = req.take_body();
    async move {
        let rows = match body {
            Some(body) => camber::spawn(move || body.split(|byte| *byte == b'\n').count()).await?,
            None => 0,
        };
        Response::json(200, &rows)
    }
});
```

These rules apply:

- The first call returns `Some`, also for an empty body. Later calls return `None`.
- A request with no buffered body returns `None`. Camber builds such a request
  from the head alone: for a route that reads no body (streaming proxy and
  streaming multipart routes, WebSocket upgrades, and GET SSE routes), for a
  routing refusal such as `404` or `405`, and for the middleware gate of a gRPC or
  streaming proxy route.
- Dropping the `AdmittedBody` returns the place. The closure above holds it until
  the blocking work ends.
- `AdmittedBody::into_bytes()` returns the place at once and keeps the bytes.
  Budget those bytes as you budget a `body_shared()` handle.
- Request end after a take releases nothing a second time. `on_disconnect()` is
  unchanged.

Returning the place and freeing the memory are separate events. The place returns
when the `AdmittedBody` drops or `into_bytes()` runs. The memory is freed when no
reference to the bytes is left. `body()`, `body_bytes()`, and `body_shared()` keep
returning the taken bytes until the handler or middleware chain that took them
returns its future. Camber then drops the request's own reference. Every
`body_shared()` handle and every `req.multipart()` part shares the same allocation,
so each one taken earlier keeps the bytes alive after the place returns.

### Observing Disconnect

`req.on_disconnect()` returns a `DisconnectSignal` for that one response. Awaiting `cancelled()` resolves exactly once, to a `DisconnectCause`:

| Cause | Meaning |
|---|---|
| `Completed` | the response body finished being produced |
| `ServerShutdown` | the server or runtime began shutting down |
| `PeerDisconnect` | the peer closed the connection, or the transport failed |
| `StreamReset` | this request ended early while its connection stayed live |

The signal is `Send + Sync + Clone`, and every clone resolves to the same cause. The first transition wins, and when more than one condition applies the causes resolve in the order above. `Completed` is set eagerly, before the drop that resolves the other three, so it outranks them; among the drop-resolved rows a shutdown that races a peer close reports `ServerShutdown`, and `StreamReset` is the residual — the connection is live, nothing is shutting down, and no completion was recorded. An HTTP/2 `RST_STREAM` is its canonical source, but any request that ends without producing its response over a live connection lands there on either protocol version. A panicking handler is one of those requests; see [Handler panics](#handler-panics).

**`PeerDisconnect` cannot tell a half-close from a full one.** Read EOF is what marks the connection terminating, and a client that sends its request and then calls `shutdown(WR)` produces exactly that EOF while it waits for the answer. A completed response wins the table, so this reaches one case: a handler still producing its response observes `PeerDisconnect` while a live client is still waiting for it. The transport offers no clean way to separate the two, so this is a limit of the signal rather than a case it discriminates.

**`Completed` means produced, not delivered.** It fires when Camber has handed the whole response body to Hyper, which is what an in-flight producer needs to know: it can release subprocesses, cursors, permits, and temp files. Hyper exposes frame production, not transport delivery, so "the last byte reached the client" is not observable and is not what this reports.

A response that hands its transport on rather than writing a body still completes at that handoff. A WebSocket upgrade resolves `Completed` when the `101` is committed — the point where the WebSocket subsystem takes over and the HTTP response is over; the upgraded peer's lifetime is the WebSocket close contract, not this signal. Building the `101` is not that point: an upgrade held short of its handoff has not resolved there, and one the server refuses never reaches the handoff at all. A refused upgrade falls back to its own response body, which is an ordinary one — `400` or `426` from handshake validation, `403` for a rejected Origin, `502`, `504`, or `408` for a proxied upgrade whose backend negotiation failed (see [Proxied WebSocket upgrades](#proxied-websocket-upgrades)), and on an owned server `503` when the supervisor rejects the registration or `500` when it is unavailable — so it resolves `Completed` when that body is produced. A peer that abandons the handshake before the `101` resolves `PeerDisconnect`. A gRPC request resolves `Completed` when Camber's own body around tonic's answer has produced tonic's last frame and its trailers; see [gRPC handoff](#grpc-handoff).

**Hold the signal somewhere that outlives the handler.** Camber's per-request future is dropped when the peer goes away — that drop is the observation — so a handler awaiting its own signal is cancelled instead of woken. Clone the signal into the task that owns the resource:

```rust
router.get("/report", |req| {
    let disconnect = req.on_disconnect();
    async move {
        camber::spawn_async(async move {
            // Runs whether the response completed or the peer went away.
            let cause = disconnect.cancelled().await;
            release_report_resources(cause);
        });
        Response::text(200, "report queued")
    }
});
```

**The cleanup task needs a Camber runtime context.** `spawn_async` admits its future to the owning runtime's root scope.
Server terminals capture that runtime when called. They carry its context through connections and HTTP/2 stream tasks, including polls after `.await`.
Both HTTP/1.1 and HTTP/2 handlers can use `spawn` and `spawn_async` under the same admission rules.

`serve_background*` and `serve_async*` capture the ambient context when the supervisor is built.
This happens before either terminal returns its handle or future.
Moving the future to another executor does not change its owner. A server created on bare Tokio retains no Camber runtime authority.
`serve_listener` requires an existing Camber runtime, while `serve` establishes one.

Dropping a handler or its result waiter does not remove an admitted child from the runtime's scope.
The scope still owns that child until it completes or the normal runtime shutdown process settles it.

With no context `spawn_async` refuses with `RuntimeError::NoRuntime`, drops the cleanup future unrun, and reports the refusal only on the returned handle. The example above discards that handle, so on those paths it cleans up nothing and says nothing.

**A closed scope refuses it too.** Closure return from `runtime::run` closes root-scope admission, but it is not a shutdown request, so an owned server keeps serving until one arrives. In that window `spawn_async` refuses with `RuntimeError::ScopeClosed` and drops the cleanup future unrun, exactly as `NoRuntime` does. If requests can still arrive after the closure returns, read the handle, or own the cleanup task outside the scope.

Where a refusal is possible, hand the signal to a task the application owns — a `tokio::spawn` the application joins, or a channel into a worker it already runs — or start the server inside a Camber runtime that is still open and keep the pattern above. Awaiting the signal inside the handler is not an alternative: the guard that resolves it is held across the handler, so nothing can resolve while the handler is still running.

A request built with `Request::builder()` has no transport, so its signal never resolves.

## Responses

Construct responses explicitly:

```rust
Response::text(200, "hello")?
Response::json(200, &value)?
Response::empty(204)?
Response::bytes(200, bytes)?
```

All constructors return `Result<Response, RuntimeError>`.

`IntoResponse` is implemented for:

- `Response`
- `Result<Response, RuntimeError>`

That lets handlers return either directly. The conversion is fallible: it carries a handler error to the router's rejection boundary instead of turning it into a response on the spot. See [Error Handling](error.md#handler-behavior) for the answers that boundary gives.

### Handler panics

A panic is not a handler error. No rejection boundary or mapper sees it, and the
peer gets no response. Camber catches the unwind around the request's middleware
and handler, and records it as one ERROR event, `HTTP handler panicked`, with the
panic payload. The request's `on_disconnect()` signal resolves `StreamReset`.

The panic ends only that request's transport. On HTTP/1, Camber closes the
connection. On HTTP/2, Camber resets the stream, and the connection carries its
other streams. The server is not stopped: it keeps accepting connections, and the
panic does not become its result.

## Rejections

Camber answers its own HTTP refusals through one boundary. A routing miss, a body
limit, a parser failure, a handler error, a handshake refusal, and a proxy failure all
become one typed value before they become a response. `Router::rejection_mapper` and
`HostRouter::rejection_mapper` replace the answer that value produces.

```rust
use camber::http::{Rejection, RejectionContext, Response, Router};

let router = Router::new().rejection_mapper(|rejection: &Rejection, context: &RejectionContext| {
    Response::json(
        rejection.status(),
        &serde_json::json!({
            "error": rejection.message(),
            "request_id": context.request_id().as_str(),
        }),
    )
});
```

The mapper is synchronous. It runs at failure and shutdown boundaries, where awaiting
application work would start a second cancellable lifecycle.

### Categories

`RejectionKind` names the producer that found the failure. Two categories a mapper
answers with the same status stay distinct.

| Kind | Default status | Default body | Raised by |
|---|---|---|---|
| `Routing` | `404`, `400` for an unusable `Host`, or `414` for a target nested too deep | `not found`, `invalid host header`, `URI path too deep` | No host or route claims the target, or the path nests past the segment limit the router matches |
| `MethodSelection` | `405` | `method not allowed` | A route claims the path, not the method |
| `BodyLimit` | `413` | `request body too large` | The body exceeds the effective limit, or a streaming multipart field exceeds `max_field_bytes` |
| `BodyAdmission` | `503` | `service unavailable` | A route's body-admission policy declined the work |
| `TurnAdmission` | `503` | `service unavailable` | A queued service turn was cancelled, expired, or closed |
| `BodyUnreadable` | `400` | `request body could not be read` | The body stopped arriving for a reason that is not the limit |
| `BodyTimeout` | `408` | `request body timed out` | The body left a longer quiet interval between data frames than the effective `RequestBudget` allows |
| `RequestTimeout` | `408` | `request timed out` | The admitted request outlived its `RequestBudget` total before a response head committed |
| `MalformedBody` | `400` | `malformed request body` | `Request::json` could not parse the body, or the request framed its body under a transfer coding Camber does not undo |
| `Multipart` | `400` | `invalid multipart body` | `Request::multipart` could not parse the body, or a `Router::multipart` session hit a grammar, count, header, boundary, nesting, buffer, truncation, or abandonment failure |
| `InvalidHeader` | `500` | `internal server error` | A response cannot be put on the wire |
| `Application` | `400` | the message the handler declared safe | A handler returned `RuntimeError::BadRequest` |
| `Middleware` | `400` or `500` | the declared message, or fixed text | A middleware frame failed |
| `WebSocketHandshake` | `400`, `403`, `426`, `431`, or `503` | fixed handshake text | A handshake failed before `101` |
| `Proxy` | `502`, `503`, or `504` | `bad gateway`, `service unavailable`, `gateway timeout` | A proxied request failed before an upstream head |
| `InternalService` | `500` or `503` | `internal server error`, `service unavailable` | Camber could not complete the request |

A mid-body transport failure or a peer reset is not an admission refusal: it is
`BodyUnreadable`.

### Waiting for a service turn

Share a `Turn` across handlers when a resource can serve only a fixed number of
operations at once. Pass `camber::on_shutdown()` as the cancellation future, so a
queued request stops waiting when the runtime starts shutdown:

```rust,no_run
use camber::Turn;
use camber::http::{Response, Router};
use std::time::{Duration, Instant};

let turn = Turn::new();
let mut router = Router::new();
router.post("/sort", move |req| {
    let values = req.json::<Vec<u64>>();
    // Parsed: return the body's admission place before waiting for a turn.
    drop(req.take_body());
    let turn = turn.clone();
    async move {
        let mut values = values?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let guard = turn.acquire_until(Some(deadline), camber::on_shutdown()).await?;
        let sorted = camber::spawn(move || {
            values.sort_unstable();
            drop(guard);
            values
        }).await?;
        Response::json(200, &sorted)
    }
});
```

Serve this router inside a Camber runtime so the blocking closure can join its
task scope. The handler takes and drops its body before it queues, so a queued
request does not hold a body-admission place. The closure owns the guard until
sorting ends, even if the request or its result waiter disappears. Cancellation
of a queued request removes its queue entry. It does not stop work that already
owns a guard.

`Turn` does not subscribe to request or runtime cancellation itself. When the
peer disconnects, Camber drops the handler future. The dropped acquisition
removes its queue entry at once, so a handler needs no disconnect branch.
A handler's own `req.on_disconnect()` signal cannot wake that handler, as
[Observing Disconnect](#observing-disconnect) explains. Pass that signal as the
cancellation future only in a task that outlives the handler.

Before response commitment, `RuntimeError::Turn(TurnRefused::Deadline)`,
`Cancelled`, and `Closed` map to `RejectionKind::TurnAdmission` with status `503`
and fixed text, `service unavailable`. Camber adds no `Retry-After` estimate.
`Rejection::turn_refusal()` names the cause. A rejection mapper can answer an
expired deadline with `429` and a retry delay that the application knows, and
keep `503` for closure and cancellation:

```rust
use camber::TurnRefused;
use camber::http::{Rejection, RejectionContext, Response, Router};

let router = Router::new().rejection_mapper(|rejection: &Rejection, _: &RejectionContext| {
    match rejection.turn_refusal() {
        Some(TurnRefused::Deadline) => Response::text(429, "queue full")
            .map(|response| response.with_header("Retry-After", "2")),
        Some(TurnRefused::Cancelled | TurnRefused::Closed) | None => {
            Response::text(rejection.status(), rejection.message())
        }
    }
});
```

A handler can also answer one cause itself. Match the error before it reaches the
rejection boundary:

```rust
use camber::{RuntimeError, Turn, TurnRefused};
use camber::http::{Response, Router};
use std::time::{Duration, Instant};

let turn = Turn::new();
let mut router = Router::new();
router.get("/report", move |_req| {
    let turn = turn.clone();
    async move {
        let deadline = Instant::now() + Duration::from_secs(5);
        match turn.acquire_until(Some(deadline), camber::on_shutdown()).await {
            Ok(guard) => {
                drop(guard);
                Response::text(200, "report ready")
            }
            Err(RuntimeError::Turn(TurnRefused::Deadline)) => Response::text(429, "queue full")
                .map(|response| response.with_header("Retry-After", "2")),
            Err(other) => Err(other),
        }
    }
});
```

The enclosing request deadline still applies while the handler waits.

For FIFO ordering, queue counts, and closure, see
[Fair Service Turns](tasks-and-channels.md#fair-service-turns).

### Inspecting effective policies

Policies nest: the runtime contains the server, the server contains a host
router, the host router contains its routers, and a router contains a
specialized route. Each dimension resolves at each edge by one rule:

| Outer | Inner | Applies |
| --- | --- | --- |
| explicit | explicit | the narrower value |
| default | explicit | the inner value |
| explicit | default | the outer value |
| default | default | the narrower value |

A default never narrows an explicit setting. Two bounds always apply, even at
their defaults. The request-body hard cap contains every host and router ceiling.
The runtime's `shutdown_timeout` bounds every server drain, because the runtime
stops every participant when it expires. A standalone server keeps its documented
defaults. The health route keeps its own exposure rule: either side disabling it
wins, and a server that names no path takes the runtime's.

#### Long-running handlers and shutdown

This service lets an answer take as long as it needs, stops a quiet upload after
60 seconds, and drains for up to two minutes when the process stops:

```rust,no_run
use camber::http::{self, RequestBudget, Response, Router, ServerPolicy};
use camber::{RuntimeError, runtime};
use std::time::Duration;

fn main() -> Result<(), RuntimeError> {
    runtime::builder()
        .shutdown_timeout(Duration::from_secs(120))
        .run(|| -> Result<(), RuntimeError> {
            let mut router = Router::new();
            router.post("/summarize", |_req| async { Response::text(200, "done") });
            let router = router.request_budget(
                RequestBudget::unbounded().with_body_idle(Duration::from_secs(60))?,
            );
            let listener = camber::net::listen("0.0.0.0:8080")?;
            http::server(router)
                .policy(ServerPolicy::default())
                .on_policy_resolved(|report| {
                    let total = report.routes()[0].request_budget().total().value();
                    let drain = report.server().shutdown_timeout().value();
                    match (total, drain) {
                        (None, drain) if drain == Duration::from_secs(120) => Ok(()),
                        _ => Err(RuntimeError::InvalidArgument(
                            "this service needs no request total and a two-minute drain".into(),
                        )),
                    }
                })
                .serve_listener(listener)
        })?
}
```

The runtime sets the drain explicitly, so the server's 30-second default drain
yields to it. The router sets both request deadlines explicitly: no total, and a
60-second body idle. The 30-second defaults at the runtime and the server yield
to them. An explicit server or runtime request budget would still contain the
router, and the narrower value would apply. After response headers commit, the
download budget controls response time.

#### The startup report

`ServerBuilder::on_policy_resolved` receives the actual startup report. The
callback runs once, before any connection is accepted, at the terminal `serve*`
call. It sees the runtime captured at that call. Returning an error prevents
serving. `ServerHandle::effective_policies()` and
`ServerHandleFuture::effective_policies()` retain the same immutable report.

The report exposes server bounds and frozen route registrations, including host, method, and normalized pattern.
Each bound exposes its value and every tied limiting layer through `sources()`.
Each `LayerSource` says whether that layer used its default.
`serve(addr)` builds a runtime from the server's own policy; the report does not name that runtime as a layer.
Implicit HEAD fallback is not a separate registration.
Handler-created response budgets and request-dependent admission decisions can narrow the startup envelope later.
Route upload and download budgets describe the envelope used by streaming-transfer owners.
Multipart and streaming proxy upload budgets expose idle and total deadlines. Their
`max_bytes()` is `None`, with no byte-limit source, because `request_body_limit()`
owns payload-byte admission. A proxy registration's own upload maximum narrows that limit.
`route.proxy()` reports upstream phase timeouts and a `BufferedResponseLimit`:
`Streamed`, `Bytes(max)`, or `Unbounded`.

`diagnostics()` records each explicit setting that resolution narrowed, with its
layer, `PolicyDimension`, configured value, effective value, and limiting layers.
An explicit outer value, the hard cap, or the runtime shutdown deadline can narrow
a setting. At the route layer, the router's resolved request-body ceiling narrows
a proxy registration's upload maximum. That ceiling can be the eight MiB default,
so a proxy upload maximum above eight MiB under a router with no
`max_request_body` produces a diagnostic. A setting left at its default never
produces a diagnostic of its own. Startup also emits each one as
a `camber.http.policy.narrowed` warning with the fields `layer`, `dimension`,
`configured`, `effective`, and `limiting_layers`.

Policy equality includes configuration intent, so a setter that restates a default
makes a different `ServerPolicy`. Use `same_bounds` on `EffectivePolicies`,
`EffectiveServerPolicy`, or `EffectiveRoutePolicy` to compare only enforced values.

### Request deadline enforcement

An admitted request carries two independent deadlines from the effective
`RequestBudget`, and neither is derived from the other.

- `body_idle` is the longest quiet interval allowed between request body data
  frames. Only a frame that delivered payload restarts it: trailers and empty
  frames renew nothing, so a peer cannot hold a body open with them.
- `total` is the lifetime from the admitted head to the committed response head.
  It covers middleware, body collection, handler execution, response production,
  a streaming proxy's upload and upstream head, and a streaming multipart
  session. Every route class spends it the same way: a chain that stalls holds a
  `get_stream`, `sse`, `ws`, proxied, or `multipart` request no longer than it
  holds a buffered one. It ends at the committed head — response-body time
  belongs to the selected download `TransferBudget`, not to the request. A
  WebSocket route ends its total at the successful handoff instead: a direct or
  proxied upgrade that never reaches its `101` is refused on the total like any
  other request, and the session behind a committed `101` spends none of it.

Both are pre-commit, so each may invoke the selected rejection mapper at most
once, and each leaves the peer's unread payload behind: the HTTP/1 connection
closes because nothing establishes where the next request would begin, and the
HTTP/2 failure stays on its own stream while the connection carries others.

The header boundary is not one of these. `ServerPolicy::header_timeout` bounds
Hyper's wait for a complete HTTP/1 request head, before any request exists. A
head that never arrives closes its transport and claims no request ID, no route
policy, no mapper call, and no completion record.

Route-aware body admission stays the only authority over request payload bytes
and permit lifetime. A deadline ends the read; it never re-counts bytes, never
re-classifies the route, and never releases the permit a second time. When a
byte maximum and a deadline both come ready in one scheduling turn, the byte
maximum wins, because it names the smaller bound the peer actually crossed.

### What a mapper is given

`Rejection` carries the category, the default status, the client-safe message, and the
safe default headers. It carries no diagnostic, no source error, no panic payload, no
upstream address, and no filesystem path. There is no accessor from it to the private
cause.

`RejectionContext` carries the request. Method, raw path, and request identifier are
present for every mapped request. Every other value is present exactly when its owner
established it:

| Failure stage | Route | Protocol | Content type | Subprotocol |
|---|---|---|---|---|
| Malformed or unmatched `Host` | absent | absent | absent | absent |
| URI depth or unmatched path | absent | absent | absent | absent |
| Wrong or unsupported method | present | absent | absent | absent |
| Body limit, timeout, or collection failure | present | present | absent | absent |
| Middleware, handler, or internal route | present | present | present after an accepted head | absent |
| WebSocket gate refusal | present | `WebSocket` | absent | absent |
| WebSocket refusal after negotiation | present | `WebSocket` | absent | present |

### Which mapper answers

The resolved child router's mapper wins. The `HostRouter`'s mapper answers a request no
child claimed. The built-in mapper answers when neither is configured, and adds
`X-Request-Id` to what it builds. Precedence is the same for buffered, head-only,
streaming, WebSocket, proxied, gRPC, and host-routed requests.

### What the framework keeps

A mapper owns the final non-informational status, the application headers, the content
type, and the body. Camber corrects the output the protocol owns, after the mapper
returns:

- A final `405` carries the `Allow` set of every route that claims the path, in `GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS` order. A static route and a parameterized one can both claim a concrete path; the header names what they serve between them.
- A final `426` on an unsupported WebSocket version carries `Sec-WebSocket-Version: 13`.
- A refusal that must close the connection overwrites `Connection` with `close`. `BodyLimit`, `BodyAdmission`, `BodyUnreadable`, `BodyTimeout`, and the `MalformedBody` an undecodable transfer coding raises each leave a framed request body unread, so all five close: nothing establishes where a next request on that connection would begin. A panicking admission policy closes for the same reason, under `InternalService`. Under HTTP/2 there is nothing to close for — each request owns its own stream, so an unread body cannot desynchronize the connection — and the header is illegal on that version, so it is removed.
- A `HEAD` sends no body bytes. The status and the representation headers do not change.

Mapper `Err`, a mapper panic, a `1xx` mapped status, or a mapped response Hyper cannot
build produces one fixed answer: status `500`, `Content-Type: text/plain`, body
`internal server error`, and `X-Request-Id`. The fallback never calls a mapper, so
response construction cannot recurse.

### Request identity

Camber mints a `RequestId` for every request Hyper hands it, before classification. It
is a 32-digit lowercase hexadecimal value, and it never comes from an inbound header —
a peer sending `X-Request-Id` is sending application data. The same value reaches
`Request::request_id`, `RejectionContext::request_id`, the built-in rejection headers,
and both operator events.

### What the mapper never sees

Failures outside Camber's control never reach a mapper: a request Hyper or rustls
refuses before Camber admits the head, a gRPC failure after the tonic handoff, a
WebSocket failure after `101`, and a streaming-source failure after the response head
is committed. No replacement response can be sent at those points.

### What operators see

Every mapped refusal records one `request rejected` event at error level, at the
conversion that puts the answer on the wire. Its fields are the request identifier, the
category, the sent status, the default status, the method, the raw path, the established
route, protocol, content type and subprotocol, the peer address, and the complete
private source chain. The message is fixed text, so the cause never becomes part of what
an operator filters on.

The status is the one the peer received. When a mapped response cannot be built, the
peer gets the fixed `500` fallback and that is the status this event records; a separate
`mapped rejection response could not be represented` event names the status policy had
chosen, so the displaced answer is reported rather than lost.

A refusal no peer receives is recorded too. An outer middleware or gate frame may answer
with its own response in place of the mapped one, and a request may end before its answer
is sent. Such a refusal has no sent status, so it records one `rejection response was not
sent` event instead, carrying the same identity, category, and private cause under a
`mapped_status` field naming what policy had chosen. It has no `status` field, and
`http_rejections_total` does not move for it: that counter is labelled by the status the
peer received, and the peer received the other answer. A frame that only
re-encodes the mapped answer does not replace it. When `compression::auto()`
gzips a mapped refusal, the refusal records `request rejected` and moves
`http_rejections_total` under the status the peer received.

Each request also records one `request completed` event carrying the same identifier
and the same sent status. For a replaced refusal that event, and `http_requests_total`,
report the answer the peer actually got.

That record is written where the operation actually ends, not where its head is built.
A buffered answer ends when Hyper has written its body; a stream, an SSE feed, a proxied
download, and a gRPC answer end when their bodies do; a WebSocket upgrade ends at the
committed `101`, after which the session reports through its own terminals. So the
duration covers the whole span from admitted head to terminal, and a request that is
still streaming has not been counted yet.

Seven fields name how it ended:
status, origin, rejection, delivery, connection_end, boundary, and shutdown.
They are orthogonal, and setting one neither erases nor outranks another, because a
request does not end on one thing.

- `origin` is the producer that took the operation's response commitment —
  `application`, `middleware`, `router`, `framework`, `upstream`, `static-file`, `sse`,
  `grpc`, `websocket`, `internal`, or `protocol` for a head Hyper wrote with no Camber
  producer behind it. It is `none` when the operation ended before any producer
  committed a head.
- `rejection` is the typed framework rejection its mapper applied, and only a
  `framework` origin carries one. Every other record names `none`.
- `delivery` is `not-committed`, `produced`, or `interrupted`.
- `connection_end` is `peer-disconnected`, `stream-reset`, or `transport-failed`, and
  `none` for an operation whose connection outlived it.
- `boundary` is the configured bound that ended it, drawn from the same
  `DeadlineBoundary` and `ByteBoundary` vocabularies every typed failure names.
  It is `source_failure` when the body's source failed instead, and `none` when
  the operation crossed no bound.
- `shutdown` is the last server phase committed before the operation finalized —
  `graceful`, `cancelled`, or `deadline-expired` — and `none` for a running server.
- `status` is the status the peer was given, and `none` when no head committed.

Each fact is written once, by the one owner that can state it: the response commitment
names the origin, the mapper names the rejection, the enforcer names the boundary, the
connection owner names the connection end, and one finalizer names delivery and the
shutdown it snapshotted. No single fact outranks the rest and none is folded into
another, so an application response interrupted by a departing peer keeps its producer
and a payload past its route maximum still says the refusal it produced reached the peer.
Which fact ended the operation is the causal question, and the response commitment
answers it: the first committed fact owns the answer.

With metrics enabled, `http_rejections_total` counts refusals under two labels: `kind`
and `status`. `http_requests_total` and `http_request_duration_seconds` carry nine, and
they are causal facts rather than a ranking: `method`, `status`, `origin`, `rejection`,
`delivery`, `connection_end`, `boundary`, and `shutdown`, beside `protocol`. Every
vocabulary is closed. A request identifier, a path, a route, a peer address, and an
error string are never labels — they appear in the structured events, where cardinality
is not a cost.

## Cookies

Read cookies from requests and set them on responses:

```rust,no_run
use camber::http::{CookieOptions, Request, Response, SameSite};

router.get("/session", |req: &Request| {
    let session = req.cookie("session_id").unwrap_or("none").to_owned();
    async move {
        let opts = CookieOptions::new()
            .path("/")
            .same_site(SameSite::Strict)
            .secure()
            .http_only();

        let response = Response::text(200, &session)?;
        Ok(response.set_cookie_with("session", "abc123", &opts))
    }
});
```

## Multipart Uploads

`req.multipart()` parses buffered `multipart/form-data` bodies into parts. Use it for uploads where full buffering is acceptable.

```rust,no_run
router.post("/upload", |req| {
    let multipart = req.multipart();
    async move {
        let multipart = multipart?;
        for part in multipart.parts() {
            camber::tracing::info!(filename = ?part.filename(), bytes = part.data().len(), "received upload");
        }
        Response::text(200, "uploaded")
    }
});
```

## Streaming Multipart Uploads

`Router::multipart` registers an ordinary route whose handler is given metadata
and payload as they arrive, instead of a materialized body.

```rust
use camber::http::{Method, MultipartLimits, MultipartStream, Request, Response};

router.multipart(
    Method::Post,
    "/upload",
    MultipartLimits::default(),
    |_req: &Request, mut stream: MultipartStream| async move {
        while let Some(mut field) = stream.next_field().await? {
            let name = field.name().to_owned();
            while let Some(chunk) = field.next_chunk().await? {
                append(&name, &chunk);
            }
        }
        Response::text(200, "uploaded")
    },
);
```

`MultipartField` exposes `name()`, `filename()`, and `content_type()` as borrowed
strings, plus `next_chunk()` and `discard()`. `next_chunk` yields
`Option<Bytes>`; `camber::http::Bytes` is a re-export of the `bytes` crate's
type, so `bytes` is part of Camber's public API.

A `GET` multipart route does not answer `HEAD`. Every other route kind answers a
`HEAD` from its `GET` handler; this one reads a payload a `HEAD` request never
sends. Such a route names `GET` alone in its `Allow` value and refuses `HEAD`
with `405`.

### Limits

`MultipartLimits` is immutable and copyable. Build it from the defaults and
narrow what a route needs narrowed.

| Setting | Default | Bounds |
|---|---|---|
| `max_fields` | `128` | fields in one body |
| `max_field_bytes` | `8 MiB` | data bytes in one field |
| `max_headers_per_field` | `32` | header lines on one field |
| `max_header_bytes_per_field` | `16 KiB` | the whole header block of one field |
| `max_boundary_bytes` | `70` | the request boundary, which RFC 2046 caps at 70 |
| `max_chunk_bytes` | `64 KiB` | one delivered chunk |
| `max_parser_buffer_bytes` | `128 KiB` | parser capacity retained at once |

Every value must be greater than zero, `max_boundary_bytes` must not exceed the
protocol maximum of 70, and `max_parser_buffer_bytes` must be at least `max(2 *
max_header_bytes_per_field, max_chunk_bytes + max_boundary_bytes + 5)`. `build()`
returns `RuntimeError::InvalidArgument` otherwise.

There is no total-byte setting here. `Router::max_request_body`,
`HostRouter::max_request_body`, and the router's body-admission policy already
resolve one effective maximum before the first payload frame is polled.

### Ownership and backpressure

The framework owns the incoming body, the admitted permit, the parser buffers,
and the one source frame. The handler owns only its access to them. That split
decides the rest:

- **Backpressure is the command boundary.** Camber polls the transport only while
  a `next_field`, `next_chunk`, or `discard` call is outstanding. A handler that
  stops reading stalls the peer's socket on HTTP/1.1 and withholds flow-control
  credit on HTTP/2.
- **An escaped handle goes inert.** Moving `MultipartStream` into a task, a
  channel, or a longer-lived value cannot keep the body alive. When the handler
  returns, Camber revokes access and drives the session to a terminal state
  before it selects a response; later calls on the escaped handle fail.
- **Read to the end.** A handler that returns success while the body is
  incomplete is answered with `Multipart` instead. A handler that returns an
  error keeps its own category either way; the incomplete body changes only the
  connection disposition. `discard()` completes one field and is not an early
  exit from the request.

### Failure categories

| Terminal | Kind | Status |
|---|---|---|
| Total or per-field bytes exceeded | `BodyLimit` | `413` |
| The transport stopped delivering | `BodyUnreadable` | `400` |
| Grammar, count, header, boundary, nesting, buffer, or truncation | `Multipart` | `400` |
| The handler returned success over an incomplete body | `Multipart` | `400` |
| The handler returned an error, over a complete or an incomplete body | `Application` | `400` |

A parser or byte-limit failure outranks the handler: catching the error the read
handed you does not commit a success. An incomplete body is the weaker claim. A
handler error keeps its own category whether or not the body was read to its
end; only a handler that returns success over an incomplete body is overridden
with `Multipart`.

A refusal that left payload unread also decides the transport's disposition.
HTTP/1.1 answers with `Connection: close`, because no second request can be
framed behind bytes nothing read. HTTP/2 states no connection disposition; only
the refused stream ends, and the connection carries later streams.

Camber creates no file while parsing streaming multipart. Nothing spills to disk.

## WebSocket

With the `ws` feature, register WebSocket handlers with `router.ws(...)`.

```rust
use camber::http::{Request, Router, WsConn};

let mut router = Router::new();
router.ws("/chat", |_req: &Request, mut conn: WsConn| async move {
    while let Some(msg) = conn.recv().await {
        conn.send(&format!("echo: {msg}")).await?;
    }
    Ok(())
});
```

The handler is an async callback factory. It receives the upgrade request and a
`WsConn`, and it returns the future that serves the connection. The future must
be `Send + 'static`. It does not need to be `Sync` or `Unpin`. The factory may
read the request before it returns. The future cannot borrow `&Request`, so
anything it needs across an `.await` must move into it as owned data:

```rust
use camber::http::{Request, Router, WsConn};

let mut router = Router::new();
router.ws("/rooms/:room", |req: &Request, mut conn: WsConn| {
    let room = req.param("room").unwrap_or("lobby").to_owned();
    async move {
        while let Some(msg) = conn.recv().await {
            conn.send(&format!("{room}: {msg}")).await?;
        }
        Ok(())
    }
});
```

`WsConn` receives with `recv` (text), `recv_binary`, and `recv_message` (the
next text or binary message as a `WsMessage`, with ping and pong frames still
skipped). Each is a future that resolves when a message arrives, and each
resolves to `None` when the connection ends. `recv_timeout(duration)` is the
bounded form of `recv`. There is no bounded form of `recv_binary` or
`recv_message` on the facade.

`recv` discards binary messages and `recv_binary` discards text. They discard
on purpose. If you cancel one of these receives after it discarded a message,
that message stays discarded. `recv_message` discards nothing, so cancelling it
loses nothing.

Camber enforces a same-host Origin policy for browser WebSocket upgrades.
WebSocket upgrades are classified before request-body buffering, so upgrade requests do not hit
the normal request-body limit on the handshake path.

A handshake carries no payload. A request that declares one — a non-zero `Content-Length`, or any
`Transfer-Encoding` — is refused `400` instead of earning a `101`. The upgrade hands the transport
to the WebSocket bridge, which would leave those declared bytes unframed, and the `101` would then
go out marked `Connection: close` — the one reply RFC 6455 requires a conforming client to fail the
handshake over. Every `101` Camber emits carries `Connection: Upgrade`.

### Migrating from synchronous callbacks

WebSocket callbacks and waits are async. This is a breaking change, and there
is no blocking alternative. To migrate a handler:

1. Return `async move { ... }` from the `router.ws` callback. The block ends in
   `Ok(())`, as the old body did.
2. Copy request data out before `async move`. The future cannot hold
   `&Request`.
3. Add `.await` to every wait. On `WsSender`: `send`, `send_binary`, and
   `send_shared_binary`. On `WsReceiver`: `recv` and `recv_timeout`. On
   `WsConn`: `send`, `send_binary`, `recv`, `recv_timeout`, `recv_binary`, and
   `recv_message`.
4. Keep `WsSender::try_send`, `try_send_binary`, and `try_send_shared_binary`,
   and `WsConn::sender` and `split`, as they are. They do not wait, so they
   stay synchronous.
5. Move a sender into async work with `camber::spawn_async`, not into a
   `camber::spawn` closure. A `camber::spawn` closure cannot await a send.
6. Do not block the thread inside the callback. Use async I/O. For blocking
   work, make a channel with `camber::channel::mpsc(1)`, move the sender into
   a `camber::spawn` closure, and send the result from that closure. In the
   callback, await `MpscReceiver::recv`. Do not call `JoinHandle::join` in the
   callback. It blocks the thread.

Current-thread Tokio runtimes now serve WebSockets. A wait no longer returns
`BlockingInAsyncContext` there. Operators who watched for the WARN event
`camber.websocket.callback.outstanding` must watch for
`camber.websocket.callback.cancelled` instead. See
[Callback settlement](#callback-settlement).

### Direction ownership

A direct WebSocket has one receive owner and any number of send handles.
`WsConn::sender()` clones the send capability and leaves the receive owner
alone. `WsConn::split()` gives up the facade for `(WsSender, WsReceiver)`.

```rust
use camber::http::{Request, Router, WsConn, WsMessage, WsReceive};

let mut router = Router::new();
router.ws("/events", |_req: &Request, conn: WsConn| async move {
    let (sender, mut receiver) = conn.split();
    let publisher = sender.clone();
    let welcome = camber::spawn_async(async move { publisher.send("welcome").await });
    loop {
        match receiver.recv().await? {
            WsReceive::Message(WsMessage::Text(text)) => sender.send(&format!("echo: {text}")).await?,
            WsReceive::Message(WsMessage::Binary(bytes)) => sender.send_shared_binary(bytes).await?,
            WsReceive::Closed(_) => return welcome.await?,
        }
    }
});
```

`WsSender` is `Clone + Send + Sync`. `WsReceiver` is `Send`, is not `Clone`, and
takes `&mut self` on every receive, so one receive runs at a time. Their futures
are `Send`, so either half can move into a spawned task.

Both halves keep the connection live. A callback that moves both halves into
owned application work may return without ending the connection. A callback that
drops `WsConn`, or that drops the last of its split halves, ends it.

The typed halves report the terminal cause. `WsReceiver::recv` answers
`WsReceive::Closed(cause)` once the connection ends, and every send after that
fails with `RuntimeError::WebSocketClosed(cause)`. The `WsConn` facade hides the
cause: its receives answer `None`, and its sends fail with `Io` of kind
`BrokenPipe`.

### Send admission and backpressure

`ws_buffer_size` bounds each direction. Every sender clone enqueues through the
same outbound queue. `send` completes when the frame enters that queue, not when
its bytes reach the peer — the terminal table below decides whether an admitted
frame is written or dropped. By default, while the queue is full, `send` waits for a free
slot. `try_send` never waits and reports `ChannelFull` while the connection is
open. Both report `WebSocketClosed(cause)` once it is over.

A borrowed binary send copies the slice once, at admission. Cloning a sender
copies the handle alone; it makes no zero-copy payload claim.

### Route capacity and session control

Use `ws_with_policy` for a direct callback that owns a `WsConn`. Use
`ws_session` when Camber should run authorization, dispatch messages in order
and report departures. Both operate on standard WebSocket text and binary
messages. The application chooses its payload format.

```rust,no_run
use camber::http::{Router, WsMessage, WsPolicy};
use std::time::Duration;

fn devices(router: &mut Router, permitted: [u8; 32]) -> Result<(), camber::RuntimeError> {
    let policy = WsPolicy::new()
        .message_limit(64 * 1024)?
        .connection_limit(256)?
        .handler_timeout(Duration::from_secs(5))?
        .heartbeat(Duration::from_secs(30), Duration::from_secs(10))?
        .evict_slow_consumers(true);

    router.ws_session(
        "/devices",
        policy,
        move |session| async move { Ok(session.peer_sha256() == Some(permitted)) },
        |call, message| async move {
            match message {
                WsMessage::Text(text) => call.try_send(&text),
                WsMessage::Binary(bytes) => call.try_send_shared_binary(bytes),
            }
        },
        |session, cause| async move {
            camber::tracing::info!(path = session.path(), %cause, "device left");
        },
    );
    Ok(())
}
```

Each registration owns its connection slots. After handshake validation a
full route answers `503` before the upgrade. The bridge holds the slot until
its transport and callback settle. A failed handoff returns it automatically.
The server-wide connection limit still applies. Registration of a replacement
for the same method and route releases the old handler immediately.

Managed routes default to 1,024 slots and 64 KiB per message. Raw routes keep
the existing transport defaults unless configured. Heartbeats and automatic
eviction are opt-in. The default invocation timeout is ten seconds. Durations
must be positive and at most one day.

**Identity and authorization.** Configure a TLS client certificate verifier
when using the fingerprint in the example. Camber measures the path without
its query and all header names and values before copying them. A managed
handshake over 16 KiB gets `431`. The owned `WsSession` exposes `path`,
`remote_addr`, `header`, `cookie` and `peer_sha256`. Headers can carry
credentials. Avoid logging them or retaining the session beyond its use.

The authorization callback runs once **after HTTP 101**. Only `Ok(true)`
permits message dispatch. A refusal or error closes the session. Use
middleware for an HTTP rejection before upgrading. Authorization and each
message callback have independent deadlines. No callback starts a second
message handler while the first is pending. The bounded receive queue applies
backpressure while the handler runs.

**Revocation.** Store a clone of `WsSession` with the application's device
record. On permission loss, call `session.revoke()` even if the device is idle.
The first successful call returns true. It cancels outstanding work and queued
delivery. Bytes already written to the transport cannot be recalled. Use
`same_connection` before deleting an entry during departure so that an old
connection cannot remove its replacement. Raw callbacks can call
`WsSender::revoke()` for the same termination behavior.

**Replies and departures.** A `WsInvocation` offers immediate text, shared
text and shared binary replies. An expired invocation returns `ScopeClosed`.
Check current permissions through `call.session()` when an operation needs
fresh authorization. A callback error or panic ends the session. The leave
observer receives the session and its final `WsCloseCause` after active work
is dropped. Its timeout is limited by the bridge's remaining settlement
budget. Forced shutdown can cut the observer short. Keep required cleanup in
drop guards.

**Heartbeat and overload.** Each native Ping carries a distinct eight-byte
nonce. Only a matching Pong answers it. The deadline begins at queue
admission and the next interval starts after the answer. The bridge runs the
timer while callbacks await. A full queue that cannot accept the probe ends
the connection as `SlowConsumer`. A missed reply ends it as
`HeartbeatExpired`. No JavaScript heartbeat code is required.

With eviction enabled, a full immediate send or a waiting send that cannot
enter the outbound queue within the handler timeout ends only that connection.
Other peers can keep receiving the same shared payload. Without eviction,
ordinary immediate sends report `ChannelFull` and waiting sends retain
backpressure.

### Shared text and bounded JSON

Build a `WsText` once from a `String` or a static string. Cloning it for
`WsSender::send_shared_text` or `try_send_shared_text` shares its UTF-8
storage across queues and frames. The peer receives a text frame.
`WsInvocation::try_send_shared_text` uses the same representation.

`http::json_with_limit(&value, max_bytes)` stops serialization on the first
write that would exceed the encoded UTF-8 byte limit. The limit applies to the
JSON bytes, including quotes and escapes. No partial result is sent.
`Response::json_with_limit(status, &value, max_bytes)`, both SSE writers'
`json_with_limit` methods and `WsSender::send_json_with_limit` use that
encoder. SSE framing is additional. WebSocket sends use the smaller of the
encoding and route limits. For managed replies, encode once and pass the
result to `try_send_shared_text` with `.into()`.

### Message limits

`router.ws_with_limit(path, max_message_bytes, handler)` registers a direct
route that limits each message to `max_message_bytes` in both directions. It
takes the same callback as `router.ws`. Only connections this route opens use
the limit. Ordinary `ws` routes and proxied WebSockets keep their own framing.

```rust
router.ws_with_limit("/chat", 64 * 1024, |_req: &Request, mut conn: WsConn| async move {
    while let Some(text) = conn.recv().await {
        conn.send(&text).await?;
    }
    Ok(())
})?;
```

The registration returns `InvalidArgument` for zero, and for a value so large
that one message and its framing overflow a `usize`. A refused registration
adds no route and keeps the route already on that path. Any limit from one byte
up is valid.

Incoming, the limit applies to the whole message, in payload bytes, however the
peer fragments it. One frame carries at most the limit or 16 MiB, whichever is
smaller. Camber refuses an oversized frame from its header, before it allocates
the declared payload, and refuses a fragmented message before it keeps the
crossing fragment. The connection then ends with `PeerDisconnected`, and the
callback receives none of the excess. Control frames keep the protocol's
125-byte bound.

Outbound text and binary sends measure UTF-8 or payload bytes before copying
or queueing. An oversized message returns
`WebSocketMessageTooLarge { limit, attempted }`. A refused shared send drops
only the handle it received. The connection stays open. Messages exactly at
the limit remain eligible for admission. `send_json_with_limit` enforces the
limit during serialization and returns `InvalidArgument` on encoding overflow.

### Cancellation

Every waiting operation is a future, and you can drop one before it completes —
for example, when another `tokio::select!` branch wins.

- A pending send has admitted nothing. Dropping it drops the payload it was
  offered and frees its place in line. Nothing enqueues that payload later.
- A pending typed receive has consumed nothing. Dropping it leaves the message
  for the next receive, which takes it exactly once. This holds for
  `WsReceiver::recv`, `WsReceiver::recv_timeout`, and `WsConn::recv_message`.
- A filtered facade receive (`WsConn::recv`, `recv_binary`, or `recv_timeout`)
  can discard opposite-kind messages before it is dropped. Cancellation does not
  restore them.

Once a send completes, the bridge owns the frame. A later terminal cause cannot
take that success back, and success still does not promise delivery.

### Receive timeouts

`recv_timeout` fixes one Tokio deadline when the future is first polled.
Re-polling never moves it, and a message the facade skips does not extend it.
The connection is asked before the clock: a message already queued, or a
connection that has already ended, answers at once. So a zero `timeout` is an
immediate check, not a close.

- An expired deadline returns `RuntimeError::Timeout`. The connection stays
  open, and the next receive can take the next message.
- A receive that has to wait with no Tokio runtime entered returns
  `RuntimeError::NoRuntime`. The runtime must enable its time driver.

The untimed waits need no runtime clock.

### Shared binary payloads

`send_binary(&[u8])` and `try_send_binary(&[u8])` take a borrow, so each
admission copies the slice into an owned buffer — the frame outlives the call
and the borrow does not. A producer that already owns immutable storage uses the
shared pair instead, which takes `Bytes` by value and copies nothing:

```rust
use camber::http::{Bytes, WsSender};

async fn broadcast(encoded: Vec<u8>, recipients: &[WsSender]) -> Result<(), camber::RuntimeError> {
    let payload = Bytes::from(encoded);
    for recipient in recipients {
        recipient.send_shared_binary(payload.clone()).await?;
    }
    Ok(())
}
```

Cloning a `Bytes` changes a reference count. One payload sent to a hundred
recipients is one allocation, not a hundred copies, and dropping the producer's
own handle after admission leaves every queued clone valid.

| Operation | Input | Payload cost | Waits |
|---|---|---|---|
| `send_binary` | `&[u8]` | one copy per admission | yes, `.await` |
| `try_send_binary` | `&[u8]` | one copy per admission | no |
| `send_shared_binary` | `Bytes` | none — the handle moves | yes, `.await` |
| `try_send_shared_binary` | `Bytes` | none — the handle moves | no |

All four report the same results: success means the frame entered this
connection's bounded queue, `ChannelFull` means a live queue with no free slot,
and `WebSocketClosed(cause)` means the connection is over. On a limited route,
`WebSocketMessageTooLarge` means the payload is longer than the limit. A refused shared send
drops only the handle it was given; every other clone of that payload is
untouched. A pending shared send that is dropped releases its handle, as a
refusal does.

The admitted handle belongs to the connection until its terminal cause decides
what to do with it. A cause that drains writes the frame; a cause that cancels
drops it. Either way every queued, pending, and framed handle is released when
that connection's bridge completes. `WsConn` gains no second spelling of this:
a facade caller takes its own sender with `WsConn::sender()`.

Camber makes no claim about copies the transport or the operating system makes
while writing each recipient's socket. The guarantee is that Camber creates no
new payload-sized buffer per recipient.

Waits suspend the calling task and hold no thread. They make progress on
current-thread and multi-thread Tokio runtimes alike.

### Terminal causes

A connection has one cause. It is set once, and every sender clone and the
receiver read that same cause. The cause is causal, not ranked: the first fact
committed is the one both directions report, and nothing committed afterwards
rewrites it. So a shutdown deadline that escalates cannot turn `ServerShutdown`
into `ServerCancelled`, and a peer close the bridge has already answered stands
under a later stop.

Server control is ordered against the connection through the server's own stop
state rather than through the notification that carries it. `cancel` commits
forced termination before it returns, so a connection that had not committed a
cause of its own by then reports `ServerCancelled`, whatever it notices next. A
graceful `shutdown` closes admission and lets open connections finish, so a
connection that ends during the drain reports why it ended; only one that ends
for nothing else reports `ServerShutdown`.

Two facts with no barrier between them are genuinely concurrent, and either may
commit. A peer that disconnects while cancellation is being committed reports
`PeerDisconnected` or `ServerCancelled`; both release the same owners.

Which half the application let go of decides which cause it gets. Dropping the
receiver alone ends the connection with `ReceiverDropped`, and dropping the last
sender alone ends it with `SendersDropped`. Letting go of the whole connection —
both halves, or the `WsConn` itself — is `SendersDropped`, not `ReceiverDropped`:
an application that released everything is done producing rather than refusing to
read, so the frames it already admitted are drained to the peer before the close.
A peer frame that arrives after the whole release has no receiver to take it.
Camber discards that frame, and the cause stays `SendersDropped`.

The cause fixes what happens to the frames each queue still holds:

| Cause | Admitted outbound frames | Queued inbound messages | Protocol close |
|---|---|---|---|
| `ServerCancelled` | cancel | discard | none |
| `ServerShutdown` | drain within the server deadline | deliver, then the cause | send close, await peer within the deadline |
| `PeerClosed` | cancel | deliver, then the cause | echo the peer's close |
| `PeerDisconnected` | cancel | deliver, then the cause | impossible |
| `ReceiverDropped` | cancel | discard | attempt a normal close |
| `SendersDropped` | drain | deliver, then the cause | send a normal close without awaiting the peer |
| `Revoked`, `SlowConsumer`, `HeartbeatExpired`, `Unauthorized`, `HandlerExpired`, `HandlerFailed` | cancel | discard | none |

Every cause closes send admission at once. A send already waiting for capacity
fails there with `WebSocketClosed`.

### Callback runtime context

The callback's factory and its future run inside the runtime context of the
server that serves the connection. That context holds across every `.await`.
What the callback may admit through `camber::spawn` or `camber::spawn_async`
follows that server:

| Serving path | `camber::spawn` in the callback |
|---|---|
| Owned server started inside a Camber runtime | admitted to that runtime's root scope, or refused with `ScopeClosed` once admission has closed |
| Owned server started on bare Tokio | refused with `NoRuntime` |
| Synchronous serving (`serve`, `serve_listener`) | admitted to the runtime the terminal call captured, which `serve` establishes when none is ambient |

A refused spawn never runs its closure, so whatever that closure captured is
dropped. A closure holding only the receiver ends the connection with
`ReceiverDropped`; one holding the whole connection ends it with
`SendersDropped`.

The callback itself is not a root-scope child. The child it admits is, and
runtime completion waits for that child. Server completion owns the bridge, its
two directional pumps, the transport, the callback future, and the connection
permit. It makes no claim about application-owned work the callback started.

### Callback settlement

The connection's upgrade task owns the callback future and polls it beside the
transport. A pending callback stops neither the transport nor another
connection, and a completed callback is never polled again. A callback that
returns an error or panics is logged; neither changes the terminal cause.

Every terminal closes the endpoints a callback is meant to wake on — the receive
queue and send admission. The connection then fixes one settlement deadline at
that close. Transport cleanup and callback settlement spend that one deadline
together:

| What the server had committed when the endpoints closed | The callback may finish until |
|---|---|
| Nothing: a peer, direction-owner, or transport terminal | that close, plus the fixed 100 ms forced-join grace |
| A graceful stop | the later of the shutdown deadline and that close plus 100 ms; no grace is added to the shutdown deadline |
| A cancellation | that close, plus that same 100 ms |
| An expired shutdown deadline | that close, plus that same 100 ms |

The graceful row takes the later of the two on purpose. A shutdown deadline that
had already passed at the close would otherwise fix a deadline in the past, and
the callback would be cancelled without ever having been given time.

A cancellation accepted during a graceful drain brings the deadline forward to
the grace, measured from the instant the settlement hears the escalation — not
from the commit — so a bridge the executor reaches late still gets its whole
grace. Only a commanded `cancel()` narrows it. An abandoned handle forces the
same stop but keeps the aggregate's remaining time, because giving that time up
is something a caller has to ask for. Nothing pushes the deadline back.

A callback that returns inside its deadline completes, and Camber says nothing
about it. A callback still pending at the deadline is dropped, and its captures
are dropped with it, before the upgrade settles. The connection emits one WARN
event, `camber.websocket.callback.cancelled`, carrying
`disposition="cancelled"`, the committed `cause`, and
`shutdown=none|graceful|cancelled|deadline-expired`. That event is the whole
observable form of the disposition. `shutdown` names the server transition in
force when the callback was dropped, and `none` means the server had committed
no stop. A callback that entered a graceful drain and was still
pending when the drain ran out reports `shutdown=deadline-expired`. One cut
short by a commanded `cancel()` reports `shutdown=cancelled`.

The connection gives its permit back only after the callback has completed or
been dropped. So a joined server or upgrade proves that its callback futures are
gone.

The callback must cooperate. Camber drops a pending future, but it cannot
preempt a poll, a factory call, or a destructor that blocks the thread. Such a
callback stops its own connection's settlement. The outer lifecycle owner then
reports that work as unjoined; it does not claim the work stopped.

## Server-Sent Events

Use `router.get_sse(...)` for long-lived event streams:

```rust
use camber::http::{Request, Router, SseWriter};
use camber::RuntimeError;

let mut router = Router::new();
router.get_sse("/events", |_req: &Request, sse: &mut SseWriter| -> Result<(), RuntimeError> {
    sse.event("update", r#"{"status":"ok"}"#)?;
    Ok(())
});
```

SSE routes are also classified before request-body buffering. They keep the same handler API, but
the framework does not collect request bodies for routes that never use them.

`SseWriter::event` sends a typed event. `SseWriter::data` sends a data-only
event, which clients dispatch as `message`. `SseWriter::comment` sends `:` as a
keepalive.

### Async event streams

`get_sse` runs its handler on a blocking thread. Use `get_sse_async` when the
feed awaits an async source, such as a channel, a subprocess, or an upstream
connection. Use `post_sse` when the feed starts from a request body, such as a
completion API or a job submission.

```rust
use camber::http::{AsyncSseWriter, Request, Router};

let mut router = Router::new();
router.post_sse("/jobs", |req: &Request, sse: AsyncSseWriter| {
    let job: Box<str> = req.body().into();
    async move {
        sse.event("queued", &job).await?;
        sse.comment().await?;
        sse.data("done").await?;
        Ok(())
    }
});
```

The handler reads the request and returns the future that writes the feed. Move
anything the future needs into it, as with `Router::ws`. `AsyncSseWriter` has
the same `event`, `data`, and `comment` methods as `SseWriter`. Each call waits
for room in the event channel and returns an error after the client disconnects.

`post_sse` reads the request body before the handler runs, under the route's
request-body policy. A body over the route's maximum gets its refusal, such as
`413`, and no feed starts. `get_sse_async` reads its body the same way.

The feed ends when its future ends. Camber drops the future when the client
disconnects, when the feed crosses its transfer budget, or when a server stop
releases the stream. So a feed that waits on something other than its writer
still stops. A handler error ends the feed after the events it already sent.
A `HEAD` request gets the `200` head and runs no handler.

### Heartbeats while queued

Pin one acquisition before the heartbeat loop. Recreating it on each tick drops
its queue entry and registers again at the back of the queue.

```rust,no_run
use camber::Turn;
use camber::http::Router;
use std::time::{Duration, Instant};

let turn = Turn::new();
let mut router = Router::new();
router.get_sse_async("/turn", move |_req, sse| {
    let turn = turn.clone();
    async move {
        let deadline = Instant::now() + Duration::from_secs(30);
        let acquisition = turn.acquire_until(Some(deadline), camber::on_shutdown());
        tokio::pin!(acquisition);
        let mut heartbeat = tokio::time::interval(Duration::from_secs(5));
        let guard = loop {
            tokio::select! {
                biased;
                result = &mut acquisition => break result?,
                result = async {
                    heartbeat.tick().await;
                    sse.comment().await
                } => result?,
            }
        };
        sse.event("admitted", "your turn").await?;
        drop(guard);
        Ok(())
    }
});
```

The acquisition stays active while a heartbeat waits for channel capacity.
Shutdown, deadline expiry, or a peer disconnect removes the waiter. A disconnect
drops the feed future and the acquisition with it. An SSE route has already
committed `200` before its callback runs, so a turn refusal ends this feed.
It cannot replace that status with `503`. If admission must choose the HTTP
status, acquire before returning a stream from `get_stream` or `post_stream`.

### Bounding an event stream

`get_sse` states `TransferBudget::unbounded()` for the feed it registers: an event
stream has no payload maximum and no lifetime of its own, and its memory stays
bounded by the configured event-channel depth. Under a router, host, server, or
runtime download policy it inherits that policy rather than widening it.

`get_sse_with_budget(path, budget, handler)` is how one feed names its own payload
maximum, quiet interval between events, and lifetime. `get_sse_async_with_budget`
and `post_sse_with_budget` take the same budget for an async feed. The budget is applied under
whatever the outer layers already selected: an unbounded dimension here inherits
the outer bound, and two finite values resolve to the smaller. The bounds are
enforced on the event body, after the `200` has committed, so a crossing ends the
stream rather than replacing its status.

For untrusted or long-lived consumers, set a finite download policy on the router
or the server rather than leaving every feed unbounded.

### Choosing between a feed and a response

An SSE route always answers `200 text/event-stream` before its handler runs. If
the handler must choose its answer from the request, register it with
`post_stream` or `get_stream`. Then return `StreamResponse::sse()` only when it
starts a feed:

```rust
router.post_stream("/jobs", |req: &Request| {
    let job: Box<str> = req.body().into();
    async move {
        if job.is_empty() {
            return Ok::<StreamResponse, camber::RuntimeError>(
                Response::json(400, &serde_json::json!({"error": "empty job"}))?.into(),
            );
        }
        let (resp, sse) = StreamResponse::sse();
        camber::spawn_async(async move { sse.event("queued", &job).await });
        Ok(resp)
    }
});
```

`StreamResponse::sse()` sets `Content-Type: text/event-stream` and
`Cache-Control: no-cache`. It gives the same `AsyncSseWriter` that `post_sse`
gives. It uses the default stream buffer, not the router's `sse_buffer_size`.
`StreamResponse::sse_with_budget(cap, budget)` names the buffer and transfer
policy, as `with_budget` does.

## Streaming Responses

Use `router.get_stream(...)` or `router.post_stream(...)` when a handler can stream its answer.
Both accept ordinary async futures returning `Response`, `StreamResponse`, or either type wrapped in
`Result<_, RuntimeError>`. `IntoStreamResponse` supplies this conversion, as `IntoResponse` does for buffered routes.

Use `StreamResponse::from(response)` or `response.into()` when one handler chooses between the two body forms.
A buffered answer declares its exact `Content-Length`, as it does on an ordinary route.
The conversion retains the complete response, including headers and rejection provenance, without a channel or body copy.
Typed errors reach the selected rejection mapper once before commitment. Buffered application answers keep the route's download bounds;
mapped rejections keep the framework's rejection delivery rules. Both body forms suppress payloads for `HEAD`.

Streaming routes run middleware as a gate. The gate runs first. Camber calls the
handler only after the gate passes, so a refusing gate stops the handler before
any of its code runs, and the gate reads the whole body before the handler can
take it. Passing middleware can project headers onto either response form;
body-transforming middleware does not wrap these handlers, even when they return a buffered answer.

Migrating from boxed handlers: a closure whose branches return different `Box::pin(async { ... })` values no longer compiles. Return one `async move` block, or annotate the closure's return type as `Pin<Box<dyn Future<Output = StreamResponse> + Send>>`.

`StreamResponse::new(status)` uses the default stream buffer. Use
`StreamResponse::with_buffer(status, cap)` when you need explicit channel depth control.

`StreamResponse::with_budget(status, cap, budget)` adds the transfer policy this
response's body runs under: a payload maximum, a quiet interval between frames,
and a lifetime. `new` and `with_buffer` both state `TransferBudget::unbounded()`,
which inherits the router, host, server, or runtime download policy rather than
widening it — an unbounded dimension at the response is not an unbounded
dimension at the service.

The bounds are enforced on the body, after the head has committed. A crossing
therefore ends the response rather than replacing its status: the frame that would
cross the payload maximum is never written, HTTP/1 closes the connection whose
framing cannot continue, and HTTP/2 resets the one affected stream. The route's
rejection mapper is not called — there is no response left to map.

A source that fails after the head is committed ends the response the same way.
Two cases count as a source failure: an upstream on a streaming proxy that fails
a read or goes quiet past its `upstream_idle_timeout`, and a body that ends with
bytes still owed against its declared `Content-Length`.
The second applies even when the producer closed its sender cleanly. Camber never
sends a short declared body as a clean end. The committed status stays, HTTP/1
closes the connection, and HTTP/2 resets only the affected stream. The completion
record names `delivery=interrupted` and `boundary=source_failure`. It never
records a normal completion for that body.

Upload and download are accounted separately. A streaming upload's bytes, quiet
interval, and lifetime are its own, and route-aware body admission remains the
only authority over request payload bytes; a transfer policy adds time to that
path and never a second byte accountant.

Generic `StreamResponse` handlers remain on the buffered request path because the handler receives
the public owned `Request` and may inspect its body.

## Proxying

Use `proxy(...)` for buffered reverse proxying and `proxy_stream(...)` when request and response
bodies should stay streaming end to end.

- `proxy(...)` buffers the request into Camber's public `Request` model before forwarding
- `proxy_stream(...)` preserves the incoming request body stream for the upstream call
- Middleware on `proxy_stream(...)` acts as a request gate before streaming begins

### The buffered upstream maximum

A buffered proxy route reads the whole upstream answer into this process, so it
reads it under a maximum. `proxy(...)` and `proxy_checked(...)` freeze
`ProxyPolicy`'s default of eight MiB. `proxy_with_policy(...)` and
`proxy_checked_with_policy(...)` freeze the one the policy names:

```rust
use camber::http::{ProxyPolicy, Router};

let policy = ProxyPolicy::default().buffered_response_limit(1024 * 1024)?;
let mut router = Router::new();
router.proxy_with_policy("/api", "http://backend:8080", policy);
```

The maximum is frozen with the route, so two routes to one backend keep the
maximum each of them chose. An upstream that declares more than the maximum is
refused before anything is allocated; one that declares nothing is counted
frame by frame, and the frame that would cross the maximum is dropped rather
than retained. Either way the peer is answered `502` with no part of the
upstream payload in it, and the operator record names the boundary that was
crossed.

`ProxyPolicy::unbounded_buffered_response()` removes the maximum, and it is the
only proxy configuration that does. An upstream that then answers with an
unbounded or hostile body is read entirely into this process's memory: use it
only for an upstream you control and trust, and prefer `proxy_stream(...)` for
large payloads.

### Distinct proxy phases

`ProxyPolicy` bounds five things that fail separately, and each keeps its own
name in the operator record:

| Phase | Bound | Peer answer |
| --- | --- | --- |
| connect | `connect_timeout` | `502`, or `504` when the deadline expired |
| request | `request_timeout`, up to a usable upstream head | `504` |
| upstream idle | `upstream_idle_timeout`, between answer body frames | `504` before the head commits |
| upload | `upload_budget`, narrowed by route body admission | the route's own body refusal |
| download | `download_budget`, or `buffered_response_limit` | `502` buffered; post-commit the transport ends |

A failure before the response head commits is mapped once through the route's
rejection policy. A failure after it never rewrites the committed status: HTTP/1
closes the connection and HTTP/2 resets that one stream. The peer is told only
the safe sentence; the upstream's own account stays in the operator record.

`proxy_stream_with_policy(...)` and `proxy_checked_stream_with_policy(...)`
register a streaming route under a named policy; `proxy_stream(...)` and
`proxy_checked_stream(...)` take the documented defaults. Route-aware body
admission stays the request payload's byte authority — an `upload_budget`
maximum narrows what the route admits and never widens it.

Each registration freezes the client it forwards through, so a route's connect
deadline is the route's. Two routes registered under equal policies on one
router share that client; two routes under different policies never do, and no
router shares one with another.

One owner is process-wide, and only one: `proxy_forward(...)` takes a backend
and a prefix and no policy, so the documented defaults are the only bounds it
can carry. Every `proxy_forward` call in a process shares that default-policy
client and its connection pool. Register a route to name your own bounds.

### The forwarding header perimeter

Every proxied request reads one header policy. A buffered request, a streaming
request, and a proxied WebSocket offer apply the same three rules, in this
order:

1. Drop every field the peer's own `Connection` values name. Camber scans all
   repeated `Connection` fields, in any casing, with the padding and separators
   HTTP permits. A fragment that is not a token names no field and is dropped on
   its own, so the valid names beside it still apply.
2. Drop every peer-supplied forwarding field. That is the whole case-insensitive
   `X-Forwarded-` family — `X-Forwarded-Port` and `X-Forwarded-Prefix` stop here
   with `X-Forwarded-For` — plus `Forwarded` and `X-Real-IP`.
3. Drop the fixed hop-by-hop fields: `Connection`, `Keep-Alive`,
   `Proxy-Authenticate`, `Proxy-Authorization`, `Proxy-Connection`, `TE`,
   `Trailer`, `Transfer-Encoding`, `Upgrade`, and `Host`.

An ordinary proxied request then carries Camber's own metadata: one
`X-Forwarded-For` and one `X-Real-IP` naming the peer the transport reported,
one `X-Forwarded-Host` carrying the peer's `Host` field, and one
`X-Forwarded-Proto` naming the scheme the request arrived over. A field whose
source is absent is not sent: no `X-Forwarded-For` or `X-Real-IP` without a
reported peer address, and no `X-Forwarded-Host` for a request that carried no
`Host` field, such as an HTTP/2 request that states only `:authority`. An
upstream reads each field it receives once. Camber vouches for no forwarding
field it did not write, which is why the whole prefix family stops at this hop.

A proxied WebSocket offer is narrower still. Camber builds its own handshake
fields and forwards only `Authorization`, `Cookie`, and `X-*` fields that the
first two rules left. It adds no forwarding metadata of its own. A handshake
whose `Connection` list cannot be read as tokens is refused `400` at ingress
rather than sanitized — a list Camber cannot read is not one it can honour.

Upstream answers keep their own contract. Camber strips the hop-by-hop fields
and the fields the upstream's own `Connection` names, and nothing else. An
answer never acquires forwarding metadata, and an answer that carries an
`X-Forwarded-` field the upstream wrote reaches the peer unchanged.

### Proxied WebSocket upgrades

A proxy route that receives a WebSocket offer negotiates with its backend
before it answers the peer. Camber sends the offer, waits for the backend's
answer, and validates that answer. Only then does it build the downstream `101`
and register the bridge:

1. Camber admits the peer's offer under the same handshake and Origin rules as
   a direct route.
2. Camber connects to the backend. An `https` backend is reached over TLS. The
   certificate must chain to the public WebPKI roots and name the configured
   host, and ALPN offers HTTP/1.1 only. A TLS failure never falls back to
   plaintext.
3. Camber sends the backend every protocol the peer offered, in the peer's
   order. It does not select a protocol for the backend.
4. The backend's answer must be `101`, with one `Upgrade: websocket`, a valid
   `upgrade` token in `Connection`, and one `Sec-WebSocket-Accept` that matches
   the key Camber sent. It must not name an extension. If it names a protocol,
   that must be exactly one token the peer offered.
5. The downstream `101` names the protocol the backend selected, or none.

Backend negotiation failures are `Proxy` refusals mapped through the route's
rejection policy. Camber answers `502` when the backend refuses, sends an
invalid answer, or cannot be reached. It also answers `502` when the peer's
path holds a traversal segment, or when the configured backend forms no
`http` or `https` target. It answers `504` when the route's
`connect` or `request` deadline expires. A failed backend negotiation reports
no negotiated subprotocol.

Inbound offer validation and bridge registration retain their own rejection
categories. The inbound request `total` also bounds negotiation; its expiry
produces a `RequestTimeout` rejection with default status `408`. A handoff
refusal after successful negotiation retains the backend's selected protocol,
if any. Camber releases the backend connection on every refusal.

A registered bridge frames over the connection negotiated here and never
connects a second time. Bytes the backend sent after its `101` reach the peer.

A direct route selects the first protocol the peer offered. A proxied route
never makes that selection: only the backend selects.

## Host Routing

Use `HostRouter` to dispatch by `Host` header:

```rust
use camber::http::{self, HostRouter, Router};

let mut api = Router::new();
let mut web = Router::new();

let mut hosts = HostRouter::new();
hosts.add("api.example.com", api);
hosts.add("www.example.com", web);

let listener = camber::net::listen("0.0.0.0:8080")?;
http::serve_hosts(listener, hosts)?;
```

Host matching ignores ASCII case and the request's port. Write a host as a bare
name or a bracketed IPv6 literal such as `[::1]`.

`add` itself checks nothing. The terminal `serve*` call refuses two kinds of host
table with `RuntimeError::InvalidArgument`, which names the lowercased host:

- a host added more than once, after lowercasing, such as `A.test` and `a.test`
- a host no request can select: an empty host, a host that is not a valid
  authority (`[::1` or `user@a.test`), or a host with a port (`a.test:8080` or
  `[::1]:8080`)

`ServerBuilder::serve(addr)` refuses before it binds `addr`. The other terminals
refuse before they serve the listener you bound.

## Background Server Lifecycle

The four `serve_background*` functions return `Result<ServerHandle, RuntimeError>`.
The refusal is synchronous — a server that never started has no owner to hand
back — and `ServerHandle` is an armed owner of the server lifecycle. Use the
owner operations according to the transition you need:

```rust
let handle = http::serve_background(listener, router)?;

// Stop admission gracefully, then retain a concrete completion proof.
let completion: camber::http::ServerHandleFuture = handle.shutdown_and_join();
completion.await?;
```

- `shutdown(&self)` requests graceful shutdown without consuming the handle.
- `cancel(&self)` requests forced shutdown without consuming the handle.
- `join(self)` transfers control into `ServerHandleFuture` without stopping admission.
- `shutdown_and_join(self)` requests graceful shutdown, then returns that same concrete future.
- `ServerHandleFuture::shutdown(&self)` and `ServerHandleFuture::cancel(&self)` keep control available after `join`.
- Awaiting `ServerHandle` is the same concrete path as `join` and returns one flat `Result<(), RuntimeError>`.

A `ServerHandleFuture` from `serve_async*` is different. It holds no stop
authority, so its `shutdown()` and `cancel()` do nothing. The future is the
server itself: dropping it commits no stop phase, and it aborts every
connection task the server owns. Only a future from `ServerHandle` carries the
controls and the armed `Drop` below.

Both owner forms from `serve_background*` are armed. Dropping a handle or a
pending future abandons the server: `Drop` commits the forced stop phase and
then publishes `Abort` to the server. The independently running supervisor
retains and joins its owned tasks. An abandoned server is not a cancelled one.
`cancel()` gives up the rest of the aggregate shutdown deadline, but an
abandoned server keeps that time in its forced window. Polling a ready
`ServerHandleFuture` disarms this `Drop` behavior before it returns the
immutable result. A control request after result completion is a no-op.

A successful join proves that each owned accepted transport, connection permit,
and registered WebSocket bridge has completed. It is safe to release resources
whose lifetime is tied to those transport owners after the join returns.

The boundary is deliberately narrower than arbitrary application execution:

- Tokio cancellation cannot preempt non-yielding async code, so the grace deadline bounds escalation to forced cancellation rather than execution time.
- Join is not proof that code blocking a thread has returned. A WebSocket callback that blocks inside a poll or a destructor is not finished, and the outer lifecycle owner reports it as unjoined.
- A joined WebSocket bridge does prove that its callback future completed or was dropped, with its captures and its callback-side `WsConn`. Tasks the callback spawned are not part of that proof.
- Join does not extend runtime teardown or restore a signal watcher after that watcher is gone.

Graceful shutdown lets Hyper finish an in-flight HTTP/1 response, closes
keep-alive progression, and sends HTTP/2 GOAWAY before draining accepted
streams. Forced cancellation may close transports without graceful protocol
completion, but the returned result still waits for cooperatively abortable
owned transport tasks to be joined.

`shutdown()` and `cancel()` are not two speeds of the same request. `shutdown()`
starts the one aggregate deadline — a `ServerBuilder` inside a Camber runtime
shares that runtime's, so a server that begins draining late gets the time that
is left rather than a fresh copy of the grace. `cancel()` starts no grace at
all: the server enters forced termination immediately, under the fixed
forced-join window. Neither request restarts a deadline an earlier transition
already fixed. See
[One aggregate shutdown deadline](runtime.md#one-aggregate-shutdown-deadline).

A server's own answer stays flat — `Cancelled`, `Timeout`, or the fatal error
that ended it — on the handle its caller already holds. The runtime entry point
returns the aggregate for the owners no caller holds a handle for.

Every `ServerBuilder` dimension has a default and every default is finite except
the connection limit, which is unbounded when omitted. A production service
should set a finite connection limit; see
[`connection_limit`](runtime.md#runtime-builder).

## gRPC

With the `grpc` feature, register tonic-generated services via `GrpcRouter`:

```rust
use camber::http::{GrpcRouter, Router};

let greeter = greeter_service::serve(MyGreeter);
let grpc = GrpcRouter::new().add_service(greeter);

let mut router = Router::new();
router.grpc(grpc);
```

Any tonic service that implements `NamedService` works with `add_service`. Camber dispatches
requests with `content-type: application/grpc` by matching the URI path prefix against
registered service names.

### Reflection

Register tonic's reflection service alongside your application services:

```rust
let greeter = greeter_service::serve(MyGreeter);

let reflection = tonic_reflection::server::Builder::configure()
    .register_encoded_file_descriptor_set(proto::FILE_DESCRIPTOR_SET)
    .build_v1()
    .unwrap();

let grpc = GrpcRouter::new()
    .add_service(greeter)
    .add_service(reflection);
```

Include the file descriptor set in your proto module:

```rust
mod proto {
    tonic::include_proto!("greeter");

    pub const FILE_DESCRIPTOR_SET: &[u8] =
        tonic::include_file_descriptor_set!("greeter_descriptor");
}
```

### Health Checks

Register tonic's health service for gRPC health checking protocol support:

```rust
let (health_reporter, health_service) = tonic_health::server::health_reporter();
health_reporter
    .set_service_status("greeter.Greeter", tonic_health::ServingStatus::Serving)
    .await;

let grpc = GrpcRouter::new()
    .add_service(greeter)
    .add_service(health_service);
```

### Auth via Camber Middleware

Camber middleware runs before gRPC dispatch. Use it for auth instead of tonic interceptors:

```rust
router.use_middleware(|req, next| {
    let has_auth = req
        .headers()
        .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
    let response = has_auth.then(|| next.call(req));
    async move {
        match response {
            Some(response) => Ok(response.await),
            None => Response::text(401, "unauthorized"),
        }
    }
});
router.grpc(grpc);
```

This example checks header presence only. Validate the credentials before calling `next.call(req)` in an application.

Middleware acts as a gate: it sees the request headers but not the gRPC response body, which
streams directly from tonic.

### Middleware Interaction

gRPC requests pass through the middleware gate before reaching tonic. The gate constructs an
owned `Request` from the hyper request only when middleware is registered — zero overhead when
there is none. This is a gate-only path: middleware can short-circuit (return 401, 403, 429)
but cannot wrap or rewrite the streaming response body, which streams directly from tonic.

### gRPC handoff

Camber coordinates a gRPC call only until tonic commits its response head.

Up to that head the call runs under the same admitted operation every other request
does. Its payload reaches tonic as a `GrpcRequestBody`, which carries the effective
upload budget — byte maximum, quiet interval, lifetime — and the request's own
body-idle interval. One coordinator then reads four sources: a terminal that body
fixed, the request total, the server's shutdown or cancellation, and tonic's head.
They are not ranked against each other. Each reaches the operation's one set-once
response commitment, and the first one there owns the answer — tonic takes it as
it crosses the handoff, a cause takes it where it is read. A cause that took the
commitment cancels the tonic future. A body bound or the request total answers
through the route's rejection mapper, exactly once. A cancellation or an expired
shutdown deadline answers an unmapped `503`. A cause that finds the commitment
taken maps nothing. Application work inside tonic may already have run;
cancellation makes no rollback claim.

A head that took the commitment is committed as tonic produced it, and the RPC is
tonic's from there:

- A later upload failure ends tonic's request stream with the typed `RuntimeError`
  the owner that measured the bound named. Tonic converts it to an RPC status.
  Camber maps nothing.
- A later download byte, idle, total, disconnect, or shutdown terminal comes from
  Camber's outer response body. It ends or resets that one HTTP/2 stream and
  records the typed direction terminal. It does not synthesize `grpc-status`,
  replace tonic's trailers, or call the rejection mapper.
- The request total is unreachable past the committed head. Response body time
  belongs to the download `TransferBudget`.

Tonic's response headers and trailers pass through unchanged.

Long-lived streaming RPCs answer to the request policy in force. The server default
is a 30-second request total, which bounds head acquisition, and a 30-second
body-idle interval, which bounds a retained upload's quiet time. A service whose
streams outlive either needs a wider `RequestBudget` on the runtime, server, host,
or router that serves it, and a download `TransferBudget` wide enough for the
answers it streams.

### gRPC transfer bounds

All four native forms use the same bounds. Each bound acts in one phase.

Before tonic's head is committed:

- An upload that crosses its byte maximum, quiet interval, or lifetime takes
  the commitment. This is true also when tonic has produced a head that is not
  committed yet. The route's mapper answers once: `413` (`BodyLimit`) for bytes,
  `408` (`BodyTimeout`) for the quiet interval or the lifetime.
- A request total that expires answers `408` (`RequestTimeout`) once. An upload
  that completed earlier does not restart it.

After tonic's head is committed:

- **Bidirectional.** An upload that is still open and crosses its byte
  maximum, quiet interval, or lifetime ends tonic's request stream with the
  typed error. Tonic changes that error to a status and writes it in the
  trailers. Camber maps nothing.
- **Client-streaming.** A method can answer before the request stream ends and
  continue to read it. While its one reply has not been delivered, the upload
  keeps its bounds. An upload that crosses its byte maximum, quiet interval, or
  lifetime ends the method's request stream with the typed error. The reply
  that follows keeps the status that tonic committed, and Camber maps nothing.
  When the reply is delivered first, the answer ends the upload: the method
  receives `ChannelClosed`.
- **Unary and server-streaming.** Tonic reads the whole request before the
  method runs. No upload stays open, and the request total cannot end a
  committed answer.
- **Download, all forms.** A reply that crosses the byte maximum, a stream that
  stays quiet past its interval, or a stream that outlives its lifetime resets
  that one HTTP/2 stream. The head stays, Camber writes no `grpc-status`, and no
  mapper runs. The other streams on the connection continue.
- A unary or client-streaming answer is ready when its head commits, so its
  download quiet interval cannot expire. Its download lifetime can.
- The two directions have separate timers. Progress in one direction does not
  renew the quiet interval of the other. Progress does not renew a lifetime.

A status that a streaming method returns while it keeps its response stream
open goes to the peer immediately: the trailers end tonic's body.

### gRPC cancellation and shutdown

All four native forms settle a peer reset and a server stop the same way. Each
stop acts in one phase.

Before tonic's head is committed:

- A peer that resets the stream ends the call. No head commits, no mapper runs,
  and the other streams on the connection continue.
- `cancel()` takes the commitment. The peer gets `503` with no `grpc-status`,
  and no mapper runs.
- `shutdown()` does not end an accepted call. New connections are refused, and
  tonic's head commits when it is ready.
- An expired aggregate deadline takes the commitment. The peer gets `503` with
  no `grpc-status`, and no mapper runs.

After tonic's head is committed:

- A peer reset ends only that stream's answer. The other streams continue.
- `cancel()` resets that one stream. Camber writes no `grpc-status`, and no
  mapper runs.
- `shutdown()` lets the answer finish inside the grace, with tonic's trailers.
- An answer that cannot move when the aggregate deadline expires is ended by
  the forced abort, which closes the connection.

A unary answer is held at the same body boundary as a streamed one. Camber owns
each call until its last frame and trailers, not until tonic returns its
response. Every call records one completion, releases each direction owner, and
returns its connection permit. The join returns `Ok(())` after a graceful drain,
`Cancelled` after `cancel()`, and `Timeout` after an expired deadline. No stop
restarts the aggregate deadline, and `cancel()` mints none. A reset and a
`cancel()` that arrive together settle on the first one to commit, with the
same cleanup.

### Streaming RPCs

Camber's `GrpcRouter` supports all tonic RPC types — unary, server-streaming,
client-streaming, and bidirectional. The tonic service trait handles streaming internally.
No additional Camber configuration is needed.

All four forms take the same path through Camber:

- The middleware gate runs before tonic. A gate that refuses the call answers it,
  and no service method is entered.
- Request metadata reaches the service. Response head metadata and trailers reach
  the peer as tonic wrote them. This includes a status that a streaming method
  returns after it has sent messages; that status travels in the trailers.
- A path that matches no registered service gets `200` with `grpc-status: 12`
  (`UNIMPLEMENTED`) and `content-type: application/grpc`. Camber records this
  answer once, under `protocol="grpc"` and `origin="grpc"`, and does not call the
  rejection mapper.

`camber-build`'s `{service}_service` async wrapper covers unary services only. A
service carrying a streaming method gets an empty `{service}_service` module whose
documentation names each streaming method and the tonic trait to implement instead.
Implement `{service}_server::{Service}` directly for those, as the example below
does. Every other service in the same `.proto` file keeps its wrapper, so a unary
wrapper and a service with all four forms compile side by side.

For server-streaming responses that push from a background task, use `tokio_stream::wrappers::ReceiverStream`
to adapt a `tokio::sync::mpsc::Receiver` into a `Stream`. The return type is the stream alias
generated by tonic for your service method:

```rust
type ServerStreamStream = ReceiverStream<Result<MyReply, tonic::Status>>;

async fn server_stream(
    &self,
    request: tonic::Request<MyRequest>,
) -> Result<tonic::Response<Self::ServerStreamStream>, tonic::Status> {
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    camber::spawn_async(async move {
        let _ = tx.send(Ok(MyReply { /* ... */ })).await;
    });
    Ok(tonic::Response::new(ReceiverStream::new(rx)))
}
```

### Testing gRPC Services

Use `runtime::test()` or `common::test_runtime()` with `serve_background` or the test helpers:

```rust
#[test]
fn grpc_responds() {
    common::test_runtime()
        .header_timeout(Duration::from_millis(500))
        .shutdown_timeout(Duration::from_secs(2))
        .run(|| {
            let grpc = GrpcRouter::new().add_service(greeter_service::serve(MyGreeter));
            let mut router = Router::new();
            router.grpc(grpc);

            let addr = common::spawn_server(router);
            std::thread::sleep(Duration::from_millis(50));

            let reply = common::block_on(async {
                let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
                    .unwrap()
                    .connect()
                    .await
                    .unwrap();
                let mut client = greeter_client::GreeterClient::new(channel);
                client
                    .say_hello(tonic::Request::new(HelloRequest { name: "Test".into() }))
                    .await
            });

            assert_eq!(reply.unwrap().into_inner().message, "Hello, Test!");
            runtime::request_shutdown();
        })
        .unwrap();
}
```

Key patterns:
- `common::test_runtime()` returns a `RuntimeBuilder` with short timeouts
- `common::spawn_server(router)` binds to port 0 and returns the address
- `common::block_on(future)` bridges async into the sync `run()` closure
- Call `runtime::request_shutdown()` at the end to tear down cleanly

## Static Files

Use `router.static_files(prefix, dir)` for small static assets.

```rust
let mut router = Router::new();
router.static_files("/assets", "./public");
router.static_files_with_limit("/small", "./tiny", 64 * 1024)?;
```

Files are fully buffered into memory before sending. This is a convenience for
small assets, not a streaming file server.

Every read is bounded. `static_files` uses the eight-MiB default;
`static_files_with_limit` names its own maximum and refuses zero at
registration, so no request reaches the filesystem under a maximum nothing
accepted. A file past the maximum is refused as an internal service failure
carrying the typed `ByteBoundary::StaticFile` cause: a root holding content the
service cannot answer with is the operator's configuration, not the peer's
request. The maximum applies to actual bytes read, so a file that grew after it
was measured is still refused on the chunk that crosses.

`static_files_unbounded(prefix, dir)` is the explicit opt-out and the only
routed spelling that removes the ceiling. Every matched file is retained in
memory whatever its size, so it belongs to a root the operator controls. A root
untrusted input can write to makes the file's author the author of this
process's memory use.

### Paths

The captured path is a URL path. Camber decodes it once, one `/`-separated
segment at a time, and then confines the result to the root. `%20` names a
space, `%C3%A9` names `é`, and `%25` names a literal `%`. `+` stays a `+`.

A malformed escape (`%zz`, `%4`, or a trailing `%`) breaks the URI grammar, and
the answer is 400. Camber checks the whole path for one before it decodes any
segment, so the answer does not depend on where the escape is.

A segment names no file, and the answer is 404, when it:

- decodes to bytes that are not UTF-8;
- decodes to `..`, or to a name that holds `/`, `\`, or NUL.

### Content types

Camber chooses `Content-Type` from the file extension and ignores its case.

| Extensions | Content-Type |
| --- | --- |
| `html` | `text/html` |
| `css` | `text/css` |
| `js`, `mjs`, `cjs` | `text/javascript` |
| `json`, `map` | `application/json` |
| `txt` | `text/plain` |
| `csv` | `text/csv` |
| `xml` | `application/xml` |
| `png` | `image/png` |
| `jpg`, `jpeg` | `image/jpeg` |
| `gif` | `image/gif` |
| `svg` | `image/svg+xml` |
| `ico` | `image/x-icon` |
| `webp` | `image/webp` |
| `avif` | `image/avif` |
| `wasm` | `application/wasm` |
| `woff`, `woff2`, `ttf`, `otf` | `font/woff`, `font/woff2`, `font/ttf`, `font/otf` |
| `pbf` | `application/x-protobuf` |
| `mp4`, `webm` | `video/mp4`, `video/webm` |
| `mp3` | `audio/mpeg` |
| `pdf` | `application/pdf` |

Every other extension, and a file without one, is `application/octet-stream`.

### Ranges

A static mount answers one byte range. Each answer from a mount carries
`Accept-Ranges: bytes`.

| Request | Answer |
| --- | --- |
| `Range: bytes=a-b`, `bytes=a-`, or `bytes=-n` that holds at least one byte | 206 with exactly that window and `Content-Range: bytes a-b/len` |
| a range past the end of the file | 206; the window stops at the last byte |
| a first position at or past the end, any range of an empty file, or `bytes=-0` | 416 with `Content-Range: bytes */len` |
| several ranges, a malformed or reversed range, or another unit | 200 with the whole file |
| any `Range` together with `If-Range` | 200 with the whole file |

The unit matches without case, and optional whitespace may surround each range.
Camber issues no validators, so it cannot evaluate `If-Range` and always
answers it with the whole file.

The maximum still applies. A window longer than the maximum is clamped to it,
and `Content-Range` states the clamped window. The unbounded spellings never
clamp. A request for the whole file still gets the over-maximum refusal.

Camber measures the file it opened. If the file is shorter than its measured
length when Camber reads the window, the read fails with `RuntimeError::Io` of
kind `UnexpectedEof`, and the peer gets a 500. Camber never sends a
`Content-Range` that the body does not match.

`compression::auto()` does not compress a response that carries
`Content-Range`. When it compresses a whole file, it removes `Accept-Ranges`.

### Serving one file directly

`http::static_file(base_dir, url_path)` describes one file. Each setter
consumes the description and returns it, and `serve()` is the async terminal.
The routed family serves through the same owner.

```rust
let answer = camber::http::static_file(std::path::Path::new("./public"), "video.mp4")
    .max_bytes(1024 * 1024)?
    .ranges(req)
    .serve()
    .await?;
```

- `max_bytes(n)` sets the maximum. It returns `RuntimeError::InvalidArgument`
  when `n` is zero.
- `unbounded()` removes the maximum.
- `ranges(&Request)` reads `Range` and `If-Range` immediately and answers them
  as a static mount does. The description keeps no borrow of the request.

Without `ranges`, the answer is always the whole file and carries no
`Accept-Ranges`. `http::serve_file`, `http::serve_file_with_limit`, and
`http::serve_file_unbounded` are shorthands for the description without
ranges.

```rust
let answer = camber::http::serve_file(std::path::Path::new("./public"), "index.html").await?;
```

All three are `async` and fallible because the work they do is blocking and
unbounded. Each requires an entered Tokio runtime and returns
`RuntimeError::NoRuntime` before touching the filesystem when there is none.
Each copies its paths into owned values and runs path confinement, measurement,
and the checked read inside `spawn_blocking`, so no filesystem work ever runs on
a Tokio worker.

A caller that stops waiting — an expired request deadline, a cancelled request,
a shutdown — stops Camber waiting and nothing more. The blocking worker keeps
its own paths and its own buffer until it returns; Camber never reports it as
terminated.
