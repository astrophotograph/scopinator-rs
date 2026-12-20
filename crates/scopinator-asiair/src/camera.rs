//! The main camera's requests on the main service (port 4700), typed.
//!
//! [`CameraClient`] is one method per request over a verified
//! [`ControlConnection`]. It decides nothing; but the order the requests
//! must come in is fixed by the ASIAIR, and getting it wrong fails without
//! a word, so it is written down here:
//!
//! ```text
//! stop_exposure -> set_page -> set_camera_bin -> set_control_value -> start_exposure
//! ```
//!
//! - **`stop_exposure` first, always.** A capture abandoned without it
//!   leaves the image service answering `there is no image now` for good
//!   and the next `start_exposure` answering 206, while `get_camera_state`
//!   goes on saying `idle`.
//! - **The page decides what an exposure is.** On `preview`,
//!   `start_exposure` takes one frame and reports `Exposure` `complete`;
//!   the ASIAIR then solves and annotates it for about 6 s, and drops an
//!   exposure started meanwhile. On `focus` and `rtmp` the camera free-runs
//!   and no exposure ever completes.
//! - **`open_camera` needs the name.** Without one it opens the guide
//!   sensor.
//!
//! Cooler control exists in the app (as control values), but neither the
//! names nor the shapes are recorded, so it is not here.
//!
//! From `docs/RPC_METHODS.md`, `lib/starhunt.py` and `lib/session.py` of
//! <https://github.com/cpius/air-control> (firmware 43.97, an ASI585MC Air).

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::connection::ControlConnection;
use crate::error::AsiairError;
use crate::event::MainEvents;

/// How long `open_camera` may take: over 10 s has been seen.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// The app's screens, which decide how the camera behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    /// Single frames; each is solved and annotated by the ASIAIR.
    Preview,
    /// The camera free-runs; no solve.
    Focus,
    /// The sequence runner (`start_exposure(["light"])`).
    Autosave,
    /// Polar alignment.
    PolarAlign,
    Plan,
    /// Live stacking.
    Stack,
    /// Video.
    Rtmp,
}

impl Page {
    /// The name sent. (`video` and `autorun` are refused with 109.)
    pub fn name(self) -> &'static str {
        match self {
            Self::Preview => "preview",
            Self::Focus => "focus",
            Self::Autosave => "autosave",
            Self::PolarAlign => "pa",
            Self::Plan => "plan",
            Self::Stack => "stack",
            Self::Rtmp => "rtmp",
        }
    }
}

/// A camera the ASIAIR sees, from `get_connected_cameras`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ConnectedCamera {
    /// The name `open_camera` takes, e.g. `ZWO ASI585MC Air`.
    pub name: Option<String>,
    /// `chip_size`: the sensor's width and height in pixels. The main
    /// camera is, as a rule, the one with the larger sensor.
    pub chip_size: Option<(u32, u32)>,
    /// The entry as it came.
    pub raw: Map<String, Value>,
}

/// The reply to `get_camera_state`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CameraState {
    /// `close` when no camera is open, `idle` when one is and is not
    /// exposing. `idle` is also what a wedged camera says.
    pub state: Option<String>,
    /// The open camera's name.
    pub name: Option<String>,
    /// The reply as it came.
    pub raw: Map<String, Value>,
}

impl CameraState {
    /// Whether a camera is open: the state is something other than `close`.
    /// `None` when the reply did not say.
    pub fn is_open(&self) -> Option<bool> {
        self.state.as_deref().map(|state| state != "close")
    }
}

/// The reply to `get_camera_info`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CameraInfo {
    /// `chip_size`: the sensor's width and height in pixels.
    pub chip_size: Option<(u32, u32)>,
    /// `pixel_size_um`: the pixel pitch in micrometres.
    pub pixel_size_um: Option<f64>,
    /// The reply as it came.
    pub raw: Map<String, Value>,
}

/// The reply to `get_control_value`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ControlValue {
    /// `value`. For `Exposure`, microseconds.
    pub value: Option<f64>,
    /// The reply as it came.
    pub raw: Map<String, Value>,
}

/// The main camera's requests. See the [module](self).
#[derive(Clone)]
pub struct CameraClient {
    connection: Arc<ControlConnection>,
}

impl CameraClient {
    /// A client on a verified connection to the main service (port 4700).
    pub fn new(connection: impl Into<Arc<ControlConnection>>) -> Self {
        Self {
            connection: connection.into(),
        }
    }

