//! The client against a fake telescope that behaves like firmware 10.03:
//! once `verify_client` succeeds, every message on the control connection is
//! an encrypted `rpc1:` record, and a plain request closes the connection.
//!
//! The fake's rules are those of the seestar-spec secure-communication
//! chapter (R29 to R43), most of them read from the firmware and a few
//! observed on one S50 Pro on 2026-12-01. No telescope of ours has run
//! 10.03 against this client yet.

mod common;

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use common::{EnvelopeMaker, FakeSeestar, device_state_response};
use rsa::pkcs8::EncodePrivateKey;
use scopinator_seestar::rpc1::{self, FieldContext, Fields, Session, Side};
use scopinator_seestar::{
    ClientIdentity, ClockSync, InteropKey, SeestarClient, SeestarConfig, SeestarError,
};
use serde_json::{Value, json};

const LOCALHOST: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// A client key and what a telescope that knows its public half does with
/// each challenge: a fresh secret, wrapped.
fn key_and_telescope() -> (InteropKey, EnvelopeMaker) {
    let private = rsa::RsaPrivateKey::new(&mut rand::rngs::OsRng, 1024).unwrap();
    let public = private.to_public_key();
    let pem = private.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF).unwrap();
    let maker: EnvelopeMaker = Arc::new(move |challenge: &str| {
        let secret: [u8; rpc1::SECRET_LEN] = std::array::from_fn(|_| rand::random());
        let data = rpc1::wrap_secret(&mut rand::rngs::OsRng, &public, &secret, challenge).unwrap();
        (data, Session::from_secret(&secret, Side::Device))
    });
    (InteropKey::from_pem(pem.as_str()).unwrap(), maker)
}

async fn connect(fake: &FakeSeestar, config: SeestarConfig) -> SeestarClient {
    let client = SeestarClient::connect_with_ports_and_config(
        LOCALHOST,
        fake.control_addr,
        fake.imaging_addr,
        config,
    )
    .await
    .expect("connect");
    client
        .wait_for_connection(Duration::from_secs(5))
        .await
        .expect("control connected");
    client
}

fn methods(received: &[Value]) -> Vec<String> {
    received
        .iter()
        .map(|msg| msg["method"].as_str().unwrap_or("?").to_string())
        .collect()
}

/// The lines that crossed in plain text, as method names, and how many
/// records there were.
fn on_the_wire(fake: &FakeSeestar) -> (Vec<String>, usize) {
    let mut plain = Vec::new();
    let mut records = 0;
    for line in fake.raw_lines() {
        if rpc1::is_record(&line) {
            records += 1;
        } else if let Ok(msg) = serde_json::from_str::<Value>(line.trim()) {
            plain.push(msg["method"].as_str().unwrap_or("?").to_string());
        }
    }
    (plain, records)
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..300 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} did not happen within three seconds");
}

#[tokio::test]
async fn after_the_handshake_everything_crosses_as_records() {
    let fake = FakeSeestar::start().await;
    let (key, telescope) = key_and_telescope();
    fake.encrypt_messages(telescope);
    fake.respond("get_device_state", device_state_response(7003, "10.03"));
    fake.respond_ok("pi_get_time", json!({"year": 2026}));

    let config = SeestarConfig {
        interop_key: Some(key),
        ..SeestarConfig::default()
    };
    let client = connect(&fake, config).await;
    assert!(client.is_encrypted());

    // A command and its reply, through the records and back.
    let reply = client
        .send_raw_and_validate("get_setting", None)
        .await
        .expect("an answer");
    assert!(reply.get("echo_id").is_some(), "{reply}");
    // The firmware was learned from the connect-time probe, which was a
    // record too.
    eventually("the firmware being known", || {
        client.firmware_version().is_some()
    })
    .await;

    // Only the handshake crossed in plain text.
    let (plain, records) = on_the_wire(&fake);
    assert_eq!(plain, ["get_verify_str", "verify_client"]);
    assert!(records >= 2, "{records} records");
    // And the fake, having opened them, saw ordinary requests.
    let seen = methods(&fake.received_all());
    assert_eq!(seen[..2], ["get_verify_str", "verify_client"]);
    assert!(seen.contains(&"get_device_state".to_string()), "{seen:?}");
    assert!(seen.contains(&"get_setting".to_string()), "{seen:?}");
    // The connection is still the first: nothing got it closed.
    assert_eq!(fake.connection_count(), 1);
    client.shutdown().await;
}

