use bytes::Bytes;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::terminal::WsCloseCause;

/// A WebSocket message the peer sent — either UTF-8 text or raw binary.
///
/// Receives yield it; sends never take it. A send builds its transport frame
/// directly, so a shared payload offered to many connections moves into each
/// frame without a copy. The binary variant is the received buffer itself, not
/// a copy of it.
#[derive(Debug, Clone)]
pub enum WsMessage {
    Text(Box<str>),
    Binary(Bytes),
}

/// What one receive on a direct WebSocket answered.
///
/// Either the next application message, or the single reason this connection
/// ended. There is no third answer: a receive that finds the connection over
/// reports the cause every other half reads, and never an absence a caller has
/// to interpret.
#[derive(Debug, Clone)]
pub enum WsReceive {
    Message(WsMessage),
    Closed(WsCloseCause),
}

/// Take the application message out of one received frame.
///
/// `None` for every frame the application never sees. Ping, pong, and raw
/// frames belong to the transport, which answers them itself; a close frame is
/// the bridge's own signal and reaches the receive owner as a cause rather than
/// as a message.
pub(crate) fn from_frame(frame: Message) -> Option<WsMessage> {
    match frame {
        Message::Text(text) => Some(WsMessage::Text(Box::from(text.as_ref()))),
        Message::Binary(data) => Some(WsMessage::Binary(data)),
        Message::Ping(_) | Message::Pong(_) | Message::Close(_) | Message::Frame(_) => None,
    }
}