    /// The connection underneath.
    pub fn connection(&self) -> &Arc<ControlConnection> {
        &self.connection
    }

    /// The main service's events sent from now on.
    pub fn events(&self) -> MainEvents {
        MainEvents(self.connection.subscribe())
    }

    async fn call(&self, method: &str, params: Option<Value>) -> Result<Value, AsiairError> {
        self.connection.request(method, params).await
    }

    // --- which devices ---

    /// `get_device_state`: which devices are present and open. The shape is
    /// not recorded beyond `device.focal_len`, so it is given as it came.
    pub async fn device_state(&self) -> Result<Value, AsiairError> {
        self.call("get_device_state", None).await
    }

    /// `get_connected_cameras`: the cameras the ASIAIR sees.
    pub async fn connected_cameras(&self) -> Result<Vec<ConnectedCamera>, AsiairError> {
        let method = "get_connected_cameras";
        let reply = self.call(method, None).await?;
        let list = reply.as_array().ok_or_else(|| unexpected(method, &reply))?;
        Ok(list
            .iter()
            .filter_map(Value::as_object)
            .map(|raw| ConnectedCamera {
                name: raw.get("name").and_then(Value::as_str).map(str::to_string),
                chip_size: raw.get("chip_size").and_then(size),
                raw: raw.clone(),
            })
            .collect())
    }

    /// `open_camera([name])`: open the camera of that name as the main
    /// camera. Can take over 10 s, and is refused while another client (an
    /// Alpaca one, say) holds the sensor.
    pub async fn open(&self, name: &str) -> Result<(), AsiairError> {
        if name.is_empty() {
            // Without a name the ASIAIR opens the guide sensor.
            return Err(AsiairError::InvalidArgument(
                "open_camera needs the camera's name".to_string(),
            ));
        }
        self.connection
            .request_within("open_camera", Some(json!([name])), OPEN_TIMEOUT)
            .await
            .map(drop)
    }

    /// `close_camera`.
    pub async fn close(&self) -> Result<(), AsiairError> {
        self.call("close_camera", None).await.map(drop)
    }

    // --- reading ---

    /// `get_camera_state`: whether a camera is open, and which.
    pub async fn state(&self) -> Result<CameraState, AsiairError> {
        let raw = object(
            "get_camera_state",
            self.call("get_camera_state", None).await?,
        )?;
        let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
        Ok(CameraState {
            state: text("state"),
            name: text("name"),
            raw,
        })
    }

    /// `get_camera_info`: the open camera's sensor.
    pub async fn info(&self) -> Result<CameraInfo, AsiairError> {
        let raw = object("get_camera_info", self.call("get_camera_info", None).await?)?;
        Ok(CameraInfo {
            chip_size: raw.get("chip_size").and_then(size),
            pixel_size_um: raw.get("pixel_size_um").and_then(Value::as_f64),
            raw,
        })
    }

    /// `get_camera_exp_and_bin`. The shape is not recorded: as it came.
    pub async fn exposure_and_bin(&self) -> Result<Value, AsiairError> {
        self.call("get_camera_exp_and_bin", None).await
    }

    /// `get_controls`: the controls the camera has. The shape is not
    /// recorded: as it came.
    pub async fn controls(&self) -> Result<Value, AsiairError> {
        self.call("get_controls", None).await
    }

    /// `get_control_value([name])`: one control, e.g. `Exposure` or `Gain`.
    pub async fn control_value(&self, name: &str) -> Result<ControlValue, AsiairError> {
        let method = "get_control_value";
        let raw = object(method, self.call(method, Some(json!([name]))).await?)?;
        Ok(ControlValue {
            value: raw.get("value").and_then(Value::as_f64),
            raw,
        })
    }

    /// The exposure time now set.
    pub async fn exposure(&self) -> Result<Option<Duration>, AsiairError> {
        let micros = self.control_value("Exposure").await?.value;
        Ok(micros
            .filter(|micros| micros.is_finite() && *micros >= 0.0)
            .map(|micros| Duration::from_micros(micros as u64)))
    }

    // --- setting up ---

    /// `set_page([name])`: put the ASIAIR on one of the app's screens.
    pub async fn set_page(&self, page: Page) -> Result<(), AsiairError> {
        self.call("set_page", Some(json!([page.name()])))
            .await
            .map(drop)
    }