#[tokio::test]
async fn events_arrive_through_the_records_and_plain_lines_among_them_too() {
    let fake = FakeSeestar::start().await;
    let (key, telescope) = key_and_telescope();
    fake.encrypt_messages(telescope);
    let client = connect(
        &fake,
        SeestarConfig {
            interop_key: Some(key),
            ..SeestarConfig::default()
        },
    )
    .await;
    let mut events = client.subscribe_events();

    // Sent by the device itself: sealed.
    fake.send_event(json!({"Event": "PiStatus", "Timestamp": "1.0", "temp": 31.5}));
    let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("an event")
        .unwrap();
    assert_eq!(event.name(), "PiStatus");

    // A line the device does not seal (a forwarded event can be one) is
    // read as before.
    fake.send_raw_fragment("{\"Event\":\"FocuserMove\",\"Timestamp\":\"2.0\",\"state\":\"complete\",\"position\":1500}\r\n");
    let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("an event")
        .unwrap();
    assert_eq!(event.name(), "FocuserMove");

    // A record that does not open is dropped, and the connection goes on.
    fake.send_raw_fragment("rpc1:AAAA\r\n");
    client
        .send_raw_and_validate("get_setting", None)
        .await
        .expect("still answering");
    assert_eq!(fake.connection_count(), 1);
    client.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn the_heartbeat_is_a_record_and_keeps_the_connection() {
    let fake = FakeSeestar::start().await;
    let (key, telescope) = key_and_telescope();
    fake.encrypt_messages(telescope);
    let client = connect(
        &fake,
        SeestarConfig {
            interop_key: Some(key),
            ..SeestarConfig::default()
        },
    )
    .await;
    // Past three heartbeats.
    for _ in 0..170 {
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
    }
    for _ in 0..200 {
        if methods(&fake.received_all())
            .iter()
            .filter(|method| *method == "pi_get_time")
            .count()
            >= 3
        {
            break;
        }
        tokio::time::advance(Duration::from_millis(20)).await;
        tokio::task::yield_now().await;
    }
    let beats = methods(&fake.received_all())
        .iter()
        .filter(|method| *method == "pi_get_time")
        .count();
    assert!(beats >= 3, "{beats} heartbeats");
    // A plain heartbeat would have closed the connection each time.
    assert_eq!(fake.connection_count(), 1);
    assert_eq!(on_the_wire(&fake).0, ["get_verify_str", "verify_client"]);
    assert!(client.is_control_connected() && client.is_encrypted());
    client.shutdown().await;
}

#[tokio::test]
async fn the_clock_and_the_identity_sent_at_connect_are_records() {
    let fake = FakeSeestar::start().await;
    let (key, telescope) = key_and_telescope();
    fake.encrypt_messages(telescope);
    let client = connect(
        &fake,
        SeestarConfig {
            interop_key: Some(key),
            clock_sync: ClockSync::Utc,
            ..SeestarConfig::default()
        },
    )
    .await;
    client
        .set_identity(ClientIdentity::named("scopinator test"))
        .await
        .unwrap();
    eventually("the clock and the identity arriving", || {
        let seen = methods(&fake.received_all());
        seen.contains(&"pi_set_time".to_string()) && seen.contains(&"set_setting".to_string())
    })
    .await;
    assert_eq!(on_the_wire(&fake).0, ["get_verify_str", "verify_client"]);
    assert_eq!(fake.connection_count(), 1);
    client.shutdown().await;
}

#[tokio::test]
async fn a_reconnection_negotiates_a_new_session() {
    let fake = FakeSeestar::start().await;
    let (key, telescope) = key_and_telescope();
    fake.encrypt_messages(telescope);
    let client = connect(
        &fake,
        SeestarConfig {
            interop_key: Some(key),
            ..SeestarConfig::default()
        },
    )
    .await;
    client
        .send_raw_and_validate("get_setting", None)
        .await
        .expect("an answer");

    fake.drop_connection();
    eventually("the reconnection", || fake.connection_count() == 2).await;
    client
        .wait_for_connection(Duration::from_secs(5))
        .await
        .unwrap();
    // The new connection has its own secret: a request sealed for the old
    // one would not open. This one does.
    let mut answered = false;
    for _ in 0..50 {
        if client
            .send_raw_and_validate("get_setting", None)
            .await
            .is_ok()
        {
            answered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(answered, "no answer on the new connection");
    assert!(client.is_encrypted());
    // Two handshakes in plain text, one for each connection, and no more.
    assert_eq!(
        on_the_wire(&fake).0,
        [
            "get_verify_str",
            "verify_client",
            "get_verify_str",
            "verify_client"
        ]
    );
    assert_eq!(fake.connection_count(), 2);
    client.shutdown().await;
}

#[tokio::test]
async fn an_envelope_without_a_message_format_leaves_the_connection_plain() {
    // Firmware 9.75: a key envelope, used for Wi-Fi passwords only.
    for result in [
        json!({"key_envelope": {"version": 1, "wrap": "RSA-OAEP-SHA256",
            "kdf": "HKDF-SHA256", "cipher": "AES-128-GCM", "data": "AAAA"}}),
        json!({"key_envelope": {"version": 1, "wrap": "RSA-OAEP-SHA256",
            "kdf": "HKDF-SHA256", "cipher": "AES-128-GCM", "msg_fmt": "enc1", "data": "AAAA"}}),
        json!({"key_envelope": {"msg_fmt": "none"}}),
        // A format this library has not heard of.
        json!({"key_envelope": {"msg_fmt": "rpc2", "data": "AAAA"}}),
        json!(0),
    ] {
        let fake = FakeSeestar::start().await;
        let (key, _) = key_and_telescope();
        fake.respond_ok("get_verify_str", json!({"str": "fake-challenge"}));
        fake.respond_ok("verify_client", result.clone());
        let client = connect(
            &fake,
            SeestarConfig {
                interop_key: Some(key),
                ..SeestarConfig::default()
            },
        )
        .await;
        assert!(!client.is_encrypted(), "{result}");
        client
            .send_raw_and_validate("get_setting", None)
            .await
            .expect("an answer in plain text");
        assert_eq!(on_the_wire(&fake).1, 0, "{result}");
        client.shutdown().await;
    }
}

#[tokio::test]
async fn an_envelope_that_cannot_be_used_fails_the_connection_and_says_why() {
    // An rpc1 envelope wrapped to another key, and one with a cipher this
    // library does not have: going on would only get the connection closed.
    let (_, stranger) = key_and_telescope();
    let (wrapped_for_another, _) = stranger("fake-challenge");
    for (envelope, wanted) in [
        (
            json!({"version": 1, "wrap": "RSA-OAEP-SHA256", "kdf": "HKDF-SHA256",
                "cipher": "AES-128-GCM", "msg_fmt": "rpc1", "data": wrapped_for_another}),
            "cannot be unwrapped",
        ),
        (
            json!({"version": 2, "wrap": "RSA-OAEP-SHA256", "kdf": "HKDF-SHA256",
                "cipher": "AES-256-GCM", "msg_fmt": "rpc1", "data": "AAAA"}),
            "AES-256-GCM",
        ),
        (
            json!({"version": 1, "wrap": "RSA-OAEP-SHA256", "kdf": "HKDF-SHA256",
                "cipher": "AES-128-GCM", "msg_fmt": "rpc1"}),
            "no data",
        ),
    ] {
        let fake = FakeSeestar::start().await;
        let (key, _) = key_and_telescope();
        fake.respond_ok("get_verify_str", json!({"str": "fake-challenge"}));
        fake.respond_ok("verify_client", json!({"key_envelope": envelope}));
        let client = SeestarClient::connect_with_ports_and_config(
            LOCALHOST,
            fake.control_addr,
            fake.imaging_addr,
            SeestarConfig {
                interop_key: Some(key),
                ..SeestarConfig::default()
            },
        )
        .await
        .expect("the client starts");
        let outcome = client.wait_for_connection(Duration::from_millis(700)).await;
        assert!(
            matches!(outcome, Err(SeestarError::Timeout(_))),
            "{wanted}: {outcome:?}"
        );
        assert!(!client.is_control_connected() && !client.is_encrypted());
        // Nothing was sent past the handshake.
        let seen = methods(&fake.received_all());
        assert!(
            seen.iter()
                .all(|method| method == "get_verify_str" || method == "verify_client"),
            "{wanted}: {seen:?}"
        );
        client.shutdown().await;
    }
}

#[tokio::test]
async fn the_fake_closes_on_a_plain_request_as_the_firmware_does() {
    // What 0.8.4 did on such a device, by hand: the handshake, then a plain
    // request. This pins the fake's gate, which the tests above rely on.
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let fake = FakeSeestar::start().await;
    let (_, telescope) = key_and_telescope();
    fake.encrypt_messages(telescope);
    let stream = tokio::net::TcpStream::connect(fake.control_addr)
        .await
        .unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    write
        .write_all(b"{\"id\":1,\"method\":\"verify_client\",\"params\":{\"sign\":\"x\",\"data\":\"c\"}}\r\n")
        .await
        .unwrap();
    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(reply["result"]["key_envelope"]["msg_fmt"], "rpc1");

    // One of the six still taken in plain text, answered in plain text.
    write
        .write_all(b"{\"id\":2,\"method\":\"test_connection\"}\r\n")
        .await
        .unwrap();
    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(reply["id"], 2);

    // Anything else: closed, with no reply.
    write
        .write_all(b"{\"id\":3,\"method\":\"pi_get_time\"}\r\n")
        .await
        .unwrap();
    assert_eq!(lines.next_line().await.unwrap(), None);
}

/// A telescope whose envelope secret the test knows too, so that it can
/// make the protected strings such a telescope would send.
fn key_and_known_telescope() -> (
    InteropKey,
    EnvelopeMaker,
    Arc<std::sync::Mutex<Option<Fields>>>,
) {
    let private = rsa::RsaPrivateKey::new(&mut rand::rngs::OsRng, 1024).unwrap();
    let public = private.to_public_key();
    let pem = private.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF).unwrap();
    let fields = Arc::new(std::sync::Mutex::new(None));
    let kept = Arc::clone(&fields);
    let maker: EnvelopeMaker = Arc::new(move |challenge: &str| {
        let secret: [u8; rpc1::SECRET_LEN] = std::array::from_fn(|_| rand::random());
        let data = rpc1::wrap_secret(&mut rand::rngs::OsRng, &public, &secret, challenge).unwrap();
        *kept.lock().unwrap() = Some(Session::from_secret(&secret, Side::Device).into_parts().2);
        (data, Session::from_secret(&secret, Side::Device))
    });
    (InteropKey::from_pem(pem.as_str()).unwrap(), maker, fields)
}

fn device_state_with_ap(ap: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "get_device_state", "code": 0, "id": 0,
        "result": {"ap": ap}})
}

