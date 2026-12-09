use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::auth::{InteropKey, Verification};
use crate::command::params::{
    Direction, PolarAlignParams, SetTimeParams, SetUserLocationParams, SettingParams,
    SpeedMoveParams, StartViewParams, ViewPlan,
};
use crate::command::{Command, ImagingCommand, RawMarker};
use crate::connection::control::{self, ClientRequest, Link, LinkState};
use crate::connection::imaging::{self, ImageFrame};
use crate::error::{ErrorCode, SeestarError};
use crate::event::{SeestarEvent, ViewPlanEventData};
use crate::protocol::json_rpc::{CONTROL_PORT, IMAGING_PORT, WIDE_CONTROL_PORT, WIDE_IMAGING_PORT};
use crate::response::CommandResponse;

/// Configuration for connecting to a Seestar telescope.
#[derive(Default, Clone)]
pub struct SeestarConfig {
    /// RSA interoperability key for the `verify_client` challenge/response
    /// handshake (present on firmware 6.70 and later).
    ///
    /// With a key the control socket is verified at connect and requests are
    /// sent without the `verify` marker. With `None` the client falls back to
    /// the marker where the device still serves it; a device that does not
    /// fails with [`SeestarError::VerificationRequired`]. See
    /// [`SeestarClient::verification`].
    pub interop_key: Option<InteropKey>,
    /// How long [`SeestarClient::send_command`] waits for a response before
    /// returning [`SeestarError::Timeout`]. Defaults to [`DEFAULT_RESPONSE_TIMEOUT`].
    pub response_timeout: Option<Duration>,
    /// Whether to set the telescope's clock each time the control connection
    /// is established. Off by default. See [`ClockSync`].
    pub clock_sync: ClockSync,
}

/// What a client calls itself to the telescope: `cli_name` and `cli_uuid`,
/// sent with `set_setting`.
///
/// The telescope lists the clients connected to it by these when it is in
/// guest mode. Outside guest mode a Seestar S30 (firmware 9.75) accepts them
/// and shows nothing for it. The id should be different for each
/// connection; this library does not make one up.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct ClientIdentity {
    pub name: Option<String>,
    pub uuid: Option<String>,
}

impl ClientIdentity {
    /// An identity with a name and no id.
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            uuid: None,
        }
    }

    pub fn with_uuid(mut self, uuid: impl Into<String>) -> Self {
        self.uuid = Some(uuid.into());
        self
    }

    /// The `set_setting` parameters, or `None` if there is nothing to say.
    pub(crate) fn params(&self) -> Option<serde_json::Value> {
        let mut members = serde_json::Map::new();
        if let Some(uuid) = &self.uuid {
            members.insert("cli_uuid".into(), uuid.clone().into());
        }
        if let Some(name) = &self.name {
            members.insert("cli_name".into(), name.clone().into());
        }
        (!members.is_empty()).then_some(serde_json::Value::Object(members))
    }
}

/// The telescope's own Wi-Fi network, from
/// [`SeestarClient::access_point`].
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AccessPoint {
    /// The network's name.
    pub ssid: String,
    /// Its password, when the telescope gave it.
    pub password: Option<String>,
}

impl std::fmt::Debug for AccessPoint {
    /// The password is not printed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessPoint")
            .field("ssid", &self.ssid)
            .field("password", &self.password.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

/// Setting the telescope's clock at connect.
///
/// The telescope works out where targets are from its own clock. One that
/// has never been set (a Seestar S30 on firmware 9.75 read 2020) accepts a
/// goto and then does not slew, without reporting an error. The official app
/// sets the clock on every connect; this client does so only when asked,
/// because it is a write to the device.
#[derive(Debug, Clone, Copy, Default)]
pub enum ClockSync {
    /// Leave the telescope's clock alone.
    #[default]
    Off,
    /// Set it to this computer's time as UTC. This also sets the telescope's
    /// time zone to `UTC`, replacing whatever zone it had, which changes the
    /// local times it shows and records.
    Utc,
    /// Set it to whatever this function returns, called at each connect.
    /// Use it to send local time with the telescope's own zone name.
    With(fn() -> SetTimeParams),
}

impl ClockSync {
    /// The time to send now, if any.
    pub(crate) fn time(self) -> Option<SetTimeParams> {
        match self {
            Self::Off => None,
            Self::Utc => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                Some(SetTimeParams::from_unix_utc(now))
            }
            Self::With(provider) => Some(provider()),
        }
    }
}

/// What happened to one setting sent with [`SeestarClient::set_setting`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingOutcome {
    /// The device accepted it, or the value read back afterwards matches.
    Applied,
    /// The device answered 109 "unexpected param" and the value could not be
    /// confirmed by reading the settings back: either `get_setting` does not
    /// report this setting, or it reports a different value.
    ///
    /// This only arises on a connection that needs the `verify` marker, where
    /// the marker itself draws a 109 on every `set_setting`. The setting may
    /// have been applied, or its name may be unknown to this firmware.
    Unconfirmed,
    /// The device rejected it with this error.
    Rejected { code: i32, message: String },
}

