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
}
