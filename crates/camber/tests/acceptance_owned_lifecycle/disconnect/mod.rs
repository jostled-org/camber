//! Response-lifetime disconnect journeys, proven on real transport.
//!
//! Every case here enters through `req.on_disconnect()` on a served request:
//! the signal has no constructor outside a connection, so there is nothing
//! weaker to test against.

mod causes;
pub(crate) mod fixture;
#[cfg(feature = "grpc")]
mod grpc_completion;
mod handler_panic;
mod http1_before_headers;
mod http2_stream_reset;
pub(crate) mod peer;
mod probes;
mod request_tasks;
#[cfg(feature = "grpc")]
mod request_tasks_body;
mod request_tasks_ownership;
pub(crate) mod routes;
pub(crate) mod servers;
mod streaming_complete;
mod streaming_idle;
mod streaming_race;
mod streaming_spawned;
mod sync_path;
#[cfg(feature = "ws")]
mod transport_end_order;
#[cfg(feature = "ws")]
mod websocket_handoff;
