//! Which byte limit a live direct WebSocket enforces on what its peer sends,
//! and where that limit comes from.
//!
//! One server carries two limited routes, two host children registering the
//! same path under different limits, an ordinary direct route, and a proxied
//! WebSocket. Every row writes real masked frames on a real socket and reads
//! the answer through the connection the production callback was handed, so
//! the route selection, the bridge, and the framer under each claim are the
//! ones an application reaches. A limit is proved selected by its own exact
//! boundary: each target admits exactly its limit and disconnects one byte
//! past it, and no two targets share a limit.
//!
//! The allocation rows measure a whole limited exchange driven on one
//! current-thread executor, so the framer's allocations land on the measuring
//! thread. A huge declared length must cost what a one-over declaration costs,
//! and a legitimate payload at the limit is the control that shows the oracle
//! sees the framer at all.

#![cfg(feature = "ws")]

use crate::common::{
    BINARY, CLIENT_MASK, CLOSE, DIRECTION_DEADLINE, DirectionHandoff, DirectionTestFixture,
    OwnedServer, PING, PONG, ParkingCallback, RawFrame, TEXT, assert_no_further_payload, echo_ws,
    is_closed_connection_error, on_ws_executors, parking_callback, payload_bytes,
    read_async_ws_frame_or_eof, try_write_async_raw, utf8_text, write_async_ws_frame,
};
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
use crate::common::{LARGE_PAYLOAD, WsExecutor, limited_direction_row, measure_outcome};
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
use allocation_counter::AllocationInfo;
use camber::http::{
    HostRouter, Router, ServerHandle, WsCloseCause, WsMessage, WsReceive, WsReceiver,
};
use tokio::net::TcpStream;

/// The continuation opcode, as it appears on the wire.
const CONTINUATION: u8 = 0x00;

/// The largest payload a control frame may carry.
const CONTROL_PAYLOAD: usize = 125;

/// The payload the ordinary and proxied controls carry: past every limit any
/// target here selects.
const CONTROL_LEN: usize = 4096;

/// A declared length a framer that allocated before refusing would visibly pay
/// for, and that still fits the 64-bit length form.
const HUGE_DECLARATION: u64 = 256 * 1024 * 1024;

/// The route path every host child registers.
const HOST_PATH: &str = "/ws";

/// The ordinary direct route's path.
const ORDINARY_PATH: &str = "/ordinary";

/// The prefix the proxied WebSocket is forwarded under.
const PROXY_PREFIX: &str = "/proxied";

/// The backend route the proxied WebSocket reaches.
const BACKEND_PATH: &str = "/echo";

/// One limited route a peer can reach, and the limit it registered.
#[derive(Clone, Copy)]
struct Target {
    label: &'static str,
    host: Option<&'static str>,
    path: &'static str,
    limit: usize,
}

impl Target {
    async fn connect(self, fixture: &DirectionTestFixture) -> TcpStream {
        match self.host {
            Some(host) => fixture.connect_async_to(host, self.path).await,
            None => fixture.connect_async(self.path).await,
        }
    }
}

/// The smaller limited route on the default router.
const SMALL: Target = Target {
    label: "the small route",
    host: None,
    path: "/small",
    limit: 256,
};

/// The larger limited route on the same router.
const LARGE: Target = Target {
    label: "the large route",
    host: None,
    path: "/large",
    limit: 1024,
};

/// One host child's limited route.
const ALPHA: Target = Target {
    label: "the alpha host child",
    host: Some("alpha.test"),
    path: HOST_PATH,
    limit: 512,
};

/// The other host child's limited route, on the same path.
const BETA: Target = Target {
    label: "the beta host child",
    host: Some("beta.test"),
    path: HOST_PATH,
    limit: 2048,
};

const TARGETS: [Target; 4] = [SMALL, LARGE, ALPHA, BETA];

/// One way a peer's message can cross its route's limit.
#[derive(Clone, Copy)]
enum Overflow {
    /// One binary frame one byte past the limit.
    Binary,
    /// One text frame one byte past the limit in encoded UTF-8.
    Text,
    /// Three continuation fragments, each under the limit, whose sum is one
    /// byte past it.
    Fragmented,
    /// A frame header declaring one byte past the limit, with no payload sent.
    DeclaredOneOver,
    /// A frame header declaring a huge 64-bit length, with no payload sent.
    DeclaredHuge,
}

