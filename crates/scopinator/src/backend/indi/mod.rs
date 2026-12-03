//! An INDI server's devices as the neutral device traits.
//!
//! INDI has no requests and replies: a client asks for a property to
//! change, and the driver says what became of that in its own time by
//! sending the property again. The adapters here read from the client's
//! live copy of the properties and send what they are asked to send.

mod mount;

pub use mount::IndiMount;

use scopinator_indi::IndiError;

use crate::error::ScopinatorError;

/// An INDI error as the neutral error a caller can match on.
pub(crate) fn neutral(error: IndiError) -> ScopinatorError {
    match error {
        IndiError::NotConnected => ScopinatorError::NotConnected,
        IndiError::PropertyNotFound { device, name } => {
            ScopinatorError::NotSupported(format!("{name} on {device}"))
        }
        IndiError::OutOfRange { .. } => ScopinatorError::OutOfRange(error.to_string()),
        IndiError::Timeout => ScopinatorError::Timeout,
        other => ScopinatorError::Indi(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indi_errors_become_the_neutral_ones_a_caller_matches_on() {
        assert!(matches!(
            neutral(IndiError::NotConnected),
            ScopinatorError::NotConnected
        ));
        assert!(matches!(
            neutral(IndiError::Timeout),
            ScopinatorError::Timeout
        ));
        let missing = neutral(IndiError::PropertyNotFound {
            device: "Scope".into(),
            name: "TELESCOPE_PARK".into(),
        });
        assert!(missing.is_not_supported());
        assert!(missing.to_string().contains("TELESCOPE_PARK"));
        assert!(matches!(
            neutral(IndiError::OutOfRange {
                device: "Scope".into(),
                name: "EQUATORIAL_EOD_COORD".into(),
                member: "DEC".into(),
                value: 95.0,
                min: -90.0,
                max: 90.0,
            }),
            ScopinatorError::OutOfRange(_)
        ));
        assert!(matches!(
            neutral(IndiError::DeviceNotFound("Scope".into())),
            ScopinatorError::Indi(_)
        ));
    }
}
