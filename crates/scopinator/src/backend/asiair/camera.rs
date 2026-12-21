//! The ASIAIR's main camera as a neutral camera.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use scopinator_asiair::AirErrorCode;
use scopinator_asiair::camera::{CameraClient, CameraInfo, Page};
use scopinator_asiair::connection::{AirFrame, ImageConnection, LinkState};
use scopinator_asiair::event::{ExposureState, MainEvent, StageState};
use scopinator_types::{
    CameraState, DeviceId, DeviceInfo, DeviceKind, ExposureSettings, FrameType, ImageData,
};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio::time::Instant;

use super::neutral;
use crate::device::capabilities::CameraCapabilities;
use crate::device::status::{CameraStatus, DeviceStatus};
use crate::device::traits::{Camera, Device};
use crate::error::ScopinatorError;
use crate::event::{EventPayload, EventType, UnifiedEvent, UnifiedEventBus};

/// How long an [`AsiairCamera`] waits for the ASIAIR to do what it does in
/// its own time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AsiairCameraTiming {
    /// The most a new exposure is held back for the ASIAIR to finish
    /// solving and annotating the frame before (about 6 s has been seen).
    pub frame_work_limit: Duration,
    /// An exposure the ASIAIR accepted and has reported nothing on by its
    /// exposure time plus this is taken to have been dropped.
    pub start_margin: Duration,
    /// An exposure the ASIAIR did start and has not reported the end of by
    /// its exposure time plus this is taken to be lost.
    pub end_margin: Duration,
    /// How long fetching a frame from the image service may take.
    pub image_timeout: Duration,
}

impl Default for AsiairCameraTiming {
    fn default() -> Self {
        Self {
            frame_work_limit: Duration::from_secs(10),
            start_margin: Duration::from_secs(10),
            end_margin: Duration::from_secs(60),
            image_timeout: Duration::from_secs(120),
        }
    }
}

struct Settings {
    /// The camera to open, when the user has named one.
    name: Option<String>,
    timing: AsiairCameraTiming,
}

/// The exposure started from here.
#[derive(Debug, Clone, PartialEq)]
enum Exposure {
    /// None, or one that was aborted, or whose failure has been told.
    Idle,
    /// Accepted by the ASIAIR and not seen to end.
    Started {
        accepted: Instant,
        duration: Duration,
        /// The ASIAIR has reported on it: it was not dropped.
        reported: bool,
        downloading: bool,
    },
    /// Ended well: there is an image to fetch.
    Ready,
    /// Ended badly; the next `image_ready` says so.
    Failed(String),
}

#[derive(Debug)]
struct State {
    /// The camera was opened, or found open, by `connect`.
    open: bool,
    name: Option<String>,
    info: Option<CameraInfo>,
    exposure: Exposure,
    /// Counts the exposures started from here.
    sequence: u64,
    /// The digest of the last frame fetched, and the exposure it was
    /// fetched for.
    fetched: Option<(u64, u64)>,
    /// The camera has been closed and opened again for a 238 since the
    /// last exposure that worked.
    reopened: bool,
}

struct Inner {
    id: DeviceId,
    backend_id: DeviceId,
    client: CameraClient,
    image: Arc<ImageConnection>,
    event_bus: Arc<UnifiedEventBus>,
    settings: Mutex<Settings>,
    state: Mutex<State>,
    /// Until when the ASIAIR is taken to be busy with the frame it took
    /// last (solving it, annotating it), if it is.
    frame_work: watch::Sender<Option<Instant>>,
    /// One `start_exposure` at a time: its requests must not be mixed with
    /// another's.
    starting: tokio::sync::Mutex<()>,
}

