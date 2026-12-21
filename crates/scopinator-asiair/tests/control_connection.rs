//! The control connection against the fake ASIAIR.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeAir, Service, eventually, key_pair};
use scopinator_asiair::AsiairError;
use scopinator_asiair::connection::{ControlConfig, ControlConnection, Keepalive, LinkState};
use serde_json::{Value, json};

fn methods(requests: &[Value]) -> Vec<&str> {
    requests
        .iter()
        .map(|request| request["method"].as_str().unwrap_or(""))
        .collect()
}

/// A configuration with short waits, and no keepalive unless one is given.
fn quick() -> ControlConfig {
    let mut config = ControlConfig::default();
    config.request_timeout = Duration::from_millis(300);
    config.handshake_timeout = Duration::from_millis(500);
    config
}

#[tokio::test]
async fn a_request_returns_its_result_and_an_error_reply_the_devices_error() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_get_ra_dec", json!([5.5, 30.25, 7.0]));
    air.on_error(Service::Mount, "scope_goto", 300, "internal error");
    let mount = ControlConnection::connect(air.mount_addr, quick())
        .await
        .unwrap();
    assert_eq!(mount.state(), LinkState::Ready);

    let result = mount.request("scope_get_ra_dec", None).await.unwrap();
    assert_eq!(result, json!([5.5, 30.25, 7.0]));

    let refused = mount
        .request("scope_goto", Some(json!([1.5, -20.0])))
        .await
        .unwrap_err();
    match refused {
        AsiairError::Device { code, message } => {
            assert_eq!(code, 300);
            assert_eq!(message, "internal error");
        }
        other => panic!("{other:?}"),
    }

    // Sent as given, with no marker and no handshake on a keyless connection.
    let received = air.received(Service::Mount);
    assert_eq!(methods(&received), ["scope_get_ra_dec", "scope_goto"]);
    assert!(received[0].get("params").is_none());
    assert_eq!(received[1]["params"], json!([1.5, -20.0]));
    assert_ne!(received[0]["id"], received[1]["id"]);
    mount.shutdown().await;
}

#[tokio::test]
async fn with_a_key_the_handshake_comes_first_and_gated_methods_answer() {
    let air = FakeAir::start().await;
    let (key, public) = key_pair();
    air.require_verification(&public);
    air.on(Service::Main, "get_camera_state", json!({"state": "idle"}));
    let mut config = quick();
    config.key = Some(key);

    let main = ControlConnection::connect(air.main_addr, config)
        .await
        .unwrap();
    let state = main.request("get_camera_state", None).await.unwrap();
    assert_eq!(state["state"], "idle");

    let received = air.received(Service::Main);
    assert_eq!(
        methods(&received),
        [
            "get_verify_str",
            "verify_client",
            "pi_is_verified",
            "get_camera_state"
        ]
    );
    // verify_client takes two positional strings: the signature, the challenge.
    let params = received[1]["params"].as_array().unwrap();
    assert_eq!(params.len(), 2);
    assert_eq!(params[1], common::CHALLENGE);
    main.shutdown().await;
}

#[tokio::test]
async fn a_wrong_key_fails_the_connection_once() {
    let air = FakeAir::start().await;
    let (_, public) = key_pair();
    let (wrong, _) = key_pair();
    air.require_verification(&public);
    let mut config = quick();
    config.key = Some(wrong);

    let error = ControlConnection::connect(air.main_addr, config)
        .await
        .err()
        .expect("a refused key");
    assert!(matches!(error, AsiairError::AuthFailed(_)), "{error:?}");

    // One attempt, and no socket left behind.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(air.received_method(Service::Main, "verify_client").len(), 1);
    eventually(|| air.connection_count(Service::Main) == 0).await;
}

#[tokio::test]
async fn without_a_key_a_gated_service_times_out_and_says_which_method() {
    let air = FakeAir::start().await;
    let (_, public) = key_pair();
    air.require_verification(&public);
    air.on(Service::Main, "get_camera_state", json!({"state": "idle"}));
    let main = ControlConnection::connect(air.main_addr, quick())
        .await
        .unwrap();

    let error = main.request("get_camera_state", None).await.unwrap_err();
    match error {
        AsiairError::Timeout { method, .. } => assert_eq!(method, "get_camera_state"),
        other => panic!("{other:?}"),
    }
    main.shutdown().await;
}

