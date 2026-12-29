//! The identity and revocation handle of a managed connection.
use super::super::{Request, cookie::cookie_pairs};
use super::TerminalState;
use super::WsCloseCause;
use std::net::IpAddr;
use std::sync::{Arc, Weak};

const MAX_METADATA: usize = 16 * 1024;

struct Handshake {
    path: Box<str>,
    headers: Box<[(Box<str>, Box<str>)]>,
    peer: Option<[u8; 32]>,
    remote: Option<IpAddr>,
}

/// Owned handshake snapshot and control for one connection. It holds no send
/// capability, queue or route permit. Headers may contain credentials.
#[derive(Clone)]
pub struct WsSession {
    metadata: Arc<Handshake>,
    terminal: Weak<TerminalState>,
}

impl WsSession {
    pub(in crate::http) fn fits(request: &Request) -> bool {
        request
            .headers()
            .try_fold(request.path().len(), |total, (name, value)| {
                total.checked_add(name.len())?.checked_add(value.len())
            })
            .is_some_and(|size| size <= MAX_METADATA)
    }

    pub(super) fn capture(request: &Request, terminal: &Arc<TerminalState>) -> Self {
        let metadata = Handshake {
            path: request.path().into(),
            headers: request
                .headers()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
            peer: request
                .peer_certificates()
                .and_then(|chain| chain.first())
                .map(crate::tls::certificate_sha256),
            remote: request.remote_addr(),
        };
        Self {
            metadata: Arc::new(metadata),
            terminal: Arc::downgrade(terminal),
        }
    }

    /// Upgrade path, excluding the query string.
    pub fn path(&self) -> &str {
        &self.metadata.path
    }

    /// The first value for this case-insensitive header name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.metadata
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_ref())
    }

    /// Read a cookie using the same parsing rules as [`Request::cookie`].
    pub fn cookie(&self, name: &str) -> Option<&str> {
        cookie_pairs(self.header("cookie")?)
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value)
    }

    /// Network peer, when available.
    pub fn remote_addr(&self) -> Option<IpAddr> {
        self.metadata.remote
    }

    /// SHA-256 of the immediate TLS peer's leaf. Never derived from a header.
    pub fn peer_sha256(&self) -> Option<[u8; 32]> {
        self.metadata.peer
    }

    /// Distinguish a reconnect even when credentials and network address match.
    pub fn same_connection(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.terminal, &other.terminal)
    }

    /// End this session without waiting for further traffic. Returns true once
    /// if this call established the terminal cause.
    pub fn revoke(&self) -> bool {
        self.terminal
            .upgrade()
            .is_some_and(|state| state.terminate(WsCloseCause::Revoked))
    }
}
