//! A scriptable stand-in for a ZWO ASIAIR on loopback ports, for tests.
//!
//! It runs the three services a client uses: the main and mount control
//! services (JSON lines; ports 4700 and 4400 on a real device) and the image
//! service (JSON requests, framed binary replies; port 4800). It answers the
//! methods it has been given answers for, records everything it receives,
//! can send events, and can gate the main service behind the RSA challenge a
//! real ASIAIR uses. It knows nothing about what any method means.
//!
//! The reply shape follows what is documented of the device: a success is
//! `{"id", "jsonrpc", "Timestamp", "result"}` and a failure is
//! `{"id", "jsonrpc", "Timestamp", "error", "code"}`.
#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use rsa::RsaPublicKey;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::pkcs8::DecodePublicKey;
use serde_json::{Value, json};
use sha1::Sha1;
use signature::Verifier;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// The code and text a real ASIAIR gives for a method it does not have.
pub const METHOD_NOT_FOUND: (i64, &str) = (103, "method not found");

/// What every service answers to `test_connection` unless told otherwise.
pub const SERVER_CONNECTED: &str = "server connected!";

/// The challenge the main service hands out when it is gated.
pub const CHALLENGE: &str = "fake-air-challenge";

/// The magic number that opens an image-service header.
const MAGIC: u16 = 0x03C3;

/// One of the fake's three services.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Service {
    /// Camera, focuser, filter wheel, settings (port 4700 on a device).
    Main,
    /// Mount and guiding (port 4400).
    Mount,
    /// The main camera's images (port 4800).
    Image,
}

/// The header fields of an image-service reply that a test chooses. The
/// payload length and the request id are filled in when the reply is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageHeader {
    /// 0 = text, 1 = error text, 2 = binary, 3 = zip-compressed binary.
    pub data_type: u8,
    /// Pixel format; 0 for text.
    pub img_type: u8,
    pub width: u16,
    pub height: u16,
}

impl ImageHeader {
    /// A zipped image of this size.
    pub fn zip(width: u16, height: u16) -> Self {
        Self {
            data_type: 3,
            img_type: 1,
            width,
            height,
        }
    }

    /// A successful text reply.
    pub fn text() -> Self {
        Self {
            data_type: 0,
            img_type: 0,
            width: 0,
            height: 0,
        }
    }

    /// An error message in place of an image.
    pub fn error_text() -> Self {
        Self {
            data_type: 1,
            ..Self::text()
        }
    }

    /// The 80 bytes of the header, for a payload of `length` bytes answering
    /// request `id`.
    pub fn encode(&self, length: u32, id: u64) -> [u8; 80] {
        let mut header = [0u8; 80];
        header[0..2].copy_from_slice(&MAGIC.to_be_bytes());
        header[2..4].copy_from_slice(&2u16.to_be_bytes());
        header[4..6].copy_from_slice(&80u16.to_be_bytes());
        header[6..10].copy_from_slice(&length.to_be_bytes());
        header[13] = self.img_type;
        header[14] = self.data_type;
        header[15] = id as u8;
        header[16..18].copy_from_slice(&self.width.to_be_bytes());
        header[18..20].copy_from_slice(&self.height.to_be_bytes());
        header
    }
}

/// What a control service does with a method.
#[derive(Clone)]
enum Answer {
    Result(Value),
    Error { code: i64, message: String },
    Silence,
}

enum ToClient {
    Send(Vec<u8>),
    Close,
}

#[derive(Default)]
struct ServiceState {
    answers: HashMap<String, Answer>,
    images: HashMap<String, (ImageHeader, Vec<u8>)>,
    /// Every request received, in order.
    received: Vec<Value>,
    /// The connections that are open now.
    clients: HashMap<u64, mpsc::UnboundedSender<ToClient>>,
    next_client: u64,
    /// The key that `verify_client` signatures are checked against; `None`
    /// leaves the service ungated.
    verifier: Option<VerifyingKey<Sha1>>,
}

type Shared = Arc<Mutex<ServiceState>>;

/// Handle to a running fake ASIAIR. Dropping it stops all three services.
pub struct FakeAir {
    pub main_addr: SocketAddr,
    pub mount_addr: SocketAddr,
    pub image_addr: SocketAddr,
    main: Shared,
    mount: Shared,
    image: Shared,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for FakeAir {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        for service in [Service::Main, Service::Mount, Service::Image] {
            self.drop_connections(service);
        }
    }
}

impl FakeAir {
    pub async fn start() -> Self {
        let (main_addr, main, main_task) = listen(Service::Main).await;
        let (mount_addr, mount, mount_task) = listen(Service::Mount).await;
        let (image_addr, image, image_task) = listen(Service::Image).await;
        Self {
            main_addr,
            mount_addr,
            image_addr,
            main,
            mount,
            image,
            tasks: vec![main_task, mount_task, image_task],
        }
    }

