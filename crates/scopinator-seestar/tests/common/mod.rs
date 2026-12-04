//! Shared helpers for loading the language-neutral conformance corpus.
//!
//! The corpus lives at `<repo>/conformance/sessions/<name>/control.jsonl` and is
//! replayed by both this crate's tests and the Python (pyscopinator) parity
//! harness. Each line is one captured message:
//!
//! ```json
//! {"timestamp": 1775012248.33, "direction": "client", "raw": "<json-rpc string>"}
//! ```
//!
//! `direction` is from the proxy's vantage point: `client` = app→telescope
//! (a command), `telescope` = telescope→app (a response or an async event).

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

/// One captured control-channel message.
#[derive(Debug, Clone, Deserialize)]
pub struct Record {
    pub timestamp: f64,
    pub direction: String,
    /// The raw JSON-RPC payload, as a string (it is JSON-within-JSON).
    pub raw: String,
}

impl Record {
    pub fn is_client(&self) -> bool {
        self.direction == "client"
    }
    pub fn is_telescope(&self) -> bool {
        self.direction == "telescope"
    }
    /// Parse the embedded `raw` payload into a JSON value.
    pub fn message(&self) -> Value {
        serde_json::from_str(&self.raw)
            .unwrap_or_else(|e| panic!("corpus has malformed raw JSON: {e}\n  raw = {}", self.raw))
    }
}

/// A loaded session: its directory name plus all parsed records.
pub struct Session {
    pub name: String,
    pub records: Vec<Record>,
}

impl Session {
    pub fn client_messages(&self) -> impl Iterator<Item = Value> + '_ {
        self.records
            .iter()
            .filter(|r| r.is_client())
            .map(|r| r.message())
    }
    pub fn telescope_messages(&self) -> impl Iterator<Item = Value> + '_ {
        self.records
            .iter()
            .filter(|r| r.is_telescope())
            .map(|r| r.message())
    }
}

/// Absolute path to `conformance/sessions`, resolved from this crate's manifest.
pub fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("conformance")
        .join("sessions")
}

/// Load every session directory in the corpus, sorted by name.
///
/// Panics if the corpus is missing or empty — the corpus is committed, so its
/// absence is a real test-environment failure, not a skip condition.
pub fn load_corpus() -> Vec<Session> {
    let dir = corpus_dir();
    let mut sessions = Vec::new();
    let entries = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("cannot read corpus dir {}: {e}", dir.display()));
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join("control.jsonl").is_file())
        .collect();
    paths.sort();
    for p in paths {
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        let text = std::fs::read_to_string(p.join("control.jsonl")).expect("read control.jsonl");
        let records = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Record>(l).expect("parse corpus record"))
            .collect();
        sessions.push(Session { name, records });
    }
    assert!(
        !sessions.is_empty(),
        "conformance corpus is empty at {}",
        dir.display()
    );
    sessions
}

/// Extract `firmware_ver_int` from a `get_device_state` response, if present.
pub fn firmware_int_from_response(msg: &Value) -> Option<u64> {
    if msg.get("method").and_then(Value::as_str) != Some("get_device_state") {
        return None;
    }
    msg.get("result")?
        .get("device")?
        .get("firmware_ver_int")?
        .as_u64()
}

/// Result of removing the firmware-injected `verify` marker from a params value.
pub struct Stripped {
    /// True if the captured message carried a `verify` marker.
    pub had_verify: bool,
    /// The base params with `verify` removed; `None` means "no params".
    pub base: Option<Value>,
}

/// Invert verify injection to recover the semantic (base) params of a command.
///
/// Mirrors the injection strategy in `command::serialize::inject_verify`:
/// - `["verify"]`                 -> no params
/// - array ending in `"verify"`   -> array without the trailing marker
/// - object with `"verify": true` -> object without that key
/// - anything else                -> unchanged, no verify
pub fn strip_verify(params: Option<&Value>) -> Stripped {
    match params {
        None | Some(Value::Null) => Stripped {
            had_verify: false,
            base: None,
        },
        Some(Value::Array(arr)) => {
            let ends_with_verify = arr.last() == Some(&Value::String("verify".into()));
            if !ends_with_verify {
                return Stripped {
                    had_verify: false,
                    base: Some(Value::Array(arr.clone())),
                };
            }
            let rest = &arr[..arr.len() - 1];
            let base = if rest.is_empty() {
                None
            } else {
                Some(Value::Array(rest.to_vec()))
            };
            Stripped {
                had_verify: true,
                base,
            }
        }
        Some(Value::Object(map)) => {
            if map.get("verify") == Some(&Value::Bool(true)) {
                let mut m = map.clone();
                m.remove("verify");
                Stripped {
                    had_verify: true,
                    base: Some(Value::Object(m)),
                }
            } else {
                Stripped {
                    had_verify: false,
                    base: Some(Value::Object(map.clone())),
                }
            }
        }
        Some(other) => Stripped {
            had_verify: false,
            base: Some(other.clone()),
        },
    }
}

