use super::WsMessageLimit;
use crate::RuntimeError;
use std::time::Duration;
use tokio::sync::Semaphore;

/// Resource policy for one direct WebSocket registration.
///
/// Each registration owns its capacity, even when two routes use the same policy.
#[derive(Clone, Copy, Debug)]
#[must_use]
pub struct WsPolicy {
    pub(crate) limit: Option<WsMessageLimit>,
    pub(crate) connections: Option<usize>,
    pub(crate) heartbeat: Option<(Duration, Duration)>,
    pub(crate) evict: bool,
    pub(crate) timeout: Duration,
}

impl Default for WsPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl WsPolicy {
    /// No route-specific bounds except the ten-second managed callback deadline.
    pub const fn new() -> Self {
        Self {
            limit: None,
            connections: None,
            heartbeat: None,
            evict: false,
            timeout: Duration::from_secs(10),
        }
    }

    /// Limit each complete application message in both directions.
    ///
    /// # Errors
    /// Rejects zero and sizes that leave no room for framing.
    pub fn message_limit(mut self, bytes: usize) -> Result<Self, RuntimeError> {
        self.limit = Some(WsMessageLimit::new(bytes)?);
        Ok(self)
    }

    /// Reserve one slot per direct upgrade until its bridge settles.
    ///
    /// # Errors
    /// Rejects zero and values above the semaphore ceiling.
    pub fn connection_limit(mut self, count: usize) -> Result<Self, RuntimeError> {
        if !(1..=Semaphore::MAX_PERMITS).contains(&count) {
            return Err(RuntimeError::InvalidArgument(
                "invalid WebSocket connection limit".into(),
            ));
        }
        self.connections = Some(count);
        Ok(self)
    }

    /// Enable native Ping/Pong checks. Only a matching Pong satisfies a probe.
    ///
    /// # Errors
    /// Each duration must be positive and at most one day.
    pub fn heartbeat(
        mut self,
        interval: Duration,
        timeout: Duration,
    ) -> Result<Self, RuntimeError> {
        self.heartbeat = Some((duration(interval)?, duration(timeout)?));
        Ok(self)
    }

    /// Close a peer on a full nonblocking send, or a waiting send that stalls
    /// for the handler timeout. The default preserves ordinary backpressure.
    pub const fn evict_slow_consumers(mut self, enabled: bool) -> Self {
        self.evict = enabled;
        self
    }

    /// Set the budget per managed authorization, message and leave invocation.
    /// A raw connection callback has no total lifetime limit.
    ///
    /// # Errors
    /// The timeout must be positive and at most one day.
    pub fn handler_timeout(mut self, timeout: Duration) -> Result<Self, RuntimeError> {
        self.timeout = duration(timeout)?;
        Ok(self)
    }
}

fn duration(value: Duration) -> Result<Duration, RuntimeError> {
    match !value.is_zero() && value <= Duration::from_secs(86400) {
        true => Ok(value),
        false => Err(RuntimeError::InvalidArgument(
            "WebSocket durations must be positive and at most one day".into(),
        )),
    }
}

impl WsPolicy {
    /// Fill only unset limits. The raw callback API retains transport defaults.
    pub(in crate::http) fn managed(mut self) -> Self {
        self.connections.get_or_insert(1024);
        self.limit.get_or_insert(WsMessageLimit::SESSION_DEFAULT);
        self
    }
}
