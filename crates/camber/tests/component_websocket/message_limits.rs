//! What a limited direct route's send operations do with a message one byte
//! past the route's limit, and with one exactly at it.
//!
//! Every row enters through `Router::ws_with_limit`, a real upgrade, and the
//! connection the production callback was handed, so the sender, the facade,
//! the queue, and the socket under each claim are the ones an application
//! reaches. The peer is the admission oracle: a refused message that entered
//! the queue anyway is the first frame the peer reads, ahead of the valid one
//! the row sent after it. The allocation oracle measures the caller's own
//! thread across one poll of each refused operation; an admitted borrowed copy
//! at the limit is its sensitivity control. A connection whose peer has left
//! still answers an oversized message with the limit, not the closure.

#![cfg(feature = "ws")]

use crate::common::{
    BINARY, LARGE_PAYLOAD, TEXT, assert_released_leaving_the_sibling, lifecycle_event,
    limited_direction_row, on_ws_executors, payload_bytes, read_async_ws_frame_or_eof, utf8_text,
    witnessed_payload,
};
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
use crate::common::{measure_outcome, poll_send_once};
use camber::RuntimeError;
use camber::http::{Bytes, WsConn, WsSender};
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
use std::task::Poll;
use tokio::net::TcpStream;

/// The route's byte limit.
///
/// Large enough that one payload-sized copy cannot hide inside the refusal
/// allowance below, and even, so a text of exactly this many bytes is built
/// from two-byte characters.
const LIMIT: usize = LARGE_PAYLOAD;

/// One byte past the route's limit.
const OVER: usize = LIMIT + 1;

/// The capacity the row's outbound queue is given.
///
/// Room for every boundary admission the row makes before it reads, so a
/// queue that filled cannot be mistaken for a refusal.
const BUFFER: usize = 4;

/// How many bytes a refused operation may allocate on the caller's thread.
///
/// One page: a refusal builds an error and nothing else, and a copy of the
/// offered payload is two hundred and fifty-six times this.
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
const REFUSAL_ALLOWANCE: u64 = 4096;

/// The tag the shared-ownership row's payload carries.
const SHARED_OWNER_TAG: u8 = 0x41;

/// Every send operation a limited connection exposes.
#[derive(Clone, Copy, Debug)]
enum Method {
    Send,
    TrySend,
    SendBinary,
    TrySendBinary,
    SendShared,
    TrySendShared,
    ConnSend,
    ConnSendBinary,
}

