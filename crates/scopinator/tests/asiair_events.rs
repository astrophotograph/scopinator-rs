//! What an ASIAIR reports, as unified events, against a scripted ASIAIR.
#![cfg(feature = "asiair")]

mod asiair_common;
#[path = "../../scopinator-asiair/tests/common/mod.rs"]
mod common;

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use common::{FakeAir, Service, key_pair};
use scopinator::backend::asiair::AsiairBackend;
use scopinator::{Backend, EventPayload, EventType, UnifiedEvent, UnifiedEventBus};
use serde_json::{Value, json};
use tokio::sync::broadcast;

const BACKEND: &str = "asiair:127.0.0.1";

struct Rig {
    fake: FakeAir,
    backend: AsiairBackend,
    events: broadcast::Receiver<UnifiedEvent>,
}

/// A backend on a fake ASIAIR, with the main service if `with_key`. The
/// fake answers nothing, so no device is attached or open: the events do
/// not depend on that.
async fn rig(with_key: bool) -> Rig {
    let fake = FakeAir::start().await;
    let mut config = asiair_common::config_for(&fake);
    if with_key {
        let (key, public) = key_pair();
        fake.require_verification(&public);
        config = config.with_key(key);
    }
    let bus = Arc::new(UnifiedEventBus::new(256));
    let events = bus.subscribe();
    let backend = AsiairBackend::connect(Ipv4Addr::LOCALHOST, config, bus)
        .await
        .unwrap();
    Rig {
        fake,
        backend,
        events,
    }
}

impl Rig {
    /// Everything on the bus once it has been quiet for a moment.
    async fn settled(&mut self) -> Vec<UnifiedEvent> {
        let mut seen = Vec::new();
        while let Ok(Ok(event)) =
            tokio::time::timeout(Duration::from_millis(300), self.events.recv()).await
        {
            seen.push(event);
        }
        seen
    }

    /// The same, as (type, source) pairs.
    async fn kinds(&mut self) -> Vec<(EventType, Option<String>)> {
        self.settled().await.iter().map(kind).collect()
    }
}

fn kind(event: &UnifiedEvent) -> (EventType, Option<String>) {
    (
        event.event_type.clone(),
        event.source.as_ref().map(ToString::to_string),
    )
}

fn of(device: &str, event_type: EventType) -> (EventType, Option<String>) {
    (event_type, Some(format!("{BACKEND}:{device}")))
}

fn goto(state: &str) -> Value {
    json!({"Event": "ScopeGoto", "state": state, "lapse_ms": 500, "RA": 5.6, "Dec": -5.4})
}

#[tokio::test]
async fn a_backend_that_connects_says_so_once() {
    let mut rig = rig(true).await;
    let events = rig.settled().await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(kind(&events[0]), (EventType::Connected, None));
    assert_eq!(events[0].device_id.to_string(), BACKEND);
    assert_eq!(rig.backend.id().to_string(), BACKEND);
}

#[tokio::test]
async fn a_slew_is_one_start_and_one_end_whatever_the_asiair_repeats() {
    let mut rig = rig(false).await;
    rig.settled().await;

    for state in ["working", "working", "working", "complete"] {
        rig.fake.emit(Service::Mount, goto(state));
    }
    let events = rig.settled().await;
    assert_eq!(
        events.iter().map(kind).collect::<Vec<_>>(),
        [
            of("mount", EventType::SlewStarted),
            of("mount", EventType::SlewCompleted)
        ]
    );
    assert!(events.iter().all(|e| e.device_id.to_string() == BACKEND));
    assert!(matches!(events[1].payload, EventPayload::Coordinates(_)));

    // The next slew starts anew.
    rig.fake.emit(Service::Mount, goto("working"));
    rig.fake.emit(Service::Mount, goto("working"));
    assert_eq!(rig.kinds().await, [of("mount", EventType::SlewStarted)]);
}

#[tokio::test]
async fn a_slew_that_fails_is_one_failure_with_the_asiairs_words() {
    let mut rig = rig(false).await;
    rig.settled().await;

    rig.fake.emit(Service::Mount, goto("working"));
    rig.fake.emit(
        Service::Mount,
        json!({"Event": "ScopeGoto", "state": "fail", "error": "internal error", "code": 300}),
    );
    let events = rig.settled().await;
    assert_eq!(
        events.iter().map(kind).collect::<Vec<_>>(),
        [
            of("mount", EventType::SlewStarted),
            of("mount", EventType::SlewFailed)
        ]
    );
    let EventPayload::Error {
        code,
        message,
        kind,
    } = &events[1].payload
    else {
        panic!("not an error payload");
    };
    assert_eq!(*code, 300);
    assert!(message.contains("internal error"), "{message}");
    assert_eq!(kind.as_deref(), Some("slew"));

    // A park that fails is an error about the mount.
    rig.fake.emit(
        Service::Mount,
        json!({"Event": "ScopeHome", "state": "fail", "error": "fail to operate", "code": 207}),
    );
    let events = rig.settled().await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(kind_of_error(&events[0]), (207, "park".to_string()));
}

