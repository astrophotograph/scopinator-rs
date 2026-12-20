//! The ASIAIR's unprompted messages, typed.
//!
//! Each control service sends `{"Event": name, ...}` lines among its replies.
//! The ones the mount service (port 4400) is known to send are in
//! [`MountEvent`]. A name not known here is never an error: it is
//! [`MountEvent::Other`], with the message as it came.

use serde_json::Value;

/// How far an operation the ASIAIR reports on has got.
#[derive(Debug, Clone, PartialEq)]
pub enum ProgressState {
    /// `working`: under way. Repeated, with the position, while it lasts.
    Working,
    /// `complete`: done.
    Complete,
    /// `fail`: it will not happen. A goto the mount refuses fails within
    /// some 50 ms with code 300, `internal error`.
    Failed {
        code: Option<i64>,
        error: Option<String>,
    },
    /// A state not seen before, or none at all.
    Unknown(Option<String>),
}

/// A progress event: `ScopeGoto`, `ScopeHome` and their like.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub state: ProgressState,
    /// Milliseconds since the operation began.
    pub lapse_ms: Option<u64>,
    /// Where the mount is: right ascension in **hours**, of date.
    pub ra_hours: Option<f64>,
    /// Where the mount is: declination in **degrees**, of date.
    pub dec_degrees: Option<f64>,
    /// The event as it came.
    pub raw: Value,
}

impl Progress {
    fn parse(raw: &Value) -> Self {
        let state = match raw.get("state").and_then(Value::as_str) {
            Some("working") => ProgressState::Working,
            Some("complete") => ProgressState::Complete,
            Some("fail") => ProgressState::Failed {
                code: raw.get("code").and_then(Value::as_i64),
                error: raw.get("error").and_then(Value::as_str).map(str::to_string),
            },
            other => ProgressState::Unknown(other.map(str::to_string)),
        };
        Self {
            state,
            lapse_ms: raw.get("lapse_ms").and_then(Value::as_u64),
            ra_hours: raw.get("RA").and_then(Value::as_f64),
            dec_degrees: raw.get("Dec").and_then(Value::as_f64),
            raw: raw.clone(),
        }
    }

    /// Whether the operation is over, well or badly.
    pub fn is_final(&self) -> bool {
        matches!(
            self.state,
            ProgressState::Complete | ProgressState::Failed { .. }
        )
    }
}

/// An event of the mount service.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum MountEvent {
    /// `ScopeGoto`: a slew started by `scope_goto`. The request returns on
    /// acceptance; this is how the slew's end is learned. (Declination
    /// arrives seconds before right ascension, so a position that has
    /// stopped changing is not the end.)
    Goto(Progress),
    /// `ScopeHome`: the move started by `scope_park`, which on an AM5 is
    /// its "Go Home".
    Home(Progress),
    /// `OpenMount`: the mount being attached, after `set_connected`.
    OpenMount(Progress),
    /// `AutoReconnectMount`: seen with `OpenMount` when the app re-attaches
    /// the mount.
    AutoReconnectMount(Progress),
    /// Any other event: guiding's, and whatever is not known yet.
    Other { name: String, raw: Value },
}

impl MountEvent {
    /// Read an event. `None` only for a message with no `Event` name.
    pub fn parse(raw: &Value) -> Option<Self> {
        let name = raw.get("Event").and_then(Value::as_str)?;
        Some(match name {
            "ScopeGoto" => Self::Goto(Progress::parse(raw)),
            "ScopeHome" => Self::Home(Progress::parse(raw)),
            "OpenMount" => Self::OpenMount(Progress::parse(raw)),
            "AutoReconnectMount" => Self::AutoReconnectMount(Progress::parse(raw)),
            other => Self::Other {
                name: other.to_string(),
                raw: raw.clone(),
            },
        })
    }
}

