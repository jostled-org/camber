//! One operation's TLS trust choice. Only a successful signature check after
//! an exact leaf match permits a pinned connection to carry HTTP.

use super::error::ClientError;
use crate::RuntimeError;
use crate::tls::{certificate_sha256, parse_pem_roots};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{self, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error, SignatureScheme};
use std::fmt;
use std::sync::Arc;

#[derive(Clone)]
pub(super) enum Trust {
    Roots(Arc<[reqwest::Certificate]>),
    Leaf(LeafMode),
}

#[derive(Clone, Copy)]
pub(super) enum LeafMode {
    Pin([u8; 32]),
    Inspect,
}

const CONFLICT: RuntimeError = RuntimeError::Client(ClientError::Configuration);

impl Trust {
    pub(super) fn added_roots(&self) -> usize {
        match self {
            Self::Roots(roots) => roots.len(),
            Self::Leaf(_) => 0,
        }
    }

    pub(super) fn requires_leaf(&self) -> bool {
        matches!(self, Self::Leaf(_))
    }

    pub(super) fn with_leaf(&self, mode: LeafMode) -> Result<Self, RuntimeError> {
        match (self, mode) {
            (Self::Roots(roots), _) if roots.is_empty() => Ok(Self::Leaf(mode)),
            (Self::Leaf(LeafMode::Pin(current)), LeafMode::Pin(next)) if *current == next => {
                Ok(Self::Leaf(mode))
            }
            _ => Err(CONFLICT),
        }
    }

    pub(super) fn add_roots(&self, pem: &[u8]) -> Result<Self, RuntimeError> {
        match self {
            Self::Leaf(_) => Err(CONFLICT),
            Self::Roots(roots) => {
                let added = parse_pem_roots(pem)
                    .ok_or(CONFLICT)?
                    .iter()
                    .map(|root| reqwest::Certificate::from_der(root))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| CONFLICT)?;
                Ok(Self::Roots(roots.iter().cloned().chain(added).collect()))
            }
        }
    }

    pub(super) fn configure(
        &self,
        builder: reqwest::ClientBuilder,
    ) -> Result<reqwest::ClientBuilder, ClientError> {
        match self {
            Self::Roots(roots) => Ok(builder.tls_certs_merge(roots.iter().cloned())),
            Self::Leaf(mode) => Ok(builder
                .no_proxy()
                .tls_backend_preconfigured(leaf_config(*mode)?)),
        }
    }
}

fn leaf_config(mode: LeafMode) -> Result<rustls::ClientConfig, ClientError> {
    let provider = crypto::aws_lc_rs::default_provider();
    let verifier = LeafVerifier {
        mode,
        algorithms: provider.signature_verification_algorithms,
    };
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|_| ClientError::Configuration)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.resumption = rustls::client::Resumption::disabled();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// Attached to the failed handshake itself. Concurrent calls cannot read
/// each other's observations, and formatting cannot disclose the digest.
#[derive(Clone, Copy, thiserror::Error)]
pub(super) enum LeafObservation {
    #[error("certificate mismatch")]
    Mismatch([u8; 32]),
    #[error("certificate inspected")]
    Inspected([u8; 32]),
}

impl fmt::Debug for LeafObservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

struct LeafVerifier {
    mode: LeafMode,
    algorithms: WebPkiSupportedAlgorithms,
}

impl fmt::Debug for LeafVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LeafVerifier")
    }
}

impl ServerCertVerifier for LeafVerifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        rustls::server::ParsedCertificate::try_from(leaf)?;
        let digest = certificate_sha256(leaf);
        let observation = match self.mode {
            LeafMode::Pin(expected) if digest == expected => {
                return Ok(ServerCertVerified::assertion());
            }
            LeafMode::Pin(_) => LeafObservation::Mismatch(digest),
            LeafMode::Inspect => LeafObservation::Inspected(digest),
        };
        Err(Error::Other(rustls::OtherError(Arc::new(observation))))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        crypto::verify_tls12_signature(message, cert, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        crypto::verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

pub(super) async fn inspect(
    client: &super::reusable::Client,
    url: &str,
) -> Result<[u8; 32], RuntimeError> {
    let mut policy = client.operation_policy();
    policy.trust = policy.trust.with_leaf(LeafMode::Inspect)?;
    let description =
        super::description::Description::new(reqwest::Method::HEAD, url, client.response_limit())?;
    description.admit()?;
    let (_, lifetime) = super::operation::first_poll(client, &description, &policy)?;
    super::intercept::mock_answer(&description, &policy.trust)?;
    let dialer = client.operation_dialer(&policy.trust)?;
    let transport = dialer.open(description.url(), &lifetime).await?;
    let bound = lifetime.attempt_bound(policy.attempt);
    let probe = transport.head(description.url().clone()).send();
    match lifetime.within_attempt(bound, probe).await? {
        Some(Err(error)) => super::projection::inspection_result(&error),
        Some(Ok(_)) => Err(RuntimeError::Client(ClientError::Tls)),
        None => Err(RuntimeError::Client(super::lifetime::ATTEMPT_EXPIRED)),
    }
}