/// The main camera of an ASIAIR.
///
/// An exposure returns when the ASIAIR has accepted it; the ASIAIR then
/// reports on it in events, and [`image_ready`](Camera::image_ready) and
/// [`is_exposing`](Camera::is_exposing) go by those.
///
/// Things to know about this camera:
///
/// - **Exposures are taken on the ASIAIR's preview page.** There it plate
///   solves and annotates every frame, some six seconds of work during
///   which it accepts a new exposure and silently drops it. So a new
///   exposure is held back until that work is reported over, or for
///   [`AsiairCameraTiming::frame_work_limit`]. An exposure that is dropped
///   all the same is told as a failure by `image_ready`.
/// - **[`get_image`](Camera::get_image) cannot decode the frame yet.** What
///   the ASIAIR's image file contains has not been recorded from a device,
///   and its layout is not guessed at. `get_image` fetches the frame,
///   checks it, and answers `NotSupported`;
///   [`fetch_frame`](Self::fetch_frame) gives the file as it came.
/// - Only light frames of the whole sensor: no offset, no part of the
///   sensor, one binning for both axes. A setting that cannot be honoured
///   is an error before anything is sent.
/// - Nothing here has been run against a real ASIAIR yet.
pub struct AsiairCamera {
    inner: Arc<Inner>,
    watcher: tokio::task::JoinHandle<()>,
}

impl AsiairCamera {
    /// The main camera on the main service's `client` connection, with its
    /// images from `image`, of the backend whose id is `backend_id`
    /// (`asiair:<host>`). Nothing is sent until [`connect`](Device::connect).
    pub fn new(
        client: CameraClient,
        image: Arc<ImageConnection>,
        backend_id: &DeviceId,
        event_bus: Arc<UnifiedEventBus>,
    ) -> Self {
        let inner = Arc::new(Inner {
            id: DeviceId::new(format!("{backend_id}:camera")),
            backend_id: backend_id.clone(),
            client,
            image,
            event_bus,
            settings: Mutex::new(Settings {
                name: None,
                timing: AsiairCameraTiming::default(),
            }),
            state: Mutex::new(State {
                open: false,
                name: None,
                info: None,
                exposure: Exposure::Idle,
                sequence: 0,
                fetched: None,
                reopened: false,
            }),
            frame_work: watch::Sender::new(None),
            starting: tokio::sync::Mutex::new(()),
        });
        // Listening from now on, so that no event of an exposure is missed.
        let watcher = tokio::spawn(watch(Arc::clone(&inner)));
        Self { inner, watcher }
    }

    /// The camera to open, by the name the ASIAIR lists it under
    /// (`ZWO ASI585MC Air`). Without one, the camera with the largest
    /// sensor is taken: the other is, as a rule, the guide camera.
    pub fn with_name(self, name: impl Into<String>) -> Self {
        self.inner.settings().name = Some(name.into());
        self
    }

    pub fn with_timing(self, timing: AsiairCameraTiming) -> Self {
        self.inner.settings().timing = timing;
        self
    }

    /// The ASIAIR's own camera requests, for what the neutral trait does
    /// not cover.
    pub fn client(&self) -> &CameraClient {
        &self.inner.client
    }

    /// Fetch the frame the ASIAIR holds, as the files of the archive it
    /// sends, not decoded.
    ///
    /// The ASIAIR's reply cannot tell a new frame from the one before (its
    /// image id never changes), so the contents are compared: a frame that
    /// is the same as the one fetched for an earlier exposure is an
    /// `InvalidState` error. Fetching the frame of the same exposure twice
    /// is fine.
    pub async fn fetch_frame(&self) -> Result<AirFrame, ScopinatorError> {
        self.inner.fetch_frame().await
    }

    /// Stop an exposure that is under way, before letting go of the
    /// ASIAIR. One that is abandoned without this leaves the ASIAIR
    /// refusing to expose and serving no image.
    pub(crate) async fn release(&self) {
        let exposing = matches!(self.inner.state().exposure, Exposure::Started { .. });
        if exposing && let Err(error) = self.inner.client.stop_exposure().await {
            tracing::warn!(camera = %self.inner.id, %error, "the exposure under way could not be stopped");
        }
    }
}

