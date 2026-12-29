//! A root added with `Client::add_root_certificate` joins the roots every
//! transport of that client trusts, and disables no check.
//!
//! Every row dials a real loopback TLS peer that reports how each handshake
//! ended, so a refusal is proven by a peer that saw the client refuse, and not
//! only by the client's error. Each network row runs buffered and streamed,
//! over the reusable transport and over a transport pinned by an egress
//! policy.
//!
//! | Clause | Row | Mutation the row fails under |
//! |---|---|---|
//! | A PEM is read when it is added | `a_root_is_read_when_it_is_added` | defer parsing to the transport build, or skip a section that is not a certificate |
//! | A self-signed leaf is a root | `an_added_self_signed_leaf_is_trusted` | require `CA:TRUE` of an added root |
//! | Roots accumulate | `added_roots_accumulate` | replace the earlier roots, or read one certificate of a bundle |
//! | No check is disabled | `an_added_root_disables_no_check` | skip the chain, validity, or name check |
//! | Every hop is covered | `added_roots_reach_every_redirect_hop` | trust the added roots on the first hop only |

use crate::client_egress::closing_answer;
use crate::halt::HaltableListener;
use crate::retry_upstream::{answer, client_answer, within_watchdog};
use crate::tls_support::{Validity, generate_leaf};
use crate::untrusted_tls::{NamedTlsEvent, TlsPeerEvent, named_tls_peer};

use camber::__private::{ClientDnsEdge, client_dns_edge};
use camber::RuntimeError;
use camber::http::{self, Client, ClientError, EgressPolicy, RedirectPolicy};
use std::net::{IpAddr, Ipv4Addr};

/// The address every peer listens on, and the name its leaf may hold.
const LOOPBACK: &str = "127.0.0.1";
const V4: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// The body a trusted peer answers with.
const BODY: &[u8] = b"trusted";

/// How a row's client reaches its peers.
#[derive(Clone, Copy, Debug)]
enum Transport {
    /// The client's reusable transport, under no egress policy.
    Reusable,
    /// A transport pinned to each admitted origin's checked address.
    Pinned,
}

/// Whether a row streams its response, and the transport it sends over.
type Variant = (bool, Transport);

/// Every way a row sends: buffered and streamed, over each transport.
const VARIANTS: [Variant; 4] = [
    (false, Transport::Reusable),
    (false, Transport::Pinned),
    (true, Transport::Reusable),
    (true, Transport::Pinned),
];

/// A leaf certificate and its key, as PEM.
type Leaf = (Vec<u8>, Vec<u8>);

/// The status and body of one call, or its failure.
type Answer = Result<(u16, Vec<u8>), RuntimeError>;

/// A client over `transport` that trusts each of `roots`.
///
/// A pinned client admits each of `origins` at the loopback address, and no
/// other destination.
fn trusting(transport: Transport, origins: &[&str], roots: &[&[u8]]) -> Client {
    let client = match transport {
        Transport::Reusable => http::client(),
        Transport::Pinned => http::client().egress_policy(
            origins
                .iter()
                .fold(EgressPolicy::public_internet(), |policy, origin| {
                    policy.allow_destination(origin, V4).unwrap()
                }),
        ),
    };
    roots
        .iter()
        .try_fold(client, |client, pem| client.add_root_certificate(pem))
        .unwrap_or_else(|error| panic!("{transport:?}: a root was refused: {error:?}"))
}

/// The HTTPS origin of `peer` at the loopback address.
fn origin(peer: &HaltableListener<NamedTlsEvent>) -> String {
    format!("https://{LOOPBACK}:{}", peer.addr().port())
}

/// The status and body of one GET to `url`, buffered or streamed.
async fn fetch(client: &Client, url: &str, streaming: bool) -> Answer {
    let request = client.request("GET", url)?;
    within_watchdog(client_answer(request, streaming))
        .await
        .unwrap_or_else(|| panic!("{url}: the call never settled"))
}

/// How far the next connection to `peer` got.
async fn reached(peer: &mut HaltableListener<NamedTlsEvent>, row: &str) -> TlsPeerEvent {
    match within_watchdog(peer.recv()).await {
        Some(Some(event)) => event.reached,
        other => panic!("{row}: the peer reported {other:?}"),
    }
}

