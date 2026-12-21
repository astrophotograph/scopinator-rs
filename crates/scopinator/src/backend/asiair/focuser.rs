//! The focuser an ASIAIR has open, as a neutral focuser.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use scopinator_asiair::AirErrorCode;
use scopinator_asiair::connection::LinkState;
use scopinator_asiair::event::MainEvent;
use scopinator_asiair::focuser::{FocuserClient, FocuserInfo};
use scopinator_types::{DeviceId, DeviceInfo, DeviceKind, FocuserPosition};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

use super::neutral;
use crate::device::capabilities::FocuserCapabilities;
use crate::device::status::DeviceStatus;
use crate::device::traits::{Device, Focuser};
use crate::error::ScopinatorError;
use crate::event::{EventPayload, EventType, UnifiedEvent, UnifiedEventBus};

/// How long an [`AsiairFocuser`] waits for the ASIAIR to do what it does in
/// its own time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AsiairFocuserTiming {
    /// How long the ASIAIR gets to open the focuser (a second or two has
    /// been seen).
    pub open_timeout: Duration,
    /// How often it is asked whether the focuser is open.
    pub open_poll: Duration,
    /// For this long after a move was accepted, a focuser that says it is
    /// still, away from where it was sent, is taken not to have started.
    pub start_grace: Duration,
    /// The time between two reads of the position, when nothing else says
    /// whether the focuser is moving.
    pub position_gap: Duration,
}

impl Default for AsiairFocuserTiming {
    fn default() -> Self {
        Self {
            open_timeout: Duration::from_secs(10),
            open_poll: Duration::from_millis(250),
            start_grace: Duration::from_millis(500),
            position_gap: Duration::from_millis(250),
        }
    }
}

struct Settings {
    /// Which of the ASIAIR's focusers: 0 is the first.
    focuser: u32,
    timing: AsiairFocuserTiming,
}

/// The move started from here.
#[derive(Debug, Clone, PartialEq)]
enum Move {
    /// None, or one that has ended.
    Idle,
    /// Accepted, and not seen to end.
    Accepted { target: i32, accepted: Instant },
    /// Ended badly; the next `is_moving` says so.
    Failed(String),
}

#[derive(Debug)]
struct State {
    /// The focuser was opened, or found open, by `connect`.
    open: bool,
    info: Option<FocuserInfo>,
    moving: Move,
}

struct Inner {
    id: DeviceId,
    backend_id: DeviceId,
    client: FocuserClient,
    event_bus: Arc<UnifiedEventBus>,
    settings: Mutex<Settings>,
    state: Mutex<State>,
}

/// The focuser an ASIAIR drives (a ZWO EAF).
///
/// Positions are absolute steps, from 0 to the focuser's `max_step`. A move
/// returns when the ASIAIR has accepted it.
///
/// Things to know about this focuser:
///
/// - **No backlash compensation.** Neither this backend nor the ASIAIR
///   (its `backlash` setting reads 0) takes up the slack of the gears: a
///   program that needs repeatable positions arrives from one side itself.
/// - How the ASIAIR reports the end of a move is only partly known. Its
///   `FocuserMove` event ends a move here when it says `complete` or
///   `fail`; otherwise [`is_moving`](Focuser::is_moving) asks the focuser's
///   state, and if that does not tell either, reads the position twice.
/// - [`halt`](Focuser::halt) uses a request whose name has not been seen to
///   work. If the ASIAIR does not know it, `halt` is `NotSupported`.
/// - Nothing here has been run against a real ASIAIR yet.
pub struct AsiairFocuser {
    inner: Arc<Inner>,
    watcher: tokio::task::JoinHandle<()>,
}

impl AsiairFocuser {
    /// The focuser on the main service's `client` connection, of the
    /// backend whose id is `backend_id` (`asiair:<host>`). Nothing is sent
    /// until [`connect`](Device::connect).
    pub fn new(
        client: FocuserClient,
        backend_id: &DeviceId,
        event_bus: Arc<UnifiedEventBus>,
    ) -> Self {
        let inner = Arc::new(Inner {
            id: DeviceId::new(format!("{backend_id}:focuser")),
            backend_id: backend_id.clone(),
            client,
            event_bus,
            settings: Mutex::new(Settings {
                focuser: 0,
                timing: AsiairFocuserTiming::default(),
            }),
            state: Mutex::new(State {
                open: false,
                info: None,
                moving: Move::Idle,
            }),
        });
        // Listening from now on, so that no event of a move is missed.
        let watcher = tokio::spawn(watch(Arc::clone(&inner)));
        Self { inner, watcher }
    }

    /// Which of the ASIAIR's focusers to open, by its number: 0, the
    /// default, is the first. (The ASIAIR refuses a focuser's name.)
    pub fn with_focuser(self, id: u32) -> Self {
        self.inner.settings().focuser = id;
        self
    }

    pub fn with_timing(self, timing: AsiairFocuserTiming) -> Self {
        self.inner.settings().timing = timing;
        self
    }

