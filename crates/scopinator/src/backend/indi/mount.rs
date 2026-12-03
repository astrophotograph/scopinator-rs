use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use scopinator_indi::protocol::message::IndiMessage;
use scopinator_indi::protocol::property::{PropertyState, SwitchState};
use scopinator_indi::standard::telescope as names;
use scopinator_indi::{IndiDevice, Property};
use scopinator_types::{
    AltAzCoordinates, Coordinates, DecDegrees, DeviceId, DeviceInfo, DeviceKind, Epoch,
    GuideDirection, MountAxis, PierSide, RaDegrees, SiteLocation, SlewState, TrackingRate,
};
use tokio::sync::broadcast::error::RecvError;

use super::neutral;
use crate::device::capabilities::MountCapabilities;
use crate::device::status::{DeviceStatus, MountStatus};
use crate::device::traits::{Device, Mount};
use crate::error::ScopinatorError;

/// How long the driver gets to say that it is connected.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a connected driver gets to define its coordinates.
const DEFINITIONS_TIMEOUT: Duration = Duration::from_secs(5);
/// The driver has finished defining itself when it has defined nothing for
/// this long.
const DEFINITIONS_QUIET: Duration = Duration::from_millis(250);
/// How long a slew or sync waits to hear what the driver made of it.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
/// A mount this close to a target, in degrees on the sky, is at it.
const AT_TARGET_DEG: f64 = 0.05;

/// The system INDI's `EQUATORIAL_EOD_COORD` is in: the equinox of date.
const INDI_EPOCH: Epoch = Epoch::JNow;

/// An INDI telescope device as a neutral mount.
///
/// What the mount can do follows from the properties its driver has
/// defined: [`capabilities`](Mount::capabilities) looks each time it is
/// asked, and a request whose property is not there is `NotSupported`. Most
/// drivers define nearly everything only once they are connected.
///
/// INDI has no reply to a request. A slew or sync here returns when the
/// driver has sent the coordinates again saying it is busy, or that it
/// refuses (the error, with the driver's message). A driver that says
/// neither within two seconds is taken to have accepted.
pub struct IndiMount {
    device: IndiDevice,
    id: DeviceId,
    /// A slew sent from here has not been seen to end yet: an `Alert` on
    /// the coordinates is its failure.
    slew_sent: AtomicBool,
}

impl IndiMount {
    /// The telescope `device` on the server whose backend id is
    /// `backend_id` (`indi:<host>:<port>`). Nothing is sent until
    /// [`connect`](Device::connect).
    pub fn new(device: IndiDevice, backend_id: &DeviceId) -> Self {
        let id = DeviceId::new(format!("{backend_id}:telescope:{}", device.name()));
        Self {
            device,
            id,
            slew_sent: AtomicBool::new(false),
        }
    }

    /// The INDI device, for what the neutral trait does not cover.
    pub fn device(&self) -> &IndiDevice {
        &self.device
    }

    /// The property, or why there is none: the driver is not connected, or
    /// it has no such property.
    fn require(&self, property: &str) -> Result<Property, ScopinatorError> {
        self.device.property(property).ok_or_else(|| {
            if self.is_connected() {
                ScopinatorError::NotSupported(format!("{property} on {}", self.device.name()))
            } else {
                ScopinatorError::NotConnected
            }
        })
    }

    fn has_member(&self, property: &str, member: &str) -> bool {
        self.device
            .property(property)
            .is_some_and(|property| property.member(member).is_some())
    }

    fn writable(&self, property: &str) -> bool {
        self.device
            .property(property)
            .is_some_and(|property| property.permission.can_write())
    }

