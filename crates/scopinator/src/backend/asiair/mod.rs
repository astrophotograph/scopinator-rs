//! A ZWO ASIAIR as a backend.
//!
//! An ASIAIR serves its mount on one socket, which anyone may use, and its
//! cameras, focuser and filter wheel on another, which it serves only to a
//! client that has signed its challenge with an interop key. So what an
//! [`AsiairBackend`] offers depends on whether it was given a key: see
//! [`AsiairConfig`].

mod backend;
mod camera;
mod discovery;
mod events;
mod focuser;
mod mount;

pub use backend::{AirService, AsiairBackend, AsiairConfig, MAIN_SERVICE_NEEDS_A_KEY};
pub use camera::{AsiairCamera, AsiairCameraTiming};
pub use discovery::{AsiairDiscoverer, is_asiair};
pub use focuser::{AsiairFocuser, AsiairFocuserTiming};
pub use mount::{AsiairMount, AsiairMountTiming};

/// The key the main service is verified with: each user supplies their own.
pub use scopinator_asiair::InteropKey;

use scopinator_asiair::AsiairError;

use crate::error::ScopinatorError;

/// An ASIAIR error as the neutral error a caller can match on.
pub(crate) fn neutral(error: AsiairError) -> ScopinatorError {
    match error {
        AsiairError::Disconnected => ScopinatorError::NotConnected,
        AsiairError::Timeout { .. } => ScopinatorError::Timeout,
        AsiairError::InvalidArgument(what) => ScopinatorError::InvalidArgument(what),
        other => ScopinatorError::Asiair(other),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn asiair_errors_become_the_neutral_ones_a_caller_matches_on() {
        assert!(matches!(
            neutral(AsiairError::Disconnected),
            ScopinatorError::NotConnected
        ));
        assert!(matches!(
            neutral(AsiairError::Timeout {
                method: "scope_get_info".into(),
                after: Duration::from_secs(1),
            }),
            ScopinatorError::Timeout
        ));
        assert!(matches!(
            neutral(AsiairError::InvalidArgument("dec 95".into())),
            ScopinatorError::InvalidArgument(_)
        ));
        // A refused key keeps its own text, which names the key.
        let refused = neutral(AsiairError::AuthFailed("no".into()));
        assert!(matches!(refused, ScopinatorError::Asiair(_)));
        assert!(refused.to_string().contains("key"), "{refused}");
    }
}