// ============================================================================
// FakeSeestar: a programmable localhost stand-in for a Seestar telescope.
//
// It serves a control port (line-delimited JSON-RPC) and an idle imaging port.
// Tests configure canned responses per method, then drive the real
// `SeestarClient` against it to exercise connect/correlate/event/disconnect/
// reconnect paths — the network-IO and concurrency surface.
// ============================================================================

/// JSON-RPC id of the `get_device_state` the client sends by itself right
/// after negotiating verification (to learn the firmware and model).
pub const CONNECT_PROBE_ID: u64 = 1004;

/// JSON-RPC id of the `pi_set_time` the client sends at connect when clock
/// sync is switched on.
pub const CONNECT_SET_TIME_ID: u64 = 1005;

/// Action pushed to the currently-connected control socket.
#[derive(Clone, Debug)]
enum ServerAction {
    /// Write a raw line (terminator appended if missing).
    SendLine(String),
    /// Write raw bytes exactly as given — no terminator appended. Used to
    /// deliver a line split across multiple writes (partial-read reassembly
    /// tests); the bytes concatenate with any other in-flight fragment.
    SendFragment(String),
    /// Close the current connection (EOF to the client).
    Drop,
    /// Stop (`false`) or resume (`true`) reading from the client, keeping
    /// the connection up.
    Reading(bool),
}

struct Shared {
    /// method -> full response template; the request's `id` is substituted in.
    responses: Mutex<HashMap<String, Value>>,
    /// Methods that cause the server to drop the connection without replying.
    drop_on: Mutex<HashSet<String>>,
    /// Methods the server receives but deliberately never answers (timeout tests).
    silent_on: Mutex<HashSet<String>>,
    /// Every client message the server has received, in order.
    received: Mutex<Vec<Value>>,
    /// Every raw line the server has read, exactly as it arrived on the wire
    /// (line terminator included).
    raw_lines: Mutex<Vec<String>>,
    /// When set, requests without a `verify` marker are consumed silently
    /// (all but `get_verify_str`), like an unverified socket on firmware 6.70.
    marker_gate: AtomicBool,
    /// When `Some`, `set_setting` / `get_setting` are emulated against this
    /// store the way firmware 6.70 handles them (see `emulate_settings`).
    settings: Mutex<Option<serde_json::Map<String, Value>>>,
    /// When set, every new control connection is sent the connection-limit
    /// Alert (code 429) and closed, as the device does over its client limit.
    refuse_connections: AtomicBool,
    /// Count of accepted control connections (for reconnect assertions).
    connections: AtomicUsize,
    /// Currently-established control connections: accepted minus ended.
    active_control: AtomicIsize,
    /// Broadcast of actions to the active connection.
    actions: broadcast::Sender<ServerAction>,
    /// When set, the fake is a firmware 10.03 device: a successful
    /// `verify_client` hands out a key envelope and arms the connection
    /// (see `encrypt_messages`).
    rpc1: Mutex<Option<EnvelopeMaker>>,
    /// The `msg_fmt` the key envelope names; `None` leaves the member out,
    /// as firmware 9.75 does. Only `rpc1` arms the connection.
    msg_fmt: Mutex<Option<String>>,
}

/// Makes the session of one connection from the challenge the client signed:
/// the `data` of the key envelope, and the device's end of the session.
pub type EnvelopeMaker =
    Arc<dyn Fn(&str) -> (String, scopinator_seestar::rpc1::Session) + Send + Sync>;

/// The requests a firmware 10.03 device still takes in plain text on a
/// connection whose messages are encrypted (seestar-spec, secure
/// communication R34).
const PLAIN_ON_ARMED: [&str; 6] = [
    "get_verify_str",
    "verify_client",
    "pi_set_ap",
    "pi_get_ap",
    "pi_station_set",
    "test_connection",
];