/// How far an exposure has got.
#[derive(Debug, Clone, PartialEq)]
pub enum ExposureState {
    /// `start`. On the focus and video pages this is the only state: the
    /// camera free-runs there and no exposure ever completes.
    Start,
    /// `downloading`: exposed, being read out.
    Downloading,
    /// `complete`: the frame can be fetched from the image service.
    Complete,
    /// `fail`: 238 is `exposure failed`.
    Failed {
        code: Option<i64>,
        error: Option<String>,
    },
    /// A state not seen before, or none at all.
    Unknown(Option<String>),
}

/// How far the ASIAIR's own work on a frame (solving it, annotating it)
/// has got.
#[derive(Debug, Clone, PartialEq)]
pub enum StageState {
    Start,
    /// `solving`.
    Working,
    Complete,
    Failed {
        code: Option<i64>,
        error: Option<String>,
    },
    Unknown(Option<String>),
}

fn failure(raw: &Value) -> (Option<i64>, Option<String>) {
    (
        raw.get("code").and_then(Value::as_i64),
        raw.get("error").and_then(Value::as_str).map(str::to_string),
    )
}

fn stage(raw: &Value) -> StageState {
    match raw.get("state").and_then(Value::as_str) {
        Some("start") => StageState::Start,
        Some("solving" | "working") => StageState::Working,
        Some("complete") => StageState::Complete,
        Some("fail") => {
            let (code, error) = failure(raw);
            StageState::Failed { code, error }
        }
        other => StageState::Unknown(other.map(str::to_string)),
    }
}

/// An event of the main service (port 4700).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum MainEvent {
    /// `Exposure`: the main camera's exposure.
    Exposure { state: ExposureState, raw: Value },
    /// `FocuserMove`: the focuser moving. `reason` is there when the ASIAIR
    /// moved it for its own ends (`Go back to the init position`). Which
    /// field carries the position is not recorded: it is in `raw`.
    FocuserMove {
        state: Option<String>,
        reason: Option<String>,
        raw: Value,
    },
    /// `PlateSolve`: on the preview page the ASIAIR solves every frame, and
    /// drops an exposure started while it does.
    PlateSolve { state: StageState, raw: Value },
    /// `Annotate`: the step after the solve, on the preview page.
    Annotate { state: StageState, raw: Value },
    /// `PiStatus`: the ASIAIR's own health, sent every few seconds.
    PiStatus {
        /// `is_undervolt`: its supply has sagged.
        undervolt: Option<bool>,
        /// `is_over_current`.
        over_current: Option<bool>,
        /// `temp`: its temperature in °C.
        temperature_c: Option<f64>,
        raw: Value,
    },
    /// Any other event.
    Other { name: String, raw: Value },
}

impl MainEvent {
    /// Read an event. `None` only for a message with no `Event` name.
    pub fn parse(raw: &Value) -> Option<Self> {
        let name = raw.get("Event").and_then(Value::as_str)?;
        let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
        let raw_copy = raw.clone();
        Some(match name {
            "Exposure" => {
                let state = match raw.get("state").and_then(Value::as_str) {
                    Some("start") => ExposureState::Start,
                    Some("downloading") => ExposureState::Downloading,
                    Some("complete") => ExposureState::Complete,
                    Some("fail") => {
                        let (code, error) = failure(raw);
                        ExposureState::Failed { code, error }
                    }
                    other => ExposureState::Unknown(other.map(str::to_string)),
                };
                Self::Exposure {
                    state,
                    raw: raw_copy,
                }
            }
            "FocuserMove" => Self::FocuserMove {
                state: text("state"),
                reason: text("reason"),
                raw: raw_copy,
            },
            "PlateSolve" => Self::PlateSolve {
                state: stage(raw),
                raw: raw_copy,
            },
            "Annotate" => Self::Annotate {
                state: stage(raw),
                raw: raw_copy,
            },
            "PiStatus" => Self::PiStatus {
                undervolt: raw.get("is_undervolt").and_then(Value::as_bool),
                over_current: raw.get("is_over_current").and_then(Value::as_bool),
                temperature_c: raw.get("temp").and_then(Value::as_f64),
                raw: raw_copy,
            },
            other => Self::Other {
                name: other.to_string(),
                raw: raw_copy,
            },
        })
    }

