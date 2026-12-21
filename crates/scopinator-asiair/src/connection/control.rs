//! A connection to one of the ASIAIR's control services.
//!
//! The main service (port 4700) and the mount service (port 4400) speak the
//! same way: the client sends `{"id", "method", "params"}` on one line, the
//! device answers `{"id", "result"}` or `{"id", "error", "code"}` on one
//! line, and now and then says `{"Event": ...}` unprompted. A
//! [`ControlConnection`] is one such socket, kept open:
//!
//! - **Verification.** The main service drops every request but two until
//!   the client has signed its challenge. With a key in the
//!   [`ControlConfig`], each new socket is verified before anything else is
//!   sent on it. The mount service has no such gate and is given no key.
//! - **Keepalive.** Both services hang up on a socket that has been idle for
//!   about 15 seconds. With a [`Keepalive`], a cheap request goes out
//!   whenever nothing else has for the interval.
//! - **Reconnection.** When the socket closes or goes quiet, the requests
//!   that were waiting fail with [`AsiairError::Disconnected`], and the
//!   connection is opened and verified again, backing off between attempts.
//!   [`ControlConnection::state`] says where it is.
//!
//! Requests never carry the Seestar's `verify` marker.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use scopinator_zwo::json_rpc::{self, MAX_LINE_BYTES};
use scopinator_zwo::key::{InteropKey, sign_challenge};
use scopinator_zwo::reconnect::{ReconnectPolicy, stopped, unless_stopped};
use scopinator_zwo::registry::Registry;
use scopinator_zwo::stall::{QuietLimit, write_within};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::error::AsiairError;

/// The first id given to a caller's request. Lower ids are the connection's
/// own: the handshake's and the keepalive's.
const FIRST_REQUEST_ID: u64 = 1000;
const ID_GET_VERIFY: u64 = 1;
const ID_VERIFY_CLIENT: u64 = 2;
const ID_IS_VERIFIED: u64 = 3;
const ID_KEEPALIVE: u64 = 10;

/// How many events a slow subscriber may fall behind before it loses some.
const EVENT_BUFFER: usize = 256;

/// A request sent only to keep the socket from being closed as idle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keepalive {
    /// A cheap read, e.g. `get_camera_state` on the main service and
    /// `scope_get_info` on the mount service. Its reply is discarded.
    pub method: String,
    /// Sent whenever nothing else has been sent for this long.
    pub interval: Duration,
}

impl Keepalive {
    /// `method` every 4 seconds of silence: well inside the 15 seconds after
    /// which the ASIAIR closes an idle socket.
    pub fn new(method: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            interval: Duration::from_secs(4),
        }
    }
}

/// How a [`ControlConnection`] behaves.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ControlConfig {
    /// The key to verify with. `Some` for the main service, `None` for the
    /// mount service, which has no verification.
    pub key: Option<InteropKey>,
    /// The request that keeps the socket from being closed as idle.
    pub keepalive: Option<Keepalive>,
    /// How long opening the socket may take.
    pub connect_timeout: Duration,
    /// How long each step of the verification may take.
    pub handshake_timeout: Duration,
    /// How long [`ControlConnection::request`] waits for a reply.
    pub request_timeout: Duration,
    /// How long a write may wait for the ASIAIR to take it.
    pub write_timeout: Duration,
    /// How long the ASIAIR may say nothing, once it has said something,
    /// before the socket is taken for dead. Only meaningful with a
    /// keepalive, whose replies are what breaks the silence.
    pub receive_timeout: Option<Duration>,
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            key: None,
            keepalive: None,
            connect_timeout: Duration::from_secs(10),
            handshake_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(10),
            receive_timeout: None,
        }
    }
}

impl ControlConfig {
    /// The mount service: no key, `scope_get_info` as the keepalive.
    pub fn mount() -> Self {
        Self {
            keepalive: Some(Keepalive::new("scope_get_info")),
            receive_timeout: Some(Duration::from_secs(30)),
            ..Self::default()
        }
    }