impl Method {
    const ALL: [Self; 8] = [
        Self::Send,
        Self::TrySend,
        Self::SendBinary,
        Self::TrySendBinary,
        Self::SendShared,
        Self::TrySendShared,
        Self::ConnSend,
        Self::ConnSendBinary,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Send => "WsSender::send",
            Self::TrySend => "WsSender::try_send",
            Self::SendBinary => "WsSender::send_binary",
            Self::TrySendBinary => "WsSender::try_send_binary",
            Self::SendShared => "WsSender::send_shared_binary",
            Self::TrySendShared => "WsSender::try_send_shared_binary",
            Self::ConnSend => "WsConn::send",
            Self::ConnSendBinary => "WsConn::send_binary",
        }
    }

    /// The opcode a frame admitted through this method reaches the peer with.
    const fn opcode(self) -> u8 {
        match self {
            Self::Send | Self::TrySend | Self::ConnSend => TEXT,
            Self::SendBinary
            | Self::TrySendBinary
            | Self::SendShared
            | Self::TrySendShared
            | Self::ConnSendBinary => BINARY,
        }
    }

    /// The tag a boundary payload sent through this method carries, so a
    /// frame read at the peer names the method that admitted it.
    const fn tag(self) -> u8 {
        match self {
            Self::Send => b'a',
            Self::TrySend => b'b',
            Self::SendBinary => b'c',
            Self::TrySendBinary => b'd',
            Self::SendShared => b'e',
            Self::TrySendShared => b'f',
            Self::ConnSend => b'g',
            Self::ConnSendBinary => b'h',
        }
    }

    /// Whether `answered` is how this method reports an ended connection.
    ///
    /// The facade keeps the broken pipe it has always reported; the sender
    /// names the closure.
    fn reports_closure(self, answered: &Result<(), RuntimeError>) -> bool {
        match (self, answered) {
            (Self::ConnSend | Self::ConnSendBinary, Err(RuntimeError::Io(error))) => {
                error.kind() == std::io::ErrorKind::BrokenPipe
            }
            (Self::ConnSend | Self::ConnSendBinary, _) => false,
            (_, answered) => matches!(answered, Err(RuntimeError::WebSocketClosed(_))),
        }
    }

    /// Offer `offer` through this method, waiting where the method waits.
    async fn offer(
        self,
        connection: &WsConn,
        sender: &WsSender,
        offer: &Offer,
    ) -> Result<(), RuntimeError> {
        match self {
            Self::Send => sender.send(&offer.text).await,
            Self::TrySend => sender.try_send(&offer.text),
            Self::SendBinary => sender.send_binary(&offer.binary).await,
            Self::TrySendBinary => sender.try_send_binary(&offer.binary),
            Self::SendShared => sender.send_shared_binary(offer.shared.clone()).await,
            Self::TrySendShared => sender.try_send_shared_binary(offer.shared.clone()),
            Self::ConnSend => connection.send(&offer.text).await,
            Self::ConnSendBinary => connection.send_binary(&offer.binary).await,
        }
    }

    /// Offer `offer` through this method with exactly one poll.
    ///
    /// What a measured window runs: a waiting send is built and polled on
    /// this thread, so its cost is measured and not only its construction.
    #[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
    fn poll_offer(
        self,
        connection: &WsConn,
        sender: &WsSender,
        offer: &Offer,
    ) -> Poll<Result<(), RuntimeError>> {
        match self {
            Self::Send => poll_send_once(sender.send(&offer.text)),
            Self::TrySend => Poll::Ready(sender.try_send(&offer.text)),
            Self::SendBinary => poll_send_once(sender.send_binary(&offer.binary)),
            Self::TrySendBinary => Poll::Ready(sender.try_send_binary(&offer.binary)),
            Self::SendShared => poll_send_once(sender.send_shared_binary(offer.shared.clone())),
            Self::TrySendShared => Poll::Ready(sender.try_send_shared_binary(offer.shared.clone())),
            Self::ConnSend => poll_send_once(connection.send(&offer.text)),
            Self::ConnSendBinary => poll_send_once(connection.send_binary(&offer.binary)),
        }
    }
}

/// One message of an exact encoded length, in every shape a method takes.
struct Offer {
    /// Exactly the length in UTF-8 bytes, mostly two-byte characters, so a
    /// limit counted in characters admits it.
    text: Box<str>,
    binary: Box<[u8]>,
    /// Built before any measured window, so a window measures the clone it
    /// admits and not the copy that made it.
    shared: Bytes,
}

impl Offer {
    fn sized(len: usize, tag: u8) -> Self {
        let binary = payload_bytes(len, tag);
        Self {
            text: utf8_text(len, tag),
            shared: Bytes::copy_from_slice(&binary),
            binary,
        }
    }

    /// The bytes a frame admitted through `method` carries.
    fn expected(&self, method: Method) -> &[u8] {
        match method.opcode() {
            TEXT => self.text.as_bytes(),
            _ => &self.binary,
        }
    }
}

/// The failure an answer is, unless it is the exact one-over refusal.
fn one_over_refusal(answered: &Result<(), RuntimeError>, what: &str) -> Option<String> {
    match answered {
        Err(RuntimeError::WebSocketMessageTooLarge { limit, attempted })
            if (*limit, *attempted) == (LIMIT, OVER) =>
        {
            None
        }
        other => Some(format!(
            "{what}: answered {other:?} rather than WebSocketMessageTooLarge {{ limit: {LIMIT}, attempted: {OVER} }}"
        )),
    }
}

