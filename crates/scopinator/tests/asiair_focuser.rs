//! The ASIAIR's focuser as a `Focuser`, against a scripted ASIAIR.
#![cfg(feature = "asiair")]

mod asiair_common;
#[path = "../../scopinator-asiair/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeAir, Service, eventually, key_pair};
use scopinator::backend::asiair::{AsiairFocuser, AsiairFocuserTiming};
use scopinator::types::DeviceId;
use scopinator::{
    Backend, Device, EventPayload, EventType, Focuser, ScopinatorError, UnifiedEvent,
    UnifiedEventBus, WaitOptions, wait_for_focuser,
};
use scopinator_asiair::connection::{ControlConfig, ControlConnection};
use scopinator_asiair::focuser::FocuserClient;
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// Short waits, so that the tests run in real time.
fn quick() -> AsiairFocuserTiming {
    AsiairFocuserTiming {
        open_timeout: Duration::from_secs(2),
        open_poll: Duration::from_millis(20),
        start_grace: Duration::from_millis(150),
        position_gap: Duration::from_millis(40),
    }
}

/// A fake with a focuser open and still at 11000 of 60000 steps.
async fn air() -> FakeAir {
    let fake = FakeAir::start().await;
    fake.on(Service::Main, "get_focuser_state", json!({"state": "idle"}))
        .on(Service::Main, "get_focuser_position", json!(11000))
        .on(
            Service::Main,
            "get_focuser_info",
            json!({"max_step": 60000, "backlash": 0, "temperature": 4.5}),
        );
    for method in [
        "open_focuser",
        "close_focuser",
        "move_focuser",
        "stop_focuser",
    ] {
        fake.on(Service::Main, method, json!(0));
    }
    fake
}

struct Rig {
    focuser: AsiairFocuser,
    events: broadcast::Receiver<UnifiedEvent>,
}

async fn focuser_on(fake: &FakeAir) -> Rig {
    let main = ControlConnection::connect(fake.main_addr, ControlConfig::default())
        .await
        .unwrap();
    let bus = Arc::new(UnifiedEventBus::new(64));
    let events = bus.subscribe();
    let focuser = AsiairFocuser::new(FocuserClient::new(main), &DeviceId::new("asiair:test"), bus)
        .with_timing(quick());
    Rig { focuser, events }
}

async fn connected(fake: &FakeAir) -> Rig {
    let rig = focuser_on(fake).await;
    rig.focuser.connect().await.expect("the focuser connects");
    rig
}

fn params(fake: &FakeAir, method: &str) -> Vec<Value> {
    fake.received_method(Service::Main, method)
        .iter()
        .map(|request| request["params"].clone())
        .collect()
}

fn count(fake: &FakeAir, method: &str) -> usize {
    fake.received_method(Service::Main, method).len()
}

/// The focuser is moving, somewhere short of where it was sent.
fn moving(fake: &FakeAir, position: i64) {
    fake.on(
        Service::Main,
        "get_focuser_state",
        json!({"state": "moving"}),
    )
    .on(Service::Main, "get_focuser_position", json!(position));
}

/// The focuser is still, at `position`.
fn still(fake: &FakeAir, position: i64) {
    fake.on(Service::Main, "get_focuser_state", json!({"state": "idle"}))
        .on(Service::Main, "get_focuser_position", json!(position));
}

#[tokio::test]
async fn a_move_sends_the_position_and_one_out_of_range_sends_nothing() {
    let fake = air().await;
    let rig = connected(&fake).await;

    rig.focuser.move_to(12500).await.unwrap();
    assert_eq!(params(&fake, "move_focuser"), [json!([12500])]);
    // Both ends of the range are in it.
    rig.focuser.move_to(0).await.unwrap();
    rig.focuser.move_to(60000).await.unwrap();
    assert_eq!(count(&fake, "move_focuser"), 3);

    for position in [-1, 60001, i32::MAX] {
        let error = rig.focuser.move_to(position).await.unwrap_err();
        assert!(
            matches!(error, ScopinatorError::OutOfRange(_)),
            "{position}: {error:?}"
        );
        assert!(error.to_string().contains("60000"), "{error}");
    }
    assert_eq!(count(&fake, "move_focuser"), 3, "nothing more was sent");
}