    /// The main service: verified with `key`, `get_camera_state` as the
    /// keepalive.
    pub fn main(key: InteropKey) -> Self {
        Self {
            key: Some(key),
            keepalive: Some(Keepalive::new("get_camera_state")),
            receive_timeout: Some(Duration::from_secs(30)),
            ..Self::default()
        }
    }
}

/// Where a connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkState {
    /// The socket is open and, where a key is configured, verified.
    Ready,
    /// The socket is down and another attempt is waiting or under way.
    Reconnecting,
    /// The ASIAIR refused the key on a reconnect. Nothing more is tried.
    AuthFailed,
    /// The connection was shut down.
    Closed,
}

type Pending = oneshot::Sender<Result<Value, AsiairError>>;

/// A request on its way to the socket.
struct Outgoing {
    id: u64,
    line: String,
}

/// One control socket to an ASIAIR, kept open. See the [module](self).
pub struct ControlConnection {
    outgoing: mpsc::UnboundedSender<Outgoing>,
    pending: Arc<Registry<Pending>>,
    events: broadcast::Sender<Value>,
    state: watch::Receiver<LinkState>,
    sessions: Arc<AtomicU64>,
    shutdown: watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    request_timeout: Duration,
}

impl ControlConnection {
    /// Open the socket and, with a key, verify it.
    ///
    /// This first attempt is not retried: an address that does not answer
    /// is [`AsiairError::Connection`] and a key the ASIAIR refuses is
    /// [`AsiairError::AuthFailed`]. Once it has succeeded, the connection
    /// looks after itself.
    pub async fn connect(addr: SocketAddr, config: ControlConfig) -> Result<Self, AsiairError> {
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let session = Session::open(addr, &config).await?;

        let (outgoing_tx, outgoing_rx) = mpsc::unbounded_channel();
        let (state_tx, state_rx) = watch::channel(LinkState::Ready);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let pending = Arc::new(Registry::with_start(FIRST_REQUEST_ID));
        let request_timeout = config.request_timeout;
        let sessions = Arc::new(AtomicU64::new(1));

        let actor = Actor {
            addr,
            config,
            outgoing: outgoing_rx,
            pending: Arc::clone(&pending),
            events: events.clone(),
            state: state_tx,
            sessions: Arc::clone(&sessions),
            shutdown: shutdown_rx,
        };
        let task = tokio::spawn(actor.run(session));

        Ok(Self {
            outgoing: outgoing_tx,
            pending,
            events,
            state: state_rx,
            sessions,
            shutdown: shutdown_tx,
            task: tokio::sync::Mutex::new(Some(task)),
            request_timeout,
        })
    }

    /// Send a request and wait for its reply: the `result` of a success, or
    /// [`AsiairError::Device`] with the ASIAIR's code and text.
    ///
    /// `params` is sent as given: the ASIAIR's methods disagree about
    /// whether they want a list, a bare object or nothing, and each caller
    /// knows which.
    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, AsiairError> {
        self.request_within(method, params, self.request_timeout)
            .await
    }

