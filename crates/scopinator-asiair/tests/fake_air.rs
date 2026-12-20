//! The fake ASIAIR itself, driven with a plain socket.

mod common;

use std::time::Duration;

use common::{CHALLENGE, FakeAir, ImageHeader, SERVER_CONNECTED, Service};
use rsa::RsaPrivateKey;
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use scopinator_zwo::frame::{FrameHeader, HEADER_SIZE, PayloadKind};
use scopinator_zwo::key::{InteropKey, sign_challenge};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

/// A control-service client: one JSON object per line each way.
struct Lines {
    read: tokio::io::Lines<BufReader<OwnedReadHalf>>,
    write: OwnedWriteHalf,
}

impl Lines {
    async fn connect(addr: std::net::SocketAddr) -> Self {
        let (read, write) = TcpStream::connect(addr).await.unwrap().into_split();
        Self {
            read: BufReader::new(read).lines(),
            write,
        }
    }

    async fn send(&mut self, request: Value) {
        self.write
            .write_all(format!("{request}\r\n").as_bytes())
            .await
            .unwrap();
    }

    /// The next line, or `None` if none comes within `wait`.
    async fn next_within(&mut self, wait: Duration) -> Option<Value> {
        match tokio::time::timeout(wait, self.read.next_line()).await {
            Ok(Ok(Some(line))) => Some(serde_json::from_str(&line).unwrap()),
            _ => None,
        }
    }

    async fn next(&mut self) -> Value {
        self.next_within(Duration::from_secs(2))
            .await
            .expect("a line within two seconds")
    }

    async fn call(&mut self, request: Value) -> Value {
        self.send(request).await;
        self.next().await
    }
}

async fn eventually(check: impl Fn() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the condition never became true");
}

/// A key for the client and the public half for the fake.
fn key_pair() -> (InteropKey, String) {
    let private = RsaPrivateKey::new(&mut rand::rngs::OsRng, 512).unwrap();
    let key = InteropKey::from_pem(private.to_pkcs8_pem(LineEnding::LF).unwrap().as_str()).unwrap();
    let public = private
        .to_public_key()
        .to_public_key_pem(LineEnding::LF)
        .unwrap();
    (key, public)
}

#[tokio::test]
async fn a_registered_method_gets_its_result_and_an_unknown_one_103() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_get_ra_dec", json!([5.5, 30.25, 7.0]));
    let mut client = Lines::connect(air.mount_addr).await;

    let reply = client
        .call(json!({"id": 7, "method": "scope_get_ra_dec"}))
        .await;
    assert_eq!(reply["id"], 7);
    assert_eq!(reply["jsonrpc"], "2.0");
    assert_eq!(reply["result"], json!([5.5, 30.25, 7.0]));
    assert!(reply.get("error").is_none());

    let reply = client
        .call(json!({"id": 8, "method": "scope_goto", "params": [1.0, 2.0]}))
        .await;
    assert_eq!(reply["id"], 8);
    assert_eq!(reply["code"], 103);
    assert_eq!(reply["error"], "method not found");
    assert!(reply.get("result").is_none());

    // Both were recorded, parameters included.
    assert_eq!(air.received(Service::Mount).len(), 2);
    let gotos = air.received_method(Service::Mount, "scope_goto");
    assert_eq!(gotos.len(), 1);
    assert_eq!(gotos[0]["params"], json!([1.0, 2.0]));
    // Nothing reached the other services.
    assert!(air.received(Service::Main).is_empty());
}

#[tokio::test]
async fn a_scripted_error_and_the_default_test_connection() {
    let air = FakeAir::start().await;
    air.on_error(Service::Mount, "scope_goto", 300, "internal error");
    let mut client = Lines::connect(air.mount_addr).await;

    let reply = client.call(json!({"id": 1, "method": "scope_goto"})).await;
    assert_eq!(reply["code"], 300);
    assert_eq!(reply["error"], "internal error");

    let reply = client
        .call(json!({"id": 2, "method": "test_connection"}))
        .await;
    assert_eq!(reply["result"], SERVER_CONNECTED);
}