/// The outcome for one member of a [`SeestarClient::set_setting`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingResult {
    /// The setting's wire name, e.g. `stack_after_goto`.
    pub key: String,
    pub outcome: SettingOutcome,
}

impl SettingResult {
    pub fn is_applied(&self) -> bool {
        self.outcome == SettingOutcome::Applied
    }
}

impl SettingOutcome {
    /// The device's error code, if the setting was rejected.
    pub fn error_code(&self) -> Option<ErrorCode> {
        match self {
            Self::Rejected { code, .. } => Some(ErrorCode::from(*code)),
            Self::Applied | Self::Unconfirmed => None,
        }
    }
}

/// True if `actual` (a value read back from the device) agrees with
/// `expected` (the value that was set). Objects need only contain the expected
/// members; numbers compare by value; a boolean matches a number by
/// truthiness, since the firmware takes and reports either for a flag.
fn setting_matches(actual: &serde_json::Value, expected: &serde_json::Value) -> bool {
    use serde_json::Value;
    let flag = |v: &Value| match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().map(|f| f != 0.0),
        _ => None,
    };
    match (actual, expected) {
        (Value::Object(a), Value::Object(e)) => e
            .iter()
            .all(|(k, ev)| a.get(k).is_some_and(|av| setting_matches(av, ev))),
        (Value::Number(a), Value::Number(e)) => a.as_f64() == e.as_f64(),
        (Value::Bool(_), Value::Number(_)) | (Value::Number(_), Value::Bool(_)) => {
            flag(actual) == flag(expected)
        }
        _ => actual == expected,
    }
}

/// Default command response timeout.
pub const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long [`SeestarClient::shutdown`] waits for the connections to close.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a connection may go without receiving anything, once the
/// telescope has sent something on it, before it is taken for dead, closed
/// and opened again.
///
/// A telescope answers the heartbeat sent every 5 seconds on each
/// connection, so a healthy one is never quiet for this long. One that hangs
/// or drops off the network without closing its sockets is: this is what
/// notices it. Commands waiting for a reply then fail with
/// [`SeestarError::Disconnected`], and
/// [`SeestarClient::is_control_connected`] (or
/// [`is_imaging_connected`](SeestarClient::is_imaging_connected)) is false
/// until the reconnect succeeds.
pub const RECEIVE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long one write to the telescope may wait before the connection is
/// taken for dead, closed and opened again. A write waits only when the
/// telescope has stopped taking data.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// `id` used for client-issued imaging-port commands. The device echoes its
/// low byte in every reply header, and stream frames repeat the id of
/// `begin_streaming`.
const IMAGING_CMD_ID: u64 = imaging::request_id::STREAM as u64;

/// Client for communicating with a Seestar smart telescope.
///
/// The client manages two TCP connections (control port 4700 and imaging
/// port 4800), automatic heartbeats, command-response correlation, and
/// reconnection.
///
/// # Example
///
/// ```no_run
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// use scopinator_seestar::client::SeestarClient;
/// use scopinator_seestar::command::Command;
///
/// let client = SeestarClient::connect("192.168.1.100".parse()?).await?;
///
/// let response = client.send_command(Command::GetDeviceState).await?;
/// println!("device state: {:?}", response);
///
/// client.shutdown().await;
/// # Ok(())
/// # }
/// ```
pub struct SeestarClient {
    /// Channel to send requests to the control writer task.
    request_tx: mpsc::Sender<ClientRequest>,
    /// Sender side of the event broadcast (for subscribing).
    event_tx: broadcast::Sender<SeestarEvent>,
    /// Sender side of the frame broadcast (for subscribing).
    frame_tx: broadcast::Sender<Arc<ImageFrame>>,
    /// Channel to send raw JSON commands to the imaging port (port 4800).
    imaging_cmd_tx: mpsc::Sender<Vec<u8>>,
    /// Whether the control connection is alive.
    control_connected: Arc<AtomicBool>,
    /// Verification state of the control connection.
    link: Arc<Link>,
    /// Whether the imaging connection is alive.
    imaging_connected: Arc<AtomicBool>,
    /// Shutdown signal.
    shutdown_tx: watch::Sender<bool>,
    /// The two connection tasks, until `shutdown` has waited for them.
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Per-command response timeout.
    response_timeout: Duration,
    /// Serializes one-shot image requests and counts them for id allocation.
    /// Only one may be outstanding: the device builds compressed replies in a
    /// single fixed-name scratch file.
    image_requests: tokio::sync::Mutex<u8>,
}

impl SeestarClient {
    /// Connect to a Seestar telescope at the given IP address.
    ///
    /// This starts background tasks for the control and imaging connections.
    /// The connections will automatically reconnect on failure.
    pub async fn connect(ip: Ipv4Addr) -> Result<Self, SeestarError> {
        let control_addr = SocketAddr::V4(SocketAddrV4::new(ip, CONTROL_PORT));
        let imaging_addr = SocketAddr::V4(SocketAddrV4::new(ip, IMAGING_PORT));

        Self::connect_internal(ip, control_addr, imaging_addr, SeestarConfig::default()).await
    }

