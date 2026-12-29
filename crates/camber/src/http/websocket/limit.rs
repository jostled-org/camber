use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::RuntimeError;

/// The largest payload one frame on a limited route may carry, whatever the
/// message limit.
///
/// The transport's own default, kept as a ceiling: a larger limit is reached by
/// continuation fragments, never by one frame the framer has to hold whole.
const MAX_FRAME_PAYLOAD: usize = 16 << 20;

/// The largest read buffer a limited route allocates up front.
const MAX_READ_BUFFER: usize = 16 << 10;

/// The longest data frame header: two fixed bytes, an eight-byte length, and
/// a four-byte mask.
const MAX_FRAME_HEADER: usize = 14;

/// The longest control frame: a header and the protocol's 125-byte payload.
const MAX_CONTROL_FRAME: usize = MAX_FRAME_HEADER + 125;

/// The control frames the transport may queue behind one unflushed message:
/// the answer to a ping, and a close.
const QUEUED_CONTROL_FRAMES: usize = 2;
const FRAME_OVERHEAD: usize = MAX_FRAME_HEADER + QUEUED_CONTROL_FRAMES * MAX_CONTROL_FRAME;

/// The byte policy one limited direct route selects.
///
/// Built once, checked, by the registration, and copied into every connection
/// the route opens. The same value bounds both directions: what the framer
/// reads from the peer, and what a send may admit for it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WsMessageLimit {
    max_message: usize,
    write_ceiling: usize,
}

impl WsMessageLimit {
    pub(super) const SESSION_DEFAULT: Self = Self {
        max_message: 64 * 1024,
        write_ceiling: 64 * 1024 + FRAME_OVERHEAD,
    };

    pub(super) fn cap(self, requested: usize) -> usize {
        self.max_message.min(requested)
    }
    /// Check `max_message` bytes as a route limit.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::InvalidArgument`] for zero, and for a limit whose
    /// finite write ceiling — one message, its header, and the control frames
    /// that may queue behind it — does not fit a `usize`.
    pub(crate) fn new(max_message: usize) -> Result<Self, RuntimeError> {
        match (max_message, write_ceiling(max_message)) {
            (0, _) => Err(RuntimeError::InvalidArgument(
                "WebSocket max_message_bytes must be greater than zero".into(),
            )),
            (_, None) => Err(RuntimeError::InvalidArgument(
                "WebSocket max_message_bytes leaves no finite write buffer ceiling".into(),
            )),
            (_, Some(write_ceiling)) => Ok(Self {
                max_message,
                write_ceiling,
            }),
        }
    }

    /// Refuse a message of `attempted` bytes past this limit.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::WebSocketMessageTooLarge`] naming this limit and the
    /// attempted length.
    pub(crate) fn check(self, attempted: usize) -> Result<(), RuntimeError> {
        match attempted <= self.max_message {
            true => Ok(()),
            false => Err(RuntimeError::WebSocketMessageTooLarge {
                limit: self.max_message,
                attempted,
            }),
        }
    }

    /// The transport configuration this limit frames under.
    ///
    /// Writes are eager, so the write buffer holds at most the message being
    /// flushed and the control frames queued behind it, and the ceiling is
    /// exactly that.
    pub(crate) fn transport_config(self) -> WebSocketConfig {
        WebSocketConfig::default()
            .max_message_size(Some(self.max_message))
            .max_frame_size(Some(self.max_message.min(MAX_FRAME_PAYLOAD)))
            .read_buffer_size(self.max_message.min(MAX_READ_BUFFER))
            .write_buffer_size(0)
            .max_write_buffer_size(self.write_ceiling)
    }
}

/// One message of `max_message` bytes, its header, and the control frames
/// that may queue behind it, or `None` past `usize`.
fn write_ceiling(max_message: usize) -> Option<usize> {
    max_message.checked_add(FRAME_OVERHEAD)
}
