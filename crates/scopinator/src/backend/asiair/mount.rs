//! The mount an ASIAIR has attached, as a neutral mount.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use scopinator_asiair::connection::{ControlConnection, LinkState};
use scopinator_asiair::event::{MountEvent, Progress, ProgressState};
use scopinator_asiair::mount::{
    Direction, EquatorialOfDate, MountClient, MountInfo, ScopeInfo, Site, TrackMode,
};
use scopinator_types::{
    AltAzCoordinates, Coordinates, DecDegrees, DeviceId, DeviceInfo, DeviceKind, Epoch, MountAxis,
    Prerequisite, RaDegrees, SiteLocation, SlewState, TrackingRate,
};
use tokio::sync::broadcast::error::RecvError;

use super::neutral;
use crate::device::capabilities::MountCapabilities;
use crate::device::status::{DeviceStatus, MountStatus};
use crate::device::traits::{Device, Mount};
use crate::error::ScopinatorError;
use crate::event::{EventPayload, EventType, UnifiedEvent, UnifiedEventBus};

/// The system the ASIAIR's mount coordinates are in: the equinox of date.
/// A J2000 position sent as it is lands the mount on the wrong field (18
/// arcminutes off in right ascension in 2026).
const AIR_EPOCH: Epoch = Epoch::JNow;

/// A mount this close to a target, in degrees on the sky, is at it.
const AT_TARGET_DEG: f64 = 0.05;

/// A site that reads back within this of what was written, in degrees, is
/// the site that was written.
const SITE_TOLERANCE_DEG: f64 = 1e-4;

/// What `scope_get_cap` is taken to have said when it could not be read.
const ASSUMED_CAPABILITIES: [&str; 4] = ["goto", "sync", "park", "move"];

const TRACK_MODES: [(TrackingRate, TrackMode); 3] = [
    (TrackingRate::Sidereal, TrackMode::Sidereal),
    (TrackingRate::Lunar, TrackMode::Lunar),
    (TrackingRate::Solar, TrackMode::Solar),
];

/// How long an [`AsiairMount`] waits for the ASIAIR to do what it does in
/// its own time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AsiairMountTiming {
    /// How long the ASIAIR gets to attach the mount (15 s has been seen).
    pub attach_timeout: Duration,
    /// How often it is asked whether the mount is attached.
    pub attach_poll: Duration,
    /// A site that has read back right for this long is taken to stay.
    pub site_hold: Duration,
    /// A site that reads back wrong after this long is given up on.
    pub site_deadline: Duration,
    /// How often the site is read back.
    pub site_poll: Duration,
}

impl Default for AsiairMountTiming {
    fn default() -> Self {
        Self {
            attach_timeout: Duration::from_secs(20),
            attach_poll: Duration::from_millis(500),
            site_hold: Duration::from_secs(6),
            site_deadline: Duration::from_secs(30),
            site_poll: Duration::from_secs(1),
        }
    }
}

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

struct Settings {
    site: Option<SiteLocation>,
    clock: Clock,
    timing: AsiairMountTiming,
}

/// The slew started from here.
#[derive(Debug, Clone, PartialEq)]
enum Slew {
    /// None, or one that has ended and been told.
    Idle,
    /// Sent, and not seen to end. `events` says whether the ASIAIR has
    /// reported on it on this socket: if it has, it will report the end.
    Accepted {
        ra_hours: f64,
        dec_degrees: f64,
        events: bool,
    },
    /// Ended badly; the next `is_slewing` says so.
    Failed(String),
}

#[derive(Debug)]
struct State {
    /// The mount was attached, or found attached, by `connect`.
    attached: bool,
    slew: Slew,
    /// A park was sent from here and has not been seen to end.
    parking: bool,
    /// A park sent from here has ended well, and nothing has moved the
    /// mount since, as far as this client can tell.
    parked: bool,
    /// The next `scope_get_info` is the first on its socket, and the first
    /// has been seen to be wrong.
    distrust_info: bool,
    capabilities: Option<Vec<String>>,
    track_modes: Vec<String>,
    info: Option<MountInfo>,
}

struct Inner {
    id: DeviceId,
    backend_id: DeviceId,
    client: MountClient,
    event_bus: Arc<UnifiedEventBus>,
    settings: Mutex<Settings>,
    state: Mutex<State>,
}

