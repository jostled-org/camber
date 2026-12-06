//! A transport end is ordered against the server's forced cancellation.
//!
//! The peer's end and the server's `Abort` can both be visible when an admitted
//! body's owner takes its turn. Which one the owner commits depends on which was
//! first. A transport that ended after the server published `Abort` ended because
//! of it, so the forced cancellation is the earlier fact. A transport that ended
//! before `Abort` was the peer's own end, so the peer's disconnect is the earlier
//! fact.
//!
//! Each row holds the body owner at the top of its turn, publishes the two facts
//! in its order, and waits until the server has observed each one. The cancel
//! is observed when the supervisor selects it. The transport end is observed when
//! the connection's transport reader reads the peer's close. Only then is the
//! owner let go, so its one turn reads both facts.

use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use camber::RuntimeError;
use camber::http::mock::{
    InboundTerminal, ResponseCommit, ResponseCommitmentEdge, ScopedTransportEndCommitment,
    ServerStopEdge, UpgradeOwnerEdge, transport_end_commitment,
};
use camber::http::{Request, Response, Router, ServerHandle};

use crate::common;

/// The bound every wait and the server's join is given.
const BOUND: Duration = Duration::from_secs(10);

/// The route whose admitted body the held owner reads.
const PATH: &str = "/admitted";

/// The order one row publishes its two facts in.
#[derive(Clone, Copy, Debug)]
enum Order {
    /// The server publishes `Abort`, then the peer's transport ends.
    AbortThenTransportEnd,
    /// The peer's transport ends, then the server publishes `Abort`.
    TransportEndThenAbort,
}

/// The server-side owners one row holds, and the server they watch.
struct Row {
    label: &'static str,
    addr: SocketAddr,
    owners: std::sync::Arc<ScopedTransportEndCommitment>,
    handle: ServerHandle,
}

/// The server causes the end: the peer closes only after `Abort` was published,
/// so the owner commits the forced cancellation, not the peer's disconnect.
#[tokio::test(flavor = "multi_thread")]
async fn transport_ended_after_abort_commits_forced_cancellation() {
    let committed = Row::served("abort, then transport end")
        .committed_after(Order::AbortThenTransportEnd)
        .await;
    assert_eq!(
        committed,
        Some(ResponseCommit::Cause(InboundTerminal::ForcedCancellation)),
        "a transport that ended after the server published Abort ended because of it",
    );
}

/// The peer causes the end: its transport ended before `Abort` was published,
/// so the owner commits the peer's disconnect, not the later cancellation.
#[tokio::test(flavor = "multi_thread")]
async fn transport_ended_before_abort_commits_disconnect() {
    let committed = Row::served("transport end, then abort")
        .committed_after(Order::TransportEndThenAbort)
        .await;
    assert_eq!(
        committed,
        Some(ResponseCommit::Cause(InboundTerminal::Disconnect)),
        "a transport that ended before the server published Abort is the peer's own end",
    );
}

impl Row {
    /// Serve one buffered route under the row's owners.
    fn served(label: &'static str) -> Self {
        let port = common::reserve_registered(transport_end_commitment);
        let (listener, addr, owners) = port.into_owned_parts();
        let mut router = Router::new();
        router.post(PATH, |req: &Request| {
            let len = req.body().len();
            async move { Response::text(200, &format!("admitted {len}")) }
        });
        let handle = camber::http::server(router)
            .serve_background(listener)
            .expect("owned serving requires a Tokio runtime");
        Self {
            label,
            addr,
            owners,
            handle,
        }
    }

    /// Publish both facts in `order`, let the held owner take one turn over
    /// them, and answer with what it committed.
    async fn committed_after(self, order: Order) -> Option<ResponseCommit> {
        let held = ResponseCommitmentEdge::BeforeResponseCommit;
        let settled = ResponseCommitmentEdge::AfterResponseCommit;
        let supervisor = ServerStopEdge::SupervisorSelectedControl;
        let closed = UpgradeOwnerEdge::PeerClosed;
        let commitment = &self.owners.commitment;
        commitment.pause_once(held).expect("arm the held turn");
        commitment
            .pause_once(settled)
            .expect("arm the settled commit");
        self.owners
            .stop
            .pause_once(supervisor)
            .expect("arm the supervisor's control selection");
        self.owners
            .transport
            .pause_once(closed)
            .expect("arm the transport reader's peer close");

        let peer = self.stalled_peer().await;
        self.paused(commitment.wait_until_paused(held), "the held turn")
            .await;
        match order {
            Order::AbortThenTransportEnd => {
                self.cancel_observed().await;
                self.end_observed(peer).await;
            }
            Order::TransportEndThenAbort => {
                self.end_observed(peer).await;
                self.cancel_observed().await;
            }
        }

        commitment.release(held).expect("release the held turn");
        self.paused(commitment.wait_until_paused(settled), "the settled commit")
            .await;
        let committed = commitment.observed().committed;
        commitment
            .release(settled)
            .expect("release the settled commit");
        self.joined_cancelled().await;
        committed
    }

    /// Connect a peer that sends a head promising more body than it sends.
    async fn stalled_peer(&self) -> TcpStream {
        let addr = self.addr;
        tokio::task::spawn_blocking(move || {
            let mut peer = common::connect(addr).expect("the stalled peer connected");
            common::write_stalled_body(&mut peer, None, "POST", PATH)
                .expect("write a head whose body never finishes");
            peer
        })
        .await
        .expect("the stalled peer settled")
    }

    /// Cancel the server, and wait until its supervisor selected the `Abort`
    /// the cancel published.
    ///
    /// The supervisor stays held there, so the abort it would apply next cannot
    /// take the connection, and the held owner with it, before the row reads
    /// the commitment.
    async fn cancel_observed(&self) {
        self.handle.cancel();
        self.paused(
            self.owners
                .stop
                .wait_until_paused(ServerStopEdge::SupervisorSelectedControl),
            "the supervisor's control selection",
        )
        .await;
    }

    /// Close the peer, and wait until the server's transport reader read it.
    ///
    /// The read fixes the transport's end before the reader reaches its
    /// peer-closed edge, so the end is fixed when this returns.
    async fn end_observed(&self, peer: TcpStream) {
        drop(peer);
        let closed = UpgradeOwnerEdge::PeerClosed;
        self.paused(
            self.owners.transport.wait_until_paused(closed),
            "the transport reader's peer close",
        )
        .await;
        self.owners
            .transport
            .release(closed)
            .expect("release the transport reader's peer close");
    }

    /// Let the supervisor apply the abort, and join the cancelled server.
    async fn joined_cancelled(self) {
        self.owners
            .stop
            .release(ServerStopEdge::SupervisorSelectedControl)
            .expect("release the supervisor's control selection");
        let joined = tokio::time::timeout(BOUND, self.handle.join())
            .await
            .unwrap_or_else(|_| panic!("{}: the cancelled server did not join", self.label));
        assert!(
            matches!(joined, Err(RuntimeError::Cancelled)),
            "{}: a cancelled server joins as cancelled, got {joined:?}",
            self.label,
        );
    }

    /// Wait for one held edge, under the row's bound.
    async fn paused(
        &self,
        paused: impl std::future::Future<Output = Result<(), RuntimeError>>,
        edge: &str,
    ) {
        tokio::time::timeout(BOUND, paused)
            .await
            .unwrap_or_else(|_| panic!("{}: {edge} was never reached", self.label))
            .unwrap_or_else(|error| panic!("{}: waiting on {edge} failed: {error}", self.label));
    }
}
