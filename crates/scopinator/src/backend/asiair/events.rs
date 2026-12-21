//! What an ASIAIR reports, as the events every backend emits.
//!
//! One task per backend listens to the mount service and, with a key, the
//! main service, and puts on the event bus what their events mean. Each
//! event carries the instrument's id (`asiair:<host>`) and, as its source,
//! the device it is about. The devices keep their own account of the same
//! reports for their state; the events are emitted here and nowhere else,
//! with two exceptions that need what only the mount knows: `Parked`, which
//! is a "go home" that was asked for as a park, and the error of a mount
//! that could not be attached again.
//!
//! | The ASIAIR says | Event |
//! | --- | --- |
//! | `ScopeGoto` `working`, the first of a slew | `SlewStarted` |
//! | `ScopeGoto` `complete` | `SlewCompleted`, with the position if given |
//! | `ScopeGoto` `fail` | `SlewFailed` |
//! | `ScopeHome` `fail` | `Error` (`park`) |
//! | `Exposure` `start` | `ExposureStarted` |
//! | `Exposure` `complete` | `ExposureCompleted`, then `ImageReady` |
//! | `Exposure` `fail` | `Error` (`exposure`) |
//! | `FocuserMove` `complete` | `FocuserMoveCompleted`, with the position if given |
//! | `FocuserMove` `fail` | `Error` (`focuser move`) |
//! | a control connection lost | `Disconnected`, once until all are back |
//! | all control connections back | `Connected` |
//!
//! Everything else (`PlateSolve`, `Annotate`, `PiStatus`, guiding) is not
//! translated. These events come from whatever drives the ASIAIR: a slew
//! started in the phone app is reported like one started here.

use std::sync::Arc;

use scopinator_asiair::connection::{ControlConnection, LinkState};
use scopinator_asiair::event::{ExposureState, MainEvent, MountEvent, Progress, ProgressState};
use scopinator_types::DeviceId;
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};

use super::mount::coordinates;
use crate::event::{EventPayload, EventType, UnifiedEvent, UnifiedEventBus};

/// The text of a failure the ASIAIR reports.
pub(super) fn failure_text(code: Option<i64>, error: Option<&str>) -> String {
    match (code, error) {
        (Some(code), Some(error)) => format!("{error} (code {code})"),
        (Some(code), None) => format!("code {code}"),
        (None, Some(error)) => error.to_string(),
        (None, None) => "no reason given".to_string(),
    }
}

fn failure(code: Option<i64>, error: Option<&str>, kind: &str) -> EventPayload {
    EventPayload::Error {
        code: code.and_then(|code| i32::try_from(code).ok()).unwrap_or(-1),
        message: failure_text(code, error),
        kind: Some(kind.into()),
    }
}

/// Turns one ASIAIR's events into unified ones.
struct Translator {
    backend: DeviceId,
    bus: Arc<UnifiedEventBus>,
    /// A slew has been reported under way and not yet ended.
    slewing: bool,
}

impl Translator {
    fn emit(&self, device: &str, event_type: EventType, payload: EventPayload) {
        self.bus
            .emit(UnifiedEvent::new(self.backend.clone(), event_type, payload).about(device));
    }

    fn instrument(&self, event_type: EventType) {
        self.bus.emit(UnifiedEvent::new(
            self.backend.clone(),
            event_type,
            EventPayload::None,
        ));
    }

    fn on_mount(&mut self, event: &MountEvent) {
        match event {
            MountEvent::Goto(progress) => self.on_goto(progress),
            MountEvent::Home(Progress {
                state: ProgressState::Failed { code, error },
                ..
            }) => self.emit(
                "mount",
                EventType::Error,
                failure(*code, error.as_deref(), "park"),
            ),
            _ => {}
        }
    }

    fn on_goto(&mut self, progress: &Progress) {
        match &progress.state {
            ProgressState::Working => {
                if !std::mem::replace(&mut self.slewing, true) {
                    self.emit("mount", EventType::SlewStarted, EventPayload::None);
                }
            }
            ProgressState::Complete => {
                self.slewing = false;
                let position = progress
                    .ra_hours
                    .zip(progress.dec_degrees)
                    .and_then(|(ra, dec)| coordinates(ra, dec).ok())
                    .map_or(EventPayload::None, EventPayload::Coordinates);
                self.emit("mount", EventType::SlewCompleted, position);
            }
            ProgressState::Failed { code, error } => {
                self.slewing = false;
                self.emit(
                    "mount",
                    EventType::SlewFailed,
                    failure(*code, error.as_deref(), "slew"),
                );
            }
            ProgressState::Unknown(_) => {}
        }
    }