    /// [`request`](Self::request) with its own limit on the wait, for the
    /// methods that take long to answer (opening a camera, say).
    pub async fn request_within(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, AsiairError> {
        if *self.state.borrow() != LinkState::Ready {
            return Err(AsiairError::Disconnected);
        }
        let (tx, rx) = oneshot::channel();
        let id = self.pending.register(tx);
        let line = request_line(id, method, params);
        if self.outgoing.send(Outgoing { id, line }).is_err() {
            self.pending.take(id);
            return Err(AsiairError::Disconnected);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            // The sender was dropped without an answer: the connection went.
            Ok(Err(_)) => Err(AsiairError::Disconnected),
            Err(_) => {
                self.pending.take(id);
                Err(AsiairError::Timeout {
                    method: method.to_string(),
                    after: timeout,
                })
            }
        }
    }

    /// The ASIAIR's unprompted messages, each a JSON object with an `Event`
    /// field. A receiver sees the events sent after it subscribed.
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    /// Where the connection is now.
    pub fn state(&self) -> LinkState {
        *self.state.borrow()
    }

    /// The state as a channel, for waiting on a change: after a reconnect
    /// the ASIAIR may have forgotten which devices were open.
    pub fn watch_state(&self) -> watch::Receiver<LinkState> {
        self.state.clone()
    }

    /// Which socket this is: 1 for the first, one more for each reconnect.
    /// It goes up before the state returns to [`LinkState::Ready`], so a
    /// watcher of [`watch_state`](Self::watch_state) that compares it with
    /// the number it last saw cannot miss a reconnect, however brief.
    pub fn session(&self) -> u64 {
        self.sessions.load(Ordering::Acquire)
    }

    /// Close the socket and wait until it is closed. Requests still waiting
    /// fail with [`AsiairError::Disconnected`].
    pub async fn shutdown(&self) {
        let _ = self.shutdown.send(true);
        if let Some(task) = self.task.lock().await.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ControlConnection {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

/// `{"id", "method"}` with `params` when there are any, ended as the app
/// ends it.
fn request_line(id: u64, method: &str, params: Option<Value>) -> String {
    let mut request = json!({ "id": id, "method": method });
    if let Some(params) = params {
        request["params"] = params;
    }
    format!("{request}\r\n")
}

/// Why a socket could not be made ready.
enum OpenError {
    /// Worth another attempt later.
    Io(std::io::Error),
    /// The ASIAIR said no to the key.
    Rejected(String),
}

impl From<OpenError> for AsiairError {
    fn from(error: OpenError) -> Self {
        match error {
            OpenError::Io(e) => Self::Connection(e),
            OpenError::Rejected(why) => Self::AuthFailed(why),
        }
    }
}

fn timed_out(what: &str) -> OpenError {
    OpenError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("the ASIAIR took too long over {what}"),
    ))
}

/// Reads lines without losing bytes when the read is abandoned half way
/// (as a branch of `select!` is): what has arrived stays in `partial`.
struct LineReader<R> {
    reader: BufReader<R>,
    partial: Vec<u8>,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    fn new(inner: R) -> Self {
        Self {
            reader: BufReader::new(inner),
            partial: Vec::new(),
        }
    }

    /// The next line, without its ending. `Ok(None)` at the end of the
    /// stream.
    async fn next_line(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(None);
            }
            match available.iter().position(|byte| *byte == b'\n') {
                Some(end) => {
                    self.partial.extend_from_slice(&available[..end]);
                    self.reader.consume(end + 1);
                    let mut line = std::mem::take(&mut self.partial);
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    return Ok(Some(line));
                }
                None => {
                    let taken = available.len();
                    self.partial.extend_from_slice(available);
                    self.reader.consume(taken);
                }
            }
            if self.partial.len() > MAX_LINE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    AsiairError::LineTooLong {
                        limit: MAX_LINE_BYTES,
                    },
                ));
            }
        }
    }

    /// The next line that is a JSON value; lines that are not are skipped.
    async fn next_message(&mut self) -> std::io::Result<Option<Value>> {
        loop {
            let Some(line) = self.next_line().await? else {
                return Ok(None);
            };
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice(&line) {
                Ok(message) => return Ok(Some(message)),
                Err(e) => debug!("skipping a line that is not JSON: {e}"),
            }
        }
    }
}

type Reader = LineReader<Box<dyn AsyncRead + Send + Unpin>>;

/// An open, verified socket.
struct Session {
    reader: Reader,
    writer: OwnedWriteHalf,
    /// What arrived during the handshake and was not part of it.
    deferred: Vec<Value>,
}

impl Session {
    async fn open(addr: SocketAddr, config: &ControlConfig) -> Result<Self, OpenError> {
        let stream = tokio::time::timeout(config.connect_timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| timed_out("connecting"))?
            .map_err(OpenError::Io)?;
        let _ = stream.set_nodelay(true);
        let (read, writer) = stream.into_split();
        let read: Box<dyn AsyncRead + Send + Unpin> = match config.receive_timeout {
            Some(limit) => Box::new(QuietLimit::new(read, limit)),
            None => Box::new(read),
        };
        let mut session = Self {
            reader: LineReader::new(read),
            writer,
            deferred: Vec::new(),
        };
        if let Some(key) = &config.key {
            session.verify(key, config).await?;
        }
        Ok(session)
    }