impl Overflow {
    const ALL: [Self; 5] = [
        Self::Binary,
        Self::Text,
        Self::Fragmented,
        Self::DeclaredOneOver,
        Self::DeclaredHuge,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::Text => "UTF-8 text",
            Self::Fragmented => "fragmented",
            Self::DeclaredOneOver => "one-over declaration",
            Self::DeclaredHuge => "huge declaration",
        }
    }

    /// The wire bytes of a message of exactly `limit` bytes in this shape,
    /// and the opcode and payload the callback must receive.
    ///
    /// A declaration row's admitted message is a whole binary frame: the
    /// claim there is the refusal, and the boundary still has to admit.
    fn exact(self, limit: usize) -> (Box<[u8]>, u8, Box<[u8]>) {
        match self {
            Self::Text => {
                let text = utf8_text(limit, b't');
                let payload: Box<[u8]> = text.as_bytes().into();
                (masked(true, TEXT, &payload), TEXT, payload)
            }
            Self::Fragmented => {
                let payload = payload_bytes(limit, 0x31);
                (fragmented(BINARY, &payload), BINARY, payload)
            }
            Self::Binary | Self::DeclaredOneOver | Self::DeclaredHuge => {
                let payload = payload_bytes(limit, 0x32);
                (masked(true, BINARY, &payload), BINARY, payload)
            }
        }
    }

    /// The wire bytes of this shape's overflow past `limit`.
    fn over(self, limit: usize) -> Box<[u8]> {
        match self {
            Self::Binary => masked(true, BINARY, &payload_bytes(limit + 1, 0x33)),
            Self::Text => masked(true, TEXT, utf8_text(limit + 1, b'u').as_bytes()),
            Self::Fragmented => fragmented(BINARY, &payload_bytes(limit + 1, 0x34)),
            Self::DeclaredOneOver => Box::new(declared_header(declared_len(limit + 1))),
            Self::DeclaredHuge => Box::new(declared_header(HUGE_DECLARATION)),
        }
    }
}

/// One masked client frame.
fn masked(fin: bool, opcode: u8, payload: &[u8]) -> Box<[u8]> {
    RawFrame {
        fin,
        rsv: 0,
        opcode,
        mask: Some(CLIENT_MASK),
        payload,
    }
    .encode()
}

/// One message as three masked fragments: the first carries `opcode`, the
/// other two are continuations, and only the last is final.
fn fragmented(opcode: u8, payload: &[u8]) -> Box<[u8]> {
    let third = payload.len() / 3;
    let (first, rest) = payload.split_at(third);
    let (second, last) = rest.split_at(third);
    [
        masked(false, opcode, first),
        masked(false, CONTINUATION, second),
        masked(true, CONTINUATION, last),
    ]
    .concat()
    .into_boxed_slice()
}

/// A masked binary frame header declaring `declared` payload bytes in the
/// 64-bit length form, and nothing after it.
fn declared_header(declared: u64) -> [u8; 14] {
    let mut header = [0_u8; 14];
    header[0] = 0x80 | BINARY;
    header[1] = 0x80 | 127;
    header[2..10].copy_from_slice(&declared.to_be_bytes());
    header[10..].copy_from_slice(&CLIENT_MASK);
    header
}

fn declared_len(len: usize) -> u64 {
    u64::try_from(len).expect("a declared length fits 64 bits")
}

// 1.T2
#[test]
fn limited_routes_refuse_advertised_and_fragmented_overflow() {
    on_ws_executors(|| async {
        let failures = route_matrix().await;
        assert!(
            failures.is_empty(),
            "limited route rows failed:\n{}",
            failures.join("\n")
        );
    });
    #[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
    {
        let failures = framer_allocation_rows();
        assert!(
            failures.is_empty(),
            "limited framer allocation rows failed:\n{}",
            failures.join("\n")
        );
    }
}

/// Serve every target and control on one server, run every row, and join.
async fn route_matrix() -> Vec<String> {
    let mut backend_router = Router::new();
    backend_router.ws(BACKEND_PATH, echo_ws);
    let backend = OwnedServer::bind(backend_router, "the proxied echo backend").await;
    let (callback, handoff) = parking_callback();
    let hosts = matrix_hosts(&callback, &backend.url());
    let mut failures = Vec::new();
    let collected = &mut failures;
    DirectionTestFixture::run(
        |listener| serve_hosts(listener, hosts),
        |fixture| async move {
            let mut handoff = handoff;
            fixture.hold_callbacks(handoff.take_gate());
            for target in TARGETS {
                for overflow in Overflow::ALL {
                    overflow_row(&fixture, &mut handoff, target, overflow, collected).await;
                }
            }
            control_frame_row(&fixture, &mut handoff, collected).await;
            ordinary_control_row(&fixture, &mut handoff, collected).await;
            proxy_control_row(&fixture, collected).await;
            fixture.shutdown_server();
            match fixture.join_server().await {
                Ok(()) => {}
                Err(error) => collected.push(format!("the limited server did not join: {error}")),
            }
        },
    )
    .await;
    backend.stop_cleanly("the proxied echo backend").await;
    failures
}

