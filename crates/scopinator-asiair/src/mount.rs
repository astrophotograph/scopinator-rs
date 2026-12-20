//! The mount service's requests (port 4400), typed.
//!
//! [`MountClient`] is one method per request over a
//! [`ControlConnection`]: it puts the params in the shape the ASIAIR wants
//! and reads the reply. It decides nothing: waiting for a slew to end,
//! keeping the site from being zeroed and translating to a neutral mount
//! are for the backend above it.
//!
//! **Units.** Right ascension and sidereal time are in **hours**;
//! declination, altitude, azimuth, latitude and longitude are in
//! **degrees**. Coordinates are those of date (JNow), not J2000. The types
//! here name the unit in every field, so that hours cannot be passed for
//! degrees without it showing.
//!
//! **What moves hardware.** [`goto`](MountClient::goto),
//! [`park`](MountClient::park) and [`move_toward`](MountClient::move_toward)
//! move the mount; [`sync`](MountClient::sync),
//! [`set_location`](MountClient::set_location) and
//! [`set_time`](MountClient::set_time) change what it believes. The ASIAIR
//! acts on a setter even when it answers with an error
//! (`scope_set_location` with a bad param still zeroes the site), so values
//! are checked here before anything is sent.
//!
//! Method names and param shapes from `docs/RPC_METHODS.md`, `lib/mount.py`
//! and `lib/joystick.py` of <https://github.com/cpius/air-control>
//! (firmware 43.97, an AM5N).

use std::sync::Arc;

use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use crate::connection::ControlConnection;
use crate::error::AsiairError;
use crate::event::MountEvent;

/// A position on the sky in coordinates of date (JNow).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EquatorialOfDate {
    /// Right ascension in **hours**, 0 up to but not including 24.
    pub ra_hours: f64,
    /// Declination in **degrees**, -90 to 90.
    pub dec_degrees: f64,
}

impl EquatorialOfDate {
    /// The position, or why it is not one.
    pub fn new(ra_hours: f64, dec_degrees: f64) -> Result<Self, AsiairError> {
        let position = Self {
            ra_hours,
            dec_degrees,
        };
        position.check()?;
        Ok(position)
    }

    fn check(&self) -> Result<(), AsiairError> {
        if !self.ra_hours.is_finite() || !(0.0..24.0).contains(&self.ra_hours) {
            return Err(AsiairError::InvalidArgument(format!(
                "right ascension {} is not in hours from 0 to 24",
                self.ra_hours
            )));
        }
        if !self.dec_degrees.is_finite() || !(-90.0..=90.0).contains(&self.dec_degrees) {
            return Err(AsiairError::InvalidArgument(format!(
                "declination {} is not in degrees from -90 to 90",
                self.dec_degrees
            )));
        }
        Ok(())
    }

    /// `[ra_hours, dec_degrees]`, as `scope_goto` and `scope_sync` take it.
    fn params(&self) -> Value {
        json!([self.ra_hours, self.dec_degrees])
    }
}

/// The reply to `scope_get_ra_dec`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pointing {
    /// Right ascension of date in **hours**.
    pub ra_hours: f64,
    /// Declination of date in **degrees**.
    pub dec_degrees: f64,
    /// Local sidereal time in **hours**.
    pub sidereal_hours: f64,
}

/// The reply to `scope_get_horiz_coord`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Horizontal {
    /// Altitude in **degrees**.
    pub altitude_degrees: f64,
    /// Azimuth in **degrees**.
    pub azimuth_degrees: f64,
}

/// The observing site, as `scope_get_location` gives it.
///
/// `[0, 0]` is what the ASIAIR holds after a restart or after the mount was
/// attached: see [`Site::is_zeroed`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Site {
    /// Latitude in **degrees**, north positive.
    pub latitude_degrees: f64,
    /// Longitude in **degrees**, east positive.
    pub longitude_degrees: f64,
}

impl Site {
    /// Whether this is the `[0, 0]` the ASIAIR falls back to. Every
    /// altitude and azimuth it reports is then wrong, and it says nothing.
    pub fn is_zeroed(&self) -> bool {
        self.latitude_degrees.abs() <= 0.01 && self.longitude_degrees.abs() <= 0.01
    }