    fn on_main(&mut self, event: &MainEvent) {
        match event {
            MainEvent::Exposure { state, .. } => match state {
                ExposureState::Start => {
                    self.emit("camera", EventType::ExposureStarted, EventPayload::None);
                }
                ExposureState::Complete => {
                    self.emit("camera", EventType::ExposureCompleted, EventPayload::None);
                    self.emit("camera", EventType::ImageReady, EventPayload::None);
                }
                ExposureState::Failed { code, error } => self.emit(
                    "camera",
                    EventType::Error,
                    failure(*code, error.as_deref(), "exposure"),
                ),
                _ => {}
            },
            MainEvent::FocuserMove { state, raw, .. } => match state.as_deref() {
                Some("complete") => {
                    // Which field carries the position is not recorded.
                    let position = raw
                        .get("position")
                        .and_then(Value::as_i64)
                        .and_then(|position| i32::try_from(position).ok())
                        .map_or(EventPayload::None, EventPayload::FocuserPosition);
                    self.emit("focuser", EventType::FocuserMoveCompleted, position);
                }
                Some("fail") => self.emit(
                    "focuser",
                    EventType::Error,
                    failure(
                        raw.get("code").and_then(Value::as_i64),
                        raw.get("error").and_then(Value::as_str),
                        "focuser move",
                    ),
                ),
                _ => {}
            },
            _ => {}
        }
    }
}

/// The control connections of one ASIAIR, as one link: up when all of them
/// are.
struct Link {
    connections: Vec<Arc<ControlConnection>>,
    /// The sockets last seen, so that a reconnect too brief to be seen
    /// down still counts.
    sessions: Vec<u64>,
    up: bool,
}

impl Link {
    fn all_ready(&self) -> bool {
        self.connections
            .iter()
            .all(|connection| connection.state() == LinkState::Ready)
    }

    fn sessions_now(&self) -> Vec<u64> {
        self.connections
            .iter()
            .map(|connection| connection.session())
            .collect()
    }
}

/// The next event of an optional subscription; never, without one.
async fn next(events: &mut Option<broadcast::Receiver<Value>>) -> Result<Value, RecvError> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

/// A change of an optional connection's state; never, without one.
async fn changed(states: &mut Option<watch::Receiver<LinkState>>) -> bool {
    match states {
        Some(states) => states.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// Translate the events of the ASIAIR `backend` until its connections are
/// shut down. `Connected` is emitted at once: the connections are up.
pub(super) fn spawn(
    backend: DeviceId,
    bus: Arc<UnifiedEventBus>,
    mount: Arc<ControlConnection>,
    main: Option<Arc<ControlConnection>>,
) -> tokio::task::JoinHandle<()> {
    // Subscribed before the task runs, so that nothing sent meanwhile is
    // missed.
    let mut mount_events = Some(mount.subscribe());
    let mut main_events = main.as_ref().map(|main| main.subscribe());
    let mut mount_states = mount.watch_state();
    let mut main_states = main.as_ref().map(|main| main.watch_state());
    let mut link = Link {
        connections: std::iter::once(mount).chain(main).collect(),
        sessions: Vec::new(),
        up: true,
    };
    link.sessions = link.sessions_now();
    let mut translator = Translator {
        backend,
        bus,
        slewing: false,
    };
    tokio::spawn(async move {
        translator.instrument(EventType::Connected);
        loop {
            let link_changed = tokio::select! {
                event = next(&mut mount_events) => {
                    match event {
                        Ok(raw) => {
                            if let Some(event) = MountEvent::parse(&raw) {
                                translator.on_mount(&event);
                            }
                        }
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => mount_events = None,
                    }
                    false
                }
                event = next(&mut main_events) => {
                    match event {
                        Ok(raw) => {
                            if let Some(event) = MainEvent::parse(&raw) {
                                translator.on_main(&event);
                            }
                        }
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => main_events = None,
                    }
                    false
                }
                alive = mount_states.changed() => {
                    if alive.is_err() {
                        return;
                    }
                    true
                }
                alive = changed(&mut main_states) => {
                    if !alive {
                        main_states = None;
                    }
                    true
                }
            };
            if !link_changed {
                continue;
            }
            let ready = link.all_ready();
            let sessions = link.sessions_now();
            let was_away = sessions != link.sessions;
            if link.up && (!ready || was_away) {
                link.up = false;
                // A slew's end cannot be heard over a lost connection.
                translator.slewing = false;
                translator.instrument(EventType::Disconnected);
            }
            if !link.up && ready {
                link.up = true;
                link.sessions = sessions;
                translator.instrument(EventType::Connected);
            }
        }
    })
}
