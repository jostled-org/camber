use crate::tls_support::{generate_self_signed_cert, parse_pem, root_store_trusting};
use camber::http::{self, BodyAdmission, Request, Response, Router};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use std::sync::{Arc, Mutex};

#[test]
fn synthetic_requests_cannot_supply_identity() {
    let req = Request::builder()
        .header("X-Forwarded-Client-Cert", "forged")
        .finish()
        .unwrap();
    assert!(req.peer_certificates().is_none());
}

type Pair = (Vec<u8>, Vec<u8>);
type Chain = [CertificateDer<'static>];
type Journal = Arc<Mutex<Vec<(usize, CertificateDer<'static>)>>>;

struct Clients {
    server: Pair,
    first: Pair,
    second: Pair,
}

impl Clients {
    fn new() -> Self {
        Self {
            server: generate_self_signed_cert(),
            first: generate_self_signed_cert(),
            second: generate_self_signed_cert(),
        }
    }

    fn server_config(&self, optional: bool) -> Arc<rustls::ServerConfig> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let roots = root_store_trusting(&[&self.first.0, &self.second.0]);
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            provider.clone(),
        );
        let verifier = match optional {
            true => verifier.allow_unauthenticated(),
            false => verifier,
        };
        let (chain, key) = parse_pem(&self.server.0, &self.server.1);
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier.build().unwrap())
            .with_single_cert(chain, key)
            .unwrap();
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Arc::new(tls)
    }

    fn client_config(&self, pair: &Pair) -> rustls::ClientConfig {
        let (certs, key) = parse_pem(&pair.0, &pair.1);
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(root_store_trusting(&[&self.server.0]))
        .with_client_auth_cert(certs, key)
        .unwrap()
    }

    fn client(&self, pair: &Pair, version: reqwest::Version) -> reqwest::Client {
        let mut tls = self.client_config(pair);
        tls.alpn_protocols = match version {
            reqwest::Version::HTTP_2 => vec![b"h2".to_vec()],
            _ => vec![b"http/1.1".to_vec()],
        };
        reqwest::Client::builder()
            .no_proxy()
            .tls_backend_preconfigured(tls)
            .build()
            .unwrap()
    }

    async fn connect(
        &self,
        addr: std::net::SocketAddr,
    ) -> tokio_rustls::client::TlsStream<tokio::net::TcpStream> {
        let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        tokio_rustls::TlsConnector::from(Arc::new(self.client_config(&self.first)))
            .connect("localhost".try_into().unwrap(), socket)
            .await
            .unwrap()
    }
}

async fn start(
    router: Router,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> (std::net::SocketAddr, http::ServerHandle) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = http::server(router);
    let configured = match tls {
        Some(config) => server.tls(config),
        None => server,
    };
    (addr, configured.serve_background(listener).unwrap())
}

fn record(seen: &Journal, chain: Option<&Chain>) {
    let leaf = &chain.unwrap()[0];
    seen.lock()
        .unwrap()
        .push((leaf.as_ptr() as usize, leaf.clone()));
}

fn recording_router(seen: &Journal) -> Router {
    let admission = seen.clone();
    let handler = seen.clone();
    let stream = seen.clone();
    let mut router = Router::new();
    router.post("/", move |req: &Request| {
        record(&handler, req.peer_certificates());
        async { Response::empty(200).unwrap() }
    });
    router.get_stream("/stream", move |req: &Request| {
        record(&stream, req.peer_certificates());
        async { Response::empty(200).unwrap() }
    });
    router.body_admission(move |ctx| {
        record(&admission, ctx.peer_certificates());
        Ok(BodyAdmission::new(1024))
    })
}

async fn send(client: &reqwest::Client, url: &str, version: reqwest::Version) {
    let response = client
        .post(url)
        .header("X-Forwarded-Client-Cert", "forged")
        .body("data")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.version(), version);
    response.bytes().await.unwrap();
}

async fn exercise_peer(client: reqwest::Client, url: &str, version: reqwest::Version) {
    send(&client, url, version).await;
    let stream = format!("{url}stream");
    let (response, ()) = tokio::join!(client.get(stream).send(), send(&client, url, version));
    assert_eq!(response.unwrap().status(), 200);
}

#[tokio::test]
async fn concurrent_http2_peers_keep_separate_chains() {
    let peers = Clients::new();
    let seen = Journal::default();
    let (addr, server) = start(recording_router(&seen), Some(peers.server_config(false))).await;
    let url = format!("https://localhost:{}/", addr.port());
    let h2 = reqwest::Version::HTTP_2;
    tokio::join!(
        exercise_peer(peers.client(&peers.first, h2), &url, h2),
        exercise_peer(peers.client(&peers.second, h2), &url, h2)
    );
    server.shutdown_and_join().await.unwrap();
    let rows = seen.lock().unwrap();
    for pair in [&peers.first, &peers.second] {
        let leaf = CertificateDer::from_pem_slice(&pair.0).unwrap();
        let addresses: Vec<_> = rows
            .iter()
            .filter(|row| row.1 == leaf)
            .map(|row| row.0)
            .collect();
        assert_eq!(addresses.len(), 6);
        assert!(addresses.iter().all(|&address| address == addresses[0]));
    }
}

#[tokio::test]
async fn admission_and_handlers_share_the_tls_chain() {
    let peers = Clients::new();
    let seen = Journal::default();
    let (addr, server) = start(recording_router(&seen), Some(peers.server_config(false))).await;
    let url = format!("https://localhost:{}/", addr.port());
    let version = reqwest::Version::HTTP_11;
    let client = peers.client(&peers.first, version);
    for _ in 0..2 {
        send(&client, &url, version).await;
    }
    drop(client);
    server.shutdown_and_join().await.unwrap();
    let rows = seen.lock().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows[0].1,
        CertificateDer::from_pem_slice(&peers.first.0).unwrap()
    );
    assert!(rows.iter().all(|row| row == &rows[0]));
}