impl Drop for AsiairCamera {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

/// What of an exposure's settings is sent.
#[derive(Debug)]
struct Plan {
    duration: Duration,
    bin: u32,
    gain: Option<i64>,
}

/// The settings as what can be sent, or why they cannot be honoured.
fn plan(settings: &ExposureSettings) -> Result<Plan, ScopinatorError> {
    let unsupported = |what: &str| Err(ScopinatorError::NotSupported(what.to_string()));
    if settings.frame_type != FrameType::Light {
        return unsupported(&format!(
            "{:?} frames: only light frames on an ASIAIR so far",
            settings.frame_type
        ));
    }
    if settings.offset.is_some() {
        return unsupported("setting the offset on an ASIAIR");
    }
    if settings.roi.is_some() {
        return unsupported("reading part of the sensor on an ASIAIR");
    }
    if settings.readout_mode.is_some() {
        return unsupported("choosing a read-out mode on an ASIAIR");
    }
    if settings.bin_x != settings.bin_y {
        return unsupported(&format!(
            "binning {}x{}: an ASIAIR bins both axes alike",
            settings.bin_x, settings.bin_y
        ));
    }
    if settings.bin_x == 0 {
        return Err(ScopinatorError::InvalidArgument(
            "binning starts at 1".to_string(),
        ));
    }
    let seconds = settings.duration_seconds;
    if !seconds.is_finite() || seconds <= 0.0 || seconds > 86_400.0 {
        return Err(ScopinatorError::InvalidArgument(format!(
            "an exposure of {seconds} seconds"
        )));
    }
    Ok(Plan {
        duration: Duration::from_secs_f64(seconds),
        bin: settings.bin_x,
        gain: settings.gain.map(i64::from),
    })
}

fn failure_text(code: Option<i64>, error: Option<&str>) -> String {
    match (code, error) {
        (Some(code), Some(error)) => format!("{error} (code {code})"),
        (Some(code), None) => format!("code {code}"),
        (None, Some(error)) => error.to_string(),
        (None, None) => "no reason given".to_string(),
    }
}

impl Inner {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settings(&self) -> std::sync::MutexGuard<'_, Settings> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn timing(&self) -> AsiairCameraTiming {
        self.settings().timing
    }

    fn emit(&self, event_type: EventType, payload: EventPayload) {
        self.event_bus
            .emit(UnifiedEvent::new(self.backend_id.clone(), event_type, payload).about("camera"));
    }

    /// The name of the camera to open: the one configured, or the one with
    /// the largest sensor.
    async fn camera_name(&self) -> Result<String, ScopinatorError> {
        if let Some(name) = self.settings().name.clone() {
            return Ok(name);
        }
        let cameras = self.client.connected_cameras().await.map_err(neutral)?;
        cameras
            .iter()
            .filter(|camera| camera.name.is_some())
            .max_by_key(|camera| {
                camera
                    .chip_size
                    .map_or(0, |(width, height)| u64::from(width) * u64::from(height))
            })
            .and_then(|camera| camera.name.clone())
            .ok_or_else(|| ScopinatorError::Backend("the ASIAIR sees no camera".to_string()))
    }

    /// Open the camera unless that camera is open, and learn its sensor.
    async fn connect(&self) -> Result<(), ScopinatorError> {
        let name = self.camera_name().await?;
        let current = self.client.state().await.map_err(neutral)?;
        let is_open = current.is_open() == Some(true) && current.name.as_deref() == Some(&name);
        if !is_open {
            self.client.open(&name).await.map_err(neutral)?;
        }
        let info = self.client.info().await.ok();
        let mut state = self.state();
        state.open = true;
        state.name = Some(name);
        state.info = info;
        Ok(())
    }