/// Send one GET to a fresh peer that presents `leaf`, from a client that
/// trusts each of `roots`, and return the answer and what the peer saw.
async fn exchange(
    row: &str,
    leaf: &Leaf,
    roots: &[&[u8]],
    (streaming, transport): Variant,
) -> (Answer, TlsPeerEvent) {
    let mut peer = named_tls_peer(&leaf.0, &leaf.1, closing_answer(BODY)).await;
    let address = origin(&peer);
    let client = trusting(transport, &[&address], roots);
    let result = fetch(&client, &format!("{address}/"), streaming).await;
    let seen = reached(&mut peer, row).await;
    peer.finish(row, within_watchdog).await;
    (result, seen)
}

/// What a row requires of an answer and of what the peer saw.
type Expectation = fn(&str, Answer, &TlsPeerEvent);

/// Require a trusted answer, and a handshake the peer completed.
fn assert_trusted(row: &str, result: Answer, seen: &TlsPeerEvent) {
    assert!(
        matches!(seen, TlsPeerEvent::Completed(_)),
        "{row}: the peer saw {seen:?}"
    );
    assert_eq!(
        result.unwrap_or_else(|error| panic!("{row}: the call failed: {error:?}")),
        (200, BODY.to_vec()),
        "{row}: the answer"
    );
}

/// Require a TLS refusal, and a handshake the client refused.
fn assert_refused(row: &str, result: Answer, seen: &TlsPeerEvent) {
    assert_eq!(
        *seen,
        TlsPeerEvent::HandshakeRefused,
        "{row}: the client must refuse the certificate"
    );
    assert!(
        matches!(result, Err(RuntimeError::Client(ClientError::Tls))),
        "{row}: returned {result:?}"
    );
}

/// A root is parsed when it is added, and only a PEM of certificates is a
/// root. Every refusal is `Configuration`.
#[test]
fn a_root_is_read_when_it_is_added() {
    let (first, first_key) = generate_leaf(&[LOOPBACK], Validity::Current);
    let (second, _) = generate_leaf(&[LOOPBACK], Validity::Current);
    let bundle = [first.as_slice(), second.as_slice()].concat();
    let with_key = [first.as_slice(), first_key.as_slice()].concat();
    let not_a_certificate: &[u8] = b"-----BEGIN CERTIFICATE-----\n\
        bm90IGEgY2VydGlmaWNhdGU=\n\
        -----END CERTIFICATE-----\n";
    let refused: [(&str, &[u8]); 5] = [
        ("an empty PEM", b""),
        ("text that is not PEM", b"not a certificate"),
        ("a private key alone", &first_key),
        ("a certificate beside its key", &with_key),
        (
            "a certificate section that holds no certificate",
            not_a_certificate,
        ),
    ];
    for (row, pem) in refused {
        let refusal = http::client().add_root_certificate(pem).map(drop);
        assert!(
            matches!(
                refusal,
                Err(RuntimeError::Client(ClientError::Configuration))
            ),
            "{row}: returned {refusal:?}"
        );
    }

    let added = http::client()
        .add_root_certificate(&first)
        .and_then(|client| client.add_root_certificate(&bundle))
        .unwrap();
    assert!(format!("{added:?}").contains("added_roots: 3"), "{added:?}");
}

/// The usual local fixture is a self-signed leaf, `CA:FALSE`, for both
/// `localhost` and `127.0.0.1`. Added as a root, it is trusted for either
/// name it holds.
#[tokio::test]
async fn an_added_self_signed_leaf_is_trusted() {
    let leaf = generate_leaf(&["localhost", LOOPBACK], Validity::Current);
    for variant in VARIANTS {
        let row = format!("the address, {variant:?}");
        let (result, seen) = exchange(&row, &leaf, &[&leaf.0], variant).await;
        assert_trusted(&row, result, &seen);
    }
    for streaming in [false, true] {
        let row = format!("the name, streaming {streaming}");
        let (result, seen) = exchange_by_name(&row, &leaf, streaming).await;
        assert_trusted(&row, result, &seen);
    }
}