    /// Connect with a [`SeestarConfig`] (e.g. to supply an interop key for firmware 7.18+).
    pub async fn connect_with_config(
        ip: Ipv4Addr,
        config: SeestarConfig,
    ) -> Result<Self, SeestarError> {
        let control_addr = SocketAddr::V4(SocketAddrV4::new(ip, CONTROL_PORT));
        let imaging_addr = SocketAddr::V4(SocketAddrV4::new(ip, IMAGING_PORT));

        Self::connect_internal(ip, control_addr, imaging_addr, config).await
    }

    /// Connect to the **wide camera** of a two-camera Seestar: its own imager
    /// process on control port 4702 and image port 4804.
    ///
    /// The wide camera is a second device in most respects. It has its own
    /// verification gate (the same key works), its own view (`SecondView`,
    /// started with `iscope_start_view` on this connection, which does not
    /// move the mount) and its own settings. Its frames come from
    /// `begin_streaming` on its image port; on the S30 it only streams, and
    /// one-shot image requests answer "there is no image now".
    ///
    /// Whether a device has one is reported by
    /// [`DeviceSummary::has_second_camera`](crate::DeviceSummary) on the main
    /// connection. Connecting to a one-camera device simply never connects.
    pub async fn connect_wide(ip: Ipv4Addr, config: SeestarConfig) -> Result<Self, SeestarError> {
        let control_addr = SocketAddr::V4(SocketAddrV4::new(ip, WIDE_CONTROL_PORT));
        let imaging_addr = SocketAddr::V4(SocketAddrV4::new(ip, WIDE_IMAGING_PORT));

        Self::connect_internal(ip, control_addr, imaging_addr, config).await
    }

    /// Connect with explicit addresses (useful for proxies or custom ports).
    pub async fn connect_with_ports(
        ip: Ipv4Addr,
        control_addr: SocketAddr,
        imaging_addr: SocketAddr,
    ) -> Result<Self, SeestarError> {
        Self::connect_internal(ip, control_addr, imaging_addr, SeestarConfig::default()).await
    }

    /// Connect with explicit addresses and a [`SeestarConfig`].
    pub async fn connect_with_ports_and_config(
        ip: Ipv4Addr,
        control_addr: SocketAddr,
        imaging_addr: SocketAddr,
        config: SeestarConfig,
    ) -> Result<Self, SeestarError> {
        Self::connect_internal(ip, control_addr, imaging_addr, config).await
    }

    async fn connect_internal(
        _ip: Ipv4Addr, // reserved — may be used for source binding in future
        control_addr: SocketAddr,
        imaging_addr: SocketAddr,
        config: SeestarConfig,
    ) -> Result<Self, SeestarError> {
        let (request_tx, request_rx) = mpsc::channel::<ClientRequest>(256);
        let (event_tx, _) = broadcast::channel::<SeestarEvent>(256);
        let (frame_tx, _) = broadcast::channel::<Arc<ImageFrame>>(32);
        let (imaging_cmd_tx, imaging_cmd_rx) = mpsc::channel::<Vec<u8>>(64);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let control_connected = Arc::new(AtomicBool::new(false));
        let link = Arc::new(Link::default());
        let imaging_connected = Arc::new(AtomicBool::new(false));

        let interop_key = config.interop_key.map(Arc::new);
        let response_timeout = config.response_timeout.unwrap_or(DEFAULT_RESPONSE_TIMEOUT);
        let clock_sync = config.clock_sync;

        let mut tasks = Vec::with_capacity(2);

        // Spawn control connection task
        {
            let event_tx = event_tx.clone();
            let connected = Arc::clone(&control_connected);
            let shutdown_rx = shutdown_rx.clone();
            let interop_key = interop_key.clone();
            let link = Arc::clone(&link);

            tasks.push(tokio::spawn(async move {
                control::run(
                    control_addr,
                    request_rx,
                    event_tx,
                    connected,
                    shutdown_rx,
                    control::Options {
                        interop_key,
                        clock_sync,
                    },
                    link,
                )
                .await;
            }));
        }

        // Spawn imaging connection task
        {
            let frame_tx = frame_tx.clone();
            let connected = Arc::clone(&imaging_connected);
            let shutdown_rx = shutdown_rx.clone();

            tasks.push(tokio::spawn(async move {
                imaging::run(
                    imaging_addr,
                    frame_tx,
                    connected,
                    shutdown_rx,
                    imaging_cmd_rx,
                )
                .await;
            }));
        }

        info!(
            "client started, connecting to {control_addr} (control) and {imaging_addr} (imaging)"
        );

        Ok(Self {
            request_tx,
            event_tx,
            frame_tx,
            imaging_cmd_tx,
            control_connected,
            link,
            imaging_connected,
            shutdown_tx,
            tasks: std::sync::Mutex::new(tasks),
            response_timeout,
            image_requests: tokio::sync::Mutex::new(0),
        })
    }