#[tokio::test]
async fn an_unanswered_request_times_out_and_the_next_one_works() {
    let air = FakeAir::start().await;
    air.on_silence(Service::Mount, "scope_park");
    air.on(Service::Mount, "scope_get_track_state", json!(true));
    let mount = ControlConnection::connect(air.mount_addr, quick())
        .await
        .unwrap();

    let error = mount.request("scope_park", None).await.unwrap_err();
    assert!(matches!(error, AsiairError::Timeout { .. }), "{error:?}");
    assert_eq!(
        mount.request("scope_get_track_state", None).await.unwrap(),
        json!(true)
    );
    assert_eq!(mount.state(), LinkState::Ready);
    mount.shutdown().await;
}

#[tokio::test]
async fn a_long_wait_can_be_asked_for_per_request() {
    let air = FakeAir::start().await;
    air.on_silence(Service::Mount, "scope_park");
    let mount = ControlConnection::connect(air.mount_addr, quick())
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let error = mount
        .request_within("scope_park", None, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(matches!(error, AsiairError::Timeout { .. }));
    assert!(started.elapsed() < Duration::from_millis(250));
    mount.shutdown().await;
}

#[tokio::test]
async fn an_event_reaches_every_subscriber() {
    let air = FakeAir::start().await;
    let mount = ControlConnection::connect(air.mount_addr, quick())
        .await
        .unwrap();
    let mut first = mount.subscribe();
    let mut second = mount.subscribe();
    // The fake can only send to a connection it has accepted.
    eventually(|| air.connection_count(Service::Mount) == 1).await;

    let event = json!({"Event": "ScopeGoto", "state": "working", "RA": 5.5, "Dec": 30.0});
    air.emit(Service::Mount, event.clone());

    let wait = Duration::from_secs(2);
    assert_eq!(
        tokio::time::timeout(wait, first.recv())
            .await
            .unwrap()
            .unwrap(),
        event
    );
    assert_eq!(
        tokio::time::timeout(wait, second.recv())
            .await
            .unwrap()
            .unwrap(),
        event
    );
    mount.shutdown().await;
}

#[tokio::test]
async fn an_idle_connection_sends_the_keepalive_and_a_busy_one_does_not() {
    // In real time, since the fake is on real sockets: the interval is ten
    // times the gap between the busy phase's requests.
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_get_info", json!({}));
    air.on(Service::Mount, "scope_get_track_state", json!(true));
    let mut config = quick();
    config.request_timeout = Duration::from_secs(5);
    config.keepalive = Some(Keepalive {
        method: "scope_get_info".to_string(),
        interval: Duration::from_millis(300),
    });
    let mount = ControlConnection::connect(air.mount_addr, config)
        .await
        .unwrap();

    // Busy: a request every 30 ms leaves no 300 ms of silence.
    for _ in 0..30 {
        mount.request("scope_get_track_state", None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(
        air.received_method(Service::Mount, "scope_get_info").len(),
        0,
        "a keepalive went out on a busy connection"
    );

    // Idle: one every 300 ms. Its replies reach nobody and break nothing.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let sent = air.received_method(Service::Mount, "scope_get_info").len();
    assert!((2..=4).contains(&sent), "{sent} keepalives in a second");
    assert!(
        air.received_method(Service::Mount, "scope_get_info")[0]
            .get("params")
            .is_none()
    );
    assert_eq!(
        mount.request("scope_get_track_state", None).await.unwrap(),
        json!(true)
    );
    assert_eq!(mount.state(), LinkState::Ready);
    mount.shutdown().await;
}

#[tokio::test]
async fn an_asiair_that_goes_quiet_is_reconnected_to() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_get_track_state", json!(true));
    // It stops answering the keepalive: hung, with the socket still open.
    air.on_silence(Service::Mount, "scope_get_info");
    let mut config = quick();
    config.keepalive = Some(Keepalive {
        method: "scope_get_info".to_string(),
        interval: Duration::from_millis(100),
    });
    config.receive_timeout = Some(Duration::from_millis(400));
    let mount = ControlConnection::connect(air.mount_addr, config)
        .await
        .unwrap();
    let mut states = mount.watch_state();
    // The limit counts from the last thing the ASIAIR said.
    mount.request("scope_get_track_state", None).await.unwrap();

    tokio::time::timeout(
        Duration::from_secs(3),
        states.wait_for(|state| *state == LinkState::Reconnecting),
    )
    .await
    .expect("the quiet socket is given up")
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        states.wait_for(|state| *state == LinkState::Ready),
    )
    .await
    .expect("and opened again")
    .unwrap();
    mount.shutdown().await;
}

#[tokio::test]
async fn a_key_refused_on_reconnecting_ends_the_attempts() {
    let air = FakeAir::start().await;
    let (key, public) = key_pair();
    air.require_verification(&public);
    let mut config = quick();
    config.key = Some(key);
    let main = ControlConnection::connect(air.main_addr, config)
        .await
        .unwrap();
    let mut states = main.watch_state();

    // The ASIAIR comes back wanting another key.
    let (_, other_public) = key_pair();
    air.require_verification(&other_public);
    air.drop_connections(Service::Main);

    tokio::time::timeout(
        Duration::from_secs(5),
        states.wait_for(|state| *state == LinkState::AuthFailed),
    )
    .await
    .expect("the refusal is noticed")
    .unwrap();
    let error = main.request("get_camera_state", None).await.unwrap_err();
    assert!(matches!(error, AsiairError::Disconnected), "{error:?}");
    // No further attempts.
    let attempts = air.received_method(Service::Main, "verify_client").len();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        air.received_method(Service::Main, "verify_client").len(),
        attempts
    );
    eventually(|| air.connection_count(Service::Main) == 0).await;
    main.shutdown().await;
}

