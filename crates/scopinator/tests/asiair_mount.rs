//! The ASIAIR's mount as a `Mount`, against a scripted ASIAIR.
#![cfg(feature = "asiair")]

mod asiair_common;
#[path = "../../scopinator-asiair/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use common::{FakeAir, Service, eventually};
use scopinator::backend::asiair::{AsiairMount, AsiairMountTiming};
use scopinator::types::{
    Coordinates, DeviceId, Epoch, MountAxis, Prerequisite, SiteLocation, TrackingRate,
};
use scopinator::{
    Backend, Device, EventPayload, EventType, Mount, ScopinatorError, UnifiedEvent,
    UnifiedEventBus, WaitOptions, wait_for_park, wait_for_slew,
};
use scopinator_asiair::AsiairError;
use scopinator_asiair::connection::{ControlConfig, ControlConnection};
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// The date every conversion in these tests is made for.
fn the_date() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 7, 1, 0, 0, 0).unwrap()
}

/// Short waits, so that the tests run in real time.
fn quick() -> AsiairMountTiming {
    AsiairMountTiming {
        attach_timeout: Duration::from_secs(3),
        attach_poll: Duration::from_millis(20),
        site_hold: Duration::from_millis(300),
        site_deadline: Duration::from_millis(1500),
        site_poll: Duration::from_millis(40),
    }
}

/// `scope_get_info` for a mount at `ra_hours`, `dec_degrees`.
fn info(move_status: &str, ra_hours: f64, dec_degrees: f64) -> Value {
    json!({
        "RA": ra_hours,
        "Dec": dec_degrees,
        "move_status": move_status,
        "is_enable_track": true,
        "utc_time": "2026-07-01T00:00:10",
        "time_offset": "1",
    })
}

/// A fake with a mount attached that accepts every request the mount
/// makes. It sits at 1 h, +10 degrees, not moving.
async fn air() -> FakeAir {
    let fake = FakeAir::start().await;
    let ok = json!(0);
    fake.on(
        Service::Mount,
        "get_connected",
        json!({"mount": true, "mount_name": "ZWO AM5"}),
    )
    .on(
        Service::Mount,
        "get_connected_mount_info",
        json!({"model": "AM5N", "fw_ver": "1.3.2"}),
    )
    .on(
        Service::Mount,
        "scope_get_cap",
        json!(["goto", "sync", "park", "move"]),
    )
    .on(
        Service::Mount,
        "scope_get_track_mode",
        json!({"list": ["Sidereal", "Solar", "Lunar"], "index": 0}),
    )
    .on(Service::Mount, "scope_get_info", info("none", 1.0, 10.0))
    .on(Service::Mount, "scope_get_ra_dec", json!([1.0, 10.0, 3.5]))
    .on(Service::Mount, "scope_get_track_state", json!(true))
    .on(Service::Mount, "scope_get_location", json!([55.68, 12.57]));
    for method in [
        "set_connected",
        "scope_goto",
        "scope_sync",
        "scope_park",
        "scope_abort_slew",
        "scope_move",
        "scope_set_track_state",
        "scope_set_track_mode",
        "scope_set_location",
        "scope_set_time",
    ] {
        fake.on(Service::Mount, method, ok.clone());
    }
    fake
}

struct Rig {
    mount: AsiairMount,
    events: broadcast::Receiver<UnifiedEvent>,
}

/// A mount on `fake`'s mount service, not yet connected. The connection
/// has no keepalive, so that every request the fake sees is the mount's.
async fn mount_on(fake: &FakeAir) -> Rig {
    let connection = ControlConnection::connect(fake.mount_addr, ControlConfig::default())
        .await
        .unwrap();
    let bus = Arc::new(UnifiedEventBus::new(64));
    let events = bus.subscribe();
    let mount = AsiairMount::new(Arc::new(connection), &DeviceId::new("asiair:test"), bus)
        .with_clock(the_date)
        .with_timing(quick());
    Rig { mount, events }
}