#[tokio::test]
async fn the_access_points_password_is_read_from_its_protected_string() {
    // Firmware 9.75 (plain messages, an envelope for strings) and 10.03
    // (everything encrypted, and the string inside still protected).
    for encrypt in [false, true] {
        let fake = FakeSeestar::start().await;
        let (key, telescope, device_fields) = key_and_known_telescope();
        if encrypt {
            fake.encrypt_messages(telescope);
        } else {
            fake.hand_out_key_envelope(telescope);
        }
        let client = connect(
            &fake,
            SeestarConfig {
                interop_key: Some(key),
                ..SeestarConfig::default()
            },
        )
        .await;
        assert_eq!(client.is_encrypted(), encrypt);

        let ssid = "S30_1a2b3c";
        let token = device_fields
            .lock()
            .unwrap()
            .as_mut()
            .expect("the handshake made a session")
            .seal("correct horse", &FieldContext::access_point_password(ssid))
            .unwrap();
        assert!(rpc1::is_field(&token));
        fake.respond(
            "get_device_state",
            device_state_with_ap(json!({"ssid": ssid, "passwd": token, "is_5g": true})),
        );
        let ap = client.access_point().await.expect("the access point");
        assert_eq!(ap.ssid, ssid);
        assert_eq!(ap.password.as_deref(), Some("correct horse"));
        // The password is not in what gets printed.
        assert!(!format!("{ap:?}").contains("correct horse"));
        // Only the access point was asked for.
        let asked = fake
            .received_all()
            .into_iter()
            .rfind(|msg| msg["method"] == "get_device_state" && msg["params"].is_object())
            .expect("the request");
        assert_eq!(asked["params"], json!({"keys": ["ap"]}));

        // The same string again is a replay, and one made for another
        // network does not open: both are errors, not passwords.
        let error = client.access_point().await.expect_err("replayed");
        assert!(matches!(error, SeestarError::AuthFailed(_)), "{error}");
        let elsewhere = device_fields
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .seal(
                "correct horse",
                &FieldContext::access_point_password("S30_000000"),
            )
            .unwrap();
        fake.respond(
            "get_device_state",
            device_state_with_ap(json!({"ssid": ssid, "passwd": elsewhere})),
        );
        let error = client.access_point().await.expect_err("another network's");
        assert!(matches!(error, SeestarError::AuthFailed(_)), "{error}");
        client.shutdown().await;
    }
}