/// One frame the fake image socket sends: an 80-byte header and a payload.
#[derive(Clone, Debug)]
pub struct FakeFrame {
    /// 0 text, 1 error text, 2 binary, 3 zip.
    pub data_type: u8,
    /// Pixel format; 4 is JPEG.
    pub img_type: u8,
    pub width: u16,
    pub height: u16,
    pub can_debayer: u16,
    pub payload: Vec<u8>,
    /// Header byte 15. `None` echoes the low byte of the request id, as the
    /// device does; `Some` imitates a frame that answers another request
    /// (e.g. a pushed stream frame).
    pub request_id: Option<u8>,
}

impl FakeFrame {
    pub fn error(text: &str) -> Self {
        Self {
            data_type: 1,
            img_type: 0,
            width: 0,
            height: 0,
            can_debayer: 0,
            payload: text.as_bytes().to_vec(),
            request_id: None,
        }
    }

    /// A binary image frame of the given `data_type` (2 raw, 3 zip).
    pub fn image(data_type: u8, img_type: u8, width: u16, height: u16, payload: Vec<u8>) -> Self {
        Self {
            data_type,
            img_type,
            width,
            height,
            can_debayer: 1,
            payload,
            request_id: None,
        }
    }

    pub fn with_request_id(mut self, id: u8) -> Self {
        self.request_id = Some(id);
        self
    }

    fn encode(&self, echoed_id: u8) -> Vec<u8> {
        let mut out = vec![0u8; 80];
        out[0..2].copy_from_slice(&0x03C3u16.to_be_bytes());
        out[2..4].copy_from_slice(&2u16.to_be_bytes());
        out[4..6].copy_from_slice(&80u16.to_be_bytes());
        out[6..10].copy_from_slice(&(self.payload.len() as u32).to_be_bytes());
        out[13] = self.img_type;
        out[14] = self.data_type;
        out[15] = self.request_id.unwrap_or(echoed_id);
        out[16..18].copy_from_slice(&self.width.to_be_bytes());
        out[18..20].copy_from_slice(&self.height.to_be_bytes());
        out[24..26].copy_from_slice(&1000u16.to_be_bytes());
        out[26..28].copy_from_slice(&self.can_debayer.to_be_bytes());
        out[28..30].copy_from_slice(&(-1i16).to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }
}

type ImageReplies = Arc<Mutex<HashMap<String, Vec<FakeFrame>>>>;

/// Serve one image-socket connection: for each request line, send the frames
/// programmed for its method, in order.
async fn serve_imaging(stream: TcpStream, replies: ImageReplies) {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = (msg.get("id").and_then(Value::as_u64).unwrap_or(0) & 0xff) as u8;
        let frames = replies.lock().unwrap().get(method).cloned();
        for frame in frames.unwrap_or_default() {
            if write_half.write_all(&frame.encode(id)).await.is_err() {
                return;
            }
        }
    }
}

/// Handle to a running fake telescope.
pub struct FakeSeestar {
    pub control_addr: SocketAddr,
    pub imaging_addr: SocketAddr,
    shared: Arc<Shared>,
    /// Programmed image-socket replies, by method.
    image_replies: ImageReplies,
    /// Handle to the control accept-loop task, so tests can stop accepting.
    accept_task: tokio::task::JoinHandle<()>,
}

