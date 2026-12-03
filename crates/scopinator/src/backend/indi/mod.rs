//! An INDI server's devices as the neutral device traits.
//!
//! INDI has no requests and replies: a client asks for a property to
//! change, and the driver says what became of that in its own time by
//! sending the property again. The adapters here read from the client's
//! live copy of the properties and send what they are asked to send.

mod backend;
mod camera;
pub(crate) mod events;
mod filter_wheel;
mod focuser;
mod mount;

pub use backend::{IndiBackend, IndiConfig};
pub use camera::IndiCamera;
pub use filter_wheel::IndiFilterWheel;
pub use focuser::IndiFocuser;
pub use mount::IndiMount;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use scopinator_indi::protocol::message::{IndiMessage, PropertyUpdate};
use scopinator_indi::protocol::property::{PropertyState, SwitchState};
use scopinator_indi::{IndiDevice, IndiError, Property};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use crate::error::ScopinatorError;

/// How long a driver gets to say that it is connected.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a connected driver gets to define the property its kind of
/// device cannot be without.
pub(crate) const DEFINITIONS_TIMEOUT: Duration = Duration::from_secs(5);
/// The driver has finished defining itself when it has defined nothing for
/// this long.
const DEFINITIONS_QUIET: Duration = Duration::from_millis(250);
/// How long a request waits to hear what the driver made of it.
pub(crate) const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether the driver says, right now, that it is connected to its
/// hardware, over a connection to the server that is up.
pub(crate) fn connected(device: &IndiDevice) -> bool {
    device.client().is_connected() && device.is_connected()
}

/// The property, or why there is none: the driver is not connected, or it
/// has no such property.
pub(crate) fn require(device: &IndiDevice, property: &str) -> Result<Property, ScopinatorError> {
    device.property(property).ok_or_else(|| {
        if connected(device) {
            ScopinatorError::NotSupported(format!("{property} on {}", device.name()))
        } else {
            ScopinatorError::NotConnected
        }
    })
}

pub(crate) fn has_member(device: &IndiDevice, property: &str, member: &str) -> bool {
    device
        .property(property)
        .is_some_and(|property| property.member(member).is_some())
}

pub(crate) fn writable(device: &IndiDevice, property: &str) -> bool {
    device
        .property(property)
        .is_some_and(|property| property.permission.can_write())
}

pub(crate) fn is_on(device: &IndiDevice, property: &str, member: &str) -> bool {
    device.switch(property, member) == Some(SwitchState::On)
}

/// Turn `on` on and every other member of the switch property off. `None`
/// turns them all off. Every member is sent: drivers differ in what they
/// make of the ones left out.
pub(crate) async fn select(
    device: &IndiDevice,
    property: &str,
    on: Option<&str>,
) -> Result<(), ScopinatorError> {
    let current = require(device, property)?;
    if let Some(member) = on
        && current.member(member).is_none()
    {
        return Err(ScopinatorError::NotSupported(format!(
            "{property}.{member} on {}",
            device.name()
        )));
    }
    let values: Vec<(&str, SwitchState)> = current
        .members
        .iter()
        .map(|member| {
            let state = if on == Some(member.name.as_str()) {
                SwitchState::On
            } else {
                SwitchState::Off
            };
            (member.name.as_str(), state)
        })
        .collect();
    device
        .client()
        .set_switches(device.name(), property, &values)
        .await
        .map_err(neutral)
}

pub(crate) async fn set_numbers(
    device: &IndiDevice,
    property: &str,
    values: &[(&str, f64)],
) -> Result<(), ScopinatorError> {
    require(device, property)?;
    device
        .client()
        .set_numbers(device.name(), property, values)
        .await
        .map_err(neutral)
}

