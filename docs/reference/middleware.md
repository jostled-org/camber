# Middleware Reference

Camber middleware wraps route handlers in registration order.

## Model

- The first middleware registered is the outermost wrapper.
- Middleware receives `(&Request, Next)`.
- Call `next.call(req)` before the async block, then await the returned future inside it.
- Short-circuit by returning a response directly.
- Answer with a `Response` or with `Result<Response, RuntimeError>`. A failure reaches the router's rejection policy instead of becoming a response nothing can classify.

For normal HTTP handlers, middleware wraps the full owned request/response path.
For gRPC, `proxy_stream(...)`, WebSocket upgrades, SSE, and internal routes, middleware may run as
a request gate before the streaming or head-only transport path begins.

```rust,no_run
use camber::http::{Request, Router};

let mut router = Router::new();
router.use_middleware(|req, next| {
    let method = req.method().to_owned();
    let path = req.path().to_owned();
    let response = next.call(req);
    async move {
        let resp = response.await;
        tracing::info!("{} {} -> {}", method, path, resp.status());
        resp
    }
});
```

## Ownership Rule

Neither `req` nor `next` can escape into the returned future. Copy request data and construct the downstream future before `async move`.
For an authorization gate, call `next.call(req)` only after authorization succeeds.

```rust
use camber::http::Response;

router.use_middleware(|req, next| {
    let authorized = req.header("authorization").is_some_and(valid);
    let response = authorized.then(|| next.call(req));
    async move {
        match response {
            Some(response) => Ok(response.await),
            None => Response::text(401, "unauthorized"),
        }
    }
});
```

## Built-In Middleware

### CORS

Quick form:

```rust
use camber::http::cors;

router.use_middleware(cors::allow_origins(&["https://app.example.com"]));
```

Builder form:

```rust
use camber::http::cors;

router.use_middleware(
    cors::builder()
        .origins(&["https://app.example.com"])
        .methods(&["GET", "POST"])
        .headers(&["Content-Type", "Authorization"])
        .credentials()
        .build(),
);
```

### Compression

```rust
use camber::http::compression;

router.use_middleware(compression::auto());
```

Gzips a response when the request accepts `gzip` and the response is text (`text/*`, `application/json`, or `application/xml`), at least 1 KiB, and not already encoded. A response that carries `Content-Range` is sent as it is, because its range counts the unencoded bytes. A gzipped response loses `Content-Length` and `Accept-Ranges`, and gains `Content-Encoding: gzip` and `Vary: Accept-Encoding`.

### Rate Limiting

```rust
use camber::http::rate_limit;

router.use_middleware(rate_limit::per_second(100)?);
router.use_middleware(rate_limit::per_minute(1_000)?);
```

Builder form is available for token/burst control.

### Validation

```rust
use camber::http::validate;

router.use_middleware(validate::json::<CreateUser>());
```

Validates JSON before the handler runs. A body that does not parse becomes a malformed-body rejection, answered by the router's rejection mapper or by the built-in `400`.

## Streaming And Gate-Only Paths

Camber uses one user-facing middleware API, but not every transport shape is wrapped the same way.

- Buffered HTTP handlers: full middleware chain around the owned `Request`
- `proxy_stream(...)`: middleware can inspect params, headers, and connection metadata, then allow or reject before the upstream stream starts
- gRPC: middleware gates on request metadata before tonic receives the streaming body
- WebSocket, SSE, and internal routes: middleware can still short-circuit, but the framework does not buffer request bodies these routes do not use