/// Send one GET to `localhost`, which the lookup edge answers with the
/// loopback address, from a pinned client that trusts `leaf`.
async fn exchange_by_name(row: &str, leaf: &Leaf, streaming: bool) -> (Answer, TlsPeerEvent) {
    let mut peer = named_tls_peer(&leaf.0, &leaf.1, closing_answer(BODY)).await;
    let name = format!("https://localhost:{}", peer.addr().port());
    let edge = ClientDnsEdge::new();
    edge.answer(&[V4]);
    let policy = EgressPolicy::public_internet()
        .allow_destination(&name, V4)
        .unwrap();
    let client = client_dns_edge(http::client().egress_policy(policy), &edge)
        .add_root_certificate(&leaf.0)
        .unwrap();
    let result = fetch(&client, &format!("{name}/"), streaming).await;
    let seen = reached(&mut peer, row).await;
    peer.finish(row, within_watchdog).await;
    (result, seen)
}

/// A second call adds to the first, and every certificate of a bundle is
/// added.
#[tokio::test]
async fn added_roots_accumulate() {
    let leaves: [_; 3] = std::array::from_fn(|_| generate_leaf(&[LOOPBACK], Validity::Current));
    let bundle = [leaves[1].0.as_slice(), leaves[2].0.as_slice()].concat();
    let roots: &[&[u8]] = &[&leaves[0].0, &bundle];
    for variant in VARIANTS {
        for (index, leaf) in leaves.iter().enumerate() {
            let row = format!("leaf {index}, {variant:?}");
            let (result, seen) = exchange(&row, leaf, roots, variant).await;
            assert_trusted(&row, result, &seen);
        }
    }
}

/// What a refused row's peer presents, and what its client trusts.
struct Unverified {
    row: &'static str,
    /// The one name the presented leaf holds.
    presented: &'static str,
    validity: Validity,
    trusted: Trusted,
}

/// Which root a refused row's client adds.
#[derive(Clone, Copy)]
enum Trusted {
    /// None: the client trusts only the platform's roots.
    Nothing,
    /// Another leaf for the same address, which did not sign the peer's.
    Stranger,
    /// The leaf the peer presents.
    Presented,
}

const UNVERIFIED: [Unverified; 5] = [
    Unverified {
        row: "no root added",
        presented: LOOPBACK,
        validity: Validity::Current,
        trusted: Trusted::Nothing,
    },
    Unverified {
        row: "a root that did not sign the leaf",
        presented: LOOPBACK,
        validity: Validity::Current,
        trusted: Trusted::Stranger,
    },
    Unverified {
        row: "a leaf for another name",
        presented: "other.trust.test",
        validity: Validity::Current,
        trusted: Trusted::Presented,
    },
    Unverified {
        row: "an expired leaf",
        presented: LOOPBACK,
        validity: Validity::Expired,
        trusted: Trusted::Presented,
    },
    Unverified {
        row: "a leaf that is not yet valid",
        presented: LOOPBACK,
        validity: Validity::NotYetValid,
        trusted: Trusted::Presented,
    },
];

/// With a root added, the chain, the validity window, and the name are each
/// still checked. A client that added no root still refuses a local leaf.
#[tokio::test]
async fn an_added_root_disables_no_check() {
    for case in &UNVERIFIED {
        let leaf = generate_leaf(&[case.presented], case.validity);
        let stranger = generate_leaf(&[LOOPBACK], Validity::Current).0;
        let roots: &[&[u8]] = match case.trusted {
            Trusted::Nothing => &[],
            Trusted::Stranger => &[&stranger],
            Trusted::Presented => &[&leaf.0],
        };
        for variant in VARIANTS {
            let row = format!("{}, {variant:?}", case.row);
            let (result, seen) = exchange(&row, &leaf, roots, variant).await;
            assert_refused(&row, result, &seen);
        }
    }
}