#[tokio::test]
async fn an_access_point_without_a_session_gives_what_the_telescope_gives() {
    let fake = FakeSeestar::start().await;
    let client = SeestarClient::connect_with_ports(LOCALHOST, fake.control_addr, fake.imaging_addr)
        .await
        .unwrap();
    client
        .wait_for_connection(Duration::from_secs(5))
        .await
        .unwrap();

    // Old firmware: the password as it is.
    fake.respond(
        "get_device_state",
        device_state_with_ap(json!({"ssid": "S50_abc", "passwd": "12345678"})),
    );
    let ap = client.access_point().await.unwrap();
    assert_eq!(
        (ap.ssid.as_str(), ap.password.as_deref()),
        ("S50_abc", Some("12345678"))
    );

    // 9.75 without a session: the telescope leaves the password out.
    fake.respond(
        "get_device_state",
        device_state_with_ap(json!({"ssid": "S30_abc"})),
    );
    let ap = client.access_point().await.unwrap();
    assert_eq!((ap.ssid.as_str(), ap.password), ("S30_abc", None));

    // A protected string with nothing to open it: an error that says so.
    fake.respond(
        "get_device_state",
        device_state_with_ap(json!({"ssid": "S30_abc", "passwd": "enc1:AAAA"})),
    );
    let error = client.access_point().await.expect_err("no session");
    assert!(error.to_string().contains("no session"), "{error}");

    // No access point section at all.
    fake.respond("get_device_state", device_state_response(2670, "6.70"));
    assert!(client.access_point().await.is_err());
    client.shutdown().await;
}

#[tokio::test]
async fn a_975_envelope_that_cannot_be_opened_does_not_stop_the_connection() {
    // Wrapped to another key: no protected strings, and everything else as
    // before.
    let fake = FakeSeestar::start().await;
    let (key, _) = key_and_telescope();
    let (_, strangers) = key_and_telescope();
    fake.hand_out_key_envelope(strangers);
    let client = connect(
        &fake,
        SeestarConfig {
            interop_key: Some(key),
            ..SeestarConfig::default()
        },
    )
    .await;
    assert!(!client.is_encrypted());
    client
        .send_raw_and_validate("get_setting", None)
        .await
        .expect("an answer in plain text");
    client.shutdown().await;
}
