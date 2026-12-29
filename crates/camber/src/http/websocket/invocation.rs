//! The bridge invalidates the reply capability when the callback exits.
use super::{WsSender, WsSession, WsText};
use crate::RuntimeError;
use bytes::Bytes;
use std::sync::{Arc, Mutex};
use tokio::time::Instant;

type Replies = Arc<Mutex<Option<WsSender>>>;

pub(super) struct Grant(Replies);

impl Drop for Grant {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

/// A reply capability valid only while the current message callback runs.
/// Retaining it cannot keep the connection alive.
pub struct WsInvocation {
    session: WsSession,
    sender: Replies,
    deadline: Instant,
}

impl WsInvocation {
    pub(super) fn begin(session: WsSession, sender: &WsSender, deadline: Instant) -> (Self, Grant) {
        let sender = Arc::new(Mutex::new(Some(sender.clone())));
        let grant = Grant(Arc::clone(&sender));
        (
            Self {
                session,
                sender,
                deadline,
            },
            grant,
        )
    }

    /// Read the connection's handshake and revocation handle.
    pub fn session(&self) -> &WsSession {
        &self.session
    }

    fn reply(
        &self,
        send: impl FnOnce(&WsSender) -> Result<(), RuntimeError>,
    ) -> Result<(), RuntimeError> {
        let sender = self
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match sender.as_ref() {
            Some(sender) if Instant::now() < self.deadline => send(sender),
            _ => Err(RuntimeError::ScopeClosed),
        }
    }

    /// Offer text immediately. Returns `ScopeClosed` after this invocation,
    /// otherwise follows [`WsSender::try_send`].
    pub fn try_send(&self, text: &str) -> Result<(), RuntimeError> {
        self.reply(|sender| sender.try_send(text))
    }

    /// Offer shared text under the same lifetime and limits as [`Self::try_send`].
    pub fn try_send_shared_text(&self, text: WsText) -> Result<(), RuntimeError> {
        self.reply(|sender| sender.try_send_shared_text(text))
    }

    /// Offer shared bytes under the same lifetime and limits as [`Self::try_send`].
    pub fn try_send_shared_binary(&self, bytes: Bytes) -> Result<(), RuntimeError> {
        self.reply(|sender| sender.try_send_shared_binary(bytes))
    }
}