    /// The ASIAIR's own focuser requests, for what the neutral trait does
    /// not cover.
    pub fn client(&self) -> &FocuserClient {
        &self.inner.client
    }
}

impl Drop for AsiairFocuser {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

/// A position the ASIAIR gives, as the neutral trait's steps.
fn steps(position: i64) -> Result<i32, ScopinatorError> {
    i32::try_from(position).map_err(|_| {
        ScopinatorError::Backend(format!("the ASIAIR reports focuser position {position}"))
    })
}

impl Inner {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settings(&self) -> std::sync::MutexGuard<'_, Settings> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn timing(&self) -> AsiairFocuserTiming {
        self.settings().timing
    }

    fn emit(&self, event_type: EventType, payload: EventPayload) {
        self.event_bus
            .emit(UnifiedEvent::new(self.backend_id.clone(), event_type, payload).about("focuser"));
    }

    /// The far end of the travel, if the focuser has said.
    fn max_position(&self) -> Option<i32> {
        let max = self.state().info.as_ref()?.max_step?;
        i32::try_from(max).ok()
    }

    /// Open the focuser unless one is open, wait until it is, and learn
    /// its range.
    async fn connect(&self) -> Result<(), ScopinatorError> {
        let is_open = async || -> Result<bool, ScopinatorError> {
            Ok(self.client.state().await.map_err(neutral)?.is_open() == Some(true))
        };
        if !is_open().await? {
            let (focuser, timing) = {
                let settings = self.settings();
                (settings.focuser, settings.timing)
            };
            self.client.open(focuser).await.map_err(neutral)?;
            let deadline = Instant::now() + timing.open_timeout;
            while !is_open().await? {
                if Instant::now() >= deadline {
                    return Err(ScopinatorError::Backend(format!(
                        "the ASIAIR has not opened focuser {focuser} within {:?}",
                        timing.open_timeout
                    )));
                }
                tokio::time::sleep(timing.open_poll).await;
            }
        }
        let info = self.client.info().await.ok();
        let mut state = self.state();
        state.open = true;
        state.info = info;
        Ok(())
    }

    async fn position(&self) -> Result<i32, ScopinatorError> {
        steps(self.client.position().await.map_err(neutral)?)
    }

    async fn move_to(&self, position: i32) -> Result<(), ScopinatorError> {
        let max = self.max_position();
        if position < 0 || max.is_some_and(|max| position > max) {
            return Err(ScopinatorError::OutOfRange(match max {
                Some(max) => format!("focuser position {position} (0..={max})"),
                None => format!("focuser position {position}"),
            }));
        }
        let target = u32::try_from(position).unwrap_or_default();
        // Before the request, so that the first event finds its move.
        self.state().moving = Move::Accepted {
            target: position,
            accepted: Instant::now(),
        };
        if let Err(error) = self.client.move_to(target).await {
            self.state().moving = Move::Idle;
            return Err(neutral(error));
        }
        Ok(())
    }

    /// Whether the focuser is moving, by what it says of itself.
    async fn moving_now(&self) -> Result<bool, ScopinatorError> {
        // A failure to tell first.
        let moving = {
            let mut state = self.state();
            match std::mem::replace(&mut state.moving, Move::Idle) {
                Move::Failed(message) => {
                    return Err(ScopinatorError::Backend(format!(
                        "the focuser move failed: {message}"
                    )));
                }
                other => {
                    state.moving = other.clone();
                    other
                }
            }
        };
        let timing = self.timing();
        let still = match self.client.state().await.map_err(neutral)?.state {
            Some(state) => state == "idle",
            // The state does not say: has the position changed?
            None => {
                let before = self.position().await?;
                tokio::time::sleep(timing.position_gap).await;
                before == self.position().await?
            }
        };
        if !still {
            return Ok(true);
        }
        if let Move::Accepted { target, accepted } = moving {
            // Accepted a moment ago and not there: it has yet to start.
            if accepted.elapsed() < timing.start_grace && self.position().await? != target {
                return Ok(true);
            }
            let mut state = self.state();
            if state.moving == moving {
                state.moving = Move::Idle;
            }
        }
        Ok(false)
    }