    /// Wait until the ASIAIR is done with the frame before, as far as it
    /// has said, or until the time allowed for that is up.
    async fn frame_work_over(&self) {
        let mut busy = self.frame_work.subscribe();
        loop {
            let Some(until) = *busy.borrow_and_update() else {
                return;
            };
            if Instant::now() >= until {
                tracing::debug!(camera = %self.id, "the ASIAIR never said it was done with the last frame");
                self.frame_work.send_replace(None);
                return;
            }
            tokio::select! {
                _ = busy.changed() => {}
                () = tokio::time::sleep_until(until) => {}
            }
        }
    }

    async fn start_exposure(&self, settings: &ExposureSettings) -> Result<(), ScopinatorError> {
        let plan = plan(settings)?;
        let _one_at_a_time = self.starting.lock().await;
        self.frame_work_over().await;

        // Always first: an exposure abandoned without it leaves the ASIAIR
        // answering 206 to the next and serving no image.
        self.client.stop_exposure().await.map_err(neutral)?;
        self.state().exposure = Exposure::Idle;
        self.client.set_page(Page::Preview).await.map_err(neutral)?;
        self.client.set_bin(plan.bin).await.map_err(neutral)?;
        if let Some(gain) = plan.gain {
            self.client.set_gain(gain).await.map_err(neutral)?;
        }
        self.client
            .set_exposure(plan.duration)
            .await
            .map_err(neutral)?;

        // Before the request, so that the first event finds its exposure.
        {
            let mut state = self.state();
            state.sequence += 1;
            state.exposure = Exposure::Started {
                accepted: Instant::now(),
                duration: plan.duration,
                reported: false,
                downloading: false,
            };
        }
        if let Err(error) = self.client.start_exposure().await {
            self.state().exposure = Exposure::Idle;
            return Err(match error.device_code() {
                Some(AirErrorCode::CaptureActive) => ScopinatorError::Busy(format!(
                    "the ASIAIR says a capture is under way: {error}"
                )),
                _ => neutral(error),
            });
        }
        self.emit(EventType::ExposureStarted, EventPayload::None);
        Ok(())
    }

    /// An exposure the ASIAIR accepted and then said nothing about, or
    /// started and never ended, becomes a failure.
    fn check_overdue(&self) {
        let timing = self.timing();
        let mut state = self.state();
        let Exposure::Started {
            accepted,
            duration,
            reported,
            ..
        } = state.exposure
        else {
            return;
        };
        let waited = accepted.elapsed();
        if !reported && waited > duration + timing.start_margin {
            state.exposure = Exposure::Failed(format!(
                "the ASIAIR accepted the exposure and has reported nothing on it in {waited:.1?}: \
                 it drops an exposure started while it is busy with the frame before"
            ));
        } else if reported && waited > duration + timing.end_margin {
            state.exposure = Exposure::Failed(format!(
                "the ASIAIR has not reported the end of the exposure in {waited:.1?}"
            ));
        }
    }

    async fn fetch_frame(&self) -> Result<AirFrame, ScopinatorError> {
        let timeout = self.timing().image_timeout;
        // `NoImage` goes through as it is: its text says what to do.
        let frame = self
            .image
            .current_image(timeout)
            .await
            .map_err(ScopinatorError::Asiair)?;
        let digest = frame.content_digest();
        let mut state = self.state();
        let sequence = state.sequence;
        if let Some((before, for_exposure)) = state.fetched
            && before == digest
            && for_exposure != sequence
        {
            return Err(ScopinatorError::InvalidState(
                "the ASIAIR returned the frame of an earlier exposure again: it has no new one"
                    .to_string(),
            ));
        }
        state.fetched = Some((digest, sequence));
        Ok(frame)
    }

    /// Close the camera and open it again: what the ASIAIR needs after its
    /// autofocus has run, when every exposure fails with 238.
    async fn reopen(&self) {
        let Some(name) = self.state().name.clone() else {
            return;
        };
        if let Err(error) = self.client.close().await {
            tracing::warn!(camera = %self.id, %error, "close_camera failed");
        }
        match self.client.open(&name).await {
            Ok(()) => tracing::info!(camera = %self.id, "the camera was closed and opened again"),
            Err(error) => {
                tracing::warn!(camera = %self.id, %error, "the camera could not be opened again");
            }
        }
    }