    fn check(&self) -> Result<(), AsiairError> {
        if !self.latitude_degrees.is_finite() || !(-90.0..=90.0).contains(&self.latitude_degrees) {
            return Err(AsiairError::InvalidArgument(format!(
                "latitude {} is not in degrees from -90 to 90",
                self.latitude_degrees
            )));
        }
        if !self.longitude_degrees.is_finite()
            || !(-180.0..=180.0).contains(&self.longitude_degrees)
        {
            return Err(AsiairError::InvalidArgument(format!(
                "longitude {} is not in degrees from -180 to 180",
                self.longitude_degrees
            )));
        }
        Ok(())
    }
}

/// The tracking rates `scope_set_track_mode` takes, by the names the
/// ASIAIR lists them under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrackMode {
    Sidereal,
    Solar,
    Lunar,
}

impl TrackMode {
    /// The name sent. (A number is refused with 105, `expected string`.)
    pub fn name(self) -> &'static str {
        match self {
            Self::Sidereal => "Sidereal",
            Self::Solar => "Solar",
            Self::Lunar => "Lunar",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "Sidereal" => Some(Self::Sidereal),
            "Solar" => Some(Self::Solar),
            "Lunar" => Some(Self::Lunar),
            _ => None,
        }
    }
}

/// The reply to `scope_get_track_mode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackModes {
    /// The names of the modes this mount has.
    pub list: Vec<String>,
    /// Which of them is selected.
    pub index: Option<usize>,
}

impl TrackModes {
    /// The selected mode's name.
    pub fn current_name(&self) -> Option<&str> {
        self.list.get(self.index?).map(String::as_str)
    }

    /// The selected mode, when it is one of the three known here.
    pub fn current(&self) -> Option<TrackMode> {
        TrackMode::from_name(self.current_name()?)
    }
}

/// Where `scope_move` drives the mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    North,
    South,
    East,
    West,
}

impl Direction {
    fn name(self) -> &'static str {
        match self {
            Self::North => "north",
            Self::South => "south",
            Self::East => "east",
            Self::West => "west",
        }
    }
}

/// The reply to `get_connected_mount_info`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MountInfo {
    /// E.g. `ZWO AM5N`.
    pub model: Option<String>,
    /// The mount's own firmware, e.g. `1.8.6`.
    pub firmware: Option<String>,
    pub serial: Option<String>,
    pub ble_name: Option<String>,
    /// The reply as it came.
    pub raw: Map<String, Value>,
}

/// The reply to `get_connected`: what the ASIAIR has attached on this
/// service (the mount, and the guide camera).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Connected {
    /// The reply as it came.
    pub raw: Map<String, Value>,
}

impl Connected {
    /// Whether a mount is attached: the reply has a `mount` field, as it
    /// does only then. (A `mount` of `false` or `null`, which has not been
    /// seen, would be read as not attached.)
    pub fn mount_attached(&self) -> bool {
        !matches!(
            self.raw.get("mount"),
            None | Some(Value::Null | Value::Bool(false))
        )
    }

    /// The attached mount's name.
    pub fn mount_name(&self) -> Option<&str> {
        self.raw.get("mount_name").and_then(Value::as_str)
    }
}