/// The mount attached to an ASIAIR.
///
/// A slew or a park returns when the ASIAIR has accepted it; the ASIAIR
/// then reports on it in events, and [`is_slewing`](Mount::is_slewing) and
/// [`is_parked`](Mount::is_parked) go by those.
///
/// Things to know about this mount:
///
/// - Coordinates are of date. A target in J2000 is converted before it is
///   sent, and [`get_coordinates`](Mount::get_coordinates) answers of date.
/// - The ASIAIR has no request that says whether the mount is parked, as
///   far as is known. `is_parked` is true after a park **started from
///   here** has ended, until this client moves the mount or sees it slew.
///   On a ZWO AM5, parking is going to the home position.
/// - The ASIAIR forgets its site when a mount is attached, some seconds
///   after it has said the mount is attached. With a site configured, the
///   mount writes it and writes it again until it stays.
/// - Nothing here has been run against a real ASIAIR yet.
pub struct AsiairMount {
    inner: Arc<Inner>,
    watcher: tokio::task::JoinHandle<()>,
}

impl AsiairMount {
    /// The mount on the mount service `connection`, of the backend whose id
    /// is `backend_id` (`asiair:<host>`). Nothing is sent until
    /// [`connect`](Device::connect).
    pub fn new(
        connection: Arc<ControlConnection>,
        backend_id: &DeviceId,
        event_bus: Arc<UnifiedEventBus>,
    ) -> Self {
        let inner = Arc::new(Inner {
            id: DeviceId::new(format!("{backend_id}:mount")),
            backend_id: backend_id.clone(),
            client: MountClient::new(connection),
            event_bus,
            settings: Mutex::new(Settings {
                site: None,
                clock: Arc::new(Utc::now),
                timing: AsiairMountTiming::default(),
            }),
            state: Mutex::new(State {
                attached: false,
                slew: Slew::Idle,
                parking: false,
                parked: false,
                distrust_info: true,
                capabilities: None,
                track_modes: Vec::new(),
                info: None,
            }),
        });
        // Listening from now on, so that no event of a slew is missed.
        let watcher = tokio::spawn(watch(Arc::clone(&inner)));
        Self { inner, watcher }
    }

    /// The site to give the mount each time it is attached.
    pub fn with_site(self, site: SiteLocation) -> Self {
        self.inner.settings().site = Some(site);
        self
    }

    /// Another clock than the computer's for the date that coordinates are
    /// converted to, for a program that replays a night.
    pub fn with_clock(self, clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static) -> Self {
        self.inner.settings().clock = Arc::new(clock);
        self
    }

    pub fn with_timing(self, timing: AsiairMountTiming) -> Self {
        self.inner.settings().timing = timing;
        self
    }

    /// The ASIAIR's own mount requests, for what the neutral trait does not
    /// cover.
    pub fn client(&self) -> &MountClient {
        &self.inner.client
    }

    /// Whether the ASIAIR has a site. It falls back to latitude 0,
    /// longitude 0 when it restarts and when a mount is attached, and every
    /// altitude and azimuth it reports is then wrong.
    pub async fn site_is_set(&self) -> Result<bool, ScopinatorError> {
        let site = self.inner.client.location().await.map_err(neutral)?;
        Ok(!site.is_zeroed())
    }
}

impl Drop for AsiairMount {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

impl Inner {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settings(&self) -> std::sync::MutexGuard<'_, Settings> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn timing(&self) -> AsiairMountTiming {
        self.settings().timing
    }

    fn now(&self) -> DateTime<Utc> {
        let clock = Arc::clone(&self.settings().clock);
        clock()
    }

    fn emit(&self, event_type: EventType, payload: EventPayload) {
        self.event_bus
            .emit(UnifiedEvent::new(self.backend_id.clone(), event_type, payload).about("mount"));
    }

    /// `coords` as the hours and degrees of date that the ASIAIR takes.
    fn to_native(&self, coords: &Coordinates) -> Result<EquatorialOfDate, ScopinatorError> {
        let native = coords.to_epoch(AIR_EPOCH, self.now());
        EquatorialOfDate::new(native.ra.as_hours(), native.dec.as_degrees()).map_err(neutral)
    }

    /// `scope_get_info`, read twice when it is the first on its socket.
    async fn info(&self) -> Result<ScopeInfo, ScopinatorError> {
        let discard = std::mem::take(&mut self.state().distrust_info);
        if discard && let Err(error) = self.client.info().await {
            self.state().distrust_info = true;
            return Err(neutral(error));
        }
        self.client.info().await.map_err(neutral)
    }