    /// The main service has a new socket. The ASIAIR may have restarted:
    /// if it has, the camera is closed, and the exposure is gone.
    async fn restored(&self) {
        let was_open = {
            let mut state = self.state();
            if matches!(state.exposure, Exposure::Started { .. }) {
                state.exposure = Exposure::Failed(
                    "the connection to the ASIAIR was lost during the exposure".to_string(),
                );
            }
            state.open
        };
        self.frame_work.send_replace(None);
        if !was_open {
            return;
        }
        match self.client.state().await {
            Ok(state) if state.is_open() == Some(false) => {
                tracing::warn!(camera = %self.id, "the ASIAIR came back with its camera closed; opening it again");
                if let Err(error) = self.connect().await {
                    tracing::warn!(camera = %self.id, %error, "the camera could not be opened again");
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::debug!(camera = %self.id, %error, "get_camera_state failed after a reconnect");
            }
        }
    }

    /// Returns whether the camera has to be closed and opened again.
    fn on_event(&self, event: &MainEvent) -> bool {
        match event {
            MainEvent::Exposure { state, .. } => self.on_exposure(state),
            MainEvent::PlateSolve { state, .. } => {
                // A solve that works is followed by the annotating.
                if matches!(state, StageState::Failed { .. }) {
                    self.frame_work.send_replace(None);
                }
                false
            }
            MainEvent::Annotate { state, .. } => {
                if matches!(state, StageState::Complete | StageState::Failed { .. }) {
                    self.frame_work.send_replace(None);
                }
                false
            }
            _ => false,
        }
    }

    fn on_exposure(&self, event: &ExposureState) -> bool {
        let mut state = self.state();
        let ours = matches!(state.exposure, Exposure::Started { .. });
        match event {
            ExposureState::Start | ExposureState::Downloading => {
                if let Exposure::Started {
                    reported,
                    downloading,
                    ..
                } = &mut state.exposure
                {
                    *reported = true;
                    *downloading = matches!(event, ExposureState::Downloading);
                }
                false
            }
            ExposureState::Complete => {
                // Whoever took the frame, the ASIAIR now works on it.
                let until = Instant::now() + self.timing().frame_work_limit;
                self.frame_work.send_replace(Some(until));
                if ours {
                    state.exposure = Exposure::Ready;
                    state.reopened = false;
                    drop(state);
                    self.emit(EventType::ExposureCompleted, EventPayload::None);
                    self.emit(EventType::ImageReady, EventPayload::None);
                }
                false
            }
            ExposureState::Failed { code, error } => {
                let mut message = failure_text(*code, error.as_deref());
                let reopen = *code == Some(AirErrorCode::ExposureFailed.code())
                    && !std::mem::replace(&mut state.reopened, true);
                if reopen {
                    message.push_str(
                        "; the camera is being closed and opened again, which the ASIAIR needs \
                         after its autofocus has run: try the exposure again",
                    );
                }
                if ours {
                    state.exposure = Exposure::Failed(message.clone());
                }
                drop(state);
                self.emit(
                    EventType::Error,
                    EventPayload::Error {
                        code: code.and_then(|code| i32::try_from(code).ok()).unwrap_or(-1),
                        message,
                        kind: Some("exposure".into()),
                    },
                );
                reopen
            }
            ExposureState::Unknown(_) => false,
        }
    }
}

/// Follow the main service's events, and its reconnects, for as long as
/// the camera exists.
async fn watch(inner: Arc<Inner>) {
    let connection = Arc::clone(inner.client.connection());
    let mut events = inner.client.events();
    let mut states = connection.watch_state();
    let mut session = connection.session();
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(event) => {
                    if inner.on_event(&event) {
                        // Not here: opening a camera takes a while, and the
                        // events must go on being read.
                        let inner = Arc::clone(&inner);
                        tokio::spawn(async move { inner.reopen().await });
                    }
                }
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(camera = %inner.id, missed, "camera events were missed");
                }
                Err(RecvError::Closed) => return,
            },
            changed = states.changed() => {
                if changed.is_err() {
                    return;
                }
                let state = *states.borrow_and_update();
                if state == LinkState::Ready && connection.session() != session {
                    session = connection.session();
                    let inner = Arc::clone(&inner);
                    tokio::spawn(async move { inner.restored().await });
                }
            }
        }
    }
}