    /// Send a command and wait for the response.
    ///
    /// Fails at once with [`SeestarError::VerificationRequired`] if the device
    /// is known to need an interop key that is not configured, and with
    /// [`SeestarError::ConnectionLimit`] while the device is refusing the
    /// connection for having too many clients.
    pub async fn send_command(&self, cmd: Command) -> Result<CommandResponse, SeestarError> {
        if let Some(error) = self.link.get().blocking_error() {
            return Err(error);
        }

        let (response_tx, response_rx) = oneshot::channel();

        let request = ClientRequest {
            command: cmd,
            response_tx,
        };

        self.request_tx
            .send(request)
            .await
            .map_err(|_| SeestarError::Disconnected)?;

        match tokio::time::timeout(self.response_timeout, response_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(SeestarError::Disconnected),
            Err(_) => Err(SeestarError::Timeout(self.response_timeout)),
        }
    }

    /// Send a command and return the result, failing on non-zero response codes.
    pub async fn send_and_validate(&self, cmd: Command) -> Result<serde_json::Value, SeestarError> {
        let response = self.send_command(cmd).await?;
        response
            .into_result()
            .map_err(|e| SeestarError::CommandFailed {
                code: e.code,
                message: e.message,
            })
    }

    /// Replace the plan the device holds with `plan` and start it.
    ///
    /// A view plan is a schedule of targets the telescope works through by
    /// itself: it slews, focuses and stacks without further commands, so only
    /// start one when the telescope is free to move. The device holds a
    /// single plan, the same one the official app shows as saved; this
    /// overwrites it. The clock must be right, since targets start at
    /// minutes after the device's local midnight.
    ///
    /// A success reply means the plan worker started. Progress arrives as
    /// `ViewPlan` and `Target` events. Fails with code 536 if a plan is
    /// already running and 268 if a view is active.
    pub async fn set_view_plan(&self, plan: ViewPlan) -> Result<serde_json::Value, SeestarError> {
        self.send_and_validate(Command::SetViewPlan(Box::new(plan)))
            .await
    }

    /// Start the plan the device already holds.
    pub async fn restart_view_plan(&self) -> Result<serde_json::Value, SeestarError> {
        self.send_and_validate(Command::RestartViewPlan).await
    }

    /// Stop the running plan and keep it on the device.
    pub async fn stop_view_plan(&self) -> Result<serde_json::Value, SeestarError> {
        self.send_and_validate(Command::StopViewPlan).await
    }

    /// Stop the running plan with `clear_view_plan`.
    ///
    /// This also **removes the plan the device holds**. On firmware 6.70 and
    /// 9.75 the device reports no plan afterwards, and on 9.75 a restart
    /// then fails with 207 (both observed). The protocol specification says
    /// 9.31 keeps the plan. Use [`stop_view_plan`](Self::stop_view_plan) to
    /// stop and keep the plan.
    pub async fn clear_view_plan(&self) -> Result<serde_json::Value, SeestarError> {
        self.send_and_validate(Command::ClearViewPlan).await
    }

    /// The plan the device holds and its state, from `iscope_get_app_state`.
    /// `None` if the device holds no plan.
    ///
    /// This is where to read how a plan is doing (seestar-spec, plan
    /// scheduling R26a to R26c, firmware 9.75):
    ///
    /// - The plan's own `state` is `working` from start to end, through the
    ///   waits between targets as well; `complete`, `fail` and `cancel` are
    ///   where it ends.
    /// - The view state of `get_view_state` is **not** the plan's. Each
    ///   target runs in a view that is stopped when its time is up, so that
    ///   state reads `cancel` at every hand-off between targets, and a
    ///   finished view lingers until the next one starts. A poller that
    ///   takes it for the plan sees a plan "cancelled" that is running.
    /// - The target reported is the most recent one, running or not, and
    ///   its result in the plan's list can lag behind a target that is
    ///   still under way.
    /// - Reading a plan that has ended can make the telescope save it and
    ///   write its report, once. It never starts or stops one.
    pub async fn view_plan_state(&self) -> Result<Option<ViewPlanEventData>, SeestarError> {
        let state = self
            .send_raw_and_validate("iscope_get_app_state", None)
            .await?;
        match state.get("ViewPlan") {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(plan) => Ok(Some(serde_json::from_value(plan.clone())?)),
        }
    }