    /// Attach the mount unless it is attached, and wait until it is.
    async fn attach(&self) -> Result<(), ScopinatorError> {
        let attached = async || -> Result<bool, ScopinatorError> {
            Ok(self
                .client
                .connected()
                .await
                .map_err(neutral)?
                .mount_attached())
        };
        if attached().await? {
            return Ok(());
        }
        let timing = self.timing();
        self.client.set_connected(true).await.map_err(neutral)?;
        let deadline = tokio::time::Instant::now() + timing.attach_timeout;
        while !attached().await? {
            if tokio::time::Instant::now() >= deadline {
                return Err(ScopinatorError::Backend(format!(
                    "the ASIAIR has not attached a mount within {:?}",
                    timing.attach_timeout
                )));
            }
            tokio::time::sleep(timing.attach_poll).await;
        }
        Ok(())
    }

    /// Attach, learn what the mount is and can do, and give it its site.
    async fn connect(&self) -> Result<(), ScopinatorError> {
        self.attach().await?;
        let capabilities = match self.client.capabilities().await {
            Ok(capabilities) => capabilities,
            Err(error) => {
                tracing::debug!(mount = %self.id, %error, "scope_get_cap could not be read");
                ASSUMED_CAPABILITIES.map(str::to_string).to_vec()
            }
        };
        let track_modes = self
            .client
            .track_mode()
            .await
            .map(|modes| modes.list)
            .unwrap_or_default();
        let info = self.client.mount_info().await.ok();
        {
            let mut state = self.state();
            state.attached = true;
            state.distrust_info = true;
            state.capabilities = Some(capabilities);
            state.track_modes = track_modes;
            state.info = info;
        }
        let site = self.settings().site;
        match site {
            Some(site) => self.hold_site(&site).await,
            None => Ok(()),
        }
    }

    /// Write the site, and write it again whenever it reads back as
    /// something else, until it has read back right for the hold time.
    ///
    /// An attach that is still settling undoes a write some seconds later,
    /// so one write that reads back right proves nothing. The site is given
    /// up on when it reads back wrong after the deadline; a hold that is
    /// under way at the deadline is let run.
    async fn hold_site(&self, site: &SiteLocation) -> Result<(), ScopinatorError> {
        let timing = self.timing();
        let wanted = Site {
            latitude_degrees: site.latitude_deg(),
            longitude_degrees: site.longitude_deg(),
        };
        let is_wanted = |read: &Site| {
            (read.latitude_degrees - wanted.latitude_degrees).abs() <= SITE_TOLERANCE_DEG
                && (read.longitude_degrees - wanted.longitude_degrees).abs() <= SITE_TOLERANCE_DEG
        };
        let deadline = tokio::time::Instant::now() + timing.site_deadline;
        self.client.set_location(wanted).await.map_err(neutral)?;
        let mut held_since = tokio::time::Instant::now();
        loop {
            tokio::time::sleep(timing.site_poll).await;
            let read = self.client.location().await.map_err(neutral)?;
            let now = tokio::time::Instant::now();
            if is_wanted(&read) {
                if now.duration_since(held_since) >= timing.site_hold {
                    return Ok(());
                }
                continue;
            }
            if now >= deadline {
                return Err(ScopinatorError::Backend(format!(
                    "the ASIAIR does not keep the site: {:?} after writing it for {:?}, it reads \
                     latitude {}, longitude {}",
                    (wanted.latitude_degrees, wanted.longitude_degrees),
                    timing.site_deadline,
                    read.latitude_degrees,
                    read.longitude_degrees
                )));
            }
            tracing::debug!(mount = %self.id, ?read, "the ASIAIR dropped the site; writing it again");
            self.client.set_location(wanted).await.map_err(neutral)?;
            held_since = tokio::time::Instant::now();
        }
    }

    /// The mount service has a new socket. The ASIAIR may have restarted:
    /// if it has, the mount is no longer attached and the site is gone.
    async fn restored(&self) {
        let was_attached = {
            let mut state = self.state();
            state.distrust_info = true;
            // The end of a slew that was under way may have been reported
            // on the socket that is gone.
            if let Slew::Accepted { events, .. } = &mut state.slew {
                *events = false;
            }
            state.attached
        };
        if !was_attached {
            return;
        }
        match self.client.connected().await {
            Ok(connected) if connected.mount_attached() => {}
            Ok(_) => {
                tracing::warn!(mount = %self.id, "the ASIAIR came back without its mount; attaching it again");
                if let Err(error) = self.connect().await {
                    tracing::warn!(mount = %self.id, %error, "the mount could not be attached again");
                    self.emit(
                        EventType::Error,
                        EventPayload::Error {
                            code: 0,
                            message: format!("the mount could not be attached again: {error}"),
                            kind: Some("connect".into()),
                        },
                    );
                }
            }
            Err(error) => {
                tracing::debug!(mount = %self.id, %error, "get_connected failed after a reconnect");
            }
        }
    }

