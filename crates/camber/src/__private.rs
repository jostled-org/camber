pub use crossbeam_channel;

/// The exact pure operations the production body bound is built from.
///
/// Re-exported rather than reimplemented: a focused test that proved its own
/// copy of the arithmetic right would prove nothing about the copy a served
/// request runs. Neither reads a configured limit, invokes a policy, consumes a
/// body, or owns anything.
pub use crate::http::body_admission::{checked_body_frame_total, declared_length_exceeds_limit};

/// The exact decision the outbound client replays a failed send from, over
/// the category the failure projects to.
///
/// Re-exported for the reason the pair above is: a focused contract that
/// classified a failure by its own rule would prove that rule, not the one a
/// retried request is actually refused or admitted by. It reads a category, a
/// method, and the request's replay permission, and owns nothing.
pub use crate::http::client::client_retryable_failure;

/// The exact decision the outbound client admits or refuses a destination by.
///
/// Re-exported for the reason the decision above is: a focused contract that
/// classified an address by its own ranges, or compared its own origins, would
/// prove its own rule, not the one a dial is actually admitted or refused by.
/// It reads a policy, a target, and one address, resolves nothing, and owns
/// nothing.
pub use crate::http::client::client_egress_decision;

/// The exact decisions the outbound client admits a redirect by and counts a
/// send by.
///
/// Re-exported for the reason the decision above is: a focused contract that
/// compared its own origins or added its own counters would prove its own
/// rule, not the one a redirect is actually followed or refused by. Each reads
/// its arguments and owns nothing.
pub use crate::http::client::{
    client_next_redirect, client_redirect_destination, client_send_total,
};

/// The exact projection the outbound client classifies a failed send with.
///
/// Re-exported for the reason the decision above is: a focused contract that
/// classified its own copy of a Reqwest error would prove its own categories,
/// not the one a failed request is actually returned as. It reads an error and
/// owns nothing.
pub use crate::http::client::client_error_projection;

/// The exact projection the outbound client names a failed operation's
/// outcome with in its completion event.
///
/// Re-exported for the reason the projection above is: a focused contract that
/// named its own outcomes would prove its own vocabulary, not the one an
/// emitted event carries. It reads an error and owns nothing.
pub use crate::http::client::client_terminal_outcome;

/// The exact sensitivity bit a described request hands the transport for one
/// header.
///
/// Re-exported because the bit is not visible on the wire: a peer reads the
/// header value and cannot read how the transport was told to treat it. It
/// reads a request and owns nothing.
pub use crate::http::client::client_header_sensitivity;

/// The exact cache a reusable client keeps its built transport in, as a
/// presence bit.
///
/// Re-exported because a discarded transport is not visible on the wire for
/// every setting: no local peer can hold a dial open, so a connect bound a
/// stale transport kept would answer exactly as the new one does. It reads a
/// client and owns nothing.
pub use crate::http::client::client_transport_is_built;

/// The controlled input of the outbound client's unstable lookup edge: the
/// answer of a name lookup.
///
/// Exported because no local test can change what the system resolver
/// answers. The edge supplies an input to the production path and reads a
/// count. Its addresses are read by the production visit bound, policy
/// decision, and pinned transport. It cannot admit a destination.
pub use crate::http::client::{ClientDnsEdge, client_dns_edge};

/// The component driver of the outbound client's body engine.
///
/// Exported because no local peer can send an empty frame, an overflowing
/// total, or a source that stays pending on demand. The driver runs the
/// production body owner over scripted frames and returns the real
/// `ClientBody`. It supplies frames and reads counts. It cannot commit a
/// terminal result, and it sends no request.
pub use crate::http::client::{
    ClientBodyBounds, ClientBodyDriver, ClientBodyFrame, ClientBodyObservation,
};

/// The exact functions the outbound client chooses each retry delay with.
///
/// Re-exported for the reason the decision above is: a focused contract that
/// parsed its own `Retry-After` or multiplied its own backoff would prove its
/// own arithmetic, not the wait a retried request actually takes. The wall
/// clock and the jitter sample are inputs, and neither function owns anything.
pub use crate::http::client::{client_retry_after_delay, client_retry_backoff};

/// The exact accessor a registered buffered proxy route freezes its ceiling
/// through.
///
/// Re-exported for the same reason the two above are: a focused contract that
/// read a copy of the field would prove nothing about the value a route
/// actually froze.
pub use crate::http::proxy_policy::frozen_buffered_response_limit;

/// The exact upstream owner each proxy registration on one router froze.
///
/// Re-exported for the reason the accessor above is: a contract that read its
/// own copy of a policy would prove nothing about which client a registered
/// route actually forwards through, and sharing is only observable at the owner
/// itself.
pub use crate::http::router::frozen_proxy_client_identities;

/// The exact default and the exact validator every static-file entry point
/// freezes its ceiling through.
///
/// Re-exported for the reason the accessor above is: a focused contract that
/// read its own copy of the default, or its own zero check, would prove nothing
/// about the maximum a served file is actually read under.
pub use crate::http::static_files::{DEFAULT_STATIC_FILE_LIMIT, frozen_static_file_limit};

/// The exact default and the exact accessor a served profiling route freezes its
/// output maximum through.
///
/// Re-exported for the reason the static-file pair is: a focused contract that
/// read its own copy of the documented default would prove nothing about the
/// maximum a rendered profile is actually retained under.
#[cfg(feature = "profiling")]
pub use crate::http::server_policy::{
    DEFAULT_PROFILING_RESPONSE_LIMIT, frozen_profiling_response_limit,
};

/// The exact default every resource phase deadline starts at, and the exact
/// log one lifecycle freezes its aggregate through.
///
/// Re-exported for the reason the accessors above are: a contract that built
/// its own `LifecycleFailures` would prove its own ordering and its own
/// precedence, not the ones a teardown returns, and a contract that restated
/// the documented default would prove nothing about the deadline a callback
/// actually runs under.
pub use crate::lifecycle::{DEFAULT_RESOURCE_PHASE_DEADLINE, LifecycleFailureLog};

/// The exact floor no participant's deadline is narrowed below.
///
/// Re-exported for the reason the default above is: it is the value a spent
/// aggregate hands a callback, so a contract restating the figure would prove
/// its own hundred milliseconds rather than the grace a forced stop gives an
/// owner it has just told to end.
pub use crate::lifecycle::FORCED_JOIN_GRACE;

/// The exact resource budget a configured runtime froze.
///
/// Re-exported for the reason the limit accessors above are: a contract that
/// read its own copy of a budget would prove nothing about the value the
/// coordinator running a callback reads.
pub use crate::runtime::frozen_resource_budget;

/// The exact parse and lookup a cron schedule waits on, with the clock
/// supplied.
///
/// Re-exported because no test can wait for a Sunday: a contract that read a
/// parser of its own would prove that parser's rules, not the occurrences a
/// live schedule fires at. It reads an expression and an instant, and owns
/// nothing.
pub use crate::schedule::cron_next_after;

#[cfg(feature = "dns01")]
#[doc(hidden)]
pub fn write_dns01_credentials(
    cache_dir: &std::path::Path,
    contents: &[u8],
) -> Result<(), crate::RuntimeError> {
    crate::dns01::write_account_credentials(cache_dir, contents)
        .map_err(|error| crate::RuntimeError::Integration(std::sync::Arc::new(error)))
}