#[tokio::test]
async fn a_dropped_connection_fails_what_was_waiting_and_comes_back_verified() {
    let air = FakeAir::start().await;
    let (key, public) = key_pair();
    air.require_verification(&public);
    air.on_silence(Service::Main, "open_camera");
    air.on(Service::Main, "get_camera_state", json!({"state": "idle"}));
    let mut config = quick();
    config.key = Some(key);
    config.request_timeout = Duration::from_secs(30);
    let main = Arc::new(
        ControlConnection::connect(air.main_addr, config)
            .await
            .unwrap(),
    );
    let mut states = main.watch_state();

    let waiting = {
        let main = Arc::clone(&main);
        tokio::spawn(async move { main.request("open_camera", None).await })
    };
    eventually(|| !air.received_method(Service::Main, "open_camera").is_empty()).await;

    air.drop_connections(Service::Main);

    // The request that was waiting fails now, not after its 30 seconds.
    let failed = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("the pending request ends when the connection does")
        .unwrap();
    assert!(
        matches!(failed, Err(AsiairError::Disconnected)),
        "{failed:?}"
    );

    // While it is down, a request fails at once.
    states
        .wait_for(|state| *state == LinkState::Reconnecting)
        .await
        .unwrap();
    let refused = main.request("get_camera_state", None).await.unwrap_err();
    assert!(matches!(refused, AsiairError::Disconnected), "{refused:?}");

    // It comes back by itself, verified again, and serves requests.
    tokio::time::timeout(
        Duration::from_secs(5),
        states.wait_for(|state| *state == LinkState::Ready),
    )
    .await
    .expect("reconnected within five seconds")
    .unwrap();
    let state = main.request("get_camera_state", None).await.unwrap();
    assert_eq!(state["state"], "idle");
    assert_eq!(main.session(), 2, "the second socket");
    assert_eq!(
        air.received_method(Service::Main, "verify_client").len(),
        2,
        "one handshake per socket"
    );
    main.shutdown().await;
}

#[tokio::test]
async fn shutdown_closes_the_socket_and_fails_later_requests() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_get_track_state", json!(true));
    let mount = ControlConnection::connect(air.mount_addr, quick())
        .await
        .unwrap();
    mount.request("scope_get_track_state", None).await.unwrap();
    eventually(|| air.connection_count(Service::Mount) == 1).await;

    mount.shutdown().await;

    assert_eq!(mount.state(), LinkState::Closed);
    eventually(|| air.connection_count(Service::Mount) == 0).await;
    let error = mount
        .request("scope_get_track_state", None)
        .await
        .unwrap_err();
    assert!(matches!(error, AsiairError::Disconnected), "{error:?}");
    // A second shutdown is harmless.
    mount.shutdown().await;
}

#[tokio::test]
async fn shutdown_during_a_reconnect_wait_returns_at_once() {
    let air = FakeAir::start().await;
    let mount = ControlConnection::connect(air.mount_addr, quick())
        .await
        .unwrap();
    let mut states = mount.watch_state();
    let addr = air.mount_addr;
    drop(air); // the ASIAIR is gone: every reconnect fails
    states
        .wait_for(|state| *state == LinkState::Reconnecting)
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_millis(500), mount.shutdown())
        .await
        .expect("shutdown does not wait out the backoff");
    assert_eq!(mount.state(), LinkState::Closed);
    let _ = addr;
}

#[tokio::test]
async fn an_address_nobody_listens_on_is_a_connection_error() {
    // Port 1 and not a port a fake has just left: the system may hand that
    // one to another test's fake at once.
    let addr = "127.0.0.1:1".parse().unwrap();
    let error = ControlConnection::connect(addr, quick())
        .await
        .err()
        .expect("nothing listens there");
    assert!(matches!(error, AsiairError::Connection(_)), "{error:?}");
}