    fn on_event(&self, event: MountEvent) {
        match event {
            MountEvent::Goto(progress) => self.on_goto(&progress),
            MountEvent::Home(progress) => self.on_home(&progress),
            _ => {}
        }
    }

    fn on_goto(&self, progress: &Progress) {
        let mut state = self.state();
        // A slew, whoever started it, takes the mount off its park position.
        state.parked = false;
        let ours = matches!(state.slew, Slew::Accepted { .. });
        match &progress.state {
            ProgressState::Working => {
                if let Slew::Accepted { events, .. } = &mut state.slew {
                    *events = true;
                }
            }
            ProgressState::Complete => {
                if ours {
                    state.slew = Slew::Idle;
                }
                drop(state);
                self.emit(EventType::SlewCompleted, position(progress));
            }
            ProgressState::Failed { code, error } => {
                let message = failure_text(*code, error.as_deref());
                if ours {
                    state.slew = Slew::Failed(message.clone());
                }
                drop(state);
                self.emit(
                    EventType::SlewFailed,
                    EventPayload::Error {
                        code: code.and_then(|code| i32::try_from(code).ok()).unwrap_or(-1),
                        message,
                        kind: Some("slew".into()),
                    },
                );
            }
            ProgressState::Unknown(_) => {}
        }
    }

    fn on_home(&self, progress: &Progress) {
        let mut state = self.state();
        match &progress.state {
            ProgressState::Complete => {
                let ours = std::mem::take(&mut state.parking);
                state.parked = ours;
                drop(state);
                if ours {
                    self.emit(EventType::Parked, EventPayload::None);
                }
            }
            ProgressState::Failed { code, error } => {
                state.parking = false;
                drop(state);
                self.emit(
                    EventType::Error,
                    EventPayload::Error {
                        code: code.and_then(|code| i32::try_from(code).ok()).unwrap_or(-1),
                        message: failure_text(*code, error.as_deref()),
                        kind: Some("park".into()),
                    },
                );
            }
            _ => {}
        }
    }
}

/// Follow the mount service's events, and its reconnects, for as long as
/// the mount exists.
async fn watch(inner: Arc<Inner>) {
    let connection = Arc::clone(inner.client.connection());
    let mut events = inner.client.events();
    let mut states = connection.watch_state();
    let mut session = connection.session();
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(event) => inner.on_event(event),
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(mount = %inner.id, missed, "mount events were missed");
                    // The end of a slew may be among them.
                    if let Slew::Accepted { events: seen, .. } = &mut inner.state().slew {
                        *seen = false;
                    }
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
                    // Not here: attaching and holding the site take a
                    // while, and the events must go on being read.
                    let inner = Arc::clone(&inner);
                    tokio::spawn(async move { inner.restored().await });
                }
            }
        }
    }
}

fn failure_text(code: Option<i64>, error: Option<&str>) -> String {
    match (code, error) {
        (Some(code), Some(error)) => format!("{error} (code {code})"),
        (Some(code), None) => format!("code {code}"),
        (None, Some(error)) => error.to_string(),
        (None, None) => "no reason given".to_string(),
    }
}

/// Where a progress event says the mount is, as an event payload.
fn position(progress: &Progress) -> EventPayload {
    progress
        .ra_hours
        .zip(progress.dec_degrees)
        .and_then(|(ra, dec)| coordinates(ra, dec).ok())
        .map_or(EventPayload::None, EventPayload::Coordinates)
}

/// Hours and degrees of date, as the ASIAIR gives them, as coordinates.
fn coordinates(ra_hours: f64, dec_degrees: f64) -> Result<Coordinates, ScopinatorError> {
    let bad = |e: scopinator_types::TypeError| {
        ScopinatorError::Backend(format!(
            "the ASIAIR reports a position that is no position: {e}"
        ))
    };
    let ra = RaDegrees::from_hours(ra_hours.rem_euclid(24.0)).map_err(bad)?;
    let dec = DecDegrees::new(dec_degrees).map_err(bad)?;
    Ok(Coordinates::with_epoch(ra, dec, AIR_EPOCH))
}