    fn state(&self, service: Service) -> std::sync::MutexGuard<'_, ServiceState> {
        match service {
            Service::Main => &self.main,
            Service::Mount => &self.mount,
            Service::Image => &self.image,
        }
        .lock()
        .unwrap()
    }

    fn answer(&self, service: Service, method: &str, answer: Answer) -> &Self {
        self.state(service)
            .answers
            .insert(method.to_string(), answer);
        self
    }

    /// Answer `method` on a control service with `result`.
    pub fn on(&self, service: Service, method: &str, result: Value) -> &Self {
        self.answer(service, method, Answer::Result(result))
    }

    /// Answer `method` on a control service with an error.
    pub fn on_error(&self, service: Service, method: &str, code: i64, message: &str) -> &Self {
        self.answer(
            service,
            method,
            Answer::Error {
                code,
                message: message.to_string(),
            },
        )
    }

    /// Never answer `method` on a control service.
    pub fn on_silence(&self, service: Service, method: &str) -> &Self {
        self.answer(service, method, Answer::Silence)
    }

    /// Gate the main service as a real ASIAIR does: until a connection has
    /// sent `verify_client` with the challenge signed by the private half of
    /// `public_key_pem` (RSA PKCS#1 v1.5 over SHA-1, base64), only
    /// `test_connection` and `get_verify_str` are answered and everything
    /// else is dropped without a reply.
    pub fn require_verification(&self, public_key_pem: &str) -> &Self {
        let public = RsaPublicKey::from_public_key_pem(public_key_pem).expect("public key PEM");
        self.state(Service::Main).verifier = Some(VerifyingKey::<Sha1>::new(public));
        self
    }

    /// Write an event line to every connection of a control service now.
    pub fn emit(&self, service: Service, event: Value) -> &Self {
        let mut line = event.to_string().into_bytes();
        line.extend_from_slice(b"\r\n");
        self.state(service)
            .clients
            .retain(|_, client| client.send(ToClient::Send(line.clone())).is_ok());
        self
    }

    /// Send bytes, as they are, to every client now connected to a service:
    /// a frame nobody asked for, on the image service.
    pub fn send_raw(&self, service: Service, bytes: Vec<u8>) -> &Self {
        self.state(service)
            .clients
            .retain(|_, client| client.send(ToClient::Send(bytes.clone())).is_ok());
        self
    }

    /// Answer `method` on the image service with a frame: `header`, with the
    /// payload's length and the request's id filled in, then `payload`.
    pub fn set_image(&self, method: &str, header: ImageHeader, payload: Vec<u8>) -> &Self {
        self.state(Service::Image)
            .images
            .insert(method.to_string(), (header, payload));
        self
    }

    /// Every request a service has received so far.
    pub fn received(&self, service: Service) -> Vec<Value> {
        self.state(service).received.clone()
    }

    /// The requests a service has received for one method.
    pub fn received_method(&self, service: Service, method: &str) -> Vec<Value> {
        self.received(service)
            .into_iter()
            .filter(|request| request.get("method").and_then(Value::as_str) == Some(method))
            .collect()
    }

    /// Close a service's client sockets. Its listener stays up.
    pub fn drop_connections(&self, service: Service) {
        for (_, client) in self.state(service).clients.drain() {
            let _ = client.send(ToClient::Close);
        }
    }

    /// How many connections a service has open now.
    pub fn connection_count(&self, service: Service) -> usize {
        self.state(service).clients.len()
    }
}

async fn listen(service: Service) -> (SocketAddr, Shared, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("address");
    let state: Shared = Arc::new(Mutex::new(ServiceState::default()));
    let shared = Arc::clone(&state);
    let task = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let (tx, rx) = mpsc::unbounded_channel();
            let id = {
                let mut state = shared.lock().unwrap();
                let id = state.next_client;
                state.next_client += 1;
                state.clients.insert(id, tx.clone());
                id
            };
            tokio::spawn(serve(service, socket, id, tx, rx, Arc::clone(&shared)));
        }
    });
    (addr, state, task)
}

/// One connection: answer its requests, and write what the test sends it.
async fn serve(
    service: Service,
    socket: TcpStream,
    id: u64,
    to_self: mpsc::UnboundedSender<ToClient>,
    mut outgoing: mpsc::UnboundedReceiver<ToClient>,
    shared: Shared,
) {
    let (read, mut write) = socket.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut verified = false;
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { break };
                let Ok(request) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                let reply = handle(service, &request, &mut verified, &shared);
                if let Some(bytes) = reply {
                    let _ = to_self.send(ToClient::Send(bytes));
                }
            }
            message = outgoing.recv() => match message {
                Some(ToClient::Send(bytes)) => {
                    if write.write_all(&bytes).await.is_err() || write.flush().await.is_err() {
                        break;
                    }
                }
                Some(ToClient::Close) | None => break,
            },
        }
    }
    let _ = write.shutdown().await;
    shared.lock().unwrap().clients.remove(&id);
}