#[tokio::test]
async fn anonymous_transports_never_promote_forwarded_headers() {
    let peers = Clients::new();
    for (scheme, tls, expected) in [
        ("http", None, Some(200)),
        ("https", Some(peers.server_config(true)), Some(200)),
        ("https", Some(peers.server_config(false)), None),
    ] {
        let mut router = Router::new();
        router.post("/", |req: &Request| {
            assert!(req.peer_certificates().is_none());
            async { Response::empty(200).unwrap() }
        });
        let router = router.body_admission(|ctx| {
            assert!(ctx.peer_certificates().is_none());
            Ok(BodyAdmission::new(10))
        });
        let (addr, server) = start(router, tls).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .tls_backend_preconfigured(crate::tls_support::tls_client_config(&[&peers.server.0]))
            .build()
            .unwrap();
        let response = client
            .post(format!("{scheme}://localhost:{}/", addr.port()))
            .header("X-Forwarded-Client-Cert", "forged")
            .send()
            .await;
        assert_eq!(response.ok().map(|r| r.status().as_u16()), expected);
        drop(client);
        server.shutdown_and_join().await.unwrap();
    }
}

#[tokio::test]
async fn revocation_on_keep_alive_refuses_a_withheld_body() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let peers = Clients::new();
    let mut router = Router::new();
    router.post("/", |_: &Request| async { Response::empty(200).unwrap() });
    let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = revoked.clone();
    let expected = CertificateDer::from_pem_slice(&peers.first.0).unwrap();
    let router = router.body_admission(move |ctx| {
        assert_eq!(ctx.peer_certificates().unwrap()[0], expected);
        match flag.load(std::sync::atomic::Ordering::Acquire) {
            true => Err(camber::RuntimeError::InvalidArgument("revoked".into())),
            false => Ok(BodyAdmission::new(10)),
        }
    });
    let (addr, server) = start(router, Some(peers.server_config(false))).await;
    let mut stream = BufReader::new(peers.connect(addr).await);
    for (body, status) in [("x", "200"), ("", "503")] {
        let request =
            format!("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\n\r\n{body}");
        stream.write_all(request.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let mut line = String::new();
        crate::retry_upstream::within_watchdog(stream.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(line.starts_with(&format!("HTTP/1.1 {status} ")), "{line}");
        while line != "\r\n" {
            line.clear();
            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        }
        revoked.store(true, std::sync::atomic::Ordering::Release);
    }
    drop(stream);
    server.shutdown_and_join().await.unwrap();
}

#[cfg(feature = "ws")]
#[tokio::test]
async fn websocket_callback_keeps_only_the_upgrade_fingerprint() {
    use futures_util::StreamExt;
    let peers = Clients::new();
    let mut router = Router::new();
    router.ws("/ws", |req, conn| {
        let leaf = req
            .peer_certificates()
            .and_then(|chain| chain.first())
            .map(camber::tls::certificate_sha256);
        async move {
            tokio::task::yield_now().await;
            conn.send_binary(&leaf.unwrap()).await
        }
    });
    let (addr, server) = start(router, Some(peers.server_config(false))).await;
    let (mut socket, _) =
        tokio_tungstenite::client_async("wss://localhost/ws", peers.connect(addr).await)
            .await
            .unwrap();
    let message = crate::retry_upstream::within_watchdog(socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let expected =
        camber::tls::certificate_sha256(&CertificateDer::from_pem_slice(&peers.first.0).unwrap());
    assert_eq!(message.into_data().as_ref(), expected);
    drop(socket);
    server.shutdown_and_join().await.unwrap();
}

#[cfg(feature = "ws")]
#[tokio::test]
async fn managed_session_authorizes_the_tls_leaf_once_and_revokes_while_idle() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let peers = Clients::new();
    let expected =
        camber::tls::certificate_sha256(&CertificateDer::from_pem_slice(&peers.first.0).unwrap());
    let (notifications, mut sessions) = tokio::sync::mpsc::unbounded_channel();
    let mut router = Router::new();
    router.ws_session(
        "/ws",
        http::WsPolicy::new(),
        move |session| {
            let notifications = notifications.clone();
            async move {
                tokio::task::yield_now().await;
                let allowed = session.peer_sha256() == Some(expected);
                notifications.send(session).unwrap();
                Ok(allowed)
            }
        },
        move |ctx, _| async move {
            assert_eq!(ctx.session().peer_sha256(), Some(expected));
            ctx.try_send("accepted")
        },
        |_, _| async {},
    );
    let (addr, server) = start(router, Some(peers.server_config(false))).await;
    let (mut socket, _) =
        tokio_tungstenite::client_async("wss://localhost/ws", peers.connect(addr).await)
            .await
            .unwrap();
    socket.send(Message::text("request")).await.unwrap();
    let session = crate::retry_upstream::within_watchdog(sessions.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        crate::retry_upstream::within_watchdog(socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::text("accepted")
    );
    assert!(session.revoke());
    assert!(!matches!(
        crate::retry_upstream::within_watchdog(socket.next())
            .await
            .unwrap(),
        Some(Ok(Message::Text(_) | Message::Binary(_)))
    ));
    drop(socket);
    server.shutdown_and_join().await.unwrap();
    assert!(sessions.try_recv().is_err());
    assert!(!session.revoke());
}
