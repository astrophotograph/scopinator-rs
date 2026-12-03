//! What INDI devices do, as events on the bus, against a scripted server.
#![cfg(feature = "indi")]

#[path = "../../scopinator-indi/tests/common/mod.rs"]
mod common;
mod indi_common;

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use common::FakeIndi;
use scopinator::backend::indi::{IndiBackend, IndiConfig};
use scopinator::{Backend, EventPayload, EventType, UnifiedEvent, UnifiedEventBus};
use tokio::sync::broadcast;

struct Observatory {
    fake: FakeIndi,
    backend: IndiBackend,
    events: broadcast::Receiver<UnifiedEvent>,
}

async fn observatory() -> Observatory {
    let fake = FakeIndi::start().await;
    indi_common::telescope(&fake, "Scope");
    indi_common::camera_with_wheel(&fake, "Camera");
    indi_common::focuser(&fake, "Focuser");
    let bus = Arc::new(UnifiedEventBus::new(256));
    let events = bus.subscribe();
    let backend = IndiBackend::connect(
        Ipv4Addr::LOCALHOST,
        fake.addr.port(),
        IndiConfig::default().with_settle_time(Duration::from_millis(150)),
        bus,
    )
    .await
    .expect("the backend connects");
    Observatory {
        fake,
        backend,
        events,
    }
}

impl Observatory {
    /// The events that arrive until none has for `quiet`.
    async fn collect(&mut self, quiet: Duration) -> Vec<UnifiedEvent> {
        let mut events = Vec::new();
        while let Ok(Ok(event)) = tokio::time::timeout(quiet, self.events.recv()).await {
            events.push(event);
        }
        events
    }

    /// The events up to and including the first of `wanted`.
    async fn until(&mut self, wanted: EventType) -> Vec<UnifiedEvent> {
        let mut events = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let event = tokio::time::timeout_at(deadline, self.events.recv())
                .await
                .unwrap_or_else(|_| panic!("no {wanted:?} within ten seconds: {events:?}"))
                .expect("the bus is open");
            let found = event.event_type == wanted;
            events.push(event);
            if found {
                return events;
            }
        }
    }

    fn position(&self, state: &str, ra: f64) {
        self.fake.send(&format!(
            r#"<setNumberVector device="Scope" name="EQUATORIAL_EOD_COORD" state="{state}"><oneNumber name="RA">{ra}</oneNumber><oneNumber name="DEC">20</oneNumber></setNumberVector>"#
        ));
    }
}

fn types(events: &[UnifiedEvent]) -> Vec<EventType> {
    events
        .iter()
        .map(|event| event.event_type.clone())
        .collect()
}

const QUIET: Duration = Duration::from_millis(300);

#[tokio::test]
async fn a_slew_is_one_start_and_one_completion_from_the_mount() {
    let mut observatory = observatory().await;
    // Being there is the first thing said, and the only one so far.
    let start = observatory.collect(QUIET).await;
    assert_eq!(types(&start), [EventType::Connected]);
    assert_eq!(start[0].device_id, observatory.backend.id());
    assert_eq!(start[0].source, None);

    observatory.position("Busy", 6.5);
    observatory.position("Busy", 6.8);
    observatory.position("Busy", 7.1);
    observatory.position("Ok", 7.25);
    let events = observatory.collect(QUIET).await;
    assert_eq!(
        types(&events),
        [EventType::SlewStarted, EventType::SlewCompleted]
    );
    let mount = observatory.backend.mount().unwrap().id();
    for event in &events {
        assert_eq!(event.device_id, observatory.backend.id());
        assert_eq!(event.source.as_ref(), Some(&mount));
    }
    match &events[1].payload {
        EventPayload::Coordinates(at) => assert!((at.ra.as_hours() - 7.25).abs() < 1e-9),
        other => panic!("got {other:?}"),
    }

    // Tracking: the position again and again, and nothing to report.
    for step in 0..10 {
        observatory.position("Ok", 7.25 + f64::from(step) * 0.0001);
    }
    assert!(observatory.collect(QUIET).await.is_empty());

    // One that fails on the way.
    observatory.position("Busy", 7.3);
    observatory.fake.send(
        r#"<setNumberVector device="Scope" name="EQUATORIAL_EOD_COORD" state="Alert" message="Slew limit reached"><oneNumber name="RA">7.4</oneNumber></setNumberVector>"#,
    );
    let events = observatory.collect(QUIET).await;
    assert_eq!(
        types(&events),
        [EventType::SlewStarted, EventType::SlewFailed]
    );
    assert!(matches!(
        &events[1].payload,
        EventPayload::Error { message, kind, .. }
            if message == "Slew limit reached" && kind.as_deref() == Some("slew")
    ));
}