/// The angle between two positions given in hours and degrees, in degrees.
/// Good for small angles, which is all it is used for.
fn separation_deg((ra_a, dec_a): (f64, f64), (ra_b, dec_b): (f64, f64)) -> f64 {
    let ra = ((ra_a - ra_b) * 15.0 + 180.0).rem_euclid(360.0) - 180.0;
    let ra = ra * dec_b.to_radians().cos();
    ra.hypot(dec_a - dec_b)
}

/// The mount's clock as the ASIAIR writes it in `scope_get_info`:
/// `2026-10-03T18:02:52`, in UTC. A space for the `T`, a `Z` at the end and
/// numbers without their leading zeros are read too.
fn parse_clock(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim().trim_end_matches('Z');
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
        .iter()
        .find_map(|format| chrono::NaiveDateTime::parse_from_str(text, format).ok())
        .map(|time| time.and_utc())
}

/// The offset from UTC the ASIAIR holds for the mount (`time_offset` in
/// `scope_get_info`, a number or a number written as text), in hours.
fn time_offset_hours(info: &ScopeInfo) -> Option<f64> {
    let offset = info.raw.get("time_offset")?;
    let hours = match offset.as_str() {
        Some(text) => text.trim().parse().ok()?,
        None => offset.as_f64()?,
    };
    (-12.0..=14.0).contains(&hours).then_some(hours)
}

#[async_trait]
impl Device for AsiairMount {
    fn id(&self) -> DeviceId {
        self.inner.id.clone()
    }

    fn info(&self) -> DeviceInfo {
        let state = self.inner.state();
        let model = state.info.as_ref().and_then(|info| info.model.clone());
        let mut info = DeviceInfo::new(
            self.inner.id.clone(),
            DeviceKind::Mount,
            model.clone().unwrap_or_else(|| "ASIAIR mount".to_string()),
        );
        info.model = model;
        info.firmware = state.info.as_ref().and_then(|info| info.firmware.clone());
        info
    }

    /// Have the ASIAIR attach its mount, unless it is attached already,
    /// and, with a site configured, give the mount that site and see that
    /// it stays (which takes at least six seconds).
    ///
    /// A mount that is attached already is left as it is: attaching makes
    /// the ASIAIR forget its site.
    async fn connect(&self) -> Result<(), ScopinatorError> {
        self.inner.connect().await
    }

    /// Have the ASIAIR let go of the mount. The next attach will make it
    /// forget its site again.
    async fn disconnect(&self) -> Result<(), ScopinatorError> {
        self.inner.state().attached = false;
        self.inner
            .client
            .set_connected(false)
            .await
            .map_err(neutral)
    }

    /// Whether the mount was attached when this client last looked, over a
    /// connection that is up now.
    fn is_connected(&self) -> bool {
        self.inner.state().attached && self.inner.client.connection().state() == LinkState::Ready
    }

    async fn get_status(&self) -> Result<DeviceStatus, ScopinatorError> {
        let info = Device::info(self);
        Ok(DeviceStatus {
            connected: self.is_connected(),
            name: Some(info.name),
            description: info.firmware.map(|firmware| format!("firmware {firmware}")),
        })
    }
}

#[async_trait]
impl Mount for AsiairMount {
    /// Of date.
    async fn get_coordinates(&self) -> Result<Coordinates, ScopinatorError> {
        let pointing = self.inner.client.pointing().await.map_err(neutral)?;
        coordinates(pointing.ra_hours, pointing.dec_degrees)
    }

    /// The target is converted to the equinox of date and sent. A mount
    /// that refuses (the ASIAIR's code 300 is a known state of an AM5, and
    /// 268 means another move is under way) is the error, with the code;
    /// nothing is tried again.
    async fn slew_to_coordinates(&self, coords: &Coordinates) -> Result<(), ScopinatorError> {
        let target = self.inner.to_native(coords)?;
        // Before the request: a mount that gives up does so within some
        // 50 ms, and the event that says so must find the slew it is about.
        self.inner.state().slew = Slew::Accepted {
            ra_hours: target.ra_hours,
            dec_degrees: target.dec_degrees,
            events: false,
        };
        if let Err(error) = self.inner.client.goto(target).await {
            self.inner.state().slew = Slew::Idle;
            return Err(neutral(error));
        }
        {
            let mut state = self.inner.state();
            state.parked = false;
            state.parking = false;
        }
        self.inner.emit(EventType::SlewStarted, EventPayload::None);
        Ok(())
    }

