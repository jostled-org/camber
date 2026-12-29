//! The two endpoints of one direct WebSocket, and the convenience facade
//! over them.
//!
//! A WebSocket has two independent directions, so it has two owners: one
//! `WsReceiver`, which is unique because only one operation may take the next
//! frame, and any number of `WsSender` clones, which share one bounded outbound
//! queue. `WsConn` is the callback-facing facade that holds both.

mod deadline;
mod facade;
mod heartbeat;
mod invocation;
mod limit;
mod managed;
mod message;
mod policy;
mod receiver;
mod sender;
mod session;
mod terminal;

pub use facade::WsConn;
pub use invocation::WsInvocation;
pub(super) use managed::serve as serve_session;
pub use message::{WsMessage, WsReceive};
pub use policy::WsPolicy;
pub use receiver::WsReceiver;
pub use sender::WsSender;
pub use session::WsSession;
pub use terminal::WsCloseCause;
pub use tokio_tungstenite::tungstenite::Utf8Bytes as WsText;

pub(crate) use limit::WsMessageLimit;
pub(crate) use message::from_frame;
pub(crate) use terminal::TerminalState;