/// An any-HTTPS redirect from one peer to another is verified against the
/// added roots at each hop: followed when both roots are added, and refused
/// at the second hop when only the first is.
#[tokio::test]
async fn added_roots_reach_every_redirect_hop() {
    let leaves = [
        generate_leaf(&[LOOPBACK], Validity::Current),
        generate_leaf(&[LOOPBACK], Validity::Current),
    ];
    let both: &[&[u8]] = &[&leaves[0].0, &leaves[1].0];
    let first_only: &[&[u8]] = &[&leaves[0].0];
    let cases: [(&str, &[&[u8]], Expectation); 2] = [
        ("both roots", both, assert_trusted),
        ("the first root only", first_only, assert_refused),
    ];
    for (case, roots, expect) in cases {
        for variant in VARIANTS {
            let row = format!("{case}, {variant:?}");
            let (result, seen) = redirected_exchange(&row, &leaves, roots, variant).await;
            expect(&row, result, &seen);
        }
    }
}

/// Send one GET to a fresh peer that presents the first leaf and redirects
/// to a fresh peer that presents the second, under an any-HTTPS redirect
/// policy. Return the answer and what the second peer saw.
///
/// The first handshake must complete: only the hop is in question.
async fn redirected_exchange(
    row: &str,
    [start_leaf, landing_leaf]: &[Leaf; 2],
    roots: &[&[u8]],
    (streaming, transport): Variant,
) -> (Answer, TlsPeerEvent) {
    let mut second = named_tls_peer(&landing_leaf.0, &landing_leaf.1, closing_answer(BODY)).await;
    let landing = format!("{}/landed", origin(&second));
    let moved = answer(
        "302 Found",
        &[("Location", &landing), ("Connection", "close")],
        b"",
    );
    let mut first = named_tls_peer(&start_leaf.0, &start_leaf.1, moved).await;
    let start = origin(&first);
    let client = trusting(transport, &[&start, &origin(&second)], roots)
        .redirect_policy(RedirectPolicy::cross_origin_https(2).unwrap());
    let result = fetch(&client, &format!("{start}/start"), streaming).await;
    let first_seen = reached(&mut first, row).await;
    let second_seen = reached(&mut second, row).await;
    first.finish(row, within_watchdog).await;
    second.finish(row, within_watchdog).await;
    assert!(
        matches!(first_seen, TlsPeerEvent::Completed(_)),
        "{row}: the first peer saw {first_seen:?}"
    );
    (result, second_seen)
}

fn fingerprint(pem: &[u8]) -> [u8; 32] {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    camber::tls::certificate_sha256(&CertificateDer::from_pem_slice(pem).unwrap())
}

#[tokio::test]
async fn inspection_and_wrong_pin_send_no_http_before_confirmation() {
    let (cert, key) = generate_leaf(&["unrelated.invalid"], Validity::Expired);
    let mut peer = named_tls_peer(&cert, &key, closing_answer(BODY)).await;
    let url = origin(&peer);
    let expected = fingerprint(&cert);
    let client = http::client().retries(3);
    assert_eq!(
        client.inspect_server_certificate(&url).await.unwrap(),
        expected
    );
    assert_eq!(
        reached(&mut peer, "inspection").await,
        TlsPeerEvent::HandshakeRefused
    );
    for streaming in [true, false] {
        let wrong = client
            .request("GET", &url)
            .unwrap()
            .pin_server_certificate([0; 32])
            .unwrap();
        let error = client_answer(wrong, streaming).await.unwrap_err();
        assert!(
            matches!(error,RuntimeError::Client(ClientError::CertificateMismatch {presented_sha256}) if presented_sha256 == expected),
            "{error:?}"
        );
        assert!(!format!("{error:?} {error}").contains(&format!("{expected:?}")));
        assert_eq!(
            reached(&mut peer, "wrong pin").await,
            TlsPeerEvent::HandshakeRefused
        );
        let right = client
            .request("GET", &url)
            .unwrap()
            .pin_server_certificate(expected)
            .unwrap();
        assert_trusted(
            "confirmed",
            client_answer(right, streaming).await,
            &reached(&mut peer, "confirmed").await,
        );
    }
    peer.finish("inspection and pin", within_watchdog).await;
}