/// The reply to `scope_get_info`: the mount's state in one read.
///
/// Only the fields the reference is seen to use are named; whatever else
/// the ASIAIR sends is in [`raw`](Self::raw), and a field it leaves out is
/// `None`.
///
/// The first read on a newly opened socket has been seen to be wrong (a
/// right ascension 4° off, tracking reported off while it was on). Read
/// again before trusting one.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScopeInfo {
    /// `RA`: right ascension of date in **hours**.
    pub ra_hours: Option<f64>,
    /// `Dec`: declination of date in **degrees**.
    pub dec_degrees: Option<f64>,
    /// `Alt` in **degrees**.
    pub altitude_degrees: Option<f64>,
    /// `Az` in **degrees**.
    pub azimuth_degrees: Option<f64>,
    /// `Lat`: the site's latitude in **degrees**.
    pub latitude_degrees: Option<f64>,
    /// `Lon`: the site's longitude in **degrees**.
    pub longitude_degrees: Option<f64>,
    /// `sidereal_time` in **hours**.
    pub sidereal_hours: Option<f64>,
    /// `move_status`: `none` when the mount is not being moved.
    pub move_status: Option<String>,
    /// `is_enable_track`: whether tracking is on.
    pub tracking: Option<bool>,
    /// `is_home_succeed`. Stays false after a home move that did complete:
    /// not a way to wait for one.
    pub home_succeeded: Option<bool>,
    /// `pier_side`, e.g. `west`.
    pub pier_side: Option<String>,
    /// `input_voltage`: the mount's supply in **millivolts**.
    pub input_millivolts: Option<f64>,
    /// `slew_rate_list`: the names of the rates `scope_move` can use.
    pub slew_rates: Option<Vec<String>>,
    /// `slew_rate_index`: which of them is selected.
    pub slew_rate_index: Option<usize>,
    /// `guide_rate`, as a multiple of the sidereal rate.
    pub guide_rate: Option<f64>,
    /// `utc_time`: the mount's clock, as the ASIAIR writes it.
    pub utc_time: Option<String>,
    // Unknown until captured: the names of the park state, the track mode
    // list and the capabilities in this reply. They are in `raw`.
    /// The reply as it came.
    pub raw: Map<String, Value>,
}

impl ScopeInfo {
    fn parse(raw: Map<String, Value>) -> Self {
        let number = |key: &str| raw.get(key).and_then(Value::as_f64);
        let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
        let flag = |key: &str| raw.get(key).and_then(Value::as_bool);
        let index = |key: &str| {
            raw.get(key)
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
        };
        Self {
            ra_hours: number("RA"),
            dec_degrees: number("Dec"),
            altitude_degrees: number("Alt"),
            azimuth_degrees: number("Az"),
            latitude_degrees: number("Lat"),
            longitude_degrees: number("Lon"),
            sidereal_hours: number("sidereal_time"),
            move_status: text("move_status"),
            tracking: flag("is_enable_track"),
            home_succeeded: flag("is_home_succeed"),
            pier_side: text("pier_side"),
            input_millivolts: number("input_voltage"),
            slew_rates: raw.get("slew_rate_list").and_then(names),
            slew_rate_index: index("slew_rate_index"),
            guide_rate: number("guide_rate"),
            utc_time: text("utc_time"),
            raw,
        }
    }

    /// Whether the mount is not being moved: `move_status` is `none`.
    /// `None` when the reply did not say.
    pub fn is_idle(&self) -> Option<bool> {
        self.move_status.as_deref().map(|status| status == "none")
    }
}

/// A list of names; a member that is not a string is written as JSON.
fn names(list: &Value) -> Option<Vec<String>> {
    Some(
        list.as_array()?
            .iter()
            .map(|name| match name.as_str() {
                Some(name) => name.to_string(),
                None => name.to_string(),
            })
            .collect(),
    )
}

/// The mount service's events, read as [`MountEvent`]s.
pub struct MountEvents(broadcast::Receiver<Value>);

impl MountEvents {
    /// The next event. An error when the connection is gone for good, or
    /// (`Lagged`) when this receiver fell too far behind and lost some.
    pub async fn recv(&mut self) -> Result<MountEvent, broadcast::error::RecvError> {
        loop {
            if let Some(event) = MountEvent::parse(&self.0.recv().await?) {
                return Ok(event);
            }
        }
    }
}

/// The mount service's requests. See the [module](self).
#[derive(Clone)]
pub struct MountClient {
    connection: Arc<ControlConnection>,
}

impl MountClient {
    /// A client on a connection to the mount service (port 4400).
    pub fn new(connection: impl Into<Arc<ControlConnection>>) -> Self {
        Self {
            connection: connection.into(),
        }
    }

    /// The connection underneath.
    pub fn connection(&self) -> &Arc<ControlConnection> {
        &self.connection
    }

    /// The events sent from now on.
    pub fn events(&self) -> MountEvents {
        MountEvents(self.connection.subscribe())
    }

    async fn call(&self, method: &str, params: Option<Value>) -> Result<Value, AsiairError> {
        self.connection.request(method, params).await
    }

    // --- attaching ---