/// The default router's two limited routes, ordinary route, and proxy, and
/// the two host children's limited routes.
fn matrix_hosts(callback: &ParkingCallback, backend: &str) -> HostRouter {
    let mut default = Router::new();
    callback.register_limited(&mut default, SMALL.path, SMALL.limit);
    callback.register_limited(&mut default, LARGE.path, LARGE.limit);
    callback.register(&mut default, ORDINARY_PATH);
    default.proxy(PROXY_PREFIX, backend);
    let mut alpha = Router::new();
    callback.register_limited(&mut alpha, ALPHA.path, ALPHA.limit);
    let mut beta = Router::new();
    callback.register_limited(&mut beta, BETA.path, BETA.limit);
    let mut hosts = HostRouter::new();
    hosts
        .add(host_of(ALPHA), alpha)
        .add(host_of(BETA), beta)
        .set_default(default);
    hosts
}

fn host_of(target: Target) -> &'static str {
    target.host.expect("a host child target names its host")
}

fn serve_hosts(listener: tokio::net::TcpListener, hosts: HostRouter) -> ServerHandle {
    camber::http::server_hosts(hosts)
        .policy(
            camber::http::ServerPolicy::default()
                .shutdown_timeout(DIRECTION_DEADLINE)
                .expect("the direction deadline is finite"),
        )
        .serve_background(listener)
        .expect("owned server requires a Tokio runtime")
}

/// One target admits exactly its limit in this shape, then disconnects on
/// this shape's overflow without delivering any of it.
async fn overflow_row(
    fixture: &DirectionTestFixture,
    handoff: &mut DirectionHandoff,
    target: Target,
    overflow: Overflow,
    failures: &mut Vec<String>,
) {
    let label = format!("{} {}", target.label, overflow.label());
    let mut peer = target.connect(fixture).await;
    let (sender, mut receiver) = handoff.connection().await.split();
    let (exact, opcode, payload) = overflow.exact(target.limit);
    let at_limit = format!("{label} at the limit {}", target.limit);
    match write_required(&mut peer, &exact, &at_limit, failures).await {
        true => failures.extend(delivered(&mut receiver, opcode, &payload, &at_limit).await),
        false => return,
    }
    let past_limit = format!("{label} past the limit {}", target.limit);
    offer_overflow(
        &mut peer,
        &overflow.over(target.limit),
        &past_limit,
        failures,
    )
    .await;
    failures.extend(disconnected(&mut receiver, &past_limit).await);
    drop((sender, receiver, peer));
}

/// Control frames keep the protocol's own bound on a limited route: a ping at
/// the control maximum is answered, and one past it disconnects.
async fn control_frame_row(
    fixture: &DirectionTestFixture,
    handoff: &mut DirectionHandoff,
    failures: &mut Vec<String>,
) {
    let what = "a control frame on the small route";
    let mut peer = SMALL.connect(fixture).await;
    let (sender, mut receiver) = handoff.connection().await.split();
    let ping = payload_bytes(CONTROL_PAYLOAD, 0x35);
    match write_required(&mut peer, &masked(true, PING, &ping), what, failures).await {
        true => {}
        false => return,
    }
    match read_async_ws_frame_or_eof(&mut peer, what).await {
        Some((PONG, answer)) if *answer == *ping => {}
        other => failures.push(format!(
            "{what}: a {CONTROL_PAYLOAD}-byte ping was answered with {:?}",
            other.map(|(opcode, answer)| (opcode, answer.len()))
        )),
    }
    let past = "a control frame past the protocol maximum";
    let oversized = payload_bytes(CONTROL_PAYLOAD + 1, 0x36);
    offer_overflow(&mut peer, &masked(true, PING, &oversized), past, failures).await;
    failures.extend(disconnected(&mut receiver, past).await);
    drop((sender, receiver, peer));
}