    async fn abort_slew(&self) -> Result<(), ScopinatorError> {
        // An aborted slew may be reported as failed: not a failure to tell.
        {
            let mut state = self.inner.state();
            state.slew = Slew::Idle;
            state.parking = false;
        }
        self.inner.client.abort_slew().await.map_err(neutral)
    }

    /// For a slew started from here: true until the ASIAIR reports it
    /// complete. If the ASIAIR has reported nothing on it, the mount's
    /// state is read instead, and the slew is over when the mount is not
    /// being moved and is at the target. (That its position has stopped
    /// changing would not do: declination arrives seconds before right
    /// ascension.)
    ///
    /// With no slew started from here: whether the mount is being moved.
    async fn is_slewing(&self) -> Result<bool, ScopinatorError> {
        let slew = {
            let mut state = self.inner.state();
            match std::mem::replace(&mut state.slew, Slew::Idle) {
                Slew::Failed(message) => {
                    return Err(ScopinatorError::Backend(format!(
                        "the slew failed: {message}"
                    )));
                }
                other => {
                    state.slew = other.clone();
                    other
                }
            }
        };
        match slew {
            Slew::Accepted { events: true, .. } => Ok(true),
            Slew::Accepted {
                ra_hours,
                dec_degrees,
                events: false,
            } => {
                let info = self.inner.info().await?;
                let at_target = info.ra_hours.zip(info.dec_degrees).is_some_and(|here| {
                    separation_deg(here, (ra_hours, dec_degrees)) < AT_TARGET_DEG
                });
                if info.is_idle() != Some(true) || !at_target {
                    return Ok(true);
                }
                let mut state = self.inner.state();
                // Unless an event has said otherwise in the meantime.
                if state.slew
                    == (Slew::Accepted {
                        ra_hours,
                        dec_degrees,
                        events: false,
                    })
                {
                    state.slew = Slew::Idle;
                }
                Ok(matches!(state.slew, Slew::Accepted { .. }))
            }
            Slew::Idle | Slew::Failed(_) => Ok(self.inner.info().await?.is_idle() == Some(false)),
        }
    }

    /// True once a park started from here has ended, until this client
    /// moves the mount or sees it slew. The ASIAIR is not known to say
    /// whether a mount is parked, so a mount parked by anything else reads
    /// as not parked.
    async fn is_parked(&self) -> Result<bool, ScopinatorError> {
        Ok(self.inner.state().parked)
    }

    /// On a ZWO AM5 this is going to the home position.
    async fn park(&self) -> Result<(), ScopinatorError> {
        {
            let mut state = self.inner.state();
            state.parking = true;
            state.parked = false;
        }
        if let Err(error) = self.inner.client.park().await {
            self.inner.state().parking = false;
            return Err(neutral(error));
        }
        Ok(())
    }

    async fn sync_to_coordinates(&self, coords: &Coordinates) -> Result<(), ScopinatorError> {
        let position = self.inner.to_native(coords)?;
        self.inner.client.sync(position).await.map_err(neutral)
    }

    /// Positive on the primary axis is east, positive on the secondary is
    /// north.
    ///
    /// The mount moves at the rate that is selected on the ASIAIR, whatever
    /// the size of `speed`: how a rate is chosen is not known. **It keeps
    /// moving until [`stop_motion`](Mount::stop_motion)**; this backend has
    /// no safeguard that stops it. A speed of zero stops both axes, since
    /// the ASIAIR's stop is for the mount as a whole.
    async fn move_axis(&self, axis: MountAxis, speed: f64) -> Result<(), ScopinatorError> {
        if !(-1.0..=1.0).contains(&speed) {
            return Err(ScopinatorError::InvalidArgument(format!(
                "axis speed {speed} is not between -1 and 1"
            )));
        }
        if speed == 0.0 {
            return self.stop_motion().await;
        }
        let direction = match (axis, speed > 0.0) {
            (MountAxis::Primary, true) => Direction::East,
            (MountAxis::Primary, false) => Direction::West,
            (MountAxis::Secondary, true) => Direction::North,
            (MountAxis::Secondary, false) => Direction::South,
            (other, _) => return Err(ScopinatorError::NotSupported(format!("axis {other:?}"))),
        };
        self.inner.state().parked = false;
        self.inner
            .client
            .move_toward(direction, None)
            .await
            .map_err(neutral)
    }