    /// The main service has a new socket. The ASIAIR may have restarted:
    /// if it has, the focuser is closed.
    async fn restored(&self) {
        if !self.state().open {
            return;
        }
        match self.client.state().await {
            Ok(state) if state.is_open() == Some(false) => {
                tracing::warn!(focuser = %self.id, "the ASIAIR came back with its focuser closed; opening it again");
                if let Err(error) = self.connect().await {
                    tracing::warn!(focuser = %self.id, %error, "the focuser could not be opened again");
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::debug!(focuser = %self.id, %error, "get_focuser_state failed after a reconnect");
            }
        }
    }

    fn on_event(&self, event: &MainEvent) {
        let MainEvent::FocuserMove { state, raw, .. } = event else {
            return;
        };
        let mut held = self.state();
        let Move::Accepted { target, .. } = held.moving else {
            return;
        };
        match state.as_deref() {
            Some("complete") => {
                held.moving = Move::Idle;
                drop(held);
                self.emit(
                    EventType::FocuserMoveCompleted,
                    EventPayload::FocuserPosition(target),
                );
            }
            Some("fail") => {
                let message = match (
                    raw.get("error").and_then(serde_json::Value::as_str),
                    raw.get("code").and_then(serde_json::Value::as_i64),
                ) {
                    (Some(error), Some(code)) => format!("{error} (code {code})"),
                    (Some(error), None) => error.to_string(),
                    (None, Some(code)) => format!("code {code}"),
                    (None, None) => "no reason given".to_string(),
                };
                held.moving = Move::Failed(message.clone());
                drop(held);
                self.emit(
                    EventType::Error,
                    EventPayload::Error {
                        code: -1,
                        message,
                        kind: Some("focuser move".into()),
                    },
                );
            }
            // Under way, or a state not known here: the focuser's own
            // state decides.
            _ => {}
        }
    }
}

/// Follow the main service's events, and its reconnects, for as long as
/// the focuser exists.
async fn watch(inner: Arc<Inner>) {
    let connection = Arc::clone(inner.client.connection());
    let mut events = inner.client.events();
    let mut states = connection.watch_state();
    let mut session = connection.session();
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(event) => inner.on_event(&event),
                Err(RecvError::Lagged(_)) => {}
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
impl Device for AsiairFocuser {
    fn id(&self) -> DeviceId {
        self.inner.id.clone()
    }

    fn info(&self) -> DeviceInfo {
        DeviceInfo::new(self.inner.id.clone(), DeviceKind::Focuser, "ASIAIR focuser")
    }

    /// Have the ASIAIR open the focuser, unless one is open already.
    async fn connect(&self) -> Result<(), ScopinatorError> {
        self.inner.connect().await
    }

    /// Have the ASIAIR close the focuser.
    async fn disconnect(&self) -> Result<(), ScopinatorError> {
        {
            let mut state = self.inner.state();
            state.open = false;
            state.moving = Move::Idle;
        }
        self.inner.client.close().await.map_err(neutral)
    }

    /// Whether the focuser was open when this client last looked, over a
    /// connection that is up now.
    fn is_connected(&self) -> bool {
        self.inner.state().open && self.inner.client.connection().state() == LinkState::Ready
    }

    async fn get_status(&self) -> Result<DeviceStatus, ScopinatorError> {
        Ok(DeviceStatus {
            connected: self.is_connected(),
            name: Some("ASIAIR focuser".to_string()),
            description: None,
        })
    }
}

#[async_trait]
impl Focuser for AsiairFocuser {
    /// From what the focuser said of itself when it was connected.
    fn capabilities(&self) -> FocuserCapabilities {
        let has_temperature = self
            .inner
            .state()
            .info
            .as_ref()
            .is_some_and(|info| info.temperature_c.is_some());
        FocuserCapabilities {
            absolute: true,
            max_position: self.inner.max_position(),
            has_temperature,
            ..FocuserCapabilities::default()
        }
    }

    async fn focuser_position(&self) -> Result<FocuserPosition, ScopinatorError> {
        let position = self.inner.position().await?;
        let info = self.inner.client.info().await.ok();
        let is_moving = self
            .inner
            .client
            .state()
            .await
            .ok()
            .and_then(|state| state.is_idle())
            .is_some_and(|idle| !idle);
        Ok(FocuserPosition {
            position,
            max_position: self.inner.max_position(),
            temperature: info.and_then(|info| info.temperature_c),
            is_moving,
        })
    }

    /// A position outside the focuser's range is `OutOfRange`, and nothing
    /// is sent.
    async fn move_to(&self, position: i32) -> Result<(), ScopinatorError> {
        self.inner.move_to(position).await
    }

    /// From where the focuser is now.
    async fn move_relative(&self, offset: i32) -> Result<(), ScopinatorError> {
        let here = self.inner.position().await?;
        let target = here.checked_add(offset).ok_or_else(|| {
            ScopinatorError::OutOfRange(format!("focuser position {here} moved by {offset}"))
        })?;
        self.inner.move_to(target).await
    }

    async fn is_moving(&self) -> Result<bool, ScopinatorError> {
        self.inner.moving_now().await
    }

    /// `NotSupported` if the ASIAIR does not know the request: see
    /// [`AsiairFocuser`].
    async fn halt(&self) -> Result<(), ScopinatorError> {
        match self.inner.client.stop().await {
            Ok(()) => {
                self.inner.state().moving = Move::Idle;
                Ok(())
            }
            Err(error) if error.device_code() == Some(AirErrorCode::MethodNotFound) => Err(
                ScopinatorError::NotSupported("stopping a focuser move on this ASIAIR".to_string()),
            ),
            Err(error) => Err(neutral(error)),
        }
    }
}