    /// `set_camera_bin([n])`.
    pub async fn set_bin(&self, bin: u32) -> Result<(), AsiairError> {
        if bin == 0 {
            return Err(AsiairError::InvalidArgument(
                "binning starts at 1".to_string(),
            ));
        }
        self.call("set_camera_bin", Some(json!([bin])))
            .await
            .map(drop)
    }

    /// `set_control_value([name, value])`: set a control by its name.
    pub async fn set_control_value(&self, name: &str, value: i64) -> Result<(), AsiairError> {
        self.call("set_control_value", Some(json!([name, value])))
            .await
            .map(drop)
    }

    /// `set_control_value(["Exposure", microseconds])`.
    pub async fn set_exposure(&self, exposure: Duration) -> Result<(), AsiairError> {
        self.set_control_value("Exposure", exposure_micros(exposure)?)
            .await
    }

    /// `set_control_value(["Gain", gain])`.
    pub async fn set_gain(&self, gain: i64) -> Result<(), AsiairError> {
        self.set_control_value("Gain", gain).await
    }

    // --- exposing ---

    /// `start_exposure` with no params: on the preview page, one frame.
    /// Returns on acceptance; the `Exposure` event reports the end. 206
    /// means a capture is (or is believed to be) under way.
    pub async fn start_exposure(&self) -> Result<(), AsiairError> {
        self.call("start_exposure", None).await.map(drop)
    }

    /// `stop_exposure`: stop the exposure, and clear what an abandoned one
    /// left behind. Harmless when nothing is exposing.
    pub async fn stop_exposure(&self) -> Result<(), AsiairError> {
        self.call("stop_exposure", None).await.map(drop)
    }
}

/// The one place an exposure time becomes the ASIAIR's microseconds.
fn exposure_micros(exposure: Duration) -> Result<i64, AsiairError> {
    let micros = exposure.as_micros();
    if micros == 0 {
        return Err(AsiairError::InvalidArgument(
            "an exposure of less than a microsecond".to_string(),
        ));
    }
    i64::try_from(micros)
        .map_err(|_| AsiairError::InvalidArgument(format!("an exposure of {exposure:?}")))
}

/// `[width, height]`.
fn size(value: &Value) -> Option<(u32, u32)> {
    match value.as_array()?.as_slice() {
        [width, height, ..] => Some((
            u32::try_from(width.as_u64()?).ok()?,
            u32::try_from(height.as_u64()?).ok()?,
        )),
        _ => None,
    }
}

pub(crate) fn unexpected(method: &str, reply: &Value) -> AsiairError {
    AsiairError::UnexpectedReply {
        method: method.to_string(),
        reply: reply.to_string(),
    }
}

pub(crate) fn object(method: &str, reply: Value) -> Result<Map<String, Value>, AsiairError> {
    match reply {
        Value::Object(map) => Ok(map),
        other => Err(unexpected(method, &other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exposure_is_sent_in_microseconds() {
        assert_eq!(
            exposure_micros(Duration::from_millis(2500)).unwrap(),
            2_500_000
        );
        assert_eq!(exposure_micros(Duration::from_micros(32)).unwrap(), 32);
        assert_eq!(
            exposure_micros(Duration::from_secs(300)).unwrap(),
            300_000_000
        );
        assert!(exposure_micros(Duration::ZERO).is_err());
        assert!(exposure_micros(Duration::from_nanos(900)).is_err());
        assert!(exposure_micros(Duration::MAX).is_err());
    }

    #[test]
    fn every_page_has_the_name_the_asiair_takes() {
        let names: Vec<&str> = [
            Page::Preview,
            Page::Focus,
            Page::Autosave,
            Page::PolarAlign,
            Page::Plan,
            Page::Stack,
            Page::Rtmp,
        ]
        .iter()
        .map(|page| page.name())
        .collect();
        assert_eq!(
            names,
            [
                "preview", "focus", "autosave", "pa", "plan", "stack", "rtmp"
            ]
        );
    }

    #[test]
    fn a_size_is_two_whole_numbers() {
        assert_eq!(size(&json!([3840, 2160])), Some((3840, 2160)));
        assert_eq!(size(&json!([3840])), None);
        assert_eq!(size(&json!("3840x2160")), None);
        assert_eq!(size(&json!([-1, 2])), None);
    }
}