fn kind_of_error(event: &UnifiedEvent) -> (i32, String) {
    assert_eq!(event.event_type, EventType::Error);
    let EventPayload::Error { code, kind, .. } = &event.payload else {
        panic!("not an error payload");
    };
    (*code, kind.clone().unwrap_or_default())
}

#[tokio::test]
async fn an_exposure_is_told_with_the_camera_as_its_source() {
    let mut rig = rig(true).await;
    rig.settled().await;

    for state in ["start", "downloading", "complete"] {
        rig.fake
            .emit(Service::Main, json!({"Event": "Exposure", "state": state}));
    }
    assert_eq!(
        rig.kinds().await,
        [
            of("camera", EventType::ExposureStarted),
            of("camera", EventType::ExposureCompleted),
            of("camera", EventType::ImageReady),
        ]
    );

    rig.fake.emit(
        Service::Main,
        json!({"Event": "Exposure", "state": "fail", "error": "exposure failed", "code": 238}),
    );
    let events = rig.settled().await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(kind_of_error(&events[0]), (238, "exposure".to_string()));
    assert_eq!(kind(&events[0]).1, of("camera", EventType::Error).1);
}

#[tokio::test]
async fn a_focuser_move_that_ends_is_told_with_its_position() {
    let mut rig = rig(true).await;
    rig.settled().await;

    rig.fake.emit(
        Service::Main,
        json!({"Event": "FocuserMove", "state": "working", "position": 12000}),
    );
    rig.fake.emit(
        Service::Main,
        json!({"Event": "FocuserMove", "state": "complete", "position": 12500}),
    );
    let events = rig.settled().await;
    assert_eq!(
        events.iter().map(kind).collect::<Vec<_>>(),
        [of("focuser", EventType::FocuserMoveCompleted)]
    );
    assert!(matches!(
        events[0].payload,
        EventPayload::FocuserPosition(12500)
    ));

    rig.fake.emit(
        Service::Main,
        json!({"Event": "FocuserMove", "state": "fail", "error": "stalled", "code": 207}),
    );
    let events = rig.settled().await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(kind_of_error(&events[0]), (207, "focuser move".to_string()));
}

#[tokio::test]
async fn losing_both_connections_is_one_disconnect_and_one_connect() {
    let mut rig = rig(true).await;
    rig.settled().await;

    rig.fake.drop_connections(Service::Mount);
    rig.fake.drop_connections(Service::Main);
    // Until both are back, and a while longer for anything more.
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !seen.contains(&(EventType::Connected, None)) {
        let event = tokio::time::timeout_at(deadline, rig.events.recv())
            .await
            .expect("the backend connects again")
            .unwrap();
        seen.push(kind(&event));
    }
    seen.extend(rig.kinds().await);
    assert_eq!(
        seen,
        [
            (EventType::Disconnected, None),
            (EventType::Connected, None)
        ]
    );
    // Both sockets were new ones.
    assert_eq!(rig.backend.mount_connection().session(), 2);
    assert_eq!(rig.backend.main_connection().unwrap().session(), 2);
}

#[tokio::test]
async fn what_is_not_translated_yields_nothing() {
    let mut rig = rig(true).await;
    rig.settled().await;

    for event in [
        json!({"Event": "PlateSolve", "state": "complete"}),
        json!({"Event": "Annotate", "state": "complete"}),
        json!({"Event": "PiStatus", "is_undervolt": false, "temp": 51.2}),
        json!({"Event": "SomethingNew", "state": "working"}),
        json!({"Event": "Exposure", "state": "a state not known"}),
        json!({"Event": "Exposure"}),
        json!({"no event": true}),
    ] {
        rig.fake.emit(Service::Main, event);
    }
    for event in [
        json!({"Event": "ScopeHome", "state": "working"}),
        json!({"Event": "ScopeHome", "state": "complete"}),
        json!({"Event": "OpenMount", "state": "complete"}),
        json!({"Event": "GuideStep", "dx": 0.2}),
        json!({"Event": "ScopeGoto", "state": "odd"}),
    ] {
        rig.fake.emit(Service::Mount, event);
    }
    assert_eq!(rig.kinds().await, []);

    // And the translating goes on.
    rig.fake.emit(Service::Mount, goto("complete"));
    assert_eq!(rig.kinds().await, [of("mount", EventType::SlewCompleted)]);
}
