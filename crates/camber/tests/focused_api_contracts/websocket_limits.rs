//! The limited direct-route registration, entered through `Router`.
//!
//! Validation only: no listener, socket, runtime, or peer exists. Whether a
//! registration kept its handler is read from the handler's own captures — a
//! route the router stored holds them, and a refused one has already dropped
//! them — so "nothing was added" and "nothing was replaced" are both answered
//! without serving anything. Propagation of an accepted limit belongs to the
//! live rows in the component and acceptance roots.

use std::cell::Cell;
use std::marker::PhantomPinned;
use std::sync::Arc;

use camber::RuntimeError;
use camber::http::{Request, Router, WsConn};

use crate::probes::require_send;

/// The route every replacement row registers twice.
const HELD_PATH: &str = "/held";

/// Limits refused before any route is touched: zero, and values whose finite
/// write ceiling — one message plus its framing — cannot be computed.
const REFUSED: [usize; 3] = [0, usize::MAX, usize::MAX - 1];

/// Limits a route accepts, including ones below every protocol envelope.
///
/// The route layer imposes no realtime or JSON minimum, so a one-byte limit is
/// as valid here as a frame-length boundary.
const ACCEPTED: [usize; 5] = [1, 2, 125, 126, 65_536];

// 1.T1
#[test]
fn limited_route_registration_validates_before_mutation() {
    let mut failures = Vec::new();
    refused_limits_add_no_route(&mut failures);
    refused_limits_replace_no_ordinary_route(&mut failures);
    refused_limits_replace_no_limited_route(&mut failures);
    accepted_limits_keep_their_handler(&mut failures);
    accepted_callbacks_may_hold_unshared_unpinned_state(&mut failures);
    assert!(
        failures.is_empty(),
        "ws_with_limit validation rows failed:\n{}",
        failures.join("\n")
    );
}

/// How many handles the router holds on one handler's captures.
///
/// The row's own handle is the one subtracted: a stored route adds one, a
/// refused registration adds none.
fn retained_by_router(witness: &Arc<()>) -> usize {
    Arc::strong_count(witness) - 1
}

/// A handler whose captures carry `witness` for as long as the router keeps it.
fn witnessed(
    witness: &Arc<()>,
) -> impl Fn(&Request, WsConn) -> std::future::Ready<Result<(), RuntimeError>>
+ Send
+ Sync
+ 'static
+ use<> {
    let held = Arc::clone(witness);
    move |_: &Request, connection: WsConn| {
        std::hint::black_box(&held);
        drop(connection);
        std::future::ready(Ok(()))
    }
}

/// Register `limit` on `path` with a fresh witness, and hand back the answer
/// and the witness.
fn register_limited(
    router: &mut Router,
    path: &str,
    limit: usize,
) -> (Result<(), RuntimeError>, Arc<()>) {
    let witness = Arc::new(());
    let answered = router.ws_with_limit(path, limit, witnessed(&witness));
    (answered, witness)
}

/// Record a failure unless `answered` is the invalid-argument refusal.
fn expect_refused(answered: &Result<(), RuntimeError>, label: &str, failures: &mut Vec<String>) {
    match answered {
        Err(RuntimeError::InvalidArgument(_)) => {}
        other => failures.push(format!(
            "{label}: answered {other:?} rather than InvalidArgument"
        )),
    }
}

/// Record a failure unless the router holds exactly `expected` handles on the
/// witness.
fn expect_retained(witness: &Arc<()>, expected: usize, label: &str, failures: &mut Vec<String>) {
    let retained = retained_by_router(witness);
    match retained == expected {
        true => {}
        false => failures.push(format!(
            "{label}: the router held {retained} handles on the handler rather than {expected}"
        )),
    }
}