#[tokio::test]
async fn pins_are_exclusive_and_require_https() {
    let (cert, _) = generate_leaf(&[LOOPBACK], Validity::Current);
    let pinned = http::client()
        .pin_server_certificate([0; 32])
        .unwrap()
        .pin_server_certificate([0; 32])
        .unwrap();
    let url = "http://127.0.0.1:1";
    assert!(
        pinned
            .request("GET", url)
            .unwrap()
            .pin_server_certificate([1; 32])
            .is_err()
    );
    assert!(pinned.inspect_server_certificate(url).await.is_err());
    assert!(matches!(
        pinned.request("GET", url).unwrap().send().await,
        Err(RuntimeError::Client(ClientError::Egress(
            http::ClientEgress::Scheme
        )))
    ));
    assert!(pinned.add_root_certificate(&cert).is_err());
    let rooted = http::client().add_root_certificate(&cert).unwrap();
    assert!(
        rooted
            .request("GET", url)
            .unwrap()
            .pin_server_certificate([0; 32])
            .is_err()
    );
    assert!(rooted.pin_server_certificate([0; 32]).is_err());
}

#[test]
fn fingerprints_hash_the_exact_der_bytes() {
    let leaf = rustls::pki_types::CertificateDer::from(&b"abc"[..]);
    assert_eq!(
        camber::tls::certificate_sha256(&leaf),
        [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad
        ]
    );
}

fn configured_peer(
    version: &'static rustls::SupportedProtocolVersion,
    store: camber::CertStore,
) -> std::sync::Arc<rustls::ServerConfig> {
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(std::sync::Arc::new(store));
    std::sync::Arc::new(config)
}

#[tokio::test]
async fn a_matching_pin_still_requires_a_valid_handshake_signature() {
    use crate::tls_support::certified_key_from_pem;
    let (cert, key) = generate_leaf(&["wrong.invalid"], Validity::NotYetValid);
    let (_, other_key) = generate_leaf(&[LOOPBACK], Validity::Current);
    let client = http::client()
        .pin_server_certificate(fingerprint(&cert))
        .unwrap();
    for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
        let store = camber::CertStore::new(certified_key_from_pem(&cert, &other_key));
        let config = configured_peer(version, store.clone());
        let mut peer =
            crate::untrusted_tls::configured_tls_peer(config, closing_answer(BODY)).await;
        let url = origin(&peer);
        for streaming in [true, false] {
            assert!(matches!(
                fetch(&client, &url, streaming).await,
                Err(RuntimeError::Client(ClientError::Tls))
            ));
            assert_eq!(
                reached(&mut peer, "invalid signature").await,
                TlsPeerEvent::HandshakeRefused
            );
        }
        store.swap(certified_key_from_pem(&cert, &key));
        assert_trusted(
            "correct key",
            fetch(&client, &url, false).await,
            &reached(&mut peer, "correct key").await,
        );
        peer.finish("handshake signature", within_watchdog).await;
    }
}