/// The ordinary direct route on the same server keeps its own policy: a
/// message past every selected limit is delivered whole.
async fn ordinary_control_row(
    fixture: &DirectionTestFixture,
    handoff: &mut DirectionHandoff,
    failures: &mut Vec<String>,
) {
    let mut peer = fixture.connect_async(ORDINARY_PATH).await;
    let (sender, mut receiver) = handoff.connection().await.split();
    let binary = payload_bytes(CONTROL_LEN, 0x37);
    let text: Box<[u8]> = utf8_text(CONTROL_LEN, b'o').as_bytes().into();
    for (opcode, payload, what) in [
        (BINARY, &binary, "the ordinary route's binary control"),
        (TEXT, &text, "the ordinary route's text control"),
    ] {
        match write_required(&mut peer, &masked(true, opcode, payload), what, failures).await {
            true => failures.extend(delivered(&mut receiver, opcode, payload, what).await),
            false => return,
        }
    }
    drop((sender, receiver, peer));
}

/// The proxied WebSocket on the same server keeps its own policy: a message
/// past every selected limit crosses to the backend and back whole.
async fn proxy_control_row(fixture: &DirectionTestFixture, failures: &mut Vec<String>) {
    let what = "the proxied control";
    let mut peer = fixture
        .connect_async(&format!("{PROXY_PREFIX}{BACKEND_PATH}"))
        .await;
    let text = utf8_text(CONTROL_LEN, b'p');
    match write_required(
        &mut peer,
        &masked(true, TEXT, text.as_bytes()),
        what,
        failures,
    )
    .await
    {
        true => {}
        false => return,
    }
    match read_async_ws_frame_or_eof(&mut peer, what).await {
        Some((TEXT, echoed)) if *echoed == *text.as_bytes() => {}
        other => failures.push(format!(
            "{what}: a {CONTROL_LEN}-byte text came back as {:?}",
            other.map(|(opcode, echoed)| (opcode, echoed.len()))
        )),
    }
    write_async_ws_frame(&mut peer, CLOSE, &[], "the proxied close").await;
    assert_no_further_payload(&mut peer, "the proxied transport").await;
}

/// Write frames a live connection must take, recording a failure if it
/// would not.
async fn write_required(
    peer: &mut TcpStream,
    wire: &[u8],
    what: &str,
    failures: &mut Vec<String>,
) -> bool {
    match try_write_async_raw(peer, wire, what).await {
        Ok(()) => true,
        Err(error) => {
            failures.push(format!(
                "{what}: the peer could not write its frames: {error}"
            ));
            false
        }
    }
}

/// Write an overflow the server may refuse mid-frame.
///
/// A refusal at the header closes the transport under the rest of the
/// write, so a closed peer is an accepted answer here and nowhere else.
async fn offer_overflow(peer: &mut TcpStream, wire: &[u8], what: &str, failures: &mut Vec<String>) {
    match try_write_async_raw(peer, wire, what).await {
        Ok(()) => {}
        Err(error) if is_closed_connection_error(&error) => {}
        Err(error) => failures.push(format!("{what}: writing the overflow failed: {error}")),
    }
}

/// The failure a receive is, unless it is exactly one message of `opcode`
/// carrying `expected`.
async fn delivered(
    receiver: &mut WsReceiver,
    opcode: u8,
    expected: &[u8],
    what: &str,
) -> Option<String> {
    match receiver.recv_timeout(DIRECTION_DEADLINE).await {
        Ok(WsReceive::Message(message)) => mismatched(&message, opcode, expected, what),
        other => Some(format!(
            "{what}: the callback's receive answered {other:?} rather than the message"
        )),
    }
}

/// The failure a delivered message is, unless it is of `opcode` carrying
/// `expected`.
fn mismatched(message: &WsMessage, opcode: u8, expected: &[u8], what: &str) -> Option<String> {
    let (took, payload) = message_parts(message);
    match (took, payload) == (opcode, expected) {
        true => None,
        false => Some(format!(
            "{what}: the callback received opcode {took:#x} with {} bytes rather than opcode {opcode:#x} with {}",
            payload.len(),
            expected.len()
        )),
    }
}

/// A message's opcode and payload bytes.
fn message_parts(message: &WsMessage) -> (u8, &[u8]) {
    match message {
        WsMessage::Text(text) => (TEXT, text.as_bytes()),
        WsMessage::Binary(data) => (BINARY, data.as_ref()),
    }
}

