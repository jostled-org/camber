//! Which stage of a runtime's life a lifecycle failure happened in.

use super::ResourcePhase;

/// The stage a lifecycle failure was recorded in.
///
/// Closed and exhaustively matchable. A runtime-owned participant reports the
/// drain stage it failed in; a resource callback names its own
/// [`ResourcePhase`] instead, because its deadline came
/// from the resource budget rather than from the aggregate stage it ran in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LifecyclePhase {
    /// Cooperative shutdown, before the aggregate deadline expired.
    GracefulDrain,
    /// One registered resource's own callback phase.
    Resource(ResourcePhase),
}

impl LifecyclePhase {
    /// The bounded name this stage is reported under.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::GracefulDrain => "graceful-drain",
            Self::Resource(phase) => phase.label(),
        }
    }
}

impl std::fmt::Display for LifecyclePhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}