    /// The challenge handshake: nothing else may be sent before it.
    async fn verify(&mut self, key: &InteropKey, config: &ControlConfig) -> Result<(), OpenError> {
        let reply = self
            .handshake_step(ID_GET_VERIFY, "get_verify_str", None, config)
            .await?;
        let challenge = reply
            .get("result")
            .and_then(|result| result.get("str"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                OpenError::Rejected(format!("get_verify_str gave no challenge: {reply}"))
            })?
            .to_string();

        let signature = sign_challenge(key, &challenge);
        let reply = self
            .handshake_step(
                ID_VERIFY_CLIENT,
                "verify_client",
                Some(json!([signature, challenge])),
                config,
            )
            .await?;
        if let Some(why) = refusal(&reply) {
            return Err(OpenError::Rejected(format!("verify_client: {why}")));
        }

        let reply = self
            .handshake_step(ID_IS_VERIFIED, "pi_is_verified", None, config)
            .await?;
        if reply.get("result") != Some(&Value::Bool(true)) {
            return Err(OpenError::Rejected(format!(
                "pi_is_verified did not say true: {reply}"
            )));
        }
        info!("ASIAIR connection verified");
        Ok(())
    }

    /// Send one handshake request and wait for the reply with its id.
    async fn handshake_step(
        &mut self,
        id: u64,
        method: &str,
        params: Option<Value>,
        config: &ControlConfig,
    ) -> Result<Value, OpenError> {
        let line = request_line(id, method, params);
        write_within(&mut self.writer, line.as_bytes(), config.write_timeout)
            .await
            .map_err(OpenError::Io)?;
        let wait = async {
            loop {
                match self.reader.next_message().await {
                    Ok(Some(message)) if json_rpc::json_rpc_id(&message) == Some(id) => {
                        return Ok(message);
                    }
                    Ok(Some(other)) => self.deferred.push(other),
                    Ok(None) => {
                        return Err(OpenError::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            format!("the ASIAIR closed the connection during {method}"),
                        )));
                    }
                    Err(e) => return Err(OpenError::Io(e)),
                }
            }
        };
        match tokio::time::timeout(config.handshake_timeout, wait).await {
            Ok(reply) => reply,
            // Silence after the signature is how a refusal can look too, but
            // it is also how a stalled network looks: try again later.
            Err(_) => Err(timed_out(method)),
        }
    }
}

/// The ASIAIR's reason, if `reply` is a refusal.
fn refusal(reply: &Value) -> Option<String> {
    let code = json_rpc::response_code(reply).unwrap_or(0);
    let error = json_rpc::error_message(reply);
    if code == 0 && error.is_none() {
        return None;
    }
    Some(format!("{} (code {code})", error.unwrap_or("refused")))
}

/// The reply to a caller's request, as the caller gets it.
fn outcome(reply: &Value) -> Result<Value, AsiairError> {
    let code = json_rpc::response_code(reply).unwrap_or(0);
    match json_rpc::error_message(reply) {
        Some(message) => Err(AsiairError::Device {
            code,
            message: message.to_string(),
        }),
        None if code != 0 => Err(AsiairError::Device {
            code,
            message: String::new(),
        }),
        None => Ok(reply.get("result").cloned().unwrap_or(Value::Null)),
    }
}

/// Why a session ended.
enum Ended {
    Shutdown,
    Lost(String),
}

/// The task behind a [`ControlConnection`].
struct Actor {
    addr: SocketAddr,
    config: ControlConfig,
    outgoing: mpsc::UnboundedReceiver<Outgoing>,
    pending: Arc<Registry<Pending>>,
    events: broadcast::Sender<Value>,
    state: watch::Sender<LinkState>,
    sessions: Arc<AtomicU64>,
    shutdown: watch::Receiver<bool>,
}