#[tokio::test]
async fn reissuing_the_same_key_at_one_url_requires_a_new_pin() {
    use crate::tls_support::certified_key_from_pem;
    let key = rcgen::KeyPair::generate().unwrap();
    let issue = |name: &str| {
        rcgen::CertificateParams::new(vec![name.to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap()
            .pem()
    };
    let first = issue("first.invalid");
    let second = issue("second.invalid");
    let certified =
        |pem: &str| certified_key_from_pem(pem.as_bytes(), key.serialize_pem().as_bytes());
    let store = camber::CertStore::new(certified(&first));
    let config = configured_peer(&rustls::version::TLS13, store.clone());
    let mut peer = crate::untrusted_tls::configured_tls_peer(config, closing_answer(BODY)).await;
    let url = origin(&peer);
    let client = http::client()
        .pin_server_certificate(fingerprint(first.as_bytes()))
        .unwrap();
    assert_trusted(
        "original",
        fetch(&client, &url, false).await,
        &reached(&mut peer, "original").await,
    );
    store.swap(certified(&second));
    let expected = fingerprint(second.as_bytes());
    assert!(
        matches!(fetch(&client,&url,false).await,Err(RuntimeError::Client(ClientError::CertificateMismatch{presented_sha256})) if presented_sha256==expected)
    );
    assert_eq!(
        reached(&mut peer, "rotated").await,
        TlsPeerEvent::HandshakeRefused
    );
    peer.finish("reissue", within_watchdog).await;
}

#[tokio::test]
async fn concurrent_pins_and_observations_are_operation_local() {
    let (a, ak) = generate_leaf(&[LOOPBACK], Validity::Current);
    let (b, bk) = generate_leaf(&[LOOPBACK], Validity::Current);
    let mut first = named_tls_peer(&a, &ak, closing_answer(BODY)).await;
    let mut second = named_tls_peer(&b, &bk, closing_answer(BODY)).await;
    let (left, right) = (origin(&first), origin(&second));
    let (pin_a, pin_b) = (fingerprint(&a), fingerprint(&b));
    let client = http::client().retries(2);
    let request = |url: &str, pin| {
        client
            .request("GET", url)
            .unwrap()
            .pin_server_certificate(pin)
            .unwrap()
    };
    let (one, two) = tokio::join!(
        client_answer(request(&left, pin_b), false),
        client_answer(request(&right, pin_a), true)
    );
    for (result, expected, peer) in [(one, pin_a, &mut first), (two, pin_b, &mut second)] {
        assert!(
            matches!(result,Err(RuntimeError::Client(ClientError::CertificateMismatch{presented_sha256})) if presented_sha256==expected)
        );
        assert_eq!(
            reached(peer, "crossed").await,
            TlsPeerEvent::HandshakeRefused
        );
    }
    let (one, two) = tokio::join!(
        client_answer(request(&left, pin_a), true),
        client_answer(request(&right, pin_b), false)
    );
    assert_trusted("first", one, &reached(&mut first, "first").await);
    assert_trusted("second", two, &reached(&mut second, "second").await);
    assert!(!camber::__private::client_transport_is_built(&client));
    assert_refused(
        "ordinary",
        fetch(&client, &left, false).await,
        &reached(&mut first, "ordinary").await,
    );
    first.finish("first", within_watchdog).await;
    second.finish("second", within_watchdog).await;
}

#[tokio::test]
async fn leaf_pins_never_authorize_a_different_origin() {
    let (cert, key) = generate_leaf(&[LOOPBACK], Validity::Current);
    let target = named_tls_peer(&cert, &key, closing_answer(BODY)).await;
    for (location, reason) in [
        (origin(&target), http::ClientRedirect::OriginChanged),
        (
            "http://localhost/".to_owned(),
            http::ClientRedirect::Downgrade,
        ),
    ] {
        let moved = answer(
            "302 Found",
            &[("Location", &location), ("Connection", "close")],
            b"",
        );
        let mut peer = named_tls_peer(&cert, &key, moved).await;
        let client = http::client()
            .pin_server_certificate(fingerprint(&cert))
            .unwrap();
        let url = origin(&peer);
        assert_eq!(fetch(&client, &url, false).await.unwrap().0, 302);
        assert!(matches!(
            reached(&mut peer, "disabled").await,
            TlsPeerEvent::Completed(_)
        ));
        let client = client.redirect_policy(RedirectPolicy::cross_origin_https(3).unwrap());
        for streaming in [true, false] {
            assert!(
                matches!(fetch(&client,&url,streaming).await,Err(RuntimeError::Client(ClientError::Redirect(actual))) if actual==reason)
            );
            assert!(matches!(
                reached(&mut peer, "redirect").await,
                TlsPeerEvent::Completed(_)
            ));
        }
        peer.finish("redirect", within_watchdog).await;
    }
    target.finish("no second origin", within_watchdog).await;
}

#[tokio::test]
async fn inspection_and_pins_share_address_policy_and_preserve_the_name() {
    let (cert, key) = generate_leaf(&["wrong.invalid"], Validity::Expired);
    let mut peer = named_tls_peer(&cert, &key, closing_answer(BODY)).await;
    let url = format!("https://device.invalid:{}", peer.addr().port());
    let edge = ClientDnsEdge::new();
    let policy = EgressPolicy::public_internet()
        .allow_destination(&url, V4)
        .unwrap();
    let client = client_dns_edge(http::client().egress_policy(policy), &edge);
    edge.answer(&[V4, IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))]);
    assert!(matches!(
        client.inspect_server_certificate(&url).await,
        Err(RuntimeError::Client(ClientError::Egress(
            http::ClientEgress::Address
        )))
    ));
    edge.answer(&[V4]);
    let expected = fingerprint(&cert);
    assert_eq!(
        client.inspect_server_certificate(&url).await.unwrap(),
        expected
    );
    assert_eq!(
        reached(&mut peer, "observe").await,
        TlsPeerEvent::HandshakeRefused
    );
    let client = client.pin_server_certificate(expected).unwrap();
    for streaming in [false, true] {
        edge.answer(&[V4]);
        assert_eq!(fetch(&client, &url, streaming).await.unwrap().0, 200);
        let event = within_watchdog(peer.recv()).await.unwrap().unwrap();
        assert_eq!(event.server_name.as_deref(), Some("device.invalid"));
        let bytes = match event.reached {
            TlsPeerEvent::Completed(bytes) => bytes,
            other => panic!("handshake failed: {other:?}"),
        };
        assert!(
            String::from_utf8_lossy(&bytes)
                .to_ascii_lowercase()
                .contains(&format!("host: device.invalid:{}", peer.addr().port()))
        );
    }
    assert_eq!(edge.lookups(), 4);
    peer.finish("restricted", within_watchdog).await;
}