#[tokio::test]
async fn a_relative_move_is_from_where_the_focuser_is() {
    let fake = air().await;
    let rig = connected(&fake).await;

    rig.focuser.move_relative(-200).await.unwrap();
    assert_eq!(params(&fake, "move_focuser"), [json!([10800])]);
    rig.focuser.move_relative(350).await.unwrap();
    assert_eq!(params(&fake, "move_focuser")[1], json!([11350]));

    // Past either end: refused, and nothing is sent.
    for offset in [-11001, 49001] {
        let error = rig.focuser.move_relative(offset).await.unwrap_err();
        assert!(
            matches!(error, ScopinatorError::OutOfRange(_)),
            "{offset}: {error:?}"
        );
    }
    assert_eq!(count(&fake, "move_focuser"), 2);
}

#[tokio::test]
async fn a_move_is_under_way_until_the_event_that_ends_it() {
    let fake = air().await;
    let mut rig = connected(&fake).await;
    assert!(!rig.focuser.is_moving().await.unwrap());

    rig.focuser.move_to(12500).await.unwrap();
    // It says it is still, a moment after accepting: it has yet to start.
    assert!(rig.focuser.is_moving().await.unwrap());
    moving(&fake, 11700);
    assert!(rig.focuser.is_moving().await.unwrap());
    fake.emit(
        Service::Main,
        json!({"Event": "FocuserMove", "state": "working", "position": 12000}),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(rig.focuser.is_moving().await.unwrap());

    still(&fake, 12500);
    fake.emit(
        Service::Main,
        json!({"Event": "FocuserMove", "state": "complete", "position": 12500}),
    );
    let done = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let event = rig.events.recv().await.unwrap();
            if event.event_type == EventType::FocuserMoveCompleted {
                return event;
            }
        }
    })
    .await
    .expect("the end of the move is told");
    assert_eq!(done.source.unwrap().to_string(), "asiair:test:focuser");
    assert!(matches!(done.payload, EventPayload::FocuserPosition(12500)));
    assert!(!rig.focuser.is_moving().await.unwrap());
}

#[tokio::test]
async fn with_no_events_the_focusers_own_state_says_whether_it_moves() {
    let fake = air().await;
    let rig = connected(&fake).await;

    rig.focuser.move_to(12500).await.unwrap();
    moving(&fake, 11400);
    assert!(rig.focuser.is_moving().await.unwrap());
    moving(&fake, 12499);
    assert!(rig.focuser.is_moving().await.unwrap());
    still(&fake, 12500);
    assert!(!rig.focuser.is_moving().await.unwrap());

    // A move that was stopped short: still, away from the target, and no
    // longer just accepted.
    rig.focuser.move_to(20000).await.unwrap();
    still(&fake, 15000);
    assert!(rig.focuser.is_moving().await.unwrap(), "within the grace");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!rig.focuser.is_moving().await.unwrap());

    // A move started by something else shows too.
    moving(&fake, 15500);
    assert!(rig.focuser.is_moving().await.unwrap());
    let position = rig.focuser.focuser_position().await.unwrap();
    assert_eq!(position.position, 15500);
    assert!(position.is_moving);
    assert_eq!(position.max_position, Some(60000));
    assert_eq!(position.temperature, Some(4.5));
}

#[tokio::test]
async fn a_state_that_does_not_tell_is_settled_by_reading_the_position_twice() {
    let fake = air().await;
    let rig = connected(&fake).await;
    // A reply with no `state` in it.
    fake.on(Service::Main, "get_focuser_state", json!({"busy": 1}));

    let reads = count(&fake, "get_focuser_position");
    assert!(!rig.focuser.is_moving().await.unwrap());
    assert_eq!(count(&fake, "get_focuser_position"), reads + 2);

    // The position changes between the two reads: it is moving.
    let checking = tokio::spawn(async move {
        let moving = rig.focuser.is_moving().await;
        (rig, moving)
    });
    eventually(|| count(&fake, "get_focuser_position") == reads + 3).await;
    fake.on(Service::Main, "get_focuser_position", json!(11040));
    let (_rig, moving) = checking.await.unwrap();
    assert!(moving.unwrap());
}