async fn connected(fake: &FakeAir) -> Rig {
    let rig = mount_on(fake).await;
    rig.mount.connect().await.expect("the mount connects");
    rig
}

fn params(fake: &FakeAir, method: &str) -> Vec<Value> {
    fake.received_method(Service::Mount, method)
        .iter()
        .map(|request| request["params"].clone())
        .collect()
}

fn count(fake: &FakeAir, method: &str) -> usize {
    fake.received_method(Service::Mount, method).len()
}

/// The next event of `kind` on the bus.
async fn next_event(
    events: &mut broadcast::Receiver<UnifiedEvent>,
    kind: EventType,
) -> UnifiedEvent {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.event_type == kind {
                return event;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind:?} event"))
}

/// Call `check` until it is true, for at most two seconds.
async fn until(mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the condition never became true");
}

fn m42() -> Coordinates {
    Coordinates::from_hours(5.588, -5.39).unwrap()
}

/// Where a J2000 position is in the equinox of `date`, by the yearly
/// rates of precession (Meeus, *Astronomical Algorithms*, 21.1): not the
/// rotation the library applies.
fn precessed(ra_hours: f64, dec_degrees: f64, date: DateTime<Utc>) -> (f64, f64) {
    let j2000 = Utc.with_ymd_and_hms(2000, 1, 1, 12, 0, 0).unwrap();
    let years = (date - j2000).num_seconds() as f64 / (365.25 * 86_400.0);
    // Seconds of time, and seconds of arc, a year.
    let (m, n_time, n_arc) = (3.075, 1.336, 20.04);
    // Evaluated half-way, which takes care of most of the curvature.
    let step = |ra: f64, dec: f64, span: f64| {
        let (alpha, delta) = ((ra * 15.0).to_radians(), dec.to_radians());
        (
            ra + span * (m + n_time * alpha.sin() * delta.tan()) / 3600.0,
            dec + span * n_arc * alpha.cos() / 3600.0,
        )
    };
    let (ra_mid, dec_mid) = step(ra_hours, dec_degrees, years / 2.0);
    let (alpha, delta) = ((ra_mid * 15.0).to_radians(), dec_mid.to_radians());
    (
        ra_hours + years * (m + n_time * alpha.sin() * delta.tan()) / 3600.0,
        dec_degrees + years * n_arc * alpha.cos() / 3600.0,
    )
}

#[tokio::test]
async fn a_j2000_target_is_sent_in_hours_and_degrees_of_date() {
    let fake = air().await;
    let rig = connected(&fake).await;

    rig.mount.slew_to_coordinates(&m42()).await.unwrap();

    let sent = params(&fake, "scope_goto");
    assert_eq!(sent.len(), 1);
    let (ra, dec) = (sent[0][0].as_f64().unwrap(), sent[0][1].as_f64().unwrap());
    let (expected_ra, expected_dec) = precessed(5.588, -5.39, the_date());
    // The two ways of reckoning agree to a few seconds of arc.
    assert!(
        (ra - expected_ra).abs() * 3600.0 < 1.0,
        "RA {ra} h, expected {expected_ra}"
    );
    assert!(
        (dec - expected_dec).abs() * 3600.0 < 10.0,
        "Dec {dec}, expected {expected_dec}"
    );
    // And they are not the J2000 numbers: 26.5 years are 20 arcminutes.
    assert!(
        (ra - 5.588).abs() * 3600.0 > 60.0,
        "RA {ra} h was not converted"
    );
    assert!(ra > 5.588 && dec > -5.39);

    // A target that is of date already is sent as it is.
    let plain = Coordinates::from_hours(5.6, -5.3).unwrap();
    let of_date = Coordinates::with_epoch(plain.ra, plain.dec, Epoch::JNow);
    rig.mount.slew_to_coordinates(&of_date).await.unwrap();
    let sent = params(&fake, "scope_goto");
    assert!((sent[1][0].as_f64().unwrap() - 5.6).abs() < 1e-9);

    // A sync is converted the same way.
    rig.mount.sync_to_coordinates(&m42()).await.unwrap();
    let synced = params(&fake, "scope_sync");
    assert!((synced[0][0].as_f64().unwrap() - ra).abs() < 1e-9);
    assert!((synced[0][1].as_f64().unwrap() - dec).abs() < 1e-9);
}

