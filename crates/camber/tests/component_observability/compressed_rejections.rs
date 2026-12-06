//! A refusal the compression frame encodes is still the refusal the peer got.
//!
//! The rejection mapper answers inside the chain, so `compression::auto` sees
//! the mapped response on the unwind and may gzip it. The peer then receives
//! the mapped status with an encoded body. The operator record and
//! `http_rejections_total` must name that status: encoding the body changes
//! the representation, not which answer was sent.

use crate::common;

use camber::http::{Rejection, RejectionContext, Request, Response, Router, compression};
use camber::{RuntimeError, runtime};
use common::{
    CountedOutcome, DECLARED_MESSAGE, REJECTION_MESSAGE, WIRE_TIMEOUT, assert_counted,
    assert_field_value, assert_message_is_fixed, only_event,
};
use flate2::read::GzDecoder;
use std::io::Read;
use std::net::SocketAddr;
use std::time::Duration;

/// The route whose declared failure the mapper answers.
const COMPRESSED_PATH: &str = "/compressed-refusal";

/// The status the mapper answers with.
///
/// Not the refusal's default `400`, so a record that names this status names
/// the mapped answer and not the default. Not `200`, because the scrapes are
/// themselves `200` completions.
const COMPRESSED_STATUS: u16 = 422;

/// The fixed sentence a discarded rejection response is recorded under.
const DISCARDED_MESSAGE: &str = "message=rejection response was not sent";

/// How long the private child may take to drive one refusal and two scrapes.
const COMPRESSED_BOUND: Duration = Duration::from_secs(30);

/// The mapped body: text, and well past the frame's 1 KiB floor.
fn mapped_body() -> String {
    "this refusal is long enough for the compression frame to encode. ".repeat(40)
}

/// Read the live metrics endpoint through this root's own client and bound.
fn scrape(addr: SocketAddr) -> common::HttpResponse {
    common::request(addr, "GET", "/metrics", &[], &[], WIRE_TIMEOUT)
        .expect("the metrics endpoint answered")
}

/// A router whose compression frame wraps a declared failure and its mapper.
fn compressing_router() -> Router {
    let mut router = Router::new();
    router.use_middleware(compression::auto());
    router.get(COMPRESSED_PATH, |_req: &Request| {
        std::future::ready(Err::<Response, RuntimeError>(RuntimeError::BadRequest(
            DECLARED_MESSAGE.into(),
        )))
    });
    router.rejection_mapper(|_rejection: &Rejection, _context: &RejectionContext| {
        Response::text(COMPRESSED_STATUS, &mapped_body())
    })
}

/// Assert the peer got the mapped status with a gzip body that decodes to it.
fn assert_compressed_answer(response: &common::HttpResponse) {
    assert_eq!(response.status, COMPRESSED_STATUS, "mapped status");
    assert_eq!(
        response.header("content-encoding"),
        Some("gzip"),
        "the compression frame encoded the mapped body"
    );
    let mut decoded = String::new();
    GzDecoder::new(response.body.as_ref())
        .read_to_string(&mut decoded)
        .expect("the encoded body is gzip");
    assert_eq!(
        decoded,
        mapped_body(),
        "the decoded body is the mapped body"
    );
}

/// Assert the refusal was recorded as sent, under the mapped status.
fn assert_sent_record(capture: &common::TraceCapture) {
    let label = "compressed rejection response";
    let events = capture.events();
    let event = only_event(&events, REJECTION_MESSAGE, label);
    assert_field_value(event, "kind", "application", label);
    assert_field_value(event, "status", &COMPRESSED_STATUS.to_string(), label);
    assert_message_is_fixed(event, REJECTION_MESSAGE, label);
    assert!(
        !capture.recorded(&[DISCARDED_MESSAGE]),
        "{label}: a refusal the peer received was recorded as discarded: {events:?}"
    );
}

/// A mapped refusal the compression frame gzips is recorded and counted as sent.
#[test]
fn compressed_rejection_response_is_recorded_and_counted_as_sent() {
    common::run_in_child(
        "compressed_rejections::compressed_rejection_response_is_recorded_and_counted_as_sent",
        "compressed-rejection",
        "COMPRESSED_REJECTION_COMPLETE",
        COMPRESSED_BOUND,
        assert_compressed_rejection,
    );
}

/// Drive one compressed refusal over a registry no sibling test writes into.
///
/// The recorder and the trace subscriber are process-global, and `application`
/// refusals are produced by sibling tests in this binary. The private child
/// keeps every sample and event in this window this journey's own.
fn assert_compressed_rejection() {
    let capture = common::capture_events(COMPRESSED_PATH);

    common::test_runtime()
        .with_metrics()
        .with_tracing()
        .run(|| {
            let addr = common::spawn_server(compressing_router());

            let before = common::rejection_counters(|| scrape(addr));
            let response = common::request(
                addr,
                "GET",
                COMPRESSED_PATH,
                &[("Accept-Encoding", "gzip")],
                &[],
                WIRE_TIMEOUT,
            )
            .expect("the refused request completed");
            assert_compressed_answer(&response);

            let status = COMPRESSED_STATUS.to_string();
            let settled = common::poll_until(WIRE_TIMEOUT, || {
                let now = common::rejection_counters(|| scrape(addr));
                common::delta_by(&before.completions, &now.completions, "status", &status) >= 1
            });
            assert!(settled, "the refused request never completed");
            let after = common::rejection_counters(|| scrape(addr));
            assert_counted(
                &before,
                &after,
                &CountedOutcome {
                    label: "compressed rejection response",
                    kind: "application",
                    status: COMPRESSED_STATUS,
                    rejections: 1,
                    completions: 1,
                },
            );
            assert_sent_record(&capture);

            runtime::request_shutdown();
        })
        .expect("the fixture runtime ran to completion");
}