#[async_trait]
impl Device for AsiairCamera {
    fn id(&self) -> DeviceId {
        self.inner.id.clone()
    }

    fn info(&self) -> DeviceInfo {
        let state = self.inner.state();
        let mut info = DeviceInfo::new(
            self.inner.id.clone(),
            DeviceKind::Camera,
            state
                .name
                .clone()
                .unwrap_or_else(|| "ASIAIR camera".to_string()),
        );
        info.model.clone_from(&state.name);
        info
    }

    /// Have the ASIAIR open its main camera, unless that camera is open
    /// already. Opening can take over ten seconds.
    async fn connect(&self) -> Result<(), ScopinatorError> {
        self.inner.connect().await
    }

    /// Stop any exposure and have the ASIAIR close the camera.
    async fn disconnect(&self) -> Result<(), ScopinatorError> {
        {
            let mut state = self.inner.state();
            state.open = false;
            state.exposure = Exposure::Idle;
        }
        let stopped = self.inner.client.stop_exposure().await;
        let closed = self.inner.client.close().await;
        stopped.and(closed).map_err(neutral)
    }

    /// Whether the camera was open when this client last looked, over
    /// connections that are up now.
    fn is_connected(&self) -> bool {
        self.inner.state().open
            && self.inner.client.connection().state() == LinkState::Ready
            && self.inner.image.state() == LinkState::Ready
    }

    async fn get_status(&self) -> Result<DeviceStatus, ScopinatorError> {
        Ok(DeviceStatus {
            connected: self.is_connected(),
            name: self.inner.state().name.clone(),
            description: None,
        })
    }
}

#[async_trait]
impl Camera for AsiairCamera {
    /// One light frame on the ASIAIR's preview page: any exposure there
    /// may be is stopped, the binning, the gain (if given) and the
    /// exposure time are set, and the exposure is started.
    ///
    /// This waits first, for up to
    /// [`AsiairCameraTiming::frame_work_limit`], while the ASIAIR is busy
    /// with the frame before. `Busy` if the ASIAIR says a capture is under
    /// way (its code 206).
    async fn start_exposure(&self, settings: &ExposureSettings) -> Result<(), ScopinatorError> {
        self.inner.start_exposure(settings).await
    }

    async fn abort_exposure(&self) -> Result<(), ScopinatorError> {
        self.inner.state().exposure = Exposure::Idle;
        self.inner.client.stop_exposure().await.map_err(neutral)
    }

    /// True once the ASIAIR has reported the exposure complete. A failure
    /// it reports, and an exposure it accepted and then dropped, is the
    /// error, once.
    async fn image_ready(&self) -> Result<bool, ScopinatorError> {
        self.inner.check_overdue();
        let mut state = self.inner.state();
        match std::mem::replace(&mut state.exposure, Exposure::Idle) {
            Exposure::Failed(message) => Err(ScopinatorError::Backend(format!(
                "the exposure failed: {message}"
            ))),
            other => {
                let ready = other == Exposure::Ready;
                state.exposure = other;
                Ok(ready)
            }
        }
    }