impl FakeSeestar {
    /// Start a fake telescope with no canned responses (every command gets a
    /// default success echo). Use the `respond*`/`drop_on` builders to customize.
    pub async fn start() -> Self {
        let control = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind control");
        let imaging = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind imaging");
        let control_addr = control.local_addr().unwrap();
        let imaging_addr = imaging.local_addr().unwrap();

        let (actions, _) = broadcast::channel(256);
        let shared = Arc::new(Shared {
            responses: Mutex::new(HashMap::new()),
            drop_on: Mutex::new(HashSet::new()),
            silent_on: Mutex::new(HashSet::new()),
            received: Mutex::new(Vec::new()),
            raw_lines: Mutex::new(Vec::new()),
            marker_gate: AtomicBool::new(false),
            settings: Mutex::new(None),
            refuse_connections: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
            active_control: AtomicIsize::new(0),
            actions,
            rpc1: Mutex::new(None),
            msg_fmt: Mutex::new(Some("rpc1".to_string())),
        });

        // Control accept loop. The handle is kept so tests can abort it (see
        // `stop_accepting`).
        let accept_task = {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = control.accept().await else {
                        break;
                    };
                    shared.connections.fetch_add(1, Ordering::SeqCst);
                    shared.active_control.fetch_add(1, Ordering::SeqCst);
                    let shared = Arc::clone(&shared);
                    tokio::spawn(async move {
                        let shared_for_exit = Arc::clone(&shared);
                        serve_control(stream, shared).await;
                        // Every serve_control exit (EOF, error, drop action)
                        // means the connection has ended.
                        shared_for_exit
                            .active_control
                            .fetch_sub(1, Ordering::SeqCst);
                    });
                }
            })
        };
        // Imaging accept loop. Requests with no programmed reply (including
        // the heartbeat) are read and ignored, so the port stays quiet unless
        // a test asks otherwise (see `respond_image`).
        let image_replies: ImageReplies = Arc::new(Mutex::new(HashMap::new()));
        {
            let image_replies = Arc::clone(&image_replies);
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = imaging.accept().await else {
                        break;
                    };
                    tokio::spawn(serve_imaging(stream, Arc::clone(&image_replies)));
                }
            });
        }

        FakeSeestar {
            control_addr,
            imaging_addr,
            shared,
            image_replies,
            accept_task,
        }
    }

    /// Register a full response template for `method`. `id` is overwritten per request.
    pub fn respond(&self, method: &str, template: Value) -> &Self {
        self.shared
            .responses
            .lock()
            .unwrap()
            .insert(method.to_string(), template);
        self
    }

    /// Register a successful response carrying `result` for `method`.
    pub fn respond_ok(&self, method: &str, result: Value) -> &Self {
        self.respond(
            method,
            json!({"jsonrpc": "2.0", "method": method, "code": 0, "result": result, "id": 0}),
        )
    }

    /// Register an error response for `method`.
    pub fn respond_error(&self, method: &str, code: i32, error: &str) -> &Self {
        self.respond(
            method,
            json!({"jsonrpc": "2.0", "method": method, "code": code, "error": error, "id": 0}),
        )
    }

    /// Make `method` drop the connection instead of replying.
    pub fn drop_on(&self, method: &str) -> &Self {
        self.shared
            .drop_on
            .lock()
            .unwrap()
            .insert(method.to_string());
        self
    }

    /// Behave like a device with the verification handshake: answer
    /// `get_verify_str` with a challenge, and silently consume every other
    /// request that lacks the `verify` marker. This is what an S50 on
    /// firmware 6.70 does on a socket that has not been verified.
    pub fn require_verify_marker(&self) -> &Self {
        self.respond_ok("get_verify_str", json!({"str": "fake-challenge"}));
        self.shared.marker_gate.store(true, Ordering::SeqCst);
        self
    }

    /// Behave like firmware 10.03 on port 4700 (seestar-spec, secure
    /// communication R29 to R43): answer `get_verify_str` with a challenge;
    /// on a `verify_client` that is answered with code 0, put a key envelope
    /// made by `maker` in the reply and arm the connection. An armed
    /// connection takes requests as `rpc1:` records and answers them in
    /// kind, sends its events as records, takes the six handshake and Wi-Fi
    /// methods in plain text and answers those in plain text, and closes on
    /// any other plain request or on a record it cannot open.
    pub fn encrypt_messages(&self, maker: EnvelopeMaker) -> &Self {
        self.respond_ok(
            "get_verify_str",
            json!({"str": "fake-challenge-of-32-characters."}),
        );
        self.respond_ok("verify_client", json!(0));
        *self.shared.rpc1.lock().unwrap() = Some(maker);
        self
    }

    /// Behave like firmware 9.75: hand out a key envelope made by `maker`
    /// with no `msg_fmt`, and go on in plain text. The envelope's session
    /// is then only for protected strings such as the Wi-Fi password.
    pub fn hand_out_key_envelope(&self, maker: EnvelopeMaker) -> &Self {
        self.encrypt_messages(maker);
        *self.shared.msg_fmt.lock().unwrap() = None;
        self
    }

    /// Emulate `set_setting` / `get_setting` as observed on an S50, firmware
    /// 6.70 (2026-11-14): params must be an object (else 107); members are
    /// applied in **wire order** with no rollback; the `verify` marker and
    /// any name not in `known` are unknown members and stop processing with
    /// 109; otherwise the reply is code 0, result 0. `get_setting` returns
    /// the stored values. `initial` seeds the store.
    pub fn emulate_settings(&self, initial: Value) -> &Self {
        let Value::Object(map) = initial else {
            panic!("emulate_settings needs an object");
        };
        *self.shared.settings.lock().unwrap() = Some(map);
        self
    }

    /// Current value of an emulated setting.
    pub fn setting(&self, key: &str) -> Option<Value> {
        self.shared
            .settings
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|m| m.get(key).cloned())
    }

    /// Program the image socket: each request for `method` is answered with
    /// these frames, in order. Unprogrammed methods get no reply.
    pub fn respond_image(&self, method: &str, frames: Vec<FakeFrame>) -> &Self {
        self.image_replies
            .lock()
            .unwrap()
            .insert(method.to_string(), frames);
        self
    }

    /// Refuse (or stop refusing) new control connections the way the device
    /// does when its client limit is reached: send `Alert` 429, then close.
    pub fn refuse_connections(&self, refuse: bool) -> &Self {
        self.shared
            .refuse_connections
            .store(refuse, Ordering::SeqCst);
        self
    }

    /// Make `method` be received but never answered (so the caller times out).
    pub fn silent_on(&self, method: &str) -> &Self {
        self.shared
            .silent_on
            .lock()
            .unwrap()
            .insert(method.to_string());
        self
    }

    /// Push an async event to the connected client.
    pub fn send_event(&self, event: Value) {
        let _ = self
            .shared
            .actions
            .send(ServerAction::SendLine(event.to_string()));
    }

    /// Push an arbitrary raw line (e.g. malformed JSON) to the client.
    pub fn send_raw_line(&self, line: &str) {
        let _ = self
            .shared
            .actions
            .send(ServerAction::SendLine(line.to_string()));
    }

    /// Push raw bytes with no terminator appended, letting a test deliver one
    /// line split across several writes (the reader must buffer fragments
    /// until a terminator arrives). See [`Self::send_raw_line`] for the
    /// terminated form.
    pub fn send_raw_fragment(&self, fragment: &str) {
        let _ = self
            .shared
            .actions
            .send(ServerAction::SendFragment(fragment.to_string()));
    }

    /// Stop reading what the client sends, with the connection kept up: a
    /// telescope that has hung. Once the socket's buffers are full the
    /// client's writes no longer complete. [`Self::resume_reading`] undoes it.
    pub fn stop_reading(&self) {
        let _ = self.shared.actions.send(ServerAction::Reading(false));
    }

    /// Read again after [`Self::stop_reading`].
    pub fn resume_reading(&self) {
        let _ = self.shared.actions.send(ServerAction::Reading(true));
    }

    /// Force-drop the current connection (to test disconnect/reconnect).
    pub fn drop_connection(&self) {
        let _ = self.shared.actions.send(ServerAction::Drop);
    }

    /// Snapshot of the client messages received so far, in order, without
    /// the `get_device_state` the client sends by itself at every connect
    /// (id [`CONNECT_PROBE_ID`]). See [`Self::received_all`].
    pub fn received(&self) -> Vec<Value> {
        let mut all = self.received_all();
        all.retain(|m| {
            !matches!(
                m.get("id").and_then(Value::as_u64),
                Some(CONNECT_PROBE_ID | CONNECT_SET_TIME_ID)
            )
        });
        all
    }

    /// Snapshot of every client message received so far, including the
    /// client's own connect-time `get_device_state`.
    pub fn received_all(&self) -> Vec<Value> {
        self.shared.received.lock().unwrap().clone()
    }

    /// Number of control connections accepted.
    pub fn connection_count(&self) -> usize {
        self.shared.connections.load(Ordering::SeqCst)
    }

    /// Snapshot of every raw line the server has read, exactly as received
    /// (line terminator included). Unlike [`Self::received`], this preserves
    /// the wire bytes, so tests can pin framing such as the `\r\n` terminator.
    ///
    /// Like [`Self::received`], this leaves out the client's own connect-time
    /// `get_device_state`.
    pub fn raw_lines(&self) -> Vec<String> {
        let internal = [CONNECT_PROBE_ID, CONNECT_SET_TIME_ID].map(|id| format!("\"id\":{id},"));
        let mut lines = self.shared.raw_lines.lock().unwrap().clone();
        lines.retain(|l| !internal.iter().any(|id| l.contains(id)));
        lines
    }

    /// Number of control connections currently established (accepted but not
    /// yet ended). Observes whether the client-side socket is still open —
    /// e.g. after a shutdown the TCP link may outlive the client's tasks.
    pub fn active_control_connections(&self) -> usize {
        self.shared.active_control.load(Ordering::SeqCst).max(0) as usize
    }

    /// Stop accepting new control connections: the control listener is
    /// closed, so further connects are refused (connection-refused tests:
    /// the "telescope is down" window). Already-established connections stay
    /// up until they end on their own.
    pub fn stop_accepting(&self) {
        self.accept_task.abort();
    }
}