    /// The name and password of the telescope's own Wi-Fi network, from
    /// `get_device_state`.
    ///
    /// Firmware 9.75 and later send the password as a protected string
    /// (`enc1`), which needs the session of the handshake's key envelope:
    /// so an interop key, and a connection made with it. Without one such
    /// a device leaves the password out, and it is `None` here. Older
    /// firmware sends it as it is. A protected string that cannot be opened
    /// is an error.
    ///
    /// Reading only: this crate has no call that changes the telescope's
    /// network. Read this way on a Seestar S30 on firmware 9.75.
    pub async fn access_point(&self) -> Result<AccessPoint, SeestarError> {
        let state = self
            .send_raw_and_validate(
                "get_device_state",
                Some(serde_json::json!({"keys": ["ap"]})),
            )
            .await?;
        let ap = state
            .get("ap")
            .ok_or_else(|| SeestarError::MalformedResponse {
                id: 0,
                reason: "the device state has no access point section".to_string(),
                raw: String::new(),
            })?;
        let text = |name: &str| ap.get(name).and_then(|value| value.as_str());
        let ssid = text("ssid").unwrap_or_default().to_string();
        let password = match text("passwd") {
            None => None,
            Some(token) if crate::rpc1::is_field(token) => {
                let context = crate::rpc1::FieldContext::access_point_password(&ssid);
                match self.link.open_field(token, &context) {
                    Some(Ok(password)) => Some(password),
                    Some(Err(e)) => {
                        return Err(SeestarError::AuthFailed(format!(
                            "the access point's password could not be read: {e}"
                        )));
                    }
                    None => {
                        return Err(SeestarError::AuthFailed(
                            "the access point's password is protected and this connection has \
                             no session to read it with"
                                .to_string(),
                        ));
                    }
                }
            }
            Some(plain) => Some(plain.to_string()),
        };
        Ok(AccessPoint { ssid, password })
    }

    /// Send any control method by name and wait for the response.
    ///
    /// This is the escape hatch for the methods the firmware has that
    /// [`Command`] does not model (the protocol specification lists several
    /// hundred). `params` are sent exactly as given; `None` sends none. The
    /// request is framed like any modeled command: on a connection that
    /// relies on the `verify` marker the marker is added by the shape of the
    /// params, and on a verified connection nothing is added. For a method
    /// that takes no params but reads a positional element, use
    /// [`send_raw_with`](Self::send_raw_with) and [`RawMarker::Object`].
    ///
    /// Nothing is checked: the method name, the params and what they do to
    /// the telescope are the caller's responsibility. Some firmware methods
    /// are destructive (formatting storage, factory reset); this crate gives
    /// them no typed wrapper on purpose, and this call will send them if
    /// asked.
    pub async fn send_raw(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<CommandResponse, SeestarError> {
        self.send_raw_with(method, params, RawMarker::Auto).await
    }

    /// [`send_raw`](Self::send_raw) with a choice of how the `verify` marker
    /// is attached on a connection that needs one.
    pub async fn send_raw_with(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
        marker: RawMarker,
    ) -> Result<CommandResponse, SeestarError> {
        self.send_command(Command::Raw {
            method: method.to_string(),
            params,
            marker,
        })
        .await
    }

    /// [`send_raw`](Self::send_raw), returning the result and failing on a
    /// non-zero response code.
    pub async fn send_raw_and_validate(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, SeestarError> {
        self.send_and_validate(Command::Raw {
            method: method.to_string(),
            params,
            marker: RawMarker::Auto,
        })
        .await
    }

    /// Tell the telescope who this client is, now and again each time the
    /// control connection is re-established.
    ///
    /// With the connection up, the identity is sent and the telescope's
    /// answer returned: older firmware has been seen to refuse these
    /// settings. Before the connection is up it is only remembered, and
    /// goes out at connect without its reply being checked, as it does at
    /// every reconnect.
    pub async fn set_identity(&self, identity: ClientIdentity) -> Result<(), SeestarError> {
        let params = identity.params();
        self.link.set_identity(identity);
        match params {
            Some(params) if self.is_control_connected() => self
                .send_raw_and_validate("set_setting", Some(params))
                .await
                .map(|_| ()),
            _ => Ok(()),
        }
    }

    /// The identity given to [`set_identity`](Self::set_identity), if any.
    pub fn identity(&self) -> Option<ClientIdentity> {
        self.link.identity()
    }

    /// Subscribe to telescope events.
    pub fn subscribe_events(&self) -> broadcast::Receiver<SeestarEvent> {
        self.event_tx.subscribe()
    }

    /// Subscribe to imaging frames.
    pub fn subscribe_frames(&self) -> broadcast::Receiver<Arc<ImageFrame>> {
        self.frame_tx.subscribe()
    }

    /// Send a raw JSON command to the imaging port (port 4800).
    ///
    /// `msg` should be the JSON payload without a trailing newline — the
    /// `\r\n` terminator is appended automatically.
    pub async fn send_imaging_command(&self, mut msg: Vec<u8>) -> Result<(), SeestarError> {
        msg.extend_from_slice(b"\r\n");
        self.imaging_cmd_tx
            .send(msg)
            .await
            .map_err(|_| SeestarError::Disconnected)
    }

    /// Send a typed [`ImagingCommand`] to the imaging port (4800).
    ///
    /// Fire-and-forget: the scope replies with binary frames (via
    /// [`subscribe_frames`](Self::subscribe_frames)), not a correlated response,
    /// so this returns as soon as the command is queued for the socket. For
    /// arbitrary/raw payloads use [`send_imaging_command`](Self::send_imaging_command).
    pub async fn send_imaging(&self, cmd: ImagingCommand) -> Result<(), SeestarError> {
        self.send_imaging_command(cmd.serialize(IMAGING_CMD_ID))
            .await
    }

    /// Request one image on the imaging port and wait for its reply.
    ///
    /// For [`ImagingCommand::GetStackedImage`],
    /// [`GetCurrentImage`](ImagingCommand::GetCurrentImage) and
    /// [`GetPhotometryImage`](ImagingCommand::GetPhotometryImage). The reply
    /// is matched by the request id the device echoes in the frame header,
    /// so frames of a running stream (or a heartbeat echo) are never taken
    /// for it. Use [`ImageFrame::image_bytes`] to get the pixel data, which
    /// inflates a zip-compressed reply.
    ///
    /// Errors: [`SeestarError::ImageRequest`] with the device's message when
    /// it refuses (e.g. `there is no image now`), [`SeestarError::Timeout`]
    /// when no reply arrives within the response timeout. Requests are
    /// serialized; a second caller waits for the first to finish.
    pub async fn request_image(
        &self,
        cmd: ImagingCommand,
    ) -> Result<Arc<ImageFrame>, SeestarError> {
        use imaging::request_id;

        let mut counter = self.image_requests.lock().await;
        let first = match cmd {
            ImagingCommand::GetStackedImage => request_id::STACK_FIRST,
            _ => request_id::ONE_SHOT_FIRST,
        };
        let id = first + *counter % request_id::BLOCK_LEN;
        *counter = counter.wrapping_add(1);

        // Subscribe before sending so the reply cannot be missed.
        let mut frames = self.subscribe_frames();
        self.send_imaging_command(cmd.serialize(u64::from(id)))
            .await?;

        let deadline = tokio::time::Instant::now() + self.response_timeout;
        loop {
            let frame = match tokio::time::timeout_at(deadline, frames.recv()).await {
                Err(_) => return Err(SeestarError::Timeout(self.response_timeout)),
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err(SeestarError::Disconnected);
                }
                // Skipped frames were stream frames we were not waiting for.
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Ok(frame)) => frame,
            };
            if frame.header.request_id != id {
                continue;
            }
            if let Some(message) = frame.error_text() {
                return Err(SeestarError::ImageRequest(message.into_owned()));
            }
            if !frame.payload_kind().is_image() {
                return Err(SeestarError::Protocol(format!(
                    "{} answered with {:?} instead of an image",
                    cmd.method(),
                    frame.payload_kind()
                )));
            }
            return Ok(frame);
        }
    }