/// Record a request and work out the bytes to answer it with, if any.
fn handle(
    service: Service,
    request: &Value,
    verified: &mut bool,
    shared: &Shared,
) -> Option<Vec<u8>> {
    let mut state = shared.lock().unwrap();
    state.received.push(request.clone());
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");

    if service == Service::Image {
        if matches!(state.answers.get(method), Some(Answer::Silence)) {
            return None;
        }
        let (header, payload) = match state.images.get(method) {
            Some(image) => image.clone(),
            None if method == "test_connection" => {
                (ImageHeader::text(), SERVER_CONNECTED.as_bytes().to_vec())
            }
            None => (ImageHeader::error_text(), b"unknown mothod".to_vec()),
        };
        let mut frame = header
            .encode(payload.len() as u32, id.as_u64().unwrap_or(0))
            .to_vec();
        frame.extend_from_slice(&payload);
        return Some(frame);
    }

    let answer = match &state.verifier {
        Some(verifier) => match method {
            "get_verify_str" => Answer::Result(json!({ "str": CHALLENGE })),
            "verify_client" => {
                if signature_is_valid(verifier, request) {
                    *verified = true;
                    Answer::Result(json!(0))
                } else {
                    Answer::Error {
                        code: 500,
                        message: "verify failed".to_string(),
                    }
                }
            }
            "pi_is_verified" if *verified => Answer::Result(json!(true)),
            "test_connection" => configured(&state, method),
            _ if !*verified => Answer::Silence,
            _ => configured(&state, method),
        },
        None => configured(&state, method),
    };
    control_line(&id, answer)
}

/// The answer a test registered for `method`, or the default.
fn configured(state: &ServiceState, method: &str) -> Answer {
    match state.answers.get(method) {
        Some(answer) => answer.clone(),
        None if method == "test_connection" => Answer::Result(json!(SERVER_CONNECTED)),
        None => Answer::Error {
            code: METHOD_NOT_FOUND.0,
            message: METHOD_NOT_FOUND.1.to_string(),
        },
    }
}

fn control_line(id: &Value, answer: Answer) -> Option<Vec<u8>> {
    const TIMESTAMP: &str = "2026-01-01T00:00:00.000000000Z";
    let reply = match answer {
        Answer::Result(result) => {
            json!({ "id": id, "jsonrpc": "2.0", "Timestamp": TIMESTAMP, "result": result })
        }
        Answer::Error { code, message } => {
            json!({ "id": id, "jsonrpc": "2.0", "Timestamp": TIMESTAMP, "error": message, "code": code })
        }
        Answer::Silence => return None,
    };
    let mut line = reply.to_string().into_bytes();
    line.extend_from_slice(b"\r\n");
    Some(line)
}

/// `verify_client` takes `[signature_base64, challenge]`.
fn signature_is_valid(verifier: &VerifyingKey<Sha1>, request: &Value) -> bool {
    let Some(params) = request.get("params").and_then(Value::as_array) else {
        return false;
    };
    let (Some(signature), Some(challenge)) = (
        params.first().and_then(Value::as_str),
        params.get(1).and_then(Value::as_str),
    ) else {
        return false;
    };
    if challenge != CHALLENGE {
        return false;
    }
    let Ok(signature) = BASE64.decode(signature) else {
        return false;
    };
    let Ok(signature) = Signature::try_from(signature.as_slice()) else {
        return false;
    };
    verifier.verify(challenge.as_bytes(), &signature).is_ok()
}

/// A key for a client and the PEM of its public half for
/// [`FakeAir::require_verification`]. Small, so that making it is quick.
pub fn key_pair() -> (scopinator_zwo::key::InteropKey, String) {
    use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
    let private = rsa::RsaPrivateKey::new(&mut rand::rngs::OsRng, 512).expect("key");
    let pem = private.to_pkcs8_pem(LineEnding::LF).expect("private PEM");
    let key = scopinator_zwo::key::InteropKey::from_pem(pem.as_str()).expect("load");
    let public = private
        .to_public_key()
        .to_public_key_pem(LineEnding::LF)
        .expect("public PEM");
    (key, public)
}

/// Wait, for at most two seconds, until `check` is true.
pub async fn eventually(check: impl Fn() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the condition never became true");
}