#[tokio::test]
async fn each_device_reports_under_its_own_id() {
    let mut observatory = observatory().await;
    observatory.collect(QUIET).await;
    let backend = &observatory.backend;
    let camera = backend.cameras().await.unwrap()[0].id();
    let wheel = backend.filter_wheel().unwrap().id();
    let focuser = backend.focuser().unwrap().id();
    let mount = backend.mount().unwrap().id();
    let fake = &observatory.fake;

    // Tracking on, an exposure with its image, a filter change on the
    // camera's own wheel, a focuser move, and parking.
    fake.send(r#"<setSwitchVector device="Scope" name="TELESCOPE_TRACK_STATE" state="Ok"><oneSwitch name="TRACK_ON">On</oneSwitch><oneSwitch name="TRACK_OFF">Off</oneSwitch></setSwitchVector>"#);
    fake.send(r#"<setNumberVector device="Camera" name="CCD_EXPOSURE" state="Busy"><oneNumber name="CCD_EXPOSURE_VALUE">2</oneNumber></setNumberVector>"#);
    fake.send(r#"<setNumberVector device="Camera" name="CCD_EXPOSURE" state="Busy"><oneNumber name="CCD_EXPOSURE_VALUE">1</oneNumber></setNumberVector>"#);
    fake.send(r#"<setNumberVector device="Camera" name="CCD_EXPOSURE" state="Ok"><oneNumber name="CCD_EXPOSURE_VALUE">0</oneNumber></setNumberVector>"#);
    fake.send(r#"<setBLOBVector device="Camera" name="CCD1" state="Ok"><oneBLOB name="CCD1" size="3" format=".fits">AQID</oneBLOB></setBLOBVector>"#);
    fake.send(r#"<setNumberVector device="Camera" name="FILTER_SLOT" state="Busy"><oneNumber name="FILTER_SLOT_VALUE">1</oneNumber></setNumberVector>"#);
    fake.send(r#"<setNumberVector device="Camera" name="FILTER_SLOT" state="Ok"><oneNumber name="FILTER_SLOT_VALUE">3</oneNumber></setNumberVector>"#);
    fake.send(r#"<setNumberVector device="Focuser" name="ABS_FOCUS_POSITION" state="Busy"><oneNumber name="FOCUS_ABSOLUTE_POSITION">5200</oneNumber></setNumberVector>"#);
    fake.send(r#"<setNumberVector device="Focuser" name="ABS_FOCUS_POSITION" state="Ok"><oneNumber name="FOCUS_ABSOLUTE_POSITION">7000</oneNumber></setNumberVector>"#);
    fake.send(r#"<setSwitchVector device="Scope" name="TELESCOPE_PARK" state="Busy"><oneSwitch name="PARK">On</oneSwitch><oneSwitch name="UNPARK">Off</oneSwitch></setSwitchVector>"#);
    fake.send(r#"<setSwitchVector device="Scope" name="TELESCOPE_PARK" state="Ok"><oneSwitch name="PARK">On</oneSwitch><oneSwitch name="UNPARK">Off</oneSwitch></setSwitchVector>"#);

    let events = observatory.collect(QUIET).await;
    let seen: Vec<(EventType, Option<String>)> = events
        .iter()
        .map(|event| {
            (
                event.event_type.clone(),
                event.source.as_ref().map(ToString::to_string),
            )
        })
        .collect();
    let from = |id: &scopinator_types::DeviceId| Some(id.to_string());
    assert_eq!(
        seen,
        [
            (EventType::TrackingChanged, from(&mount)),
            (EventType::ExposureStarted, from(&camera)),
            (EventType::ExposureCompleted, from(&camera)),
            (EventType::ImageReady, from(&camera)),
            (EventType::FilterChanged, from(&wheel)),
            (EventType::FocuserMoveCompleted, from(&focuser)),
            (EventType::Parked, from(&mount)),
        ]
    );
    assert!(matches!(events[0].payload, EventPayload::Tracking(true)));
    assert!(matches!(
        &events[4].payload,
        EventPayload::FilterPosition { position: 2, name } if name.as_deref() == Some("Blue")
    ));
    assert!(matches!(
        events[5].payload,
        EventPayload::FocuserPosition(7000)
    ));
}

#[tokio::test]
async fn losing_the_server_and_finding_it_again_is_one_event_each() {
    let mut observatory = observatory().await;
    observatory.collect(QUIET).await;

    observatory.fake.drop_connections();
    let lost = observatory.until(EventType::Disconnected).await;
    assert_eq!(types(&lost), [EventType::Disconnected]);
    assert_eq!(lost[0].source, None);
    let back = observatory.until(EventType::Connected).await;
    assert_eq!(types(&back), [EventType::Connected]);
    // The server defining everything anew is not a change of anything.
    assert!(observatory.collect(QUIET).await.is_empty());

    // And what happens after that is seen as before.
    observatory.position("Busy", 6.6);
    observatory.position("Ok", 6.7);
    assert_eq!(
        types(&observatory.collect(QUIET).await),
        [EventType::SlewStarted, EventType::SlewCompleted]
    );
}