/// A refused limit leaves an empty router empty: the offered handler is
/// dropped, never stored.
fn refused_limits_add_no_route(failures: &mut Vec<String>) {
    for limit in REFUSED {
        let label = format!("refused limit {limit} on a fresh path");
        let mut router = Router::new();
        let (answered, witness) = register_limited(&mut router, "/fresh", limit);
        expect_refused(&answered, &label, failures);
        expect_retained(&witness, 0, &label, failures);
        drop(router);
    }
}

/// A refused limit on a path an ordinary route already owns leaves that route
/// in place, and stores nothing of its own.
fn refused_limits_replace_no_ordinary_route(failures: &mut Vec<String>) {
    for limit in REFUSED {
        let label = format!("refused limit {limit} over an ordinary route");
        let mut router = Router::new();
        let original = Arc::new(());
        router.ws(HELD_PATH, witnessed(&original));
        let (answered, offered) = register_limited(&mut router, HELD_PATH, limit);
        expect_refused(&answered, &label, failures);
        expect_retained(&original, 1, &format!("{label} (original)"), failures);
        expect_retained(&offered, 0, &format!("{label} (offered)"), failures);
    }
}

/// A refused limit on a path a limited route already owns leaves that route
/// in place, and stores nothing of its own.
fn refused_limits_replace_no_limited_route(failures: &mut Vec<String>) {
    for limit in REFUSED {
        let label = format!("refused limit {limit} over a limited route");
        let mut router = Router::new();
        let (installed, original) = register_limited(&mut router, HELD_PATH, ACCEPTED[2]);
        match installed {
            Ok(()) => {}
            Err(error) => failures.push(format!(
                "{label}: the original limited route was refused: {error}"
            )),
        }
        let (answered, offered) = register_limited(&mut router, HELD_PATH, limit);
        expect_refused(&answered, &label, failures);
        expect_retained(&original, 1, &format!("{label} (original)"), failures);
        expect_retained(&offered, 0, &format!("{label} (offered)"), failures);
    }
}

/// Every valid limit, however small, is accepted and keeps its handler.
fn accepted_limits_keep_their_handler(failures: &mut Vec<String>) {
    let mut router = Router::new();
    let witnesses: Vec<(usize, Arc<()>)> = ACCEPTED
        .iter()
        .map(|&limit| {
            let (answered, witness) =
                register_limited(&mut router, &format!("/accepted/{limit}"), limit);
            match answered {
                Ok(()) => {}
                Err(error) => {
                    failures.push(format!("accepted limit {limit}: refused with {error}"))
                }
            }
            (limit, witness)
        })
        .collect();
    for (limit, witness) in &witnesses {
        expect_retained(witness, 1, &format!("accepted limit {limit}"), failures);
    }
    drop(router);
    for (limit, witness) in &witnesses {
        expect_retained(
            witness,
            0,
            &format!("accepted limit {limit} after the router dropped"),
            failures,
        );
    }
}

/// The limited registration takes the same callback bounds `Router::ws` does:
/// a `Send` future that is neither `Sync` nor `Unpin`.
///
/// The state is held across the receive's suspension, so the callback's future
/// itself carries it rather than one of its temporaries.
fn accepted_callbacks_may_hold_unshared_unpinned_state(failures: &mut Vec<String>) {
    let mut router = Router::new();
    match router.ws_with_limit("/unpinned", ACCEPTED[0], unshared_unpinned_callback) {
        Ok(()) => {}
        Err(error) => failures.push(format!(
            "an unshared, unpinned callback was refused: {error}"
        )),
    }
}

/// A callback whose future holds a `Cell` and a `PhantomPinned` across an
/// await.
fn unshared_unpinned_callback(
    _: &Request,
    mut connection: WsConn,
) -> impl Future<Output = Result<(), RuntimeError>> + Send + use<> {
    require_send(async move {
        let unshared = Cell::new(0_u8);
        let pinned = PhantomPinned;
        let received = connection.recv().await;
        unshared.set(u8::from(received.is_some()));
        std::hint::black_box((pinned, unshared));
        Ok(())
    })
}
