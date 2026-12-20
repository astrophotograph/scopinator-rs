//! The focuser's requests on the main service (port 4700), typed.
//!
//! Positions are absolute steps. `move_focuser` returns on acceptance; the
//! move is over when `get_focuser_state` says `idle` (an EAF does about
//! 2.1 ms a step). The ASIAIR applies no backlash compensation of its own
//! here (`get_focuser_info` reports `backlash: 0`); arriving from one side
//! is for the caller.
//!
//! From `focus/eafmove.py`, `focus/focus.py` and `lib/eaf.py` of
//! <https://github.com/cpius/air-control> (an EAF, firmware 3.8.1).

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::camera::{object, unexpected};
use crate::connection::ControlConnection;
use crate::error::AsiairError;
use crate::event::MainEvents;

/// The reply to `get_focuser_state`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FocuserState {
    /// `close` when no focuser is open, `idle` when one is and is still.
    pub state: Option<String>,
    /// The reply as it came.
    pub raw: Map<String, Value>,
}

impl FocuserState {
    /// Whether a focuser is open: the state is something other than
    /// `close`. `None` when the reply did not say.
    pub fn is_open(&self) -> Option<bool> {
        self.state.as_deref().map(|state| state != "close")
    }

    /// Whether the focuser is open and still.
    pub fn is_idle(&self) -> Option<bool> {
        self.state.as_deref().map(|state| state == "idle")
    }
}

/// The reply to `get_focuser_info`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FocuserInfo {
    /// `max_step`: the highest position (100000 on an EAF as shipped).
    pub max_step: Option<i64>,
    /// `backlash`: the compensation the ASIAIR applies, in steps.
    pub backlash: Option<i64>,
    /// `temperature`: the focuser's sensor, in °C.
    pub temperature_c: Option<f64>,
    /// The reply as it came.
    pub raw: Map<String, Value>,
}

/// The focuser's requests. See the [module](self).
#[derive(Clone)]
pub struct FocuserClient {
    connection: Arc<ControlConnection>,
}

impl FocuserClient {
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

    /// `open_focuser([id])`: open the focuser with that id (0 for the
    /// first). By id, not by name: a name is refused with 524. It takes a
    /// second or two to come up.
    pub async fn open(&self, id: u32) -> Result<(), AsiairError> {
        self.call("open_focuser", Some(json!([id]))).await.map(drop)
    }

    /// `close_focuser`.
    pub async fn close(&self) -> Result<(), AsiairError> {
        self.call("close_focuser", None).await.map(drop)
    }

    /// `get_focuser_state`: whether a focuser is open, and whether it is
    /// moving.
    pub async fn state(&self) -> Result<FocuserState, AsiairError> {
        let raw = object(
            "get_focuser_state",
            self.call("get_focuser_state", None).await?,
        )?;
        Ok(FocuserState {
            state: raw.get("state").and_then(Value::as_str).map(str::to_string),
            raw,
        })
    }

    /// `get_focuser_position`: where the focuser is, in steps.
    pub async fn position(&self) -> Result<i64, AsiairError> {
        let method = "get_focuser_position";
        let reply = self.call(method, None).await?;
        reply.as_i64().ok_or_else(|| unexpected(method, &reply))
    }

    /// `get_focuser_info`: its range, backlash setting and temperature.
    pub async fn info(&self) -> Result<FocuserInfo, AsiairError> {
        let raw = object(
            "get_focuser_info",
            self.call("get_focuser_info", None).await?,
        )?;
        Ok(FocuserInfo {
            max_step: raw.get("max_step").and_then(Value::as_i64),
            backlash: raw.get("backlash").and_then(Value::as_i64),
            temperature_c: raw.get("temperature").and_then(Value::as_f64),
            raw,
        })
    }

    /// `move_focuser([position])`: go to that step. Returns on acceptance.
    /// The range is the caller's to check against
    /// [`FocuserInfo::max_step`].
    pub async fn move_to(&self, position: u32) -> Result<(), AsiairError> {
        self.call("move_focuser", Some(json!([position])))
            .await
            .map(drop)
    }

    /// `stop_focuser`: stop a move. The name is from the app's command
    /// table and has not been seen to work: a 103 here means it is wrong.
    pub async fn stop(&self) -> Result<(), AsiairError> {
        self.call("stop_focuser", None).await.map(drop)
    }
}