/// True if `params` carries the `verify` marker in any of the three forms the
/// firmware accepts: `{"verify": true}`, an array containing `"verify"`, or
/// the bare string.
fn has_verify_marker(params: Option<&Value>) -> bool {
    match params {
        Some(Value::Object(map)) => map.get("verify") == Some(&Value::Bool(true)),
        Some(Value::Array(arr)) => arr.iter().any(|v| v == "verify"),
        Some(Value::String(s)) => s == "verify",
        _ => false,
    }
}

/// Handle `set_setting` / `get_setting` against the emulated store, if enabled.
/// `raw` is the request line as received, needed for the members' wire order
/// (a parsed `Value` object is sorted by key).
fn emulate_setting_call(
    shared: &Shared,
    method: &str,
    params: Option<&Value>,
    raw: &str,
) -> Option<Value> {
    let mut guard = shared.settings.lock().unwrap();
    let store = guard.as_mut()?;
    let error = |code: i32, error: &str| json!({"jsonrpc": "2.0", "method": method, "code": code, "error": error, "id": 0});
    match method {
        "get_setting" => Some(json!({
            "jsonrpc": "2.0", "method": method, "code": 0,
            "result": Value::Object(store.clone()), "id": 0,
        })),
        "set_setting" => {
            let Some(Value::Object(members)) = params else {
                return Some(error(107, "expected object param"));
            };
            let mut ordered: Vec<(&String, &Value)> = members.iter().collect();
            ordered.sort_by_key(|(key, _)| raw.find(&format!("\"{key}\":")));
            for (key, value) in ordered {
                if key == "verify" || !store.contains_key(key) {
                    return Some(error(109, "unexpected param"));
                }
                store.insert(key.clone(), value.clone());
            }
            Some(json!({"jsonrpc": "2.0", "method": method, "code": 0, "result": 0, "id": 0}))
        }
        _ => None,
    }
}