#[tokio::test]
async fn a_silenced_method_gets_no_reply_and_the_next_request_is_answered() {
    let air = FakeAir::start().await;
    air.on_silence(Service::Mount, "scope_park");
    air.on(Service::Mount, "scope_get_track_state", json!(true));
    let mut client = Lines::connect(air.mount_addr).await;

    client.send(json!({"id": 1, "method": "scope_park"})).await;
    assert_eq!(client.next_within(Duration::from_millis(200)).await, None);

    let reply = client
        .call(json!({"id": 2, "method": "scope_get_track_state"}))
        .await;
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["result"], true);
    assert_eq!(air.received_method(Service::Mount, "scope_park").len(), 1);
}

#[tokio::test]
async fn the_gated_main_service_opens_to_a_correct_signature() {
    let air = FakeAir::start().await;
    let (key, public) = key_pair();
    air.require_verification(&public);
    air.on(Service::Main, "get_camera_state", json!({"state": "idle"}));
    let mut client = Lines::connect(air.main_addr).await;

    // Before verification a gated method is dropped without a reply...
    client
        .send(json!({"id": 1, "method": "get_camera_state"}))
        .await;
    assert_eq!(client.next_within(Duration::from_millis(200)).await, None);
    // ...while the two ungated ones answer.
    let reply = client
        .call(json!({"id": 2, "method": "test_connection"}))
        .await;
    assert_eq!(reply["result"], SERVER_CONNECTED);
    let reply = client
        .call(json!({"id": 3, "method": "get_verify_str"}))
        .await;
    let challenge = reply["result"]["str"].as_str().unwrap().to_string();
    assert_eq!(challenge, CHALLENGE);

    let signature = sign_challenge(&key, &challenge);
    let reply = client
        .call(json!({"id": 4, "method": "verify_client", "params": [signature, challenge]}))
        .await;
    assert_eq!(reply["result"], 0);

    let reply = client
        .call(json!({"id": 5, "method": "pi_is_verified"}))
        .await;
    assert_eq!(reply["result"], true);
    let reply = client
        .call(json!({"id": 6, "method": "get_camera_state"}))
        .await;
    assert_eq!(reply["result"]["state"], "idle");

    // Verification belongs to the connection: a second one starts gated.
    let mut other = Lines::connect(air.main_addr).await;
    other
        .send(json!({"id": 1, "method": "get_camera_state"}))
        .await;
    assert_eq!(other.next_within(Duration::from_millis(200)).await, None);
}

#[tokio::test]
async fn a_wrong_signature_leaves_the_main_service_gated() {
    let air = FakeAir::start().await;
    let (_, public) = key_pair();
    let (other_key, _) = key_pair();
    air.require_verification(&public);
    air.on(Service::Main, "get_camera_state", json!({"state": "idle"}));
    let mut client = Lines::connect(air.main_addr).await;

    let signature = sign_challenge(&other_key, CHALLENGE);
    let reply = client
        .call(json!({"id": 1, "method": "verify_client", "params": [signature, CHALLENGE]}))
        .await;
    assert!(reply.get("error").is_some(), "{reply}");
    assert!(reply.get("result").is_none());

    client
        .send(json!({"id": 2, "method": "get_camera_state"}))
        .await;
    assert_eq!(client.next_within(Duration::from_millis(200)).await, None);
    client
        .send(json!({"id": 3, "method": "pi_is_verified"}))
        .await;
    assert_eq!(client.next_within(Duration::from_millis(200)).await, None);
}

#[tokio::test]
async fn the_mount_service_has_no_gate() {
    let air = FakeAir::start().await;
    let (_, public) = key_pair();
    air.require_verification(&public);
    air.on(Service::Mount, "scope_get_track_state", json!(false));
    let mut client = Lines::connect(air.mount_addr).await;

    let reply = client
        .call(json!({"id": 1, "method": "scope_get_track_state"}))
        .await;
    assert_eq!(reply["result"], false);
    // As on a real device, the mount service does not know the handshake.
    let reply = client
        .call(json!({"id": 2, "method": "get_verify_str"}))
        .await;
    assert_eq!(reply["code"], 103);
}

