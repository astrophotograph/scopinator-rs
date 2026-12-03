use async_trait::async_trait;
use scopinator_indi::protocol::message::MemberValue;
use scopinator_indi::standard::filter_wheel as names;
use scopinator_indi::{IndiDevice, Property};
use scopinator_types::{DeviceId, DeviceInfo, DeviceKind, FilterPosition};

use super::{CONNECT_TIMEOUT, Started, limits, neutral, require};
use crate::device::capabilities::FilterWheelCapabilities;
use crate::device::status::DeviceStatus;
use crate::device::traits::{Device, FilterWheel};
use crate::error::ScopinatorError;

/// An INDI filter wheel device as a neutral filter wheel.
///
/// INDI counts slots from one and the neutral trait counts positions from
/// zero: position 0 is `FILTER_SLOT` 1.
pub struct IndiFilterWheel {
    device: IndiDevice,
    id: DeviceId,
    turned: Started,
}

impl IndiFilterWheel {
    /// The wheel `device` on the server whose backend id is `backend_id`
    /// (`indi:<host>:<port>`). Nothing is sent until
    /// [`connect`](Device::connect).
    pub fn new(device: IndiDevice, backend_id: &DeviceId) -> Self {
        let id = DeviceId::new(format!("{backend_id}:filterwheel:{}", device.name()));
        Self {
            device,
            id,
            turned: Started::default(),
        }
    }

    /// The INDI device, for what the neutral trait does not cover.
    pub fn device(&self) -> &IndiDevice {
        &self.device
    }

    fn slot(&self) -> Result<Property, ScopinatorError> {
        require(&self.device, names::FILTER_SLOT)
    }

    /// The names the driver has for its filters, in slot order.
    fn named(&self) -> Vec<String> {
        self.device
            .property(names::FILTER_NAME)
            .map(|property| {
                property
                    .members
                    .iter()
                    .filter_map(|member| match &member.value {
                        MemberValue::Text(name) => Some(name.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// How many slots the wheel has: the highest slot the driver takes, or
    /// failing that the number of names it gave.
    fn slot_count(&self) -> u32 {
        // A slot number is a small whole number.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        limits(&self.device, names::FILTER_SLOT, names::FILTER_SLOT_VALUE)
            .filter(|(_, max)| *max >= 1.0)
            .map(|(_, max)| max.round() as u32)
            .unwrap_or_else(|| u32::try_from(self.named().len()).unwrap_or(u32::MAX))
    }

    /// A name for every slot: the driver's, and `Filter n` for a slot it
    /// has no name for.
    fn names(&self) -> Vec<String> {
        let mut names = self.named();
        let slots = self.slot_count() as usize;
        for slot in names.len()..slots {
            names.push(format!("Filter {}", slot + 1));
        }
        names
    }
}

#[async_trait]
impl Device for IndiFilterWheel {
    fn id(&self) -> DeviceId {
        self.id.clone()
    }

    fn info(&self) -> DeviceInfo {
        let mut info =
            DeviceInfo::new(self.id.clone(), DeviceKind::FilterWheel, self.device.name());
        info.driver = self.device.driver();
        info
    }

    async fn connect(&self) -> Result<(), ScopinatorError> {
        super::connect(&self.device, &[names::FILTER_SLOT]).await
    }

    async fn disconnect(&self) -> Result<(), ScopinatorError> {
        self.device
            .disconnect(CONNECT_TIMEOUT)
            .await
            .map_err(neutral)
    }

    /// Whether the driver says, right now, that it is connected to its
    /// wheel, over a connection to the server that is up.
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
impl FilterWheel for IndiFilterWheel {
    /// From the properties the driver has defined by now.
    fn capabilities(&self) -> FilterWheelCapabilities {
        FilterWheelCapabilities {
            slot_count: self.slot_count(),
            has_focus_offsets: false,
        }
    }

    /// `None` while the wheel is turning.
    async fn filter_position(&self) -> Result<Option<FilterPosition>, ScopinatorError> {
        let slot = self.slot()?;
        if self.turned.busy(&slot, "the filter change")? {
            return Ok(None);
        }
        let Some(number) = slot.number(names::FILTER_SLOT_VALUE) else {
            return Err(ScopinatorError::Backend(format!(
                "{} has no {}",
                names::FILTER_SLOT,
                names::FILTER_SLOT_VALUE
            )));
        };
        // Slots count from one. A driver that reports slot 0 has not found
        // its position.
        if number < 1.0 {
            return Ok(None);
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let position = number.round() as u32 - 1;
        Ok(Some(FilterPosition {
            position,
            name: self.names().get(position as usize).cloned(),
        }))
    }

    /// Refused with `OutOfRange`, before anything is sent, for a position
    /// the wheel does not have.
    async fn set_filter_position(&self, position: u32) -> Result<(), ScopinatorError> {
        self.slot()?;
        let slots = self.slot_count();
        if slots > 0 && position >= slots {
            return Err(ScopinatorError::OutOfRange(format!(
                "filter position {position} (the wheel has positions 0 to {})",
                slots - 1
            )));
        }
        self.turned.clear();
        super::start(
            &self.device,
            names::FILTER_SLOT,
            &[(names::FILTER_SLOT_VALUE, f64::from(position) + 1.0)],
            "the filter change",
        )
        .await?;
        self.turned.set();
        Ok(())
    }

    async fn is_moving(&self) -> Result<bool, ScopinatorError> {
        self.turned.busy(&self.slot()?, "the filter change")
    }

    async fn get_filter_names(&self) -> Result<Vec<String>, ScopinatorError> {
        self.slot()?;
        Ok(self.names())
    }
}