#[tokio::test]
async fn the_position_is_read_in_degrees_and_labelled_of_date() {
    let fake = air().await;
    fake.on(Service::Mount, "scope_get_ra_dec", json!([5.5, 20.25, 3.5]));
    let rig = connected(&fake).await;

    let here = rig.mount.get_coordinates().await.unwrap();
    assert!((here.ra.as_degrees() - 82.5).abs() < 1e-9);
    assert!((here.dec.as_degrees() - 20.25).abs() < 1e-9);
    assert_eq!(here.epoch, Epoch::JNow);
    assert_eq!(rig.mount.capabilities().equatorial_system, Epoch::JNow);
}

#[tokio::test]
async fn a_slew_returns_at_once_and_is_under_way_until_the_asiair_says_complete() {
    let fake = air().await;
    let mut rig = connected(&fake).await;
    fake.on(Service::Mount, "scope_get_info", info("slewing", 3.0, 2.0));

    rig.mount.slew_to_coordinates(&m42()).await.unwrap();
    next_event(&mut rig.events, EventType::SlewStarted).await;
    assert!(rig.mount.is_slewing().await.unwrap());

    fake.emit(
        Service::Mount,
        json!({"Event": "ScopeGoto", "state": "working", "lapse_ms": 800, "RA": 4.0, "Dec": 0.0}),
    );
    // From here on the events are what counts. Reading the mount would say
    // that it has arrived: it is not moving, and it is at the target.
    let sent = params(&fake, "scope_goto");
    let (ra, dec) = (sent[0][0].as_f64().unwrap(), sent[0][1].as_f64().unwrap());
    fake.on(Service::Mount, "scope_get_info", info("none", ra, dec));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let reads = count(&fake, "scope_get_info");
    assert!(rig.mount.is_slewing().await.unwrap());
    assert_eq!(
        count(&fake, "scope_get_info"),
        reads,
        "the mount was not read"
    );

    fake.emit(
        Service::Mount,
        json!({"Event": "ScopeGoto", "state": "complete", "lapse_ms": 9000, "RA": ra, "Dec": dec}),
    );
    let done = next_event(&mut rig.events, EventType::SlewCompleted).await;
    assert_eq!(done.source.unwrap().to_string(), "asiair:test:mount");
    assert!(matches!(done.payload, EventPayload::Coordinates(_)));
    assert!(!rig.mount.is_slewing().await.unwrap());
}

#[tokio::test]
async fn a_slew_that_fails_is_told_once_and_as_an_event() {
    let fake = air().await;
    let mut rig = connected(&fake).await;

    rig.mount.slew_to_coordinates(&m42()).await.unwrap();
    fake.emit(
        Service::Mount,
        json!({"Event": "ScopeGoto", "state": "fail", "error": "internal error", "code": 300}),
    );
    let failed = next_event(&mut rig.events, EventType::SlewFailed).await;
    let EventPayload::Error {
        code,
        message,
        kind,
    } = failed.payload
    else {
        panic!("not an error payload");
    };
    assert_eq!(code, 300);
    assert!(message.contains("internal error"), "{message}");
    assert_eq!(kind.as_deref(), Some("slew"));

    let error = rig.mount.is_slewing().await.unwrap_err();
    assert!(error.to_string().contains("internal error"), "{error}");
    assert!(error.to_string().contains("300"), "{error}");
    assert!(!rig.mount.is_slewing().await.unwrap());
    assert!(!rig.mount.is_slewing().await.unwrap());
}