    /// `set_connected([{"mount": attach}])`: attach or detach the mount.
    ///
    /// Attaching settles over the following seconds (up to 15 have been
    /// seen), and **zeroes the site** some seconds after this returns: the
    /// site has to be written again, and checked until it stays.
    pub async fn set_connected(&self, attach: bool) -> Result<(), AsiairError> {
        self.call("set_connected", Some(json!([{ "mount": attach }])))
            .await
            .map(drop)
    }

    /// `get_connected`: what is attached.
    pub async fn connected(&self) -> Result<Connected, AsiairError> {
        let reply = self.call("get_connected", None).await?;
        Ok(Connected {
            raw: object("get_connected", reply)?,
        })
    }

    /// `get_connected_mount_info`: the attached mount's model and firmware.
    pub async fn mount_info(&self) -> Result<MountInfo, AsiairError> {
        let raw = object(
            "get_connected_mount_info",
            self.call("get_connected_mount_info", None).await?,
        )?;
        let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
        Ok(MountInfo {
            model: text("model"),
            firmware: text("fw_ver"),
            serial: text("sn"),
            ble_name: text("ble_name"),
            raw,
        })
    }

    // --- reading ---

    /// `scope_get_ra_dec`: where the mount points, and the sidereal time.
    pub async fn pointing(&self) -> Result<Pointing, AsiairError> {
        let method = "scope_get_ra_dec";
        let reply = self.call(method, None).await?;
        match numbers(&reply).as_deref() {
            Some([ra_hours, dec_degrees, sidereal_hours, ..]) => Ok(Pointing {
                ra_hours: *ra_hours,
                dec_degrees: *dec_degrees,
                sidereal_hours: *sidereal_hours,
            }),
            _ => Err(unexpected(method, &reply)),
        }
    }

    /// `scope_get_horiz_coord`: altitude and azimuth. Wrong, without any
    /// sign of it, while the site is zeroed.
    pub async fn horizontal(&self) -> Result<Horizontal, AsiairError> {
        let method = "scope_get_horiz_coord";
        let reply = self.call(method, None).await?;
        match numbers(&reply).as_deref() {
            Some([altitude_degrees, azimuth_degrees, ..]) => Ok(Horizontal {
                altitude_degrees: *altitude_degrees,
                azimuth_degrees: *azimuth_degrees,
            }),
            _ => Err(unexpected(method, &reply)),
        }
    }

    /// `scope_get_info`: the mount's state in one read.
    pub async fn info(&self) -> Result<ScopeInfo, AsiairError> {
        let reply = self.call("scope_get_info", None).await?;
        Ok(ScopeInfo::parse(object("scope_get_info", reply)?))
    }

    /// `scope_get_cap`: what the mount can do (`goto`, `sync`, `park`,
    /// `move`, ...).
    pub async fn capabilities(&self) -> Result<Vec<String>, AsiairError> {
        let method = "scope_get_cap";
        let reply = self.call(method, None).await?;
        names(&reply).ok_or_else(|| unexpected(method, &reply))
    }

    /// `scope_get_track_state`: whether tracking is on.
    pub async fn tracking(&self) -> Result<bool, AsiairError> {
        let method = "scope_get_track_state";
        let reply = self.call(method, None).await?;
        reply.as_bool().ok_or_else(|| unexpected(method, &reply))
    }

    /// `scope_get_track_mode`: the tracking rates and the selected one.
    pub async fn track_mode(&self) -> Result<TrackModes, AsiairError> {
        let method = "scope_get_track_mode";
        let reply = self.call(method, None).await?;
        let list = reply
            .get("list")
            .and_then(names)
            .ok_or_else(|| unexpected(method, &reply))?;
        let index = reply
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        Ok(TrackModes { list, index })
    }

    /// `scope_get_location`: the site the ASIAIR holds.
    pub async fn location(&self) -> Result<Site, AsiairError> {
        let method = "scope_get_location";
        let reply = self.call(method, None).await?;
        match numbers(&reply).as_deref() {
            Some([latitude_degrees, longitude_degrees, ..]) => Ok(Site {
                latitude_degrees: *latitude_degrees,
                longitude_degrees: *longitude_degrees,
            }),
            _ => Err(unexpected(method, &reply)),
        }
    }

