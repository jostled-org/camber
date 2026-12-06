//! A handler panic ends its own request, and the server keeps serving.
//!
//! The same journey on both protocol versions, because they reach the panic
//! through different owners: HTTP/2 polls each stream's service future in its
//! own task, and HTTP/1 polls it inside the connection task the server
//! supervises. The contract is one: the signal resolves `StreamReset`, the
//! payload is recorded at ERROR, and only that request's transport ends.

use super::fixture::{BOUND, bounded};
use super::http2_stream_reset::H2Session;
use super::peer::{send, start_request};
use super::routes::{READY_PATH, probe_router, route_panicking};
use super::servers::with_owned_handle;
use crate::common::{TraceCapture, capture_events};
use camber::http::{DisconnectCause, ServerHandle};
use futures_util::FutureExt;
use std::net::SocketAddr;

/// The route each case's handler panics on.
const PANIC_PATH: &str = "/panic";

/// The HTTP/1 case's payload. Distinct per case, because it is also the needle
/// each capture records by, and both cases may run at once in this binary.
const HTTP1_PAYLOAD: &str = "handler panic payload over HTTP/1";

/// The HTTP/2 case's payload.
const HTTP2_PAYLOAD: &str = "handler panic payload over HTTP/2";

/// The fixed sentence production records a caught handler panic under.
const PANIC_SENTENCE: &str = "HTTP handler panicked";

/// Require that the server still admits and serves a new connection, and that
/// its handle has not finished.
///
/// The request comes first, so the handle is read after the server has had a
/// full request's time to act on the panic. A supervisor that took the panic
/// as fatal closes admission and drains, and either one shows here.
fn assert_still_serving(addr: SocketAddr, handle: ServerHandle) {
    let next = send(
        addr,
        "GET",
        READY_PATH,
        "the request on a new connection after the handler panic",
    );
    assert_eq!(
        next.status, 200,
        "a new connection after the handler panic missed the router"
    );
    let mut completion = Box::pin(handle.join());
    let finished = completion.as_mut().now_or_never();
    assert!(
        finished.is_none(),
        "the server finished after a handler panic: {finished:?}"
    );
}

/// Require exactly one ERROR record of the caught panic carrying `payload`.
fn assert_panic_recorded(capture: &TraceCapture, payload: &str) {
    assert!(
        capture.recorded(&[PANIC_SENTENCE, payload, "metadata_level=ERROR"]),
        "the handler panic was not recorded at ERROR with its payload: {:?}",
        capture.events()
    );
}

#[test]
fn http1_handler_panic_ends_only_its_connection() {
    let capture = capture_events(HTTP1_PAYLOAD);
    let mut router = probe_router();
    let panicking = route_panicking(&mut router, PANIC_PATH, HTTP1_PAYLOAD);

    let (cause, answered) = with_owned_handle(router, |addr, handle| {
        let mut client = start_request(addr, PANIC_PATH);
        let cause = panicking.cause();
        let answered = crate::common::read_until_closed(&mut client, BOUND)
            .expect("the panicking request's connection never closed");
        assert_still_serving(addr, handle);
        (cause, answered)
    });

    assert_eq!(
        cause,
        DisconnectCause::StreamReset,
        "an HTTP/1 handler panic on a live connection did not resolve StreamReset"
    );
    assert!(
        answered.is_empty(),
        "the server answered a request whose handler panicked: {:?}",
        String::from_utf8_lossy(&answered)
    );
    assert_panic_recorded(&capture, HTTP1_PAYLOAD);
}

#[test]
fn http2_handler_panic_ends_only_its_stream() {
    let capture = capture_events(HTTP2_PAYLOAD);
    let mut router = probe_router();
    let panicking = route_panicking(&mut router, PANIC_PATH, HTTP2_PAYLOAD);

    let (cause, reset, reused_status) = with_owned_handle(router, |addr, handle| {
        let mut session = H2Session::open(addr);
        let (response, send_half) = bounded(
            "the HTTP/2 panic request to start",
            session.start(PANIC_PATH),
        );
        let answer = bounded("the panicking stream to end", response);
        drop(send_half);
        let cause = panicking.cause();
        // The same connection answering next is what proves the panic ended the
        // stream rather than the transport.
        let reused_status = session.status(READY_PATH);
        session.close();
        assert_still_serving(addr, handle);
        let reset = answer.err().and_then(|error| error.reason());
        (cause, reset, reused_status)
    });

    assert_eq!(
        cause,
        DisconnectCause::StreamReset,
        "an HTTP/2 handler panic did not resolve StreamReset"
    );
    assert!(
        reset.is_some(),
        "the panicking stream was answered instead of reset"
    );
    assert_eq!(
        reused_status, 200,
        "the HTTP/2 connection did not survive its stream's handler panic"
    );
    assert_panic_recorded(&capture, HTTP2_PAYLOAD);
}