#[tokio::test]
async fn with_no_events_a_slew_is_over_when_the_mount_is_still_and_at_the_target() {
    let fake = air().await;
    let rig = connected(&fake).await;
    rig.mount.slew_to_coordinates(&m42()).await.unwrap();
    let sent = params(&fake, "scope_goto");
    let (ra, dec) = (sent[0][0].as_f64().unwrap(), sent[0][1].as_f64().unwrap());

    fake.on(Service::Mount, "scope_get_info", info("slewing", 3.0, 2.0));
    assert!(rig.mount.is_slewing().await.unwrap());
    // Still for a moment, far from the target: not there.
    fake.on(Service::Mount, "scope_get_info", info("none", 3.0, 2.0));
    assert!(rig.mount.is_slewing().await.unwrap());
    // Declination is there, right ascension is not yet.
    fake.on(
        Service::Mount,
        "scope_get_info",
        info("none", ra - 0.2, dec),
    );
    assert!(rig.mount.is_slewing().await.unwrap());
    // Moving, at the target: not settled.
    fake.on(Service::Mount, "scope_get_info", info("slewing", ra, dec));
    assert!(rig.mount.is_slewing().await.unwrap());

    fake.on(
        Service::Mount,
        "scope_get_info",
        info("none", ra + 0.001, dec),
    );
    assert!(!rig.mount.is_slewing().await.unwrap());
    assert!(!rig.mount.is_slewing().await.unwrap());

    // With no slew of its own, it says whether the mount is being moved.
    fake.on(Service::Mount, "scope_get_info", info("slewing", 3.0, 2.0));
    assert!(rig.mount.is_slewing().await.unwrap());
}