    /// `scope_get_time`: the mount's clock. The shape of the reply is not
    /// recorded, so it is given as it came.
    pub async fn time(&self) -> Result<Value, AsiairError> {
        self.call("scope_get_time", None).await
    }

    // --- changing what the mount believes ---

    /// `scope_set_track_state([on])`: turn tracking on or off.
    pub async fn set_tracking(&self, on: bool) -> Result<(), AsiairError> {
        self.call("scope_set_track_state", Some(json!([on])))
            .await
            .map(drop)
    }

    /// `scope_set_track_mode([name])`: choose the tracking rate.
    pub async fn set_track_mode(&self, mode: TrackMode) -> Result<(), AsiairError> {
        self.call("scope_set_track_mode", Some(json!([mode.name()])))
            .await
            .map(drop)
    }

    /// `scope_sync([ra_hours, dec_degrees])`: tell the mount that this is
    /// where it points now.
    pub async fn sync(&self, position: EquatorialOfDate) -> Result<(), AsiairError> {
        position.check()?;
        self.call("scope_sync", Some(position.params()))
            .await
            .map(drop)
    }

    /// `scope_set_location([latitude, longitude])`: write the site.
    ///
    /// A write can read back right and still be undone 20 s later, when an
    /// attach that is settling zeroes it: check again.
    pub async fn set_location(&self, site: Site) -> Result<(), AsiairError> {
        site.check()?;
        self.call(
            "scope_set_location",
            Some(json!([site.latitude_degrees, site.longitude_degrees])),
        )
        .await
        .map(drop)
    }

    /// `scope_set_time([utc, offset])`: set the mount's clock.
    ///
    /// `utc` is the time in UTC written `YYYY-MM-DDTHH:MM:SS`.
    /// `standard_offset_hours` is the zone's offset from UTC in standard
    /// (winter) time, summer or not: 1.0 for Copenhagen. It is sent with
    /// two decimals, as the app sends it.
    pub async fn set_time(&self, utc: &str, standard_offset_hours: f64) -> Result<(), AsiairError> {
        if !is_iso_seconds(utc) {
            return Err(AsiairError::InvalidArgument(format!(
                "`{utc}` is not a time written YYYY-MM-DDTHH:MM:SS"
            )));
        }
        if !standard_offset_hours.is_finite() || !(-12.0..=14.0).contains(&standard_offset_hours) {
            return Err(AsiairError::InvalidArgument(format!(
                "{standard_offset_hours} is not an offset from UTC in hours"
            )));
        }
        let offset = format!("{standard_offset_hours:.2}");
        self.call("scope_set_time", Some(json!([utc, offset])))
            .await
            .map(drop)
    }

    // --- moving the mount ---

    /// `scope_goto([ra_hours, dec_degrees])`: slew there.
    ///
    /// Returns when the ASIAIR has accepted the slew, not when it is over:
    /// [`MountEvent::Goto`] reports that. Nothing here checks the horizon.
    /// While another move is under way the answer is code 268.
    pub async fn goto(&self, target: EquatorialOfDate) -> Result<(), AsiairError> {
        target.check()?;
        self.call("scope_goto", Some(target.params()))
            .await
            .map(drop)
    }

    /// `scope_park`: on an AM5, go to the home position (declination 90).
    /// Returns on acceptance; [`MountEvent::Home`] reports the end.
    pub async fn park(&self) -> Result<(), AsiairError> {
        self.call("scope_park", None).await.map(drop)
    }

    /// `scope_abort_slew`: stop a slew that is under way.
    pub async fn abort_slew(&self) -> Result<(), AsiairError> {
        self.call("scope_abort_slew", None).await.map(drop)
    }

    /// `scope_move([direction])` or `scope_move([direction, speed])`: start
    /// driving the mount that way. **It keeps going until
    /// [`stop_moving`](Self::stop_moving).**
    ///
    /// What range `speed` has is not recorded; without one the rate is the
    /// selected member of [`ScopeInfo::slew_rates`].
    pub async fn move_toward(
        &self,
        direction: Direction,
        speed: Option<u32>,
    ) -> Result<(), AsiairError> {
        let params = match speed {
            Some(speed) => json!([direction.name(), speed]),
            None => json!([direction.name()]),
        };
        self.call("scope_move", Some(params)).await.map(drop)
    }