    async fn stop_motion(&self) -> Result<(), ScopinatorError> {
        self.inner.client.stop_moving().await.map_err(neutral)
    }

    /// Wrong, with nothing to show it, while the ASIAIR has no site: see
    /// [`AsiairMount::site_is_set`].
    async fn get_alt_az(&self) -> Result<AltAzCoordinates, ScopinatorError> {
        let horizontal = self.inner.client.horizontal().await.map_err(neutral)?;
        AltAzCoordinates::new(
            horizontal.altitude_degrees,
            horizontal.azimuth_degrees.rem_euclid(360.0),
        )
        .map_err(|e| ScopinatorError::Backend(e.to_string()))
    }

    async fn set_tracking_rate(&self, rate: TrackingRate) -> Result<(), ScopinatorError> {
        let unsupported = || ScopinatorError::NotSupported(format!("the {rate:?} tracking rate"));
        let Some((_, mode)) = TRACK_MODES.iter().find(|(known, _)| *known == rate) else {
            return Err(unsupported());
        };
        let mut modes = self.inner.state().track_modes.clone();
        if modes.is_empty() {
            modes = self.inner.client.track_mode().await.map_err(neutral)?.list;
            self.inner.state().track_modes.clone_from(&modes);
        }
        if !modes.iter().any(|name| name == mode.name()) {
            return Err(unsupported());
        }
        self.inner
            .client
            .set_track_mode(*mode)
            .await
            .map_err(neutral)
    }

    /// The site the ASIAIR holds for the mount. Latitude 0, longitude 0 is
    /// what it holds when it has none, and is `NotReady`.
    async fn get_site(&self) -> Result<SiteLocation, ScopinatorError> {
        let site = self.inner.client.location().await.map_err(neutral)?;
        if site.is_zeroed() {
            return Err(ScopinatorError::NotReady(vec![Prerequisite::SiteLocation]));
        }
        SiteLocation::new(site.latitude_degrees, site.longitude_degrees)
            .map_err(|e| ScopinatorError::Backend(format!("the ASIAIR reports an {e}")))
    }

    /// Write the site and see that it stays, which takes at least six
    /// seconds: see [`AsiairMount`]. The ASIAIR keeps no elevation. The
    /// site also becomes the one given again after each attach.
    async fn set_site(&self, site: &SiteLocation) -> Result<(), ScopinatorError> {
        self.inner.hold_site(site).await?;
        self.inner.settings().site = Some(*site);
        Ok(())
    }

    async fn get_utc(&self) -> Result<DateTime<Utc>, ScopinatorError> {
        let info = self.inner.info().await?;
        let text = info.utc_time.as_deref().unwrap_or_default();
        parse_clock(text)
            .ok_or_else(|| ScopinatorError::Backend(format!("the mount's clock reads {text:?}")))
    }

    /// The offset from UTC that the ASIAIR holds is sent back as it is, or
    /// as none when it cannot be read.
    async fn set_utc(&self, time: DateTime<Utc>) -> Result<(), ScopinatorError> {
        let offset = match self.inner.info().await {
            Ok(info) => time_offset_hours(&info).unwrap_or(0.0),
            Err(_) => 0.0,
        };
        let utc = time.format("%Y-%m-%dT%H:%M:%S").to_string();
        self.inner
            .client
            .set_time(&utc, offset)
            .await
            .map_err(neutral)
    }

    async fn set_tracking(&self, enabled: bool) -> Result<(), ScopinatorError> {
        self.inner
            .client
            .set_tracking(enabled)
            .await
            .map_err(neutral)
    }

    async fn is_tracking(&self) -> Result<bool, ScopinatorError> {
        self.inner.client.tracking().await.map_err(neutral)
    }