impl Actor {
    async fn run(mut self, first: Session) {
        let mut session = Some(first);
        let mut policy = ReconnectPolicy::with_jitter(Duration::ZERO);
        let mut reconnected = false;
        loop {
            let current = match session.take() {
                Some(session) => session,
                None => {
                    let wait = policy.next_backoff();
                    debug!("reconnecting to the ASIAIR at {} in {wait:?}", self.addr);
                    let mut shutdown = self.shutdown.clone();
                    if unless_stopped(&mut shutdown, tokio::time::sleep(wait))
                        .await
                        .is_none()
                    {
                        break;
                    }
                    let opened =
                        unless_stopped(&mut shutdown, Session::open(self.addr, &self.config)).await;
                    match opened {
                        None => break,
                        Some(Ok(session)) => session,
                        Some(Err(OpenError::Io(e))) => {
                            debug!("could not reconnect to the ASIAIR: {e}");
                            continue;
                        }
                        Some(Err(OpenError::Rejected(why))) => {
                            warn!("the ASIAIR refused the key on reconnecting: {why}");
                            let _ = self.state.send(LinkState::AuthFailed);
                            self.fail_pending();
                            return;
                        }
                    }
                }
            };
            policy.reset();
            if reconnected {
                // Requests queued for the socket that has gone were for it.
                // (Nothing is accepted between then and now: the state was
                // not `Ready`.) The first socket has no such leftovers, and
                // what is queued for it already is to be sent.
                self.discard_queued();
                self.sessions.fetch_add(1, Ordering::AcqRel);
                let _ = self.state.send(LinkState::Ready);
            }
            reconnected = true;
            let ended = self.serve(current).await;
            match ended {
                Ended::Shutdown => break,
                Ended::Lost(why) => {
                    warn!("lost the ASIAIR at {}: {why}", self.addr);
                    let _ = self.state.send(LinkState::Reconnecting);
                    self.fail_pending();
                }
            }
        }
        let _ = self.state.send(LinkState::Closed);
        self.fail_pending();
    }

    /// Everything waiting for a reply learns that none will come.
    fn fail_pending(&mut self) {
        for waiting in self.pending.drain() {
            let _ = waiting.send(Err(AsiairError::Disconnected));
        }
    }

    /// Drop what was queued before this socket existed, and tell whoever is
    /// still waiting for it.
    fn discard_queued(&mut self) {
        while let Ok(stale) = self.outgoing.try_recv() {
            if let Some(waiting) = self.pending.take(stale.id) {
                let _ = waiting.send(Err(AsiairError::Disconnected));
            }
        }
    }

    /// Run one socket until it fails or the connection is shut down.
    async fn serve(&mut self, session: Session) -> Ended {
        let Session {
            mut reader,
            mut writer,
            deferred,
        } = session;
        for message in deferred {
            self.dispatch(message);
        }
        let mut shutdown = self.shutdown.clone();
        let mut last_sent = Instant::now();
        let ended = loop {
            let keepalive_due = self
                .config
                .keepalive
                .as_ref()
                .map(|keepalive| last_sent + keepalive.interval);
            tokio::select! {
                biased;
                () = stopped(&mut shutdown) => break Ended::Shutdown,
                message = reader.next_message() => match message {
                    Ok(Some(message)) => self.dispatch(message),
                    Ok(None) => break Ended::Lost("the ASIAIR closed the connection".into()),
                    Err(e) => break Ended::Lost(e.to_string()),
                },
                request = self.outgoing.recv() => match request {
                    Some(request) => {
                        let written =
                            write_within(&mut writer, request.line.as_bytes(), self.config.write_timeout);
                        if let Err(e) = written.await {
                            break Ended::Lost(e.to_string());
                        }
                        last_sent = Instant::now();
                    }
                    // Every handle is gone.
                    None => break Ended::Shutdown,
                },
                () = sleep_until_due(keepalive_due) => {
                    let method = self.config.keepalive.as_ref().map(|k| k.method.as_str());
                    let line = request_line(ID_KEEPALIVE, method.unwrap_or("test_connection"), None);
                    if let Err(e) = write_within(&mut writer, line.as_bytes(), self.config.write_timeout).await {
                        break Ended::Lost(e.to_string());
                    }
                    last_sent = Instant::now();
                }
            }
        };
        // Close our half so the ASIAIR sees the end at once.
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut writer).await;
        ended
    }

    /// Route one incoming message: a reply to whoever asked, an event to
    /// the subscribers.
    fn dispatch(&mut self, message: Value) {
        if json_rpc::is_event(&message) {
            // No subscriber is not an error.
            let _ = self.events.send(message);
            return;
        }
        match json_rpc::json_rpc_id(&message) {
            Some(id) => {
                if let Some(waiting) = self.pending.take(id) {
                    let _ = waiting.send(outcome(&message));
                }
                // Otherwise: a keepalive's reply, or one that came after its
                // caller stopped waiting.
            }
            None => debug!("message with neither an id nor an event: {message}"),
        }
    }
}

