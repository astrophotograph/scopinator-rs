use async_trait::async_trait;
use scopinator_indi::IndiDevice;
use scopinator_indi::protocol::property::PropertyState;
use scopinator_indi::standard::focuser as names;
use scopinator_types::{DeviceId, DeviceInfo, DeviceKind, FocuserPosition};

use super::{CONNECT_TIMEOUT, Started, limits, neutral, require};
use crate::device::capabilities::FocuserCapabilities;
use crate::device::status::DeviceStatus;
use crate::device::traits::{Device, Focuser};
use crate::error::ScopinatorError;

/// An INDI focuser device as a neutral focuser.
///
/// A focuser whose driver defines `ABS_FOCUS_POSITION` knows where it is
/// and can be sent to a position; one with only `REL_FOCUS_POSITION` moves
/// by amounts. A move returns when the driver has answered: an answer of
/// `Alert` is the error. A move that fails later is the error of the next
/// [`is_moving`](Focuser::is_moving), once.
pub struct IndiFocuser {
    device: IndiDevice,
    id: DeviceId,
    moved: Started,
}

impl IndiFocuser {
    /// The focuser `device` on the server whose backend id is `backend_id`
    /// (`indi:<host>:<port>`). Nothing is sent until
    /// [`connect`](Device::connect).
    pub fn new(device: IndiDevice, backend_id: &DeviceId) -> Self {
        let id = DeviceId::new(format!("{backend_id}:focuser:{}", device.name()));
        Self {
            device,
            id,
            moved: Started::default(),
        }
    }

    /// The INDI device, for what the neutral trait does not cover.
    pub fn device(&self) -> &IndiDevice {
        &self.device
    }

    /// A focuser must have one of the two position properties.
    fn present(&self) -> Result<(), ScopinatorError> {
        if self.device.has(names::ABS_FOCUS_POSITION) {
            return Ok(());
        }
        require(&self.device, names::REL_FOCUS_POSITION).map(|_| ())
    }

    fn moving(&self) -> Result<bool, ScopinatorError> {
        self.present()?;
        let mut moving = false;
        for property in [names::ABS_FOCUS_POSITION, names::REL_FOCUS_POSITION] {
            if let Some(property) = self.device.property(property) {
                moving |= self.moved.busy(&property, "the focuser move")?;
            }
        }
        Ok(moving)
    }
}

/// A step count as the driver gives it.
#[allow(clippy::cast_possible_truncation)]
fn steps(value: f64) -> i32 {
    value.round() as i32
}

#[async_trait]
impl Device for IndiFocuser {
    fn id(&self) -> DeviceId {
        self.id.clone()
    }

    fn info(&self) -> DeviceInfo {
        let mut info = DeviceInfo::new(self.id.clone(), DeviceKind::Focuser, self.device.name());
        info.driver = self.device.driver();
        info
    }

    async fn connect(&self) -> Result<(), ScopinatorError> {
        super::connect(
            &self.device,
            &[names::ABS_FOCUS_POSITION, names::REL_FOCUS_POSITION],
        )
        .await
    }

    async fn disconnect(&self) -> Result<(), ScopinatorError> {
        self.device
            .disconnect(CONNECT_TIMEOUT)
            .await
            .map_err(neutral)
    }

    /// Whether the driver says, right now, that it is connected to its
    /// focuser, over a connection to the server that is up.
    fn is_connected(&self) -> bool {
        super::connected(&self.device)
    }

    async fn get_status(&self) -> Result<DeviceStatus, ScopinatorError> {
        Ok(DeviceStatus {
            connected: self.is_connected(),
            name: Some(self.device.name().to_string()),
            description: self.device.driver(),
        })
    }
}