// 1.T3
#[test]
fn limited_sender_methods_refuse_without_admission_or_copy() {
    on_ws_executors(|| async {
        limited_direction_row(
            LIMIT,
            BUFFER,
            |_fixture, mut peer, mut connection| async move {
                let sender = connection.sender();
                let mut failures = Vec::new();
                refuse_one_over_through_every_method(&connection, &sender, &mut failures).await;
                #[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
                refuse_without_copy(&connection, &sender, &mut failures);
                admit_the_limit_through_every_method(
                    &connection,
                    &sender,
                    &mut peer,
                    &mut failures,
                )
                .await;
                #[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
                observe_an_admitted_copy(&sender, &mut peer, &mut failures).await;
                refuse_a_shared_payload_and_release_it(&sender, &mut failures).await;
                drop(peer);
                let ended =
                    lifecycle_event("the receive after the peer left", connection.recv()).await;
                assert_eq!(ended, None, "the connection outlived its peer");
                refuse_one_over_after_the_end(&connection, &sender, &mut failures).await;
                assert!(
                    failures.is_empty(),
                    "limited sender rows failed:\n{}",
                    failures.join("\n")
                );
                drop((sender, connection));
            },
        )
        .await;
    });
}

/// Every method still refuses one byte past the limit once the connection has
/// ended, while the same method at the limit reports the closure.
///
/// The at-limit answer is the control: it proves each method saw the ended
/// connection, so the oversize answer is the limit outranking that state and
/// not a connection that was still live.
async fn refuse_one_over_after_the_end(
    connection: &WsConn,
    sender: &WsSender,
    failures: &mut Vec<String>,
) {
    let over = Offer::sized(OVER, b'v');
    let exact = Offer::sized(LIMIT, b'w');
    for method in Method::ALL {
        let what = format!("{} one byte past the limit after the end", method.label());
        let answered = lifecycle_event(&what, method.offer(connection, sender, &over)).await;
        failures.extend(one_over_refusal(&answered, &what));
        let what = format!("{} at the limit after the end", method.label());
        let answered = lifecycle_event(&what, method.offer(connection, sender, &exact)).await;
        match method.reports_closure(&answered) {
            true => {}
            false => failures.push(format!(
                "{what}: answered {answered:?} rather than the method's closure"
            )),
        }
    }
}

/// Every method refuses one byte past the limit with the exact fields, and
/// the connection stays open for what follows.
async fn refuse_one_over_through_every_method(
    connection: &WsConn,
    sender: &WsSender,
    failures: &mut Vec<String>,
) {
    let over = Offer::sized(OVER, b'x');
    for method in Method::ALL {
        let what = format!("{} one byte past the limit", method.label());
        let answered = lifecycle_event(&what, method.offer(connection, sender, &over)).await;
        failures.extend(one_over_refusal(&answered, &what));
    }
}

/// Every method admits exactly the limit, and the peer reads each admitted
/// frame in order and nothing ahead of it.
///
/// Read one at a time: a refused message that was queued anyway is what the
/// peer reads first, and its length names it.
async fn admit_the_limit_through_every_method(
    connection: &WsConn,
    sender: &WsSender,
    peer: &mut TcpStream,
    failures: &mut Vec<String>,
) {
    for method in Method::ALL {
        let what = format!("{} at the limit", method.label());
        let exact = Offer::sized(LIMIT, method.tag());
        match lifecycle_event(&what, method.offer(connection, sender, &exact)).await {
            Ok(()) => {}
            Err(error) => {
                failures.push(format!("{what}: refused with {error}"));
                continue;
            }
        }
        match read_async_ws_frame_or_eof(peer, &what).await {
            Some((opcode, payload)) if opcode == method.opcode() => {
                failures.extend(frame_mismatch(&payload, exact.expected(method), &what));
            }
            Some((opcode, payload)) => failures.push(format!(
                "{what}: the peer read opcode {opcode:#x} with {} bytes",
                payload.len()
            )),
            None => {
                failures.push(format!("{what}: the peer's transport ended"));
                return;
            }
        }
    }
}