    /// Turn `on` on and every other member of the switch property off.
    /// `None` turns them all off.
    async fn select(&self, property: &str, on: Option<&str>) -> Result<(), ScopinatorError> {
        let current = self.require(property)?;
        if let Some(member) = on
            && current.member(member).is_none()
        {
            return Err(ScopinatorError::NotSupported(format!(
                "{property}.{member} on {}",
                self.device.name()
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
        self.device
            .client()
            .set_switches(self.device.name(), property, &values)
            .await
            .map_err(neutral)
    }

    async fn set_numbers(
        &self,
        property: &str,
        values: &[(&str, f64)],
    ) -> Result<(), ScopinatorError> {
        self.require(property)?;
        self.device
            .client()
            .set_numbers(self.device.name(), property, values)
            .await
            .map_err(neutral)
    }

    fn is_on(&self, property: &str, member: &str) -> bool {
        self.device.switch(property, member) == Some(SwitchState::On)
    }

    /// `coords` as the hours and degrees of date that INDI takes.
    fn to_native(coords: &Coordinates) -> (f64, f64) {
        let native = coords.to_epoch(INDI_EPOCH, chrono::Utc::now());
        (native.ra.as_hours(), native.dec.as_degrees())
    }

    /// Write `target` to the coordinates, to be taken as `ON_COORD_SET`
    /// says, and wait to hear what the driver made of it.
    async fn send_coordinates(
        &self,
        mode: &str,
        (ra_hours, dec_degrees): (f64, f64),
    ) -> Result<(), ScopinatorError> {
        self.select(names::ON_COORD_SET, Some(mode)).await?;
        // Listen before asking, so that the answer cannot be missed.
        let mut messages = self.device.client().subscribe();
        self.set_numbers(
            names::EQUATORIAL_EOD_COORD,
            &[(names::RA, ra_hours), (names::DEC, dec_degrees)],
        )
        .await?;

        let deadline = tokio::time::Instant::now() + ANSWER_TIMEOUT;
        loop {
            let update = match tokio::time::timeout_at(deadline, messages.recv()).await {
                // No word: the driver is taken to have accepted.
                Err(_) => return Ok(()),
                Ok(Err(RecvError::Closed)) => return Err(ScopinatorError::NotConnected),
                Ok(Err(RecvError::Lagged(_))) => continue,
                Ok(Ok(IndiMessage::Update(update)))
                    if update.device == self.device.name()
                        && update.name == names::EQUATORIAL_EOD_COORD =>
                {
                    update
                }
                Ok(Ok(_)) => continue,
            };
            match update.state {
                Some(PropertyState::Alert) => {
                    return Err(ScopinatorError::Backend(format!(
                        "{} refused the coordinates: {}",
                        self.device.name(),
                        update.message.as_deref().unwrap_or("no reason given")
                    )));
                }
                Some(PropertyState::Busy) => return Ok(()),
                // The mount's position as it reports it all the time, or
                // the answer of a mount that is there already.
                _ => {
                    if let Ok(now) = self.get_coordinates().await
                        && separation_deg(
                            (now.ra.as_hours(), now.dec.as_degrees()),
                            (ra_hours, dec_degrees),
                        ) < AT_TARGET_DEG
                    {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Wait until the driver has stopped defining properties.
    async fn definitions_settled(&self) {
        let mut messages = self.device.client().subscribe();
        let deadline = tokio::time::Instant::now() + DEFINITIONS_TIMEOUT;
        let mut quiet_until = tokio::time::Instant::now() + DEFINITIONS_QUIET;
        loop {
            match tokio::time::timeout_at(quiet_until.min(deadline), messages.recv()).await {
                Ok(Ok(IndiMessage::Define(definition)))
                    if definition.device == self.device.name() =>
                {
                    quiet_until = tokio::time::Instant::now() + DEFINITIONS_QUIET;
                }
                // Anything else, the mount's position among it, is not a
                // definition and does not break the quiet.
                Ok(Ok(_) | Err(RecvError::Lagged(_))) => {}
                Ok(Err(RecvError::Closed)) | Err(_) => return,
            }
        }
    }
}

/// The angle between two positions given in hours and degrees, in degrees.
/// Good for small angles, which is all it is used for.
fn separation_deg((ra_a, dec_a): (f64, f64), (ra_b, dec_b): (f64, f64)) -> f64 {
    let ra = ((ra_a - ra_b) * 15.0 + 180.0).rem_euclid(360.0) - 180.0;
    let ra = ra * dec_b.to_radians().cos();
    ra.hypot(dec_a - dec_b)
}

/// Which of `count` rates, slowest first, is nearest to `speed` as a
/// fraction of the fastest.
fn rate_index(speed: f64, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    // Small and positive by now: the cast cannot lose anything.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let nearest = (speed.abs() * count as f64).round() as usize;
    Some(nearest.clamp(1, count) - 1)
}

const TRACK_MODES: [(&str, TrackingRate); 3] = [
    (names::TRACK_SIDEREAL, TrackingRate::Sidereal),
    (names::TRACK_LUNAR, TrackingRate::Lunar),
    (names::TRACK_SOLAR, TrackingRate::Solar),
];

/// INDI's longitude, 0 to 360 east-positive, as -180 to 180.
fn longitude_from_indi(longitude: f64) -> f64 {
    (longitude + 180.0).rem_euclid(360.0) - 180.0
}

fn longitude_to_indi(longitude: f64) -> f64 {
    longitude.rem_euclid(360.0)
}

#[async_trait]
impl Device for IndiMount {
    fn id(&self) -> DeviceId {
        self.id.clone()
    }

    fn info(&self) -> DeviceInfo {
        let mut info = DeviceInfo::new(self.id.clone(), DeviceKind::Mount, self.device.name());
        info.driver = self.device.driver();
        info
    }

    /// Connect the driver to its mount, and wait until it has defined what
    /// it has.
    async fn connect(&self) -> Result<(), ScopinatorError> {
        self.device
            .connect(CONNECT_TIMEOUT)
            .await
            .map_err(neutral)?;
        self.device
            .client()
            .wait_for(
                self.device.name(),
                names::EQUATORIAL_EOD_COORD,
                DEFINITIONS_TIMEOUT,
                |_| true,
            )
            .await
            .map_err(|_| {
                ScopinatorError::Backend(format!(
                    "{} is connected but has no {}: is it a telescope?",
                    self.device.name(),
                    names::EQUATORIAL_EOD_COORD
                ))
            })?;
        self.definitions_settled().await;
        Ok(())
    }

    async fn disconnect(&self) -> Result<(), ScopinatorError> {
        self.device
            .disconnect(CONNECT_TIMEOUT)
            .await
            .map_err(neutral)
    }

    /// Whether the driver says, right now, that it is connected to its
    /// mount, over a connection to the server that is up.
    fn is_connected(&self) -> bool {
        self.device.client().is_connected() && self.device.is_connected()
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
impl Mount for IndiMount {
    async fn get_coordinates(&self) -> Result<Coordinates, ScopinatorError> {
        let property = self.require(names::EQUATORIAL_EOD_COORD)?;
        let number = |member: &str| {
            property.number(member).ok_or_else(|| {
                ScopinatorError::Backend(format!("{} has no {member}", names::EQUATORIAL_EOD_COORD))
            })
        };
        let ra = RaDegrees::from_hours(number(names::RA)?.rem_euclid(24.0))
            .map_err(|e| ScopinatorError::Backend(e.to_string()))?;
        let dec = DecDegrees::new(number(names::DEC)?)
            .map_err(|e| ScopinatorError::Backend(e.to_string()))?;
        Ok(Coordinates::with_epoch(ra, dec, INDI_EPOCH))
    }

    /// Slew, and track when there. Refused with `Parked` while the mount is
    /// parked.
    async fn slew_to_coordinates(&self, coords: &Coordinates) -> Result<(), ScopinatorError> {
        self.require(names::EQUATORIAL_EOD_COORD)?;
        if self.is_on(names::TELESCOPE_PARK, names::PARK) {
            return Err(ScopinatorError::Parked);
        }
        // A driver without tracking has only `SLEW`.
        let mode = if self.has_member(names::ON_COORD_SET, names::TRACK) {
            names::TRACK
        } else {
            names::SLEW
        };
        self.slew_sent.store(false, Ordering::SeqCst);
        self.send_coordinates(mode, Self::to_native(coords)).await?;
        self.slew_sent.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn abort_slew(&self) -> Result<(), ScopinatorError> {
        // Some drivers end an aborted slew in `Alert`: that is not a failure
        // to report.
        self.slew_sent.store(false, Ordering::SeqCst);
        self.select(names::TELESCOPE_ABORT_MOTION, Some(names::ABORT))
            .await
    }

    /// True while the driver says the coordinates are `Busy`. A slew sent
    /// from here that ends in `Alert` is the error, once, with the driver's
    /// message.
    async fn is_slewing(&self) -> Result<bool, ScopinatorError> {
        let property = self.require(names::EQUATORIAL_EOD_COORD)?;
        match property.state {
            PropertyState::Busy => Ok(true),
            PropertyState::Alert if self.slew_sent.swap(false, Ordering::SeqCst) => {
                Err(ScopinatorError::Backend(format!(
                    "the slew failed: {}",
                    property.message.as_deref().unwrap_or("no reason given")
                )))
            }
            PropertyState::Alert => Ok(false),
            _ => {
                self.slew_sent.store(false, Ordering::SeqCst);
                Ok(false)
            }
        }
    }

    /// A mount whose driver has no `TELESCOPE_PARK` is never parked.
    async fn is_parked(&self) -> Result<bool, ScopinatorError> {
        self.require(names::EQUATORIAL_EOD_COORD)?;
        Ok(self
            .device
            .property(names::TELESCOPE_PARK)
            .is_some_and(|park| park.is_on(names::PARK) && park.state != PropertyState::Busy))
    }

    async fn park(&self) -> Result<(), ScopinatorError> {
        self.select(names::TELESCOPE_PARK, Some(names::PARK)).await
    }

    async fn unpark(&self) -> Result<(), ScopinatorError> {
        self.select(names::TELESCOPE_PARK, Some(names::UNPARK))
            .await
    }

    /// Sync, and leave the mount so that the next coordinates written to it
    /// are a slew again.
    async fn sync_to_coordinates(&self, coords: &Coordinates) -> Result<(), ScopinatorError> {
        self.require(names::EQUATORIAL_EOD_COORD)?;
        if !self.has_member(names::ON_COORD_SET, names::SYNC) {
            return Err(ScopinatorError::NotSupported("sync".into()));
        }
        let sent = self
            .send_coordinates(names::SYNC, Self::to_native(coords))
            .await;
        // Whatever became of the sync: a program that writes coordinates
        // next, this one or another, means a slew.
        let back = if self.has_member(names::ON_COORD_SET, names::TRACK) {
            names::TRACK
        } else {
            names::SLEW
        };
        let restored = self.select(names::ON_COORD_SET, Some(back)).await;
        sent.and(restored)
    }

    /// Positive on the primary axis is east (`MOTION_EAST`), which
    /// increases right ascension; positive on the secondary is north. Both
    /// were seen on `indi_simulator_telescope`.
    ///
    /// INDI moves at one of a few named rates (`TELESCOPE_SLEW_RATE`,
    /// slowest first): the one nearest to `speed` as a fraction of the
    /// fastest is chosen, and it is the rate of both axes. A driver without
    /// that property moves at the speed it has.
    async fn move_axis(&self, axis: MountAxis, speed: f64) -> Result<(), ScopinatorError> {
        if !(-1.0..=1.0).contains(&speed) {
            return Err(ScopinatorError::InvalidArgument(format!(
                "axis speed {speed} is not between -1 and 1"
            )));
        }
        let (property, positive, negative) = match axis {
            MountAxis::Primary => (
                names::TELESCOPE_MOTION_WE,
                names::MOTION_EAST,
                names::MOTION_WEST,
            ),
            MountAxis::Secondary => (
                names::TELESCOPE_MOTION_NS,
                names::MOTION_NORTH,
                names::MOTION_SOUTH,
            ),
            other => return Err(ScopinatorError::NotSupported(format!("axis {other:?}"))),
        };
        self.require(property)?;
        if speed == 0.0 {
            return self.select(property, None).await;
        }
        if let Some(rates) = self.device.property(names::TELESCOPE_SLEW_RATE)
            && let Some(index) = rate_index(speed, rates.members.len())
        {
            let rate = rates.members[index].name.clone();
            if !rates.is_on(&rate) {
                self.select(names::TELESCOPE_SLEW_RATE, Some(&rate)).await?;
            }
        }
        self.select(
            property,
            Some(if speed > 0.0 { positive } else { negative }),
        )
        .await
    }

    async fn stop_motion(&self) -> Result<(), ScopinatorError> {
        let mut stopped = false;
        for property in [names::TELESCOPE_MOTION_WE, names::TELESCOPE_MOTION_NS] {
            if self.device.has(property) {
                self.select(property, None).await?;
                stopped = true;
            }
        }
        if stopped {
            Ok(())
        } else {
            self.require(names::TELESCOPE_MOTION_WE).map(|_| ())
        }
    }

    async fn get_alt_az(&self) -> Result<AltAzCoordinates, ScopinatorError> {
        let property = self.require(names::HORIZONTAL_COORD)?;
        let (Some(altitude), Some(azimuth)) =
            (property.number(names::ALT), property.number(names::AZ))
        else {
            return Err(ScopinatorError::Backend(format!(
                "{} has no altitude and azimuth",
                names::HORIZONTAL_COORD
            )));
        };
        AltAzCoordinates::new(altitude, azimuth.rem_euclid(360.0))
            .map_err(|e| ScopinatorError::Backend(e.to_string()))
    }

    async fn set_tracking_rate(&self, rate: TrackingRate) -> Result<(), ScopinatorError> {
        let Some((member, _)) = TRACK_MODES.iter().find(|(_, known)| *known == rate) else {
            return Err(ScopinatorError::NotSupported(format!(
                "the {rate:?} tracking rate"
            )));
        };
        self.select(names::TELESCOPE_TRACK_MODE, Some(member)).await
    }

    /// `Unknown` when the driver has the property and neither side is on.
    async fn side_of_pier(&self) -> Result<PierSide, ScopinatorError> {
        let property = self.require(names::TELESCOPE_PIER_SIDE)?;
        Ok(if property.is_on(names::PIER_EAST) {
            PierSide::East
        } else if property.is_on(names::PIER_WEST) {
            PierSide::West
        } else {
            PierSide::Unknown
        })
    }

    async fn pulse_guide(
        &self,
        direction: GuideDirection,
        duration: Duration,
    ) -> Result<(), ScopinatorError> {
        let (property, on, off) = match direction {
            GuideDirection::North => (
                names::TELESCOPE_TIMED_GUIDE_NS,
                names::TIMED_GUIDE_N,
                names::TIMED_GUIDE_S,
            ),
            GuideDirection::South => (
                names::TELESCOPE_TIMED_GUIDE_NS,
                names::TIMED_GUIDE_S,
                names::TIMED_GUIDE_N,
            ),
            GuideDirection::East => (
                names::TELESCOPE_TIMED_GUIDE_WE,
                names::TIMED_GUIDE_E,
                names::TIMED_GUIDE_W,
            ),
            GuideDirection::West => (
                names::TELESCOPE_TIMED_GUIDE_WE,
                names::TIMED_GUIDE_W,
                names::TIMED_GUIDE_E,
            ),
            other => {
                return Err(ScopinatorError::NotSupported(format!("guiding {other:?}")));
            }
        };
        let milliseconds = u32::try_from(duration.as_millis()).map_err(|_| {
            ScopinatorError::InvalidArgument(format!("a guide pulse of {duration:?}"))
        })?;
        self.set_numbers(property, &[(on, f64::from(milliseconds)), (off, 0.0)])
            .await
    }

    async fn get_site(&self) -> Result<SiteLocation, ScopinatorError> {
        let property = self.require(names::GEOGRAPHIC_COORD)?;
        let (Some(latitude), Some(longitude)) =
            (property.number(names::LAT), property.number(names::LONG))
        else {
            return Err(ScopinatorError::Backend(format!(
                "{} has no latitude and longitude",
                names::GEOGRAPHIC_COORD
            )));
        };
        let site = SiteLocation::new(latitude, longitude_from_indi(longitude))
            .map_err(|e| ScopinatorError::Backend(format!("the mount reports an {e}")))?;
        Ok(match property.number(names::ELEV) {
            Some(elevation) => site.with_elevation(elevation),
            None => site,
        })
    }

    /// A site given without an elevation keeps the one the mount has.
    async fn set_site(&self, site: &SiteLocation) -> Result<(), ScopinatorError> {
        let property = self.require(names::GEOGRAPHIC_COORD)?;
        let mut values = vec![
            (names::LAT, site.latitude_deg()),
            (names::LONG, longitude_to_indi(site.longitude_deg())),
        ];
        // Drivers read all three members from what is sent.
        if let Some(elevation) = site.elevation_m().or(property.number(names::ELEV)) {
            values.push((names::ELEV, elevation));
        }
        self.set_numbers(names::GEOGRAPHIC_COORD, &values).await
    }

    async fn get_utc(&self) -> Result<chrono::DateTime<chrono::Utc>, ScopinatorError> {
        let property = self.require(names::TIME_UTC)?;
        let text = property.text(names::UTC).unwrap_or_default().trim();
        chrono::NaiveDateTime::parse_from_str(text.trim_end_matches('Z'), "%Y-%m-%dT%H:%M:%S%.f")
            .map(|time| time.and_utc())
            .map_err(|_| ScopinatorError::Backend(format!("the mount's clock reads {text:?}")))
    }

    /// The offset from UTC that the mount keeps is sent back as it is.
    async fn set_utc(&self, time: chrono::DateTime<chrono::Utc>) -> Result<(), ScopinatorError> {
        let property = self.require(names::TIME_UTC)?;
        let utc = time.format("%Y-%m-%dT%H:%M:%S").to_string();
        let mut values = vec![(names::UTC, utc.as_str())];
        let offset = property
            .text(names::OFFSET)
            .map(|offset| match offset.trim() {
                "" => "0".to_string(),
                offset => offset.to_string(),
            });
        // Drivers read both members from what is sent.
        if let Some(offset) = &offset {
            values.push((names::OFFSET, offset.as_str()));
        }
        self.device
            .client()
            .set_text(self.device.name(), names::TIME_UTC, &values)
            .await
            .map_err(neutral)
    }

    async fn set_tracking(&self, enabled: bool) -> Result<(), ScopinatorError> {
        let member = if enabled {
            names::TRACK_ON
        } else {
            names::TRACK_OFF
        };
        self.select(names::TELESCOPE_TRACK_STATE, Some(member))
            .await
    }

    /// A mount whose driver has no `TELESCOPE_TRACK_STATE` does not track.
    async fn is_tracking(&self) -> Result<bool, ScopinatorError> {
        self.require(names::EQUATORIAL_EOD_COORD)?;
        Ok(self.is_on(names::TELESCOPE_TRACK_STATE, names::TRACK_ON))
    }

    /// From the properties the driver has defined by now.
    fn capabilities(&self) -> MountCapabilities {
        let mut capabilities = MountCapabilities::default();
        capabilities.can_slew = self.writable(names::EQUATORIAL_EOD_COORD);
        capabilities.can_sync =
            capabilities.can_slew && self.has_member(names::ON_COORD_SET, names::SYNC);
        capabilities.can_park = self.writable(names::TELESCOPE_PARK);
        capabilities.can_unpark =
            capabilities.can_park && self.has_member(names::TELESCOPE_PARK, names::UNPARK);
        capabilities.can_track = self.writable(names::TELESCOPE_TRACK_STATE);
        capabilities.can_move_axis =
            self.writable(names::TELESCOPE_MOTION_WE) || self.writable(names::TELESCOPE_MOTION_NS);
        capabilities.tracking_rates = TRACK_MODES
            .iter()
            .filter(|(member, _)| self.has_member(names::TELESCOPE_TRACK_MODE, member))
            .map(|(_, rate)| *rate)
            .collect();
        capabilities.can_set_tracking_rate = capabilities.tracking_rates.len() > 1;
        capabilities.can_pulse_guide = self.writable(names::TELESCOPE_TIMED_GUIDE_NS)
            && self.writable(names::TELESCOPE_TIMED_GUIDE_WE);
        capabilities.can_set_site = self.writable(names::GEOGRAPHIC_COORD);
        capabilities.can_set_time = self.writable(names::TIME_UTC);
        capabilities.equatorial_system = INDI_EPOCH;
        capabilities
    }

    async fn get_mount_status(&self) -> Result<MountStatus, ScopinatorError> {
        let coordinates = self.require(names::EQUATORIAL_EOD_COORD)?;
        let tracking = self.is_on(names::TELESCOPE_TRACK_STATE, names::TRACK_ON);
        let slew_state = if coordinates.state == PropertyState::Busy {
            SlewState::Slewing
        } else if self.is_parked().await? {
            SlewState::Parked
        } else if tracking {
            SlewState::Tracking
        } else {
            SlewState::Idle
        };
        Ok(MountStatus {
            slew_state,
            is_tracking: tracking,
            tracking_rate: TRACK_MODES
                .iter()
                .find(|(member, _)| self.is_on(names::TELESCOPE_TRACK_MODE, member))
                .map(|(_, rate)| *rate),
            coordinates: self.get_coordinates().await.ok(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_speed_picks_the_nearest_of_the_named_rates() {
        // Four rates: a quarter, a half, three quarters and all of the
        // fastest.
        assert_eq!(rate_index(0.5, 4), Some(1));
        assert_eq!(rate_index(-0.5, 4), Some(1));
        assert_eq!(rate_index(1.0, 4), Some(3));
        assert_eq!(rate_index(0.7, 4), Some(2));
        // Slower than the slowest is the slowest.
        assert_eq!(rate_index(0.01, 4), Some(0));
        assert_eq!(rate_index(0.3, 1), Some(0));
        assert_eq!(rate_index(0.5, 0), None);
    }

    #[test]
    fn longitude_goes_between_east_of_greenwich_and_plus_or_minus_180() {
        assert_eq!(longitude_from_indi(270.0), -90.0);
        assert_eq!(longitude_from_indi(90.0), 90.0);
        assert_eq!(longitude_from_indi(0.0), 0.0);
        assert_eq!(longitude_to_indi(-90.0), 270.0);
        assert_eq!(longitude_to_indi(90.0), 90.0);
        for longitude in [-179.5, -90.0, -0.25, 0.0, 12.5, 179.5] {
            let there_and_back = longitude_from_indi(longitude_to_indi(longitude));
            assert!((there_and_back - longitude).abs() < 1e-9, "{longitude}");
        }
    }

    #[test]
    fn separation_is_measured_on_the_sky() {
        // Across 0 h, and an hour of right ascension near the pole is
        // little.
        assert!(separation_deg((23.999, 10.0), (0.001, 10.0)) < 0.05);
        assert!(separation_deg((1.0, 89.99), (2.0, 89.99)) < 0.05);
        assert!(separation_deg((1.0, 0.0), (1.1, 0.0)) > 1.0);
        assert!(separation_deg((1.0, 10.0), (1.0, 10.2)) > 0.1);
    }
}