    /// Fetch the stacked image ([`ImagingCommand::GetStackedImage`] through
    /// [`request_image`](Self::request_image)).
    pub async fn get_stacked_image(&self) -> Result<Arc<ImageFrame>, SeestarError> {
        self.request_image(ImagingCommand::GetStackedImage).await
    }

    /// Start the live imaging frame stream.
    ///
    /// Convenience for [`send_imaging`](Self::send_imaging) with
    /// [`ImagingCommand::BeginStreaming`]. This goes to the **imaging port
    /// (4800)** — the only place the telescope accepts it; on the control port
    /// (4700) it is rejected with code 103. In star mode the scope then pushes
    /// full-resolution raw frames (`FrameKind::Preview`); solar/moon/planet/
    /// scenery modes use a separate RTSP stream instead.
    ///
    /// Call this after entering a view with
    /// [`Command::IscopeStartView`] on
    /// the control port — `begin_streaming` starts the frame pipe, not the view.
    pub async fn begin_streaming(&self) -> Result<(), SeestarError> {
        self.send_imaging(ImagingCommand::BeginStreaming).await
    }

    /// Change device settings and report what happened to each one.
    ///
    /// On a connection verified by the handshake (an interop key is
    /// configured) this is one `set_setting` request: code 0 applies every
    /// member, and any other code is returned as
    /// [`SeestarError::CommandFailed`]. The firmware does not roll back, so
    /// members ahead of the rejected one may already have been applied.
    ///
    /// On a connection that relies on the `verify` marker, the firmware
    /// answers every `set_setting` with 109 because of the marker, whether or
    /// not it applied the setting. There each member is sent in its own
    /// request, and a 109 is resolved by reading the settings back with
    /// `get_setting`: a matching value is [`SettingOutcome::Applied`],
    /// anything else [`SettingOutcome::Unconfirmed`]. Other error codes are
    /// [`SettingOutcome::Rejected`].
    ///
    /// Results are in the order the settings were sent (alphabetical by wire
    /// name). `Err` is returned only for transport failures, or for a
    /// rejected request on a verified connection.
    pub async fn set_setting(
        &self,
        params: SettingParams,
    ) -> Result<Vec<SettingResult>, SeestarError> {
        let serde_json::Value::Object(members) = serde_json::to_value(&params)? else {
            return Err(SeestarError::Protocol(
                "set_setting params did not serialize to an object".to_string(),
            ));
        };
        if members.is_empty() {
            return Ok(Vec::new());
        }

        if self.verification() == Some(Verification::Handshake) {
            self.send_and_validate(Command::SetSetting(params)).await?;
            return Ok(members
                .into_iter()
                .map(|(key, _)| SettingResult {
                    key,
                    outcome: SettingOutcome::Applied,
                })
                .collect());
        }

        // One member per request, so that an error belongs to one setting.
        let mut results = Vec::with_capacity(members.len());
        let mut unconfirmed = false;
        for (key, value) in &members {
            let single: SettingParams =
                serde_json::from_value(serde_json::json!({ key.as_str(): value }))?;
            let resp = self.send_command(Command::SetSetting(single)).await?;
            let outcome = match resp.code {
                0 => SettingOutcome::Applied,
                code if ErrorCode::from(code) == ErrorCode::UnexpectedParam => {
                    unconfirmed = true;
                    SettingOutcome::Unconfirmed
                }
                code => SettingOutcome::Rejected {
                    code,
                    message: resp.error.unwrap_or_default(),
                },
            };
            results.push(SettingResult {
                key: key.clone(),
                outcome,
            });
        }

        if unconfirmed {
            let current = self.send_and_validate(Command::GetSetting).await?;
            for result in &mut results {
                if result.outcome == SettingOutcome::Unconfirmed
                    && current
                        .get(&result.key)
                        .is_some_and(|actual| setting_matches(actual, &members[&result.key]))
                {
                    result.outcome = SettingOutcome::Applied;
                }
            }
        }
        Ok(results)
    }