/// The failure a delivered payload is, unless it is exactly `expected`.
///
/// Reported rather than asserted, so the matrix names every method whose
/// frame was wrong. The length is what names a queued refusal: it is one byte
/// longer than every admitted frame.
fn frame_mismatch(taken: &[u8], expected: &[u8], what: &str) -> Option<String> {
    match taken == expected {
        true => None,
        false => Some(format!(
            "{what}: the peer read {} bytes rather than the {}-byte admitted payload; first difference at {:?}",
            taken.len(),
            expected.len(),
            taken
                .iter()
                .zip(expected)
                .position(|(took, owed)| took != owed)
        )),
    }
}

/// No refused method copies the offered payload before it refuses.
///
/// One poll each, inside a window that measures only this thread: a check
/// placed after the copy pays a payload-sized allocation first.
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
fn refuse_without_copy(connection: &WsConn, sender: &WsSender, failures: &mut Vec<String>) {
    let over = Offer::sized(OVER, b'y');
    for method in Method::ALL {
        let what = format!("{} measured one byte past the limit", method.label());
        let (measured, polled) = measure_outcome(|| method.poll_offer(connection, sender, &over));
        match polled {
            Poll::Ready(answered) => failures.extend(one_over_refusal(&answered, &what)),
            Poll::Pending => failures.push(format!("{what}: waited rather than refusing")),
        }
        match measured.bytes_total <= REFUSAL_ALLOWANCE {
            true => {}
            false => failures.push(format!(
                "{what}: the refusal allocated {} bytes against an allowance of {REFUSAL_ALLOWANCE}",
                measured.bytes_total
            )),
        }
    }
}

/// The allocation oracle sees a borrowed copy at the limit.
///
/// Without this the refusal bound is unfalsifiable: a window that counted
/// nothing would satisfy it.
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
async fn observe_an_admitted_copy(
    sender: &WsSender,
    peer: &mut TcpStream,
    failures: &mut Vec<String>,
) {
    let what = "the measured borrowed admission at the limit";
    let exact = Offer::sized(LIMIT, b'z');
    let (measured, answered) = measure_outcome(|| sender.try_send_binary(&exact.binary));
    match answered {
        Ok(()) => {}
        Err(error) => {
            failures.push(format!("{what}: refused with {error}"));
            return;
        }
    }
    let owed = u64::try_from(LIMIT).expect("the limit fits a 64-bit count");
    match measured.bytes_total >= owed {
        true => {}
        false => failures.push(format!(
            "{what}: the oracle counted {} bytes for a {LIMIT}-byte copy",
            measured.bytes_total
        )),
    }
    match read_async_ws_frame_or_eof(peer, what).await {
        Some((BINARY, payload)) => failures.extend(frame_mismatch(&payload, &exact.binary, what)),
        other => failures.push(format!(
            "{what}: the peer read {:?} rather than the admitted frame",
            other.map(|(opcode, payload)| (opcode, payload.len()))
        )),
    }
}

/// Both shared refusals release the clone they were handed, leave the
/// caller's sibling readable, and let the backing go once that sibling does.
async fn refuse_a_shared_payload_and_release_it(sender: &WsSender, failures: &mut Vec<String>) {
    let expected = payload_bytes(OVER, SHARED_OWNER_TAG);
    let (payload, mut witness) = witnessed_payload(&expected, "the refused shared payload");
    let sibling = payload.clone();
    let waited = lifecycle_event(
        "the waiting shared refusal",
        sender.send_shared_binary(payload.clone()),
    )
    .await;
    let immediate = sender.try_send_shared_binary(payload);
    failures.extend(one_over_refusal(
        &waited,
        "the witnessed waiting shared send",
    ));
    failures.extend(one_over_refusal(
        &immediate,
        "the witnessed immediate shared send",
    ));
    assert_released_leaving_the_sibling(&mut witness, sibling, &expected, "the shared refusals")
        .await;
}