#[tokio::test]
async fn a_mount_that_refuses_the_goto_is_an_error_and_is_not_asked_again() {
    let fake = air().await;
    fake.on_error(Service::Mount, "scope_goto", 300, "internal error");
    let rig = connected(&fake).await;

    let error = rig.mount.slew_to_coordinates(&m42()).await.unwrap_err();
    assert!(
        matches!(
            &error,
            ScopinatorError::Asiair(AsiairError::Device { code: 300, message }) if message == "internal error"
        ),
        "{error:?}"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(count(&fake, "scope_goto"), 1);
    // No slew is under way, and no failure is waiting to be told.
    assert!(!rig.mount.is_slewing().await.unwrap());
}

#[tokio::test]
async fn altitude_and_azimuth_are_not_swapped() {
    let fake = air().await;
    fake.on(
        Service::Mount,
        "scope_get_horiz_coord",
        json!([35.5, 120.25]),
    );
    let rig = connected(&fake).await;
    let pointing = rig.mount.get_alt_az().await.unwrap();
    assert_eq!((pointing.altitude, pointing.azimuth), (35.5, 120.25));
}

#[tokio::test]
async fn the_first_read_of_the_mounts_state_on_a_socket_is_not_used() {
    let fake = air().await;
    let rig = connected(&fake).await;
    assert_eq!(count(&fake, "scope_get_info"), 0);

    let clock = rig.mount.get_utc().await.unwrap();
    assert_eq!(clock, Utc.with_ymd_and_hms(2026, 7, 1, 0, 0, 10).unwrap());
    assert_eq!(count(&fake, "scope_get_info"), 2, "one read thrown away");

    rig.mount.get_utc().await.unwrap();
    assert_eq!(count(&fake, "scope_get_info"), 3, "only the first");

    // A new socket: the first read on it is thrown away again.
    fake.drop_connections(Service::Mount);
    let connection = Arc::clone(rig.mount.client().connection());
    until(async || connection.session() == 2 && rig.mount.is_connected()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let before = count(&fake, "scope_get_info");
    rig.mount.get_utc().await.unwrap();
    assert_eq!(count(&fake, "scope_get_info"), before + 2);
}

#[tokio::test]
async fn a_site_the_asiair_drops_is_written_again_until_it_stays() {
    let fake = air().await;
    let rig = connected(&fake).await;
    let site = SiteLocation::new(55.68, 12.57).unwrap();
    fake.on(Service::Mount, "scope_get_location", json!([0.0, -0.0]));

    let started = tokio::time::Instant::now();
    let setting = tokio::spawn(async move {
        let done = rig.mount.set_site(&site).await;
        (rig, done)
    });
    // It reads back as nothing: written again, and again.
    eventually(|| count(&fake, "scope_set_location") >= 3).await;
    // Now it takes...
    fake.on(Service::Mount, "scope_get_location", json!([55.68, 12.57]));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !setting.is_finished(),
        "one good read is not a site that stays"
    );
    // ...and the attach that was settling undoes it.
    let written = count(&fake, "scope_set_location");
    fake.on(Service::Mount, "scope_get_location", json!([0.0, -0.0]));
    eventually(|| count(&fake, "scope_set_location") > written).await;
    fake.on(Service::Mount, "scope_get_location", json!([55.68, 12.57]));
    let held_from = tokio::time::Instant::now();

    let (rig, done) = setting.await.unwrap();
    done.expect("the site stays in the end");
    assert!(
        held_from.elapsed() >= Duration::from_millis(250),
        "held for the hold time"
    );
    assert!(started.elapsed() < Duration::from_millis(1500));
    for sent in params(&fake, "scope_set_location") {
        assert_eq!(sent, json!([55.68, 12.57]));
    }
    assert_eq!(rig.mount.get_site().await.unwrap(), site);
    assert!(rig.mount.site_is_set().await.unwrap());
}

#[tokio::test]
async fn a_site_that_never_stays_is_an_error_after_the_deadline() {
    let fake = air().await;
    let rig = connected(&fake).await;
    fake.on(Service::Mount, "scope_get_location", json!([0.0, -0.0]));

    let started = tokio::time::Instant::now();
    let error = rig
        .mount
        .set_site(&SiteLocation::new(55.68, 12.57).unwrap())
        .await
        .unwrap_err();
    assert!(
        started.elapsed() >= Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert!(
        error.to_string().contains("does not keep the site"),
        "{error}"
    );
    assert!(count(&fake, "scope_set_location") > 5);

    // Having no site is told as what is missing.
    let missing = rig.mount.get_site().await.unwrap_err();
    assert!(
        matches!(&missing, ScopinatorError::NotReady(needs) if needs == &[Prerequisite::SiteLocation]),
        "{missing:?}"
    );
    assert!(!rig.mount.site_is_set().await.unwrap());
}

#[tokio::test]
async fn connecting_attaches_a_mount_that_is_not_attached_and_gives_it_its_site() {
    let fake = air().await;
    fake.on(Service::Mount, "get_connected", json!({}));
    let rig = mount_on(&fake).await;
    let mount = rig
        .mount
        .with_site(SiteLocation::new(55.68, 12.57).unwrap());
    assert!(!mount.is_connected());
    assert!(
        !mount.capabilities().can_slew,
        "nothing is known before connecting"
    );

    let connecting = tokio::spawn(async move {
        let done = mount.connect().await;
        (mount, done)
    });
    eventually(|| count(&fake, "set_connected") == 1).await;
    assert_eq!(params(&fake, "set_connected")[0], json!([{"mount": true}]));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !connecting.is_finished(),
        "it waits for the mount to be attached"
    );
    fake.on(
        Service::Mount,
        "get_connected",
        json!({"mount": true, "mount_name": "ZWO AM5"}),
    );

    let (mount, done) = connecting.await.unwrap();
    done.unwrap();
    assert!(mount.is_connected());
    assert_eq!(count(&fake, "set_connected"), 1);
    assert_eq!(
        params(&fake, "scope_set_location")[0],
        json!([55.68, 12.57])
    );

    let info = mount.info();
    assert_eq!(info.id.to_string(), "asiair:test:mount");
    assert_eq!(info.model.as_deref(), Some("AM5N"));
    assert_eq!(info.firmware.as_deref(), Some("1.3.2"));
    let capabilities = mount.capabilities();
    assert!(capabilities.can_slew && capabilities.can_sync && capabilities.can_park);
    assert!(capabilities.can_move_axis && capabilities.can_set_site);
    assert!(!capabilities.can_unpark && !capabilities.can_pulse_guide);
    assert_eq!(
        capabilities.tracking_rates,
        [
            TrackingRate::Sidereal,
            TrackingRate::Lunar,
            TrackingRate::Solar
        ]
    );
}

#[tokio::test]
async fn a_mount_that_is_attached_already_is_left_attached() {
    let fake = air().await;
    let rig = connected(&fake).await;
    assert!(rig.mount.is_connected());
    assert_eq!(count(&fake, "set_connected"), 0);
    // No site was configured, so none is written.
    assert_eq!(count(&fake, "scope_set_location"), 0);
}

#[tokio::test]
async fn a_mount_the_asiair_never_attaches_is_an_error() {
    let fake = air().await;
    fake.on(Service::Mount, "get_connected", json!({}));
    let rig = mount_on(&fake).await;
    let mount = rig.mount.with_timing(AsiairMountTiming {
        attach_timeout: Duration::from_millis(200),
        ..quick()
    });
    let error = mount.connect().await.unwrap_err();
    assert!(
        error.to_string().contains("has not attached a mount"),
        "{error}"
    );
    assert!(!mount.is_connected());
}

#[tokio::test]
async fn an_asiair_that_comes_back_without_its_mount_has_it_attached_again() {
    let fake = air().await;
    let rig = mount_on(&fake).await;
    let mount = rig
        .mount
        .with_site(SiteLocation::new(55.68, 12.57).unwrap());
    mount.connect().await.unwrap();
    assert_eq!(count(&fake, "set_connected"), 0);
    let sites = count(&fake, "scope_set_location");

    // The ASIAIR restarts: the socket goes, and the mount with it.
    fake.on(Service::Mount, "get_connected", json!({}));
    fake.drop_connections(Service::Mount);
    eventually(|| count(&fake, "set_connected") == 1).await;
    fake.on(
        Service::Mount,
        "get_connected",
        json!({"mount": true, "mount_name": "ZWO AM5"}),
    );
    // And the site is given again.
    eventually(|| count(&fake, "scope_set_location") > sites).await;
    assert!(mount.is_connected());
}

#[tokio::test]
async fn parked_is_true_once_a_park_from_here_has_ended_and_until_the_mount_moves() {
    let fake = air().await;
    let mut rig = connected(&fake).await;
    assert!(!rig.mount.is_parked().await.unwrap());

    rig.mount.park().await.unwrap();
    assert_eq!(count(&fake, "scope_park"), 1);
    assert!(!rig.mount.is_parked().await.unwrap(), "on its way");

    let mount = Arc::new(rig.mount);
    let waiting = tokio::spawn({
        let mount = Arc::clone(&mount);
        async move {
            let options = WaitOptions {
                poll_interval: Duration::from_millis(20),
                ..WaitOptions::with_timeout(Duration::from_secs(5))
            };
            wait_for_park(mount.as_ref(), options).await
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished());
    fake.emit(
        Service::Mount,
        json!({"Event": "ScopeHome", "state": "complete", "lapse_ms": 20000}),
    );
    waiting.await.unwrap().expect("the park is waited for");
    next_event(&mut rig.events, EventType::Parked).await;
    assert!(mount.is_parked().await.unwrap());

    // A slew takes it off the park position.
    mount.slew_to_coordinates(&m42()).await.unwrap();
    assert!(!mount.is_parked().await.unwrap());

    // A home move this client did not start is not a park of its own.
    fake.emit(
        Service::Mount,
        json!({"Event": "ScopeHome", "state": "complete", "lapse_ms": 20000}),
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!mount.is_parked().await.unwrap());
}

#[tokio::test]
async fn the_wait_helper_waits_for_a_slew_to_end() {
    let fake = air().await;
    let rig = connected(&fake).await;
    rig.mount.slew_to_coordinates(&m42()).await.unwrap();
    fake.emit(
        Service::Mount,
        json!({"Event": "ScopeGoto", "state": "working", "lapse_ms": 500, "RA": 4.0, "Dec": 0.0}),
    );

    let emitter = async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        fake.emit(
            Service::Mount,
            json!({"Event": "ScopeGoto", "state": "complete", "lapse_ms": 9000}),
        );
    };
    let options = WaitOptions {
        poll_interval: Duration::from_millis(20),
        ..WaitOptions::with_timeout(Duration::from_secs(5))
    };
    let started = tokio::time::Instant::now();
    let (waited, ()) = tokio::join!(wait_for_slew(&rig.mount, options), emitter);
    waited.expect("the slew is waited for");
    assert!(started.elapsed() >= Duration::from_millis(250));

    // And a failure ends the wait with the failure.
    rig.mount.slew_to_coordinates(&m42()).await.unwrap();
    fake.emit(
        Service::Mount,
        json!({"Event": "ScopeGoto", "state": "fail", "error": "internal error", "code": 300}),
    );
    let error = wait_for_slew(&rig.mount, options).await.unwrap_err();
    assert!(error.to_string().contains("internal error"), "{error}");
}

#[tokio::test]
async fn an_aborted_slew_is_not_a_failure_to_tell() {
    let fake = air().await;
    let mut rig = connected(&fake).await;
    rig.mount.slew_to_coordinates(&m42()).await.unwrap();
    rig.mount.abort_slew().await.unwrap();
    assert_eq!(count(&fake, "scope_abort_slew"), 1);
    fake.emit(
        Service::Mount,
        json!({"Event": "ScopeGoto", "state": "fail", "error": "aborted", "code": 300}),
    );
    // The event is passed on, as the contract has it for a cancelled slew.
    next_event(&mut rig.events, EventType::SlewFailed).await;
    assert!(!rig.mount.is_slewing().await.unwrap());
}

#[tokio::test]
async fn tracking_and_its_rate_go_by_the_asiairs_names() {
    let fake = air().await;
    fake.on(
        Service::Mount,
        "scope_get_track_mode",
        json!({"list": ["Sidereal", "Solar"], "index": 1}),
    );
    let rig = connected(&fake).await;

    assert!(rig.mount.is_tracking().await.unwrap());
    rig.mount.set_tracking(false).await.unwrap();
    assert_eq!(params(&fake, "scope_set_track_state")[0], json!([false]));

    rig.mount
        .set_tracking_rate(TrackingRate::Solar)
        .await
        .unwrap();
    assert_eq!(params(&fake, "scope_set_track_mode")[0], json!(["Solar"]));
    // A rate this mount's list lacks, and one the ASIAIR has no name for.
    for rate in [TrackingRate::Lunar, TrackingRate::King] {
        let error = rig.mount.set_tracking_rate(rate).await.unwrap_err();
        assert!(error.is_not_supported(), "{rate:?}: {error:?}");
    }
    assert_eq!(count(&fake, "scope_set_track_mode"), 1);
    assert_eq!(
        rig.mount.capabilities().tracking_rates,
        [TrackingRate::Sidereal, TrackingRate::Solar]
    );

    let status = rig.mount.get_mount_status().await.unwrap();
    assert!(status.is_tracking);
    assert_eq!(status.tracking_rate, Some(TrackingRate::Solar));
    assert_eq!(status.slew_state, scopinator::types::SlewState::Tracking);
    assert!((status.coordinates.unwrap().ra.as_hours() - 1.0).abs() < 1e-9);
}

#[tokio::test]
async fn an_axis_is_moved_by_direction_and_zero_stops_the_mount() {
    let fake = air().await;
    let rig = connected(&fake).await;

    rig.mount.move_axis(MountAxis::Primary, 0.5).await.unwrap();
    rig.mount.move_axis(MountAxis::Primary, -1.0).await.unwrap();
    rig.mount
        .move_axis(MountAxis::Secondary, 0.1)
        .await
        .unwrap();
    rig.mount
        .move_axis(MountAxis::Secondary, -0.1)
        .await
        .unwrap();
    rig.mount
        .move_axis(MountAxis::Secondary, 0.0)
        .await
        .unwrap();
    rig.mount.stop_motion().await.unwrap();
    assert_eq!(
        params(&fake, "scope_move"),
        [
            json!(["east"]),
            json!(["west"]),
            json!(["north"]),
            json!(["south"]),
            json!(["none"]),
            json!(["none"]),
        ]
    );

    let error = rig
        .mount
        .move_axis(MountAxis::Primary, 1.5)
        .await
        .unwrap_err();
    assert!(
        matches!(error, ScopinatorError::InvalidArgument(_)),
        "{error:?}"
    );
    assert_eq!(count(&fake, "scope_move"), 6);
}

#[tokio::test]
async fn the_clock_is_set_in_utc_with_the_offset_the_asiair_holds() {
    let fake = air().await;
    let rig = connected(&fake).await;
    let time = Utc.with_ymd_and_hms(2026, 10, 3, 18, 2, 52).unwrap();
    rig.mount.set_utc(time).await.unwrap();
    assert_eq!(
        params(&fake, "scope_set_time")[0],
        json!(["2026-10-03T18:02:52", "1.00"])
    );
}

#[tokio::test]
async fn what_the_asiair_cannot_do_is_not_supported() {
    let fake = air().await;
    let rig = connected(&fake).await;
    assert!(rig.mount.unpark().await.unwrap_err().is_not_supported());
    assert!(rig.mount.find_home().await.unwrap_err().is_not_supported());
    assert!(
        rig.mount
            .side_of_pier()
            .await
            .unwrap_err()
            .is_not_supported()
    );
    assert!(
        rig.mount
            .pulse_guide(
                scopinator::types::GuideDirection::North,
                Duration::from_millis(100)
            )
            .await
            .unwrap_err()
            .is_not_supported()
    );
}

#[tokio::test]
async fn the_backend_hands_out_the_mount_connected_and_leaves_it_attached() {
    let fake = air().await;
    let config = asiair_common::config_for(&fake)
        .with_mount_timing(quick())
        .with_site(SiteLocation::new(55.68, 12.57).unwrap());
    let backend = asiair_common::connect(config).await.unwrap();

    let mount = backend.mount().expect("an ASIAIR has a mount");
    assert_eq!(mount.id().to_string(), "asiair:127.0.0.1:mount");
    assert!(mount.is_connected());
    assert!(mount.capabilities().can_slew);
    assert_eq!(
        params(&fake, "scope_set_location")[0],
        json!([55.68, 12.57])
    );
    assert_eq!(backend.asiair_mount().id(), mount.id());

    backend.disconnect().await.unwrap();
    assert_eq!(
        count(&fake, "set_connected"),
        0,
        "the mount is not detached"
    );
}

#[tokio::test]
async fn an_asiair_with_no_mount_still_connects() {
    let fake = FakeAir::start().await;
    // Nothing is scripted: every mount request is refused.
    let config = asiair_common::config_for(&fake).with_mount_timing(quick());
    let backend = asiair_common::connect(config).await.expect("not an error");
    let mount = backend.mount().expect("handed out all the same");
    assert!(!mount.is_connected());
    assert!(!mount.capabilities().can_slew);
    backend.disconnect().await.unwrap();
}