    /// Whether this says the ASIAIR is busy with a frame it has taken
    /// (solving or annotating it), `Some(false)` when it says that work has
    /// ended, and `None` for an event that says neither.
    pub fn frame_work(&self) -> Option<bool> {
        match self {
            Self::PlateSolve { state, .. } | Self::Annotate { state, .. } => {
                Some(matches!(state, StageState::Start | StageState::Working))
            }
            _ => None,
        }
    }
}

/// The main service's events, read as [`MainEvent`]s.
pub struct MainEvents(pub(crate) tokio::sync::broadcast::Receiver<Value>);

impl MainEvents {
    /// The next event. An error when the connection is gone for good, or
    /// (`Lagged`) when this receiver fell too far behind and lost some.
    pub async fn recv(&mut self) -> Result<MainEvent, tokio::sync::broadcast::error::RecvError> {
        loop {
            if let Some(event) = MainEvent::parse(&self.0.recv().await?) {
                return Ok(event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_goto_that_works_and_then_completes() {
        let working = json!({"Event": "ScopeGoto", "Timestamp": "1.0", "state": "working",
            "lapse_ms": 1200, "RA": 5.5881, "Dec": -5.39});
        match MountEvent::parse(&working).unwrap() {
            MountEvent::Goto(progress) => {
                assert_eq!(progress.state, ProgressState::Working);
                assert_eq!(progress.lapse_ms, Some(1200));
                assert_eq!(progress.ra_hours, Some(5.5881));
                assert_eq!(progress.dec_degrees, Some(-5.39));
                assert!(!progress.is_final());
            }
            other => panic!("{other:?}"),
        }
        let complete = json!({"Event": "ScopeGoto", "state": "complete", "lapse_ms": 14400,
            "RA": 5.6, "Dec": -5.4});
        match MountEvent::parse(&complete).unwrap() {
            MountEvent::Goto(progress) => {
                assert_eq!(progress.state, ProgressState::Complete);
                assert!(progress.is_final());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_goto_the_mount_refuses() {
        let fail = json!({"Event": "ScopeGoto", "state": "fail", "error": "internal error",
            "code": 300, "lapse_ms": 42});
        match MountEvent::parse(&fail).unwrap() {
            MountEvent::Goto(progress) => {
                assert_eq!(
                    progress.state,
                    ProgressState::Failed {
                        code: Some(300),
                        error: Some("internal error".to_string())
                    }
                );
                assert!(progress.is_final());
                assert_eq!(progress.ra_hours, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn home_and_attach_events_have_their_own_variants() {
        let home = json!({"Event": "ScopeHome", "state": "working", "lapse_ms": 10, "Dec": 88.3});
        assert!(matches!(
            MountEvent::parse(&home),
            Some(MountEvent::Home(_))
        ));
        let open = json!({"Event": "OpenMount", "state": "complete"});
        assert!(matches!(
            MountEvent::parse(&open),
            Some(MountEvent::OpenMount(_))
        ));
        let auto = json!({"Event": "AutoReconnectMount"});
        match MountEvent::parse(&auto).unwrap() {
            MountEvent::AutoReconnectMount(progress) => {
                assert_eq!(progress.state, ProgressState::Unknown(None));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn what_is_not_known_is_kept_not_refused() {
        let guiding = json!({"Event": "GuidingDithered", "dx": 1.5, "dy": -0.5});
        match MountEvent::parse(&guiding).unwrap() {
            MountEvent::Other { name, raw } => {
                assert_eq!(name, "GuidingDithered");
                assert_eq!(raw, guiding);
            }
            other => panic!("{other:?}"),
        }
        // A state never seen, and fields of the wrong type: still an event.
        let odd = json!({"Event": "ScopeGoto", "state": "paused", "lapse_ms": "soon", "RA": null});
        match MountEvent::parse(&odd).unwrap() {
            MountEvent::Goto(progress) => {
                assert_eq!(
                    progress.state,
                    ProgressState::Unknown(Some("paused".to_string()))
                );
                assert_eq!(progress.lapse_ms, None);
                assert_eq!(progress.ra_hours, None);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(MountEvent::parse(&json!({"id": 1, "result": 0})), None);
    }

    #[test]
    fn an_exposure_that_completes_and_one_that_fails() {
        let states: Vec<ExposureState> = ["start", "downloading", "complete"]
            .iter()
            .map(|state| {
                match MainEvent::parse(&json!({"Event": "Exposure", "state": state})).unwrap() {
                    MainEvent::Exposure { state, .. } => state,
                    other => panic!("{other:?}"),
                }
            })
            .collect();
        assert_eq!(
            states,
            [
                ExposureState::Start,
                ExposureState::Downloading,
                ExposureState::Complete
            ]
        );
        let fail = json!({"Event": "Exposure", "state": "fail", "error": "exposure failed",
            "code": 238});
        match MainEvent::parse(&fail).unwrap() {
            MainEvent::Exposure { state, .. } => assert_eq!(
                state,
                ExposureState::Failed {
                    code: Some(238),
                    error: Some("exposure failed".to_string())
                }
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_work_after_a_preview_frame_is_told_from_the_rest() {
        let busy = |event: Value| MainEvent::parse(&event).unwrap().frame_work();
        assert_eq!(
            busy(json!({"Event": "PlateSolve", "state": "start"})),
            Some(true)
        );
        assert_eq!(
            busy(json!({"Event": "PlateSolve", "state": "solving"})),
            Some(true)
        );
        assert_eq!(
            busy(json!({"Event": "PlateSolve", "state": "complete"})),
            Some(false)
        );
        assert_eq!(
            busy(json!({"Event": "PlateSolve", "state": "fail", "code": 1})),
            Some(false)
        );
        assert_eq!(
            busy(json!({"Event": "Annotate", "state": "start"})),
            Some(true)
        );
        assert_eq!(
            busy(json!({"Event": "Annotate", "state": "complete"})),
            Some(false)
        );
        assert_eq!(
            busy(json!({"Event": "Exposure", "state": "complete"})),
            None
        );
    }

    #[test]
    fn focuser_and_status_events_and_unknown_ones() {
        let moved = json!({"Event": "FocuserMove", "state": "complete", "position": 5120,
            "reason": "Go back to the init position"});
        match MainEvent::parse(&moved).unwrap() {
            MainEvent::FocuserMove { state, reason, raw } => {
                assert_eq!(state.as_deref(), Some("complete"));
                assert_eq!(reason.as_deref(), Some("Go back to the init position"));
                assert_eq!(raw["position"], 5120);
            }
            other => panic!("{other:?}"),
        }
        let status = json!({"Event": "PiStatus", "is_undervolt": true, "is_over_current": false,
            "temp": 51.5});
        match MainEvent::parse(&status).unwrap() {
            MainEvent::PiStatus {
                undervolt,
                over_current,
                temperature_c,
                ..
            } => {
                assert_eq!(undervolt, Some(true));
                assert_eq!(over_current, Some(false));
                assert_eq!(temperature_c, Some(51.5));
            }
            other => panic!("{other:?}"),
        }
        match MainEvent::parse(&json!({"Event": "AutoFocus", "state": "start"})).unwrap() {
            MainEvent::Other { name, .. } => assert_eq!(name, "AutoFocus"),
            other => panic!("{other:?}"),
        }
        assert_eq!(MainEvent::parse(&json!({"result": 0})), None);
    }
}