/// Sleep until `due`, or for ever when there is no keepalive.
async fn sleep_until_due(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_line_has_params_only_when_given() {
        assert_eq!(
            request_line(7, "scope_park", None),
            "{\"id\":7,\"method\":\"scope_park\"}\r\n"
        );
        assert_eq!(
            request_line(8, "scope_goto", Some(json!([1.5, -20.0]))),
            "{\"id\":8,\"method\":\"scope_goto\",\"params\":[1.5,-20.0]}\r\n"
        );
        // A bare object stays bare: some methods refuse a list around it.
        assert_eq!(
            request_line(9, "guide", Some(json!({"pixels": 1.5}))),
            "{\"id\":9,\"method\":\"guide\",\"params\":{\"pixels\":1.5}}\r\n"
        );
    }

    #[test]
    fn a_reply_is_its_result_or_the_devices_error() {
        let ok = json!({"id": 1, "jsonrpc": "2.0", "result": [1, 2]});
        assert_eq!(outcome(&ok).unwrap(), json!([1, 2]));

        // `result: 0` is a success, not an error code.
        let zero = json!({"id": 1, "result": 0});
        assert_eq!(outcome(&zero).unwrap(), json!(0));

        // The Seestar's shape, should an ASIAIR use it: code 0 with a result.
        let coded = json!({"id": 1, "code": 0, "result": "x"});
        assert_eq!(outcome(&coded).unwrap(), json!("x"));

        let refused = json!({"id": 1, "error": "method not found", "code": 103});
        match outcome(&refused) {
            Err(AsiairError::Device { code, message }) => {
                assert_eq!(code, 103);
                assert_eq!(message, "method not found");
            }
            other => panic!("{other:?}"),
        }

        let no_result = json!({"id": 1});
        assert_eq!(outcome(&no_result).unwrap(), Value::Null);
    }

    #[tokio::test]
    async fn lines_survive_being_split_across_reads_and_abandoned_waits() {
        let (mut tx, rx) = tokio::io::duplex(64);
        let mut reader = LineReader::new(rx);
        use tokio::io::AsyncWriteExt;

        tx.write_all(b"{\"a\":").await.unwrap();
        // Half a line: a wait for it is abandoned, as `select!` would.
        let abandoned = tokio::time::timeout(Duration::from_millis(20), reader.next_line()).await;
        assert!(abandoned.is_err());
        tx.write_all(b"1}\r\n{\"b\":2}\n\n").await.unwrap();

        assert_eq!(reader.next_line().await.unwrap().unwrap(), b"{\"a\":1}");
        assert_eq!(reader.next_line().await.unwrap().unwrap(), b"{\"b\":2}");
        assert_eq!(reader.next_line().await.unwrap().unwrap(), b"");
        drop(tx);
        assert_eq!(reader.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_line_without_end_is_an_error_not_an_allocation() {
        let (mut tx, rx) = tokio::io::duplex(64 * 1024);
        let mut reader = LineReader::new(rx);
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let chunk = vec![b'x'; 64 * 1024];
            // More than the limit, never a newline.
            for _ in 0..(MAX_LINE_BYTES / chunk.len() + 2) {
                if tx.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        let error = reader.next_line().await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        writer.abort();
    }

    #[tokio::test]
    async fn text_that_is_not_json_is_skipped() {
        let (mut tx, rx) = tokio::io::duplex(256);
        let mut reader = LineReader::new(rx);
        use tokio::io::AsyncWriteExt;
        tx.write_all(b"\r\nhello\r\n{\"Event\":\"PiStatus\"}\r\n")
            .await
            .unwrap();
        let message = reader.next_message().await.unwrap().unwrap();
        assert_eq!(message["Event"], "PiStatus");
    }
}