    /// `scope_move(["none"])`: stop what [`move_toward`](Self::move_toward)
    /// started.
    pub async fn stop_moving(&self) -> Result<(), AsiairError> {
        self.call("scope_move", Some(json!(["none"])))
            .await
            .map(drop)
    }
}

fn unexpected(method: &str, reply: &Value) -> AsiairError {
    AsiairError::UnexpectedReply {
        method: method.to_string(),
        reply: reply.to_string(),
    }
}

fn object(method: &str, reply: Value) -> Result<Map<String, Value>, AsiairError> {
    match reply {
        Value::Object(map) => Ok(map),
        other => Err(unexpected(method, &other)),
    }
}

/// A list whose members are all numbers.
fn numbers(reply: &Value) -> Option<Vec<f64>> {
    reply.as_array()?.iter().map(Value::as_f64).collect()
}

/// Whether `text` is written `YYYY-MM-DDTHH:MM:SS`.
fn is_iso_seconds(text: &str) -> bool {
    const SHAPE: &[u8] = b"dddd-dd-ddTdd:dd:dd";
    text.len() == SHAPE.len()
        && text.bytes().zip(SHAPE).all(|(byte, shape)| match shape {
            b'd' => byte.is_ascii_digit(),
            other => byte == *other,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn a_position_out_of_range_is_refused() {
        assert!(EquatorialOfDate::new(0.0, -90.0).is_ok());
        assert!(EquatorialOfDate::new(23.999, 90.0).is_ok());
        // 24 hours, and a right ascension given in degrees.
        assert!(EquatorialOfDate::new(24.0, 0.0).is_err());
        assert!(EquatorialOfDate::new(83.8, -5.4).is_err());
        assert!(EquatorialOfDate::new(-0.1, 0.0).is_err());
        assert!(EquatorialOfDate::new(5.0, 90.1).is_err());
        assert!(EquatorialOfDate::new(f64::NAN, 0.0).is_err());
        assert!(EquatorialOfDate::new(5.0, f64::INFINITY).is_err());
    }

    #[test]
    fn a_site_out_of_range_is_refused_and_a_zeroed_one_recognised() {
        let site = |latitude_degrees, longitude_degrees| Site {
            latitude_degrees,
            longitude_degrees,
        };
        assert!(site(55.6897, 12.5553).check().is_ok());
        assert!(site(-33.9, -151.2).check().is_ok());
        assert!(site(91.0, 0.0).check().is_err());
        assert!(site(0.0, 200.0).check().is_err());
        assert!(site(f64::NAN, 0.0).check().is_err());
        assert!(site(0.0, -0.0).is_zeroed());
        assert!(!site(55.6897, 12.5553).is_zeroed());
        // On the equator at Greenwich's antipode: not zeroed.
        assert!(!site(0.0, 180.0).is_zeroed());
    }

    #[test]
    fn the_time_shape_is_checked() {
        assert!(is_iso_seconds("2026-10-03T18:02:52"));
        assert!(!is_iso_seconds("2026-10-3T18:02:52"));
        assert!(!is_iso_seconds("2026-10-03 18:02:52"));
        assert!(!is_iso_seconds("2026-10-03T18:02:52Z"));
        assert!(!is_iso_seconds(""));
    }

    #[test]
    fn scope_info_names_what_is_known_and_keeps_the_rest() {
        let reply = json!({
            "RA": 5.5881, "Dec": -5.39, "Alt": 31.2, "Az": 170.5,
            "Lat": 55.6897, "Lon": 12.5553, "sidereal_time": 4.75,
            "move_status": "none", "is_enable_track": true, "is_home_succeed": false,
            "pier_side": "west", "input_voltage": 12150,
            "slew_rate_list": ["1x", "8x", "max"], "slew_rate_index": 2,
            "guide_rate": 0.5, "utc_time": "2026-10-03T18:02:52",
            "something_new": {"a": 1}
        });
        let info = ScopeInfo::parse(reply.as_object().unwrap().clone());
        assert_eq!(info.ra_hours, Some(5.5881));
        assert_eq!(info.dec_degrees, Some(-5.39));
        assert_eq!(info.altitude_degrees, Some(31.2));
        assert_eq!(info.azimuth_degrees, Some(170.5));
        assert_eq!(info.latitude_degrees, Some(55.6897));
        assert_eq!(info.longitude_degrees, Some(12.5553));
        assert_eq!(info.sidereal_hours, Some(4.75));
        assert_eq!(info.is_idle(), Some(true));
        assert_eq!(info.tracking, Some(true));
        assert_eq!(info.home_succeeded, Some(false));
        assert_eq!(info.pier_side.as_deref(), Some("west"));
        assert_eq!(info.input_millivolts, Some(12150.0));
        assert_eq!(
            info.slew_rates.as_deref(),
            Some(&["1x".to_string(), "8x".to_string(), "max".to_string()][..])
        );
        assert_eq!(info.slew_rate_index, Some(2));
        assert_eq!(info.guide_rate, Some(0.5));
        assert_eq!(info.raw["something_new"], json!({"a": 1}));
    }

    #[test]
    fn scope_info_with_fields_missing_or_of_another_type_still_parses() {
        let info = ScopeInfo::parse(
            json!({"RA": "five", "move_status": "east", "slew_rate_list": [1, 2]})
                .as_object()
                .unwrap()
                .clone(),
        );
        assert_eq!(info.ra_hours, None);
        assert_eq!(info.dec_degrees, None);
        assert_eq!(info.tracking, None);
        assert_eq!(info.is_idle(), Some(false));
        assert_eq!(
            info.slew_rates.as_deref(),
            Some(&["1".to_string(), "2".to_string()][..])
        );
        let empty = ScopeInfo::parse(Map::new());
        assert_eq!(empty.is_idle(), None);
        assert_eq!(empty, ScopeInfo::default());
    }

    #[test]
    fn attached_means_a_mount_field_that_is_not_false() {
        let connected = |raw: Value| Connected {
            raw: raw.as_object().unwrap().clone(),
        };
        assert!(connected(json!({"mount": true, "mount_name": "ZWO AM5N"})).mount_attached());
        assert!(connected(json!({"mount": {"name": "x"}})).mount_attached());
        assert!(!connected(json!({"camera": {"name": "guide"}})).mount_attached());
        assert!(!connected(json!({"mount": false})).mount_attached());
        assert_eq!(
            connected(json!({"mount": true, "mount_name": "ZWO AM5N"})).mount_name(),
            Some("ZWO AM5N")
        );
    }

    #[test]
    fn the_selected_track_mode_is_read_from_the_list() {
        let modes = TrackModes {
            list: vec!["Sidereal".into(), "Solar".into(), "Lunar".into()],
            index: Some(2),
        };
        assert_eq!(modes.current(), Some(TrackMode::Lunar));
        let odd = TrackModes {
            list: vec!["King".into()],
            index: Some(0),
        };
        assert_eq!(odd.current_name(), Some("King"));
        assert_eq!(odd.current(), None);
        let out_of_range = TrackModes {
            list: vec![],
            index: Some(3),
        };
        assert_eq!(out_of_range.current_name(), None);
    }

    proptest! {
        /// What is sent for a goto is the right ascension in hours, then the
        /// declination in degrees, neither changed on the way to the wire
        /// and back.
        #[test]
        fn goto_params_carry_hours_then_degrees_unchanged(
            ra_hours in 0.0f64..24.0,
            dec_degrees in -90.0f64..=90.0,
        ) {
            let target = EquatorialOfDate::new(ra_hours, dec_degrees).unwrap();
            let params = target.params();
            prop_assert_eq!(params[0].as_f64(), Some(ra_hours));
            prop_assert_eq!(params[1].as_f64(), Some(dec_degrees));
            prop_assert_eq!(params.as_array().unwrap().len(), 2);

            // And as text, as it goes out.
            let sent: Value = serde_json::from_str(&params.to_string()).unwrap();
            prop_assert!((sent[0].as_f64().unwrap() - ra_hours).abs() < 1e-12);
            prop_assert!((sent[1].as_f64().unwrap() - dec_degrees).abs() < 1e-12);
        }
    }
}