    /// From what the mount said it can do when it was connected. Before
    /// that, nothing.
    fn capabilities(&self) -> MountCapabilities {
        let state = self.inner.state();
        let mut capabilities = MountCapabilities {
            equatorial_system: AIR_EPOCH,
            ..MountCapabilities::default()
        };
        let Some(named) = &state.capabilities else {
            return capabilities;
        };
        let has = |name: &str| named.iter().any(|capability| capability == name);
        capabilities.can_slew = has("goto");
        capabilities.can_sync = has("sync");
        capabilities.can_park = has("park");
        capabilities.can_move_axis = has("move");
        capabilities.can_track = true;
        capabilities.tracking_rates = TRACK_MODES
            .iter()
            .filter(|(_, mode)| state.track_modes.iter().any(|name| name == mode.name()))
            .map(|(rate, _)| *rate)
            .collect();
        capabilities.can_set_tracking_rate = capabilities.tracking_rates.len() > 1;
        capabilities.can_set_site = true;
        capabilities.can_set_time = true;
        capabilities
    }

    async fn get_mount_status(&self) -> Result<MountStatus, ScopinatorError> {
        let info = self.inner.info().await?;
        let (slewing, parked) = {
            let state = self.inner.state();
            (matches!(state.slew, Slew::Accepted { .. }), state.parked)
        };
        let tracking = info.tracking.unwrap_or(false);
        let slew_state = if slewing || info.is_idle() == Some(false) {
            SlewState::Slewing
        } else if parked {
            SlewState::Parked
        } else if tracking {
            SlewState::Tracking
        } else {
            SlewState::Idle
        };
        let tracking_rate = self
            .inner
            .client
            .track_mode()
            .await
            .ok()
            .and_then(|modes| modes.current())
            .and_then(|mode| {
                TRACK_MODES
                    .iter()
                    .find(|(_, known)| *known == mode)
                    .map(|(rate, _)| *rate)
            });
        let coordinates = info
            .ra_hours
            .zip(info.dec_degrees)
            .and_then(|(ra, dec)| coordinates(ra, dec).ok());
        Ok(MountStatus {
            slew_state,
            tracking_rate,
            coordinates,
            is_tracking: tracking,
        })
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use serde_json::json;

    use super::*;

    #[test]
    fn the_mounts_clock_is_read_as_the_asiair_writes_it() {
        let expected = Utc.with_ymd_and_hms(2026, 10, 3, 18, 2, 52).unwrap();
        assert_eq!(parse_clock("2026-10-03T18:02:52"), Some(expected));
        assert_eq!(parse_clock("2026-10-03 18:02:52"), Some(expected));
        assert_eq!(parse_clock(" 2026-10-03T18:02:52Z "), Some(expected));
        // As the reference writes it: no leading zeros.
        assert_eq!(
            parse_clock("2026-1-3T8:2:5"),
            Some(Utc.with_ymd_and_hms(2026, 1, 3, 8, 2, 5).unwrap())
        );
        // A mount that has lost its clock.
        assert_eq!(
            parse_clock("2000-01-01T00:03:10"),
            Some(Utc.with_ymd_and_hms(2000, 1, 1, 0, 3, 10).unwrap())
        );
        assert_eq!(parse_clock(""), None);
        assert_eq!(parse_clock("yesterday"), None);
    }

    #[test]
    fn the_offset_is_read_as_text_or_as_a_number_and_only_if_it_is_one() {
        let info = |offset: serde_json::Value| ScopeInfo {
            raw: json!({ "time_offset": offset })
                .as_object()
                .unwrap()
                .clone(),
            ..ScopeInfo::default()
        };
        assert_eq!(time_offset_hours(&info(json!("1"))), Some(1.0));
        assert_eq!(time_offset_hours(&info(json!("-0"))), Some(0.0));
        assert_eq!(time_offset_hours(&info(json!(-5.5))), Some(-5.5));
        assert_eq!(time_offset_hours(&info(json!("soon"))), None);
        assert_eq!(time_offset_hours(&info(json!(99))), None);
        assert_eq!(time_offset_hours(&ScopeInfo::default()), None);
    }

    #[test]
    fn separation_is_measured_on_the_sky() {
        assert!(separation_deg((23.999, 10.0), (0.001, 10.0)) < 0.05);
        assert!(separation_deg((1.0, 89.99), (2.0, 89.99)) < 0.05);
        assert!(separation_deg((1.0, 0.0), (1.1, 0.0)) > 1.0);
        assert!(separation_deg((1.0, 10.0), (1.0, 10.2)) > 0.1);
    }

    #[test]
    fn a_failure_is_told_with_what_the_asiair_said() {
        assert_eq!(
            failure_text(Some(300), Some("internal error")),
            "internal error (code 300)"
        );
        assert_eq!(failure_text(Some(300), None), "code 300");
        assert_eq!(failure_text(None, None), "no reason given");
    }
}