    /// Slew to a target and start viewing it (a "goto").
    ///
    /// `ra_hours` is right ascension in **hours** (0..24) and `dec_deg`
    /// declination in degrees. This sends `iscope_start_view` in star mode
    /// with the target, which is how the firmware slews to coordinates.
    ///
    /// The telescope needs a correct clock and location to find the target.
    /// With a wrong clock it can accept the request, enter star view and not
    /// slew at all, without reporting an error (seen on firmware 9.75 with
    /// an unset clock); [`startup`](Self::startup) sets both. The
    /// coordinates are taken as epoch of date (JNow) according to the
    /// protocol specification, not J2000.
    ///
    /// A successful reply means the request was accepted, not that the scope
    /// has arrived. The slew, plate solve and re-centring are reported by
    /// `AutoGoto` / `ScopeGoto` events (see
    /// [`subscribe_events`](Self::subscribe_events)); cancel with
    /// [`Command::IscopeStopView`] and [`StopStage::AutoGoto`](crate::command::params::StopStage::AutoGoto).
    pub async fn goto(
        &self,
        target_name: &str,
        ra_hours: f64,
        dec_deg: f64,
    ) -> Result<CommandResponse, SeestarError> {
        self.send_command(Command::IscopeStartView(StartViewParams::goto(
            target_name,
            ra_hours,
            dec_deg,
        )))
        .await
    }

    /// Manually jog the mount toward a cardinal [`Direction`].
    ///
    /// This is an **open-loop** motor move (`scope_speed_move`) — unlike a goto
    /// it needs no polar alignment. `level` is the speed gear, `percent` the
    /// speed (`0` stops), `dur_sec` the run time; the scope auto-stops after
    /// `dur_sec`. The direction→angle mapping is verified for **EQ mode** on
    /// firmware 6.70 (see [`Direction`]); call [`stop_jog`](Self::stop_jog) to
    /// halt early.
    pub async fn jog(
        &self,
        direction: Direction,
        level: i32,
        percent: i32,
        dur_sec: i32,
    ) -> Result<CommandResponse, SeestarError> {
        self.send_command(Command::ScopeSpeedMove(SpeedMoveParams::toward(
            direction, level, percent, dur_sec,
        )))
        .await
    }

    /// Stop manual jogging immediately (`scope_speed_move` with `percent = 0`).
    pub async fn stop_jog(&self) -> Result<CommandResponse, SeestarError> {
        self.send_command(Command::ScopeSpeedMove(SpeedMoveParams::stop()))
            .await
    }

    /// Start the telescope's auto-focus routine (`start_auto_focuse` — the
    /// firmware's spelling is intentional).
    ///
    /// Auto-focus requires the scope to be polar-aligned and able to see stars;
    /// it fails from a fresh, unaligned park. Use
    /// [`stop_auto_focus`](Self::stop_auto_focus) to cancel an in-progress run.
    pub async fn start_auto_focus(&self) -> Result<CommandResponse, SeestarError> {
        self.send_command(Command::StartAutoFocus).await
    }

    /// Cancel an in-progress auto-focus routine (`stop_auto_focuse`).
    pub async fn stop_auto_focus(&self) -> Result<CommandResponse, SeestarError> {
        self.send_command(Command::StopAutoFocus).await
    }