#[tokio::test]
async fn a_move_the_asiair_reports_failed_is_told_once() {
    let fake = air().await;
    let rig = connected(&fake).await;
    rig.focuser.move_to(12500).await.unwrap();
    fake.emit(
        Service::Main,
        json!({"Event": "FocuserMove", "state": "fail", "error": "focuser stalled", "code": 207}),
    );
    let mut told = None;
    for _ in 0..100 {
        if let Err(error) = rig.focuser.is_moving().await {
            told = Some(error);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let error = told.expect("the failure is told");
    assert!(error.to_string().contains("focuser stalled"), "{error}");
    assert!(!rig.focuser.is_moving().await.unwrap());
}

#[tokio::test]
async fn halt_is_not_supported_when_the_asiair_does_not_know_the_request() {
    let fake = air().await;
    let rig = connected(&fake).await;
    rig.focuser.halt().await.expect("an ASIAIR that knows it");
    assert_eq!(count(&fake, "stop_focuser"), 1);

    fake.on_error(Service::Main, "stop_focuser", 103, "method not found");
    let error = rig.focuser.halt().await.unwrap_err();
    assert!(error.is_not_supported(), "{error:?}");

    // Any other refusal is the ASIAIR's error.
    fake.on_error(Service::Main, "stop_focuser", 207, "fail to operate");
    let error = rig.focuser.halt().await.unwrap_err();
    assert!(!error.is_not_supported(), "{error:?}");
    assert!(error.to_string().contains("207"), "{error}");
}

#[tokio::test]
async fn the_wait_helper_waits_for_the_focuser_to_stop() {
    let fake = air().await;
    let rig = connected(&fake).await;
    let options = WaitOptions {
        poll_interval: Duration::from_millis(20),
        ..WaitOptions::with_timeout(Duration::from_secs(5))
    };

    rig.focuser.move_to(12500).await.unwrap();
    moving(&fake, 11500);
    let arriving = async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        still(&fake, 12500);
    };
    let started = tokio::time::Instant::now();
    let (waited, ()) = tokio::join!(wait_for_focuser(&rig.focuser, options), arriving);
    waited.expect("the move is waited for");
    assert!(started.elapsed() >= Duration::from_millis(250));
}

#[tokio::test]
async fn connecting_opens_the_first_focuser_by_number_and_waits_until_it_is_open() {
    let fake = air().await;
    fake.on(
        Service::Main,
        "get_focuser_state",
        json!({"state": "close"}),
    );
    let rig = focuser_on(&fake).await;
    assert!(!rig.focuser.is_connected());
    assert_eq!(rig.focuser.capabilities().max_position, None);

    let connecting = tokio::spawn(async move {
        let done = rig.focuser.connect().await;
        (rig, done)
    });
    eventually(|| count(&fake, "open_focuser") == 1).await;
    assert_eq!(params(&fake, "open_focuser")[0], json!([0]));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!connecting.is_finished(), "it takes a moment to come up");
    fake.on(Service::Main, "get_focuser_state", json!({"state": "idle"}));

    let (rig, done) = connecting.await.unwrap();
    done.unwrap();
    assert!(rig.focuser.is_connected());
    assert_eq!(rig.focuser.id().to_string(), "asiair:test:focuser");
    let capabilities = rig.focuser.capabilities();
    assert!(capabilities.absolute && capabilities.has_temperature);
    assert_eq!(capabilities.max_position, Some(60000));

    // One that is open already is left as it is.
    let fake = air().await;
    let _open = connected(&fake).await;
    assert_eq!(count(&fake, "open_focuser"), 0);
}

#[tokio::test]
async fn the_backend_hands_out_a_focuser_only_when_the_asiair_has_one() {
    let fake = air().await;
    let (key, public) = key_pair();
    fake.require_verification(&public);
    let config = asiair_common::config_for(&fake)
        .with_key(key.clone())
        .with_focuser_timing(quick());
    let backend = asiair_common::connect(config).await.unwrap();
    let focuser = backend.focuser().expect("the ASIAIR has a focuser");
    assert_eq!(focuser.id().to_string(), "asiair:127.0.0.1:focuser");
    assert!(focuser.is_connected());
    assert_eq!(backend.asiair_focuser().unwrap().id(), focuser.id());
    backend.disconnect().await.unwrap();
    assert_eq!(count(&fake, "close_focuser"), 0, "the focuser is left open");

    // An ASIAIR that refuses every focuser request has none.
    let bare = FakeAir::start().await;
    bare.require_verification(&public);
    let config = asiair_common::config_for(&bare)
        .with_key(key)
        .with_focuser_timing(quick());
    let backend = asiair_common::connect(config).await.unwrap();
    assert!(backend.focuser().is_none());
    backend.disconnect().await.unwrap();
}