async fn serve_control(stream: TcpStream, shared: Arc<Shared>) {
    let _ = stream.set_nodelay(true);
    let (read_half, mut write_half) = tokio::io::split(stream);
    if shared.refuse_connections.load(Ordering::SeqCst) {
        let alert = json!({
            "Event": "Alert", "Timestamp": "1.0", "code": 429, "Type": "error",
            "Msg": "Exceed the maximum number of connections",
        });
        let _ = write_half
            .write_all(format!("{alert}\r\n").as_bytes())
            .await;
        let _ = write_half.shutdown().await;
        return;
    }
    let mut reader = BufReader::new(read_half);
    let mut actions = shared.actions.subscribe();
    let mut line = String::new();
    // The device's end of this connection's record session, once a
    // `verify_client` has armed it (see `encrypt_messages`).
    let mut session: Option<(
        scopinator_seestar::rpc1::Sealer,
        scopinator_seestar::rpc1::Opener,
    )> = None;

    let mut reading = true;
    loop {
        line.clear();
        tokio::select! {
            res = reader.read_line(&mut line), if reading => {
                match res {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        shared.raw_lines.lock().unwrap().push(line.clone());
                        let trimmed = line.trim();
                        if trimmed.is_empty() { continue; }
                        // A record is opened and then handled like any
                        // request; its reply goes back as a record.
                        let opened;
                        let (trimmed, protected) = if scopinator_seestar::rpc1::is_record(trimmed) {
                            let Some((_, opener)) = session.as_mut() else { return };
                            match opener.open(trimmed) {
                                Ok(message) => { opened = message; (opened.as_str(), true) }
                                // The device closes on a record that fails.
                                Err(_) => return,
                            }
                        } else {
                            (trimmed, false)
                        };
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
                        let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                        let id = msg.get("id").cloned().unwrap_or(Value::Null);
                        let msg_params = msg.get("params").cloned();
                        shared.received.lock().unwrap().push(msg);

                        // Armed, and not one of the few plain requests still
                        // taken: closed at once, with no reply.
                        if session.is_some() && !protected && !PLAIN_ON_ARMED.contains(&method.as_str()) {
                            return;
                        }
                        // A new challenge ends the session the connection had.
                        if method == "get_verify_str" {
                            session = None;
                        }
                        if shared.drop_on.lock().unwrap().contains(&method) {
                            return; // drop without replying
                        }
                        if shared.silent_on.lock().unwrap().contains(&method) {
                            continue; // received, but never answered
                        }
                        // A device behind the verification gate consumes
                        // requests without the marker, replying to nothing.
                        if shared.marker_gate.load(Ordering::SeqCst)
                            && method != "get_verify_str"
                            && !has_verify_marker(msg_params.as_ref())
                        {
                            continue;
                        }
                        let mut response = match emulate_setting_call(&shared, &method, msg_params.as_ref(), trimmed) {
                            Some(reply) => reply,
                            // Heartbeats (pi_get_time id:1) are answered generically.
                            None => shared
                                .responses
                                .lock()
                                .unwrap()
                                .get(&method)
                                .cloned()
                                // By default the fake is a legacy device: it has
                                // no verification handshake.
                                .or_else(|| (method == "get_verify_str").then(|| json!({
                                    "jsonrpc": "2.0",
                                    "method": method,
                                    "code": 103,
                                    "error": "method not found",
                                    "id": 0,
                                })))
                                .unwrap_or_else(|| json!({
                                    "jsonrpc": "2.0",
                                    "method": method,
                                    "code": 0,
                                    "result": {"echo_id": id},
                                    "id": 0,
                                })),
                        };
                        response["id"] = id;
                        // A verified client of a 10.03 device gets the key
                        // envelope, and the connection is armed from here.
                        let mut arming = None;
                        let maker = shared.rpc1.lock().unwrap().clone();
                        if let Some(maker) = maker
                            && method == "verify_client"
                            && response.get("code").and_then(Value::as_i64) == Some(0)
                        {
                            let challenge = msg_params
                                .as_ref()
                                .and_then(|params| params.get("data"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let (data, device) = maker(challenge);
                            let msg_fmt = shared.msg_fmt.lock().unwrap().clone();
                            response["result"] = json!({"key_envelope": {
                                "version": 1, "wrap": "RSA-OAEP-SHA256", "kdf": "HKDF-SHA256",
                                "cipher": "AES-128-GCM", "data": data,
                            }});
                            if let Some(format) = &msg_fmt {
                                response["result"]["key_envelope"]["msg_fmt"] = json!(format);
                            }
                            if msg_fmt.as_deref() == Some("rpc1") {
                                arming = Some(device.split());
                            }
                        }
                        // A reply takes the form of its request.
                        let out = match (&mut session, protected) {
                            (Some((sealer, _)), true) => sealer.seal(&response.to_string()).unwrap(),
                            _ => format!("{response}\r\n"),
                        };
                        if write_half.write_all(out.as_bytes()).await.is_err() {
                            return;
                        }
                        if arming.is_some() {
                            session = arming;
                        }
                    }
                }
            }
            action = actions.recv() => {
                match action {
                    Ok(ServerAction::SendLine(s)) => {
                        // What the device sends by itself is a record on an
                        // armed connection.
                        let s = match &mut session {
                            Some((sealer, _)) => sealer.seal(s.trim_end()).unwrap(),
                            None if s.ends_with('\n') => s,
                            None => format!("{s}\r\n"),
                        };
                        if write_half.write_all(s.as_bytes()).await.is_err() { return; }
                    }
                    Ok(ServerAction::SendFragment(s)) => {
                        if write_half.write_all(s.as_bytes()).await.is_err() { return; }
                    }
                    Ok(ServerAction::Drop) => return,
                    Ok(ServerAction::Reading(on)) => reading = on,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    }
}

/// A real (sanitized) `get_device_state` response carrying the given firmware
/// int, suitable for `respond("get_device_state", device_state_response(..))`.
pub fn device_state_response(firmware_ver_int: u32, firmware_ver_string: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "get_device_state",
        "result": {
            "device": {
                "name": "fake",
                "firmware_ver_int": firmware_ver_int,
                "firmware_ver_string": firmware_ver_string,
                "product_model": "Seestar S50"
            }
        },
        "code": 0,
        "id": 0
    })
}