/// Connect the driver to its hardware, wait until it has defined one of
/// `essential`, the properties its kind of device cannot be without, and
/// then until it has stopped defining things. Most drivers define nearly
/// everything only once they are connected.
pub(crate) async fn connect(
    device: &IndiDevice,
    essential: &[&str],
) -> Result<(), ScopinatorError> {
    device.connect(CONNECT_TIMEOUT).await.map_err(neutral)?;
    let deadline = tokio::time::Instant::now() + DEFINITIONS_TIMEOUT;
    while !essential.iter().any(|property| device.has(property)) {
        if tokio::time::Instant::now() >= deadline {
            return Err(ScopinatorError::Backend(format!(
                "{} is connected but has no {}: is it the right kind of device?",
                device.name(),
                essential.join(" or ")
            )));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    definitions_settled(device).await;
    Ok(())
}

/// Wait until the driver has stopped defining properties.
async fn definitions_settled(device: &IndiDevice) {
    let mut messages = device.client().subscribe();
    let deadline = tokio::time::Instant::now() + DEFINITIONS_TIMEOUT;
    let mut quiet_until = tokio::time::Instant::now() + DEFINITIONS_QUIET;
    loop {
        match tokio::time::timeout_at(quiet_until.min(deadline), messages.recv()).await {
            Ok(Ok(IndiMessage::Define(definition))) if definition.device == device.name() => {
                quiet_until = tokio::time::Instant::now() + DEFINITIONS_QUIET;
            }
            // Anything else, a mount's position among it, is not a
            // definition and does not break the quiet.
            Ok(Ok(_) | Err(RecvError::Lagged(_))) => {}
            Ok(Err(RecvError::Closed)) | Err(_) => return,
        }
    }
}

/// The next update the driver sends for `property`, from a subscription
/// made before the request it answers. `None` if none comes before
/// `deadline`; `NotConnected` if the client is gone.
pub(crate) async fn next_update(
    device: &IndiDevice,
    messages: &mut broadcast::Receiver<IndiMessage>,
    property: &str,
    deadline: tokio::time::Instant,
) -> Result<Option<PropertyUpdate>, ScopinatorError> {
    loop {
        match tokio::time::timeout_at(deadline, messages.recv()).await {
            Err(_) => return Ok(None),
            Ok(Err(RecvError::Closed)) => return Err(ScopinatorError::NotConnected),
            Ok(Err(RecvError::Lagged(_))) => {}
            Ok(Ok(IndiMessage::Update(update)))
                if update.device == device.name() && update.name == property =>
            {
                return Ok(Some(update));
            }
            Ok(Ok(_)) => {}
        }
    }
}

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

/// The limits member `member` of `property` was defined with, if it has
/// any (INDI says "no limits" with a maximum equal to the minimum).
pub(crate) fn limits(device: &IndiDevice, property: &str, member: &str) -> Option<(f64, f64)> {
    let property = device.property(property)?;
    let limits = property
        .members
        .iter()
        .find(|defined| defined.name == member)?
        .limits
        .as_ref()?;
    (limits.max > limits.min).then_some((limits.min, limits.max))
}

/// Write numbers that start something (a move, a turn of the wheel) and
/// wait to hear what the driver made of it: an answer of `Alert` is the
/// error, with the driver's message. A driver that says nothing within two
/// seconds is taken to have started.
pub(crate) async fn start(
    device: &IndiDevice,
    property: &str,
    values: &[(&str, f64)],
    what: &str,
) -> Result<(), ScopinatorError> {
    // Listen before asking, so that the answer cannot be missed.
    let mut messages = device.client().subscribe();
    set_numbers(device, property, values).await?;
    let deadline = tokio::time::Instant::now() + ANSWER_TIMEOUT;
    match next_update(device, &mut messages, property, deadline).await? {
        Some(answer) if answer.state == Some(PropertyState::Alert) => {
            Err(ScopinatorError::Backend(format!(
                "{} refused {what}: {}",
                device.name(),
                answer.message.as_deref().unwrap_or("no reason given")
            )))
        }
        _ => Ok(()),
    }
}

/// Whether something started from here has been seen to end. A property
/// that goes to `Alert` while it has not is the failure of what was
/// started, and is told once.
#[derive(Debug, Default)]
pub(crate) struct Started(AtomicBool);

impl Started {
    pub(crate) fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub(crate) fn clear(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    /// True while `property` is `Busy`. `what` names what was started, for
    /// the error.
    pub(crate) fn busy(&self, property: &Property, what: &str) -> Result<bool, ScopinatorError> {
        match property.state {
            PropertyState::Busy => Ok(true),
            PropertyState::Alert if self.0.swap(false, Ordering::SeqCst) => {
                Err(ScopinatorError::Backend(format!(
                    "{what} failed: {}",
                    property.message.as_deref().unwrap_or("no reason given")
                )))
            }
            PropertyState::Alert => Ok(false),
            _ => {
                self.clear();
                Ok(false)
            }
        }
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