#[tokio::test]
async fn a_mock_cannot_answer_a_certificate_check() {
    let url = "https://mock-pin.invalid/observe";
    let client = http::client();
    let canned = || http::mock::http(url).returns(http::Response::empty(200).unwrap());
    let handle = canned();
    assert!(matches!(
        client.inspect_server_certificate(url).await,
        Err(RuntimeError::Client(ClientError::Configuration))
    ));
    handle.assert_called_once();
    drop(handle);
    let pinned = client.pin_server_certificate([2; 32]).unwrap();
    for streaming in [true, false] {
        let handle = canned();
        assert!(matches!(
            fetch(&pinned, url, streaming).await,
            Err(RuntimeError::Client(ClientError::Configuration))
        ));
        handle.assert_called_once();
    }
}

#[tokio::test]
async fn pinned_hops_retain_egress_and_response_limits() {
    let (cert, key) = generate_leaf(&["wrong.invalid"], Validity::Expired);
    let mut router = http::Router::new();
    router.get("/start", |_: &http::Request| async {
        http::Response::empty(302)
            .unwrap()
            .with_header("Location", "/end")
    });
    router.get("/end", |_: &http::Request| async {
        http::Response::text(200, "confirmed").unwrap()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "https://device.invalid:{}",
        listener.local_addr().unwrap().port()
    );
    let url = format!("{base}/start");
    let server = http::server(router)
        .tls(crate::tls_support::build_server_config(&cert, &key))
        .serve_background(listener)
        .unwrap();
    let edge = ClientDnsEdge::new();
    let policy = EgressPolicy::public_internet()
        .allow_destination(&base, V4)
        .unwrap();
    let client = client_dns_edge(http::client().egress_policy(policy), &edge)
        .redirect_policy(RedirectPolicy::cross_origin_https(1).unwrap())
        .pin_server_certificate(fingerprint(&cert))
        .unwrap();
    edge.answer(&[V4]);
    assert_eq!(client.get(&url).await.unwrap().text().unwrap(), "confirmed");
    for streaming in [false, true] {
        edge.answer(&[V4]);
        let request = client
            .request("GET", &url)
            .unwrap()
            .response_limit(3)
            .unwrap();
        assert!(matches!(
            client_answer(request, streaming).await,
            Err(RuntimeError::Client(ClientError::ResponseTooLarge {
                limit: 3
            }))
        ));
    }
    assert_eq!(edge.lookups(), 3);
    server.shutdown_and_join().await.unwrap();
}

#[tokio::test]
async fn inspection_uses_the_attempt_deadline_and_releases_the_connection() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/", listener.local_addr().unwrap());
    let client = http::client()
        .request_timeout(std::time::Duration::from_millis(250))
        .retries(3);
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut hello = Vec::new();
        stream.read_to_end(&mut hello).await.unwrap();
        assert_eq!(hello.first(), Some(&22));
    };
    let (result, finished) = tokio::join!(
        client.inspect_server_certificate(&url),
        within_watchdog(server)
    );
    assert!(matches!(
        result,
        Err(RuntimeError::Client(ClientError::Timeout(
            http::ClientTimeout::Attempt
        )))
    ));
    assert!(finished.is_some());
    assert!(!camber::__private::client_transport_is_built(&client));
}