#[tokio::test]
async fn an_event_reaches_every_client_of_its_service() {
    let air = FakeAir::start().await;
    let mut first = Lines::connect(air.mount_addr).await;
    let mut second = Lines::connect(air.mount_addr).await;
    let mut elsewhere = Lines::connect(air.main_addr).await;
    eventually(|| air.connection_count(Service::Mount) == 2).await;
    eventually(|| air.connection_count(Service::Main) == 1).await;

    let event = json!({"Event": "ScopeGoto", "state": "complete", "RA": 5.5, "Dec": 30.0});
    air.emit(Service::Mount, event.clone());

    assert_eq!(first.next().await, event);
    assert_eq!(second.next().await, event);
    assert_eq!(
        elsewhere.next_within(Duration::from_millis(200)).await,
        None
    );
}

#[tokio::test]
async fn an_image_request_gets_a_header_and_its_payload() {
    let air = FakeAir::start().await;
    let payload: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
    air.set_image(
        "get_current_img",
        ImageHeader::zip(1472, 830),
        payload.clone(),
    );
    let mut socket = TcpStream::connect(air.image_addr).await.unwrap();

    // An id above 255: the header carries its low byte.
    socket
        .write_all(b"{\"id\":300,\"method\":\"get_current_img\"}\r\n")
        .await
        .unwrap();
    let mut raw = [0u8; HEADER_SIZE];
    socket.read_exact(&mut raw).await.unwrap();
    let header = FrameHeader::parse(&raw);
    assert!(header.has_valid_magic());
    assert_eq!(header.size as usize, payload.len());
    assert_eq!(header.request_id, 44);
    assert_eq!(header.payload_kind(), PayloadKind::Zip);
    assert_eq!((header.width, header.height), (1472, 830));
    let mut got = vec![0u8; header.size as usize];
    socket.read_exact(&mut got).await.unwrap();
    assert_eq!(got, payload);

    // The heartbeat is a text frame; an unknown method is an error-text one.
    socket
        .write_all(b"{\"id\":1,\"method\":\"test_connection\"}\r\n")
        .await
        .unwrap();
    socket.read_exact(&mut raw).await.unwrap();
    let header = FrameHeader::parse(&raw);
    assert_eq!(header.payload_kind(), PayloadKind::Text);
    assert_eq!(header.request_id, 1);
    let mut text = vec![0u8; header.size as usize];
    socket.read_exact(&mut text).await.unwrap();
    assert_eq!(text, SERVER_CONNECTED.as_bytes());

    socket
        .write_all(b"{\"id\":2,\"method\":\"get_star_image\"}\r\n")
        .await
        .unwrap();
    socket.read_exact(&mut raw).await.unwrap();
    let header = FrameHeader::parse(&raw);
    assert_eq!(header.payload_kind(), PayloadKind::ErrorText);
    let mut text = vec![0u8; header.size as usize];
    socket.read_exact(&mut text).await.unwrap();

    assert_eq!(air.received(Service::Image).len(), 3);
}

#[tokio::test]
async fn dropped_connections_close_and_new_ones_are_accepted() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_get_track_state", json!(true));
    let mut client = Lines::connect(air.mount_addr).await;
    eventually(|| air.connection_count(Service::Mount) == 1).await;

    air.drop_connections(Service::Mount);
    // The client sees the end of the stream.
    let end = tokio::time::timeout(Duration::from_secs(2), client.read.next_line())
        .await
        .expect("the socket closes within two seconds");
    assert!(matches!(end, Ok(None) | Err(_)), "{end:?}");
    eventually(|| air.connection_count(Service::Mount) == 0).await;

    let mut again = Lines::connect(air.mount_addr).await;
    let reply = again
        .call(json!({"id": 1, "method": "scope_get_track_state"}))
        .await;
    assert_eq!(reply["result"], true);
    assert_eq!(air.connection_count(Service::Mount), 1);
}

#[tokio::test]
async fn a_client_that_leaves_is_no_longer_counted() {
    let air = FakeAir::start().await;
    let client = Lines::connect(air.main_addr).await;
    eventually(|| air.connection_count(Service::Main) == 1).await;
    drop(client);
    eventually(|| air.connection_count(Service::Main) == 0).await;
}