/// The failure a receive is, unless the connection ended for the peer's
/// transport with nothing delivered first.
async fn disconnected(receiver: &mut WsReceiver, what: &str) -> Option<String> {
    match receiver.recv_timeout(DIRECTION_DEADLINE).await {
        Ok(WsReceive::Closed(WsCloseCause::PeerDisconnected)) => None,
        Ok(WsReceive::Message(message)) => Some(format!(
            "{what}: the callback received {} rather than a disconnect",
            message_shape(&message)
        )),
        other => Some(format!(
            "{what}: the callback's receive answered {other:?} rather than PeerDisconnected"
        )),
    }
}

/// A message's kind and length, without its payload.
fn message_shape(message: &WsMessage) -> String {
    match message {
        WsMessage::Text(text) => format!("a {}-byte text", text.len()),
        WsMessage::Binary(data) => format!("a {}-byte binary", data.len()),
    }
}

/// The limit every measured exchange's route registers.
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
const MEASURED_LIMIT: usize = LARGE_PAYLOAD;

/// How far apart two measured exchanges may land when they differ only in a
/// refused declaration.
///
/// A quarter of the limit: whole-exchange bookkeeping varies by a few pages,
/// and a framer that allocated the huge declaration pays a thousand times this.
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
const FRAMER_ALLOWANCE: u64 = 256 * 1024;

/// The framer's cost is flat in the declared length it refuses, and the oracle
/// sees a legitimate payload it admits.
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
fn framer_allocation_rows() -> Vec<String> {
    let legitimate = payload_bytes(MEASURED_LIMIT, 0x38);
    let legitimate_frame = masked(true, BINARY, &legitimate);
    let one_over = declared_len(MEASURED_LIMIT + 1);
    let small = measured_exchange(one_over, None);
    let huge = measured_exchange(HUGE_DECLARATION, None);
    let control = measured_exchange(one_over, Some((&legitimate_frame, &legitimate)));
    let mut failures = Vec::new();
    for (huge_figure, small_figure, figure) in [
        (huge.bytes_max, small.bytes_max, "peak"),
        (huge.bytes_total, small.bytes_total, "total"),
    ] {
        match huge_figure <= small_figure + FRAMER_ALLOWANCE {
            true => {}
            false => failures.push(format!(
                "refusing a {HUGE_DECLARATION}-byte declaration cost a {figure} of {huge_figure} bytes against {small_figure} for a one-over declaration"
            )),
        }
    }
    let owed = declared_len(MEASURED_LIMIT);
    match control.bytes_total >= small.bytes_total + owed {
        true => {}
        false => failures.push(format!(
            "the oracle counted {} bytes for an exchange admitting {MEASURED_LIMIT} bytes against {} without it",
            control.bytes_total, small.bytes_total
        )),
    }
    failures
}

/// One whole limited exchange on a current-thread executor, measured on this
/// thread: an optional legitimate frame at the limit, then a header declaring
/// `declared` bytes and no payload.
///
/// Every frame is built before the window opens, so the window measures the
/// server's side of the exchange and the peer's reads, not the encoding.
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
fn measured_exchange(declared: u64, legitimate: Option<(&[u8], &[u8])>) -> AllocationInfo {
    let header = declared_header(declared);
    let (measured, ()) = measure_outcome(|| {
        WsExecutor::CurrentThread.run(|| {
            limited_direction_row(
                MEASURED_LIMIT,
                1,
                |_fixture, mut peer, connection| async move {
                    let (sender, mut receiver) = connection.split();
                    let mut failures = Vec::new();
                    match legitimate {
                        Some((frame, payload)) => {
                            offer_legitimate(
                                &mut peer,
                                &mut receiver,
                                frame,
                                payload,
                                &mut failures,
                            )
                            .await;
                        }
                        None => {}
                    }
                    let what = format!("the measured {declared}-byte declaration");
                    offer_overflow(&mut peer, &header, &what, &mut failures).await;
                    failures.extend(disconnected(&mut receiver, &what).await);
                    assert!(
                        failures.is_empty(),
                        "a measured exchange failed:\n{}",
                        failures.join("\n")
                    );
                    drop((sender, receiver, peer));
                },
            )
        });
    });
    measured
}

/// Write the measured legitimate frame and require its delivery.
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
async fn offer_legitimate(
    peer: &mut TcpStream,
    receiver: &mut WsReceiver,
    frame: &[u8],
    payload: &[u8],
    failures: &mut Vec<String>,
) {
    let what = "the measured legitimate frame";
    match write_required(peer, frame, what, failures).await {
        true => failures.extend(delivered(receiver, BINARY, payload, what).await),
        false => {}
    }
}
