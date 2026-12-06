# Net Reference

`camber::net` exposes lower-level networking APIs below the HTTP router layer.

Use these when you want Camber's runtime and shutdown handling, but not the full HTTP server stack.

## Listeners

Create a listener with `net::listen(addr)`.

The first characters of the address select its form:

- `unix:/path/to/socket` binds a Unix domain socket at that path.
- `:port` binds TCP on every IPv4 interface, `0.0.0.0:port`. No resolver runs. `port` must be a number from 0 to 65535, and port 0 lets the OS pick one.
- `host:port` binds TCP on each address that std's `ToSocketAddrs` resolves `host` to. It tries them in order until one binds.

A malformed address, including an empty or invalid `:port` port, returns `RuntimeError::Io` of kind `InvalidInput`. A failed lookup or bind returns `RuntimeError::Io` as the OS reports it.

`Listener` is the shared entrypoint for TCP and Unix socket binding. `ListenerAddr` reports which one you got back.

## TCP

`TcpStream` is the low-level connection type for plain TCP work.

Use the `serve_tcp*` entrypoints when you want Camber to accept connections and hand each connection to your async handler. Use `TcpStream::connect(...)` when you want an outbound connection.

There are separate plain-TCP and TCP+TLS server entrypoints. All of them participate in Camber's normal shutdown handling. Each accept loop stops on either lifecycle signal: a shutdown request, or the root scope closing when your `run` closure returns. Backgrounding one with `camber::spawn_async(...)` therefore ends it at teardown instead of holding the drain open until `shutdown_timeout`.

Outside a Camber runtime the accept loops do not fail. Both lifecycle signals resolve to inert latches that nothing can fire, so that stop condition is simply unreachable and the loop runs until you drop the future. Absence is not refused here because you own the future and can end it that way.

## UDP

`UdpSocket` is the datagram-side equivalent.

Use it directly for bind/connect/send/receive operations. Use `serve_udp` or `serve_udp_on` when you want Camber to run the recv loop for you.

UDP handlers run inline. If you need per-datagram concurrency, spawn from inside the handler.

`send_to` takes any Tokio-resolvable target, so reply with the `SocketAddr` the recv loop gave you:

```rust
serve_udp_on(socket, |datagram, src, socket| async move {
    socket.send_to(&datagram, src).await?;
    Ok(())
})
```

A `&str` target still works and still resolves the same way. Passing the address directly skips formatting and re-parsing an address that was already parsed, on the one call every datagram makes.

The recv loop stops on the same two lifecycle signals as the TCP accept loops, and takes the same absence outcome: with no runtime context both are inert latches, so the loop runs until you drop the future rather than returning an error.

## TLS Streams

`TlsStream` is the TLS equivalent of `TcpStream`. It keeps the same read/write shape and adds peer-certificate inspection for cases like certificate probing or custom validation flows.

## Forwarding

Use `net::forward(a, b)` to copy bytes bidirectionally between two async streams until one side closes.

This is the low-level primitive behind simple tunnel-style forwarding.