    /// Send the basic startup commands: set the telescope clock (UTC, from the
    /// local system clock) and the observing location, then return the
    /// device's activation status.
    ///
    /// This does **not** perform polar alignment — call
    /// [`start_polar_align`](Self::start_polar_align) separately (EQ mode, clear
    /// sky). For a specific local time-zone string, build the [`SetTimeParams`]
    /// yourself and send [`Command::PiSetTime`] instead of using this helper.
    ///
    /// Returns `true` if the device reports itself **activated**
    /// (`pi_is_verified`). Despite the method's name this is a property of the
    /// device, not of this connection: it says nothing about whether this
    /// socket passed verification. For that see
    /// [`verification`](Self::verification).
    pub async fn startup(&self, lat: f64, lon: f64) -> Result<bool, SeestarError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        self.send_and_validate(Command::PiSetTime(SetTimeParams::from_unix_utc(now)))
            .await?;
        self.send_and_validate(Command::SetUserLocation(SetUserLocationParams {
            lat,
            lon,
            force: true,
        }))
        .await?;
        // `pi_is_verified` returns a bare boolean `result` (some firmware nests
        // it under `is_verified`); treat anything else as not activated.
        let resp = self.send_command(Command::PiIsVerified).await?;
        Ok(resp
            .result
            .as_ref()
            .and_then(|r| {
                r.as_bool()
                    .or_else(|| r.get("is_verified").and_then(|v| v.as_bool()))
            })
            .unwrap_or(false))
    }

    /// Trigger EQ-mode 3-point polar alignment ("3PPA", `start_polar_align`).
    ///
    /// Requires the mount to be in EQ mode and able to see stars (it images and
    /// plate-solves); it fails otherwise. `restart` begins a fresh alignment;
    /// `dec_pos_index` selects the declination position for the points.
    pub async fn start_polar_align(
        &self,
        restart: bool,
        dec_pos_index: i32,
    ) -> Result<CommandResponse, SeestarError> {
        self.send_command(Command::StartPolarAlign(PolarAlignParams {
            restart,
            dec_pos_index,
        }))
        .await
    }

    /// How the current control connection passes the device's verification
    /// gate, or `None` while it is not connected.
    ///
    /// Negotiated afresh on every (re)connect.
    pub fn verification(&self) -> Option<Verification> {
        match self.link.get() {
            LinkState::Negotiated(mode) => Some(mode),
            LinkState::Unknown | LinkState::KeyRequired | LinkState::ConnectionLimit => None,
        }
    }

    /// The device's firmware version (`firmware_ver_int`, e.g. 2670 for
    /// 6.70), once known. It is requested as soon as the control connection
    /// is up, so it is available shortly after
    /// [`wait_for_connection`](Self::wait_for_connection) returns.
    pub fn firmware_version(&self) -> Option<scopinator_types::FirmwareVersion> {
        self.link.firmware()
    }

    /// What the device has reported about itself: firmware, model, optics,
    /// sensor size and capability flags. Fields are `None` until a
    /// `get_device_state` reply has carried them; the client requests one as
    /// soon as the control connection is up.
    pub fn device_info(&self) -> crate::response::DeviceSummary {
        self.link.device()
    }

    /// The device's product model (e.g. `Seestar S50`), once known.
    pub fn product_model(&self) -> Option<String> {
        self.link.model()
    }

    /// Returns true if the control connection is currently alive.
    pub fn is_control_connected(&self) -> bool {
        self.control_connected.load(Ordering::Acquire)
    }

    /// True while the control connection's messages are encrypted: the
    /// telescope called for it in the handshake (`rpc1`, firmware 10.03) and
    /// every request, reply and event crosses as a sealed record. False on
    /// older firmware, without an interop key, and while not connected.
    ///
    /// The encrypted connection has not yet been tried on a telescope
    /// running 10.03; see [`rpc1`](crate::rpc1).
    pub fn is_encrypted(&self) -> bool {
        self.link.encrypted()
    }

    /// Returns true if the imaging connection is currently alive.
    pub fn is_imaging_connected(&self) -> bool {
        self.imaging_connected.load(Ordering::Acquire)
    }

    /// Wait for the control connection to be established and verified.
    ///
    /// Returns [`SeestarError::VerificationRequired`] as soon as the device
    /// is found to need an interop key that is not configured, and
    /// [`SeestarError::ConnectionLimit`] as soon as it refuses the connection
    /// for having too many clients (the client keeps retrying in the
    /// background, so a later call can succeed).
    pub async fn wait_for_connection(&self, timeout: Duration) -> Result<(), SeestarError> {
        let deadline = tokio::time::Instant::now() + timeout;
        while !self.is_control_connected() {
            if let Some(error) = self.link.get().blocking_error() {
                return Err(error);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(SeestarError::Timeout(timeout));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }

    /// Close both connections and stop reconnecting.
    ///
    /// When this returns the sockets are closed: the telescope allows only
    /// a few clients at once, and a connection left open holds one of the
    /// places. Requests still waiting for a reply fail with
    /// [`SeestarError::Disconnected`]. A connection attempt or handshake
    /// in progress is abandoned. Calling it again does nothing.
    ///
    /// A write in progress is abandoned too, so a telescope that has stopped
    /// reading cannot hold this up. The wait is bounded all the same
    /// ([`SHUTDOWN_TIMEOUT`]).
    ///
    /// Dropping the client gives the same signal without the wait.
    pub async fn shutdown(&self) {
        debug!("shutting down client");
        let _ = self.shutdown_tx.send(true);
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        let ended = tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
            for task in tasks {
                let _ = task.await;
            }
        })
        .await;
        if ended.is_err() {
            warn!("the connections had not closed {SHUTDOWN_TIMEOUT:?} after shutdown");
        }
    }
}

impl Drop for SeestarClient {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}