    /// Fetches the frame and checks it as [`fetch_frame`](AsiairCamera::fetch_frame)
    /// does, and then answers `NotSupported`: what the ASIAIR's image file
    /// contains has not been recorded from a device yet, and its pixels'
    /// layout is not guessed at.
    async fn get_image(&self) -> Result<ImageData, ScopinatorError> {
        let frame = self.inner.fetch_frame().await?;
        let files: Vec<String> = frame
            .files
            .iter()
            .map(|file| format!("{} ({} bytes)", file.name, file.data.len()))
            .collect();
        Err(ScopinatorError::NotSupported(format!(
            "decoding the ASIAIR's image file (the frame is {}x{} and holds {}): \
             AsiairCamera::fetch_frame gives it as it came",
            frame.header.width,
            frame.header.height,
            files.join(", ")
        )))
    }

    async fn is_exposing(&self) -> Result<bool, ScopinatorError> {
        self.inner.check_overdue();
        Ok(matches!(
            self.inner.state().exposure,
            Exposure::Started { .. }
        ))
    }

    fn capabilities(&self) -> CameraCapabilities {
        let state = self.inner.state();
        let mut capabilities = CameraCapabilities {
            can_expose: true,
            can_abort_exposure: true,
            ..CameraCapabilities::default()
        };
        if let Some(info) = &state.info {
            if let Some((width, height)) = info.chip_size {
                capabilities.max_width = Some(width);
                capabilities.max_height = Some(height);
            }
            capabilities.pixel_size_x_um = info.pixel_size_um;
            capabilities.pixel_size_y_um = info.pixel_size_um;
        }
        capabilities
    }

    async fn get_camera_status(&self) -> Result<CameraStatus, ScopinatorError> {
        self.inner.check_overdue();
        let state = match &self.inner.state().exposure {
            Exposure::Started {
                downloading: true, ..
            } => CameraState::Downloading,
            Exposure::Started { .. } => CameraState::Exposing,
            Exposure::Failed(_) => CameraState::Error,
            Exposure::Idle | Exposure::Ready => CameraState::Idle,
        };
        // Whole numbers, and small: nothing is lost.
        #[allow(clippy::cast_possible_truncation)]
        let gain = self
            .inner
            .client
            .control_value("Gain")
            .await
            .ok()
            .and_then(|control| control.value)
            .map(|gain| gain.round() as i32);
        Ok(CameraStatus {
            state,
            gain,
            ..CameraStatus::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_an_asiair_cannot_honour_are_refused() {
        let good = plan(&ExposureSettings::new(2.5).with_gain(120)).unwrap();
        assert_eq!(good.duration, Duration::from_micros(2_500_000));
        assert_eq!((good.bin, good.gain), (1, Some(120)));
        assert_eq!(plan(&ExposureSettings::new(1.0)).unwrap().gain, None);

        let mut offset = ExposureSettings::new(1.0);
        offset.offset = Some(10);
        assert!(plan(&offset).unwrap_err().is_not_supported());

        let mut uneven = ExposureSettings::new(1.0);
        uneven.bin_x = 2;
        assert!(plan(&uneven).unwrap_err().is_not_supported());
        uneven.bin_y = 2;
        assert_eq!(plan(&uneven).unwrap().bin, 2);

        let mut dark = ExposureSettings::new(1.0);
        dark.frame_type = FrameType::Dark;
        assert!(plan(&dark).unwrap_err().is_not_supported());

        let mut mode = ExposureSettings::new(1.0);
        mode.readout_mode = Some("fast".into());
        assert!(plan(&mode).unwrap_err().is_not_supported());

        for seconds in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e9] {
            assert!(
                matches!(
                    plan(&ExposureSettings::new(seconds)),
                    Err(ScopinatorError::InvalidArgument(_))
                ),
                "{seconds}"
            );
        }
        let mut none = ExposureSettings::new(1.0);
        (none.bin_x, none.bin_y) = (0, 0);
        assert!(matches!(
            plan(&none),
            Err(ScopinatorError::InvalidArgument(_))
        ));
    }
}