#[async_trait]
impl Focuser for IndiFocuser {
    /// From the properties the driver has defined by now.
    fn capabilities(&self) -> FocuserCapabilities {
        let device = &self.device;
        let top = |property: &str, member: &str| {
            limits(device, property, member).map(|(_, max)| steps(max))
        };
        FocuserCapabilities {
            absolute: device.has(names::ABS_FOCUS_POSITION),
            // The travel the driver is set to, which can be less than the
            // most it could be set to.
            max_position: device
                .number(names::FOCUS_MAX, names::FOCUS_MAX_VALUE)
                .map(steps)
                .or_else(|| top(names::ABS_FOCUS_POSITION, names::FOCUS_ABSOLUTE_POSITION)),
            max_increment: top(names::REL_FOCUS_POSITION, names::FOCUS_RELATIVE_POSITION),
            has_temperature: device.has(names::FOCUS_TEMPERATURE),
            ..FocuserCapabilities::default()
        }
    }

    async fn focuser_position(&self) -> Result<FocuserPosition, ScopinatorError> {
        self.present()?;
        let device = &self.device;
        let busy = |property: &str| device.state(property) == Some(PropertyState::Busy);
        Ok(FocuserPosition {
            // A relative focuser has no position.
            position: device
                .number(names::ABS_FOCUS_POSITION, names::FOCUS_ABSOLUTE_POSITION)
                .map_or(0, steps),
            max_position: self.capabilities().max_position,
            temperature: device.number(names::FOCUS_TEMPERATURE, names::TEMPERATURE),
            is_moving: busy(names::ABS_FOCUS_POSITION) || busy(names::REL_FOCUS_POSITION),
        })
    }

    /// Refused with `OutOfRange`, before anything is sent, for a position
    /// below zero or beyond the travel.
    async fn move_to(&self, position: i32) -> Result<(), ScopinatorError> {
        self.present()?;
        let caps = self.capabilities();
        if !caps.absolute {
            return Err(ScopinatorError::NotSupported(
                "an absolute move on a relative focuser".into(),
            ));
        }
        if position < 0 || caps.max_position.is_some_and(|max| position > max) {
            return Err(ScopinatorError::OutOfRange(format!(
                "focuser position {position} (travel is 0 to {})",
                caps.max_position
                    .map_or_else(|| "unknown".to_string(), |max| max.to_string())
            )));
        }
        self.moved.clear();
        super::start(
            &self.device,
            names::ABS_FOCUS_POSITION,
            &[(names::FOCUS_ABSOLUTE_POSITION, f64::from(position))],
            "the focuser move",
        )
        .await?;
        self.moved.set();
        Ok(())
    }

    /// On an absolute focuser, a move to the current position plus
    /// `offset`. On a relative one, a move by `offset` steps: inward for a
    /// negative offset, outward for a positive one.
    async fn move_relative(&self, offset: i32) -> Result<(), ScopinatorError> {
        self.present()?;
        let caps = self.capabilities();
        if caps.absolute {
            let position = self.focuser_position().await?.position;
            let target = position.checked_add(offset).ok_or_else(|| {
                ScopinatorError::OutOfRange(format!("focuser move of {offset} from {position}"))
            })?;
            return self.move_to(target).await;
        }
        if caps
            .max_increment
            .is_some_and(|max| offset.unsigned_abs() > max.unsigned_abs())
        {
            return Err(ScopinatorError::OutOfRange(format!(
                "focuser move of {offset} steps (at most {} at a time)",
                caps.max_increment.unwrap_or_default()
            )));
        }
        if offset == 0 {
            return Ok(());
        }
        let direction = if offset < 0 {
            names::FOCUS_INWARD
        } else {
            names::FOCUS_OUTWARD
        };
        super::select(&self.device, names::FOCUS_MOTION, Some(direction)).await?;
        self.moved.clear();
        super::start(
            &self.device,
            names::REL_FOCUS_POSITION,
            &[(
                names::FOCUS_RELATIVE_POSITION,
                f64::from(offset.unsigned_abs()),
            )],
            "the focuser move",
        )
        .await?;
        self.moved.set();
        Ok(())
    }

    /// True while either position property is `Busy`.
    async fn is_moving(&self) -> Result<bool, ScopinatorError> {
        self.moving()
    }

    async fn halt(&self) -> Result<(), ScopinatorError> {
        self.present()?;
        // Some drivers end a halted move in `Alert`: not a failure to tell.
        self.moved.clear();
        super::select(&self.device, names::FOCUS_ABORT_MOTION, Some(names::ABORT)).await
    }
}
