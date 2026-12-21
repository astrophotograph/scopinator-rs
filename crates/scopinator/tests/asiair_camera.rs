//! The ASIAIR's main camera as a `Camera`, against a scripted ASIAIR.
#![cfg(feature = "asiair")]

mod asiair_common;
#[path = "../../scopinator-asiair/tests/common/mod.rs"]
mod common;

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use common::{FakeAir, ImageHeader, Service, eventually, key_pair};
use scopinator::backend::asiair::{AsiairCamera, AsiairCameraTiming};
use scopinator::types::{DeviceId, ExposureSettings, FrameType};
use scopinator::{
    Backend, Camera, Device, EventPayload, EventType, ScopinatorError, UnifiedEvent,
    UnifiedEventBus, WaitOptions, wait_for_image,
};
use scopinator_asiair::AsiairError;
use scopinator_asiair::camera::CameraClient;
use scopinator_asiair::connection::{
    ControlConfig, ControlConnection, ImageConfig, ImageConnection, Keepalive,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;

const MAIN_CAMERA: &str = "ZWO ASI585MC Air";

/// Short waits, so that the tests run in real time.
fn quick() -> AsiairCameraTiming {
    AsiairCameraTiming {
        frame_work_limit: Duration::from_secs(3),
        start_margin: Duration::from_millis(200),
        end_margin: Duration::from_millis(400),
        image_timeout: Duration::from_secs(3),
    }
}

/// A zip archive with these members.
fn archive(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, data) in members {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

/// The image service holds a frame whose pixels are all `value`.
fn frame_of(fake: &FakeAir, value: u8) {
    fake.set_image(
        "get_current_img",
        ImageHeader::zip(64, 48),
        archive(&[("raw_data", &vec![value; 64 * 48 * 2])]),
    );
}

/// Script what the camera asks of the main service: two cameras are seen,
/// the main one is open, and every request is accepted.
fn script(fake: &FakeAir) {
    fake.on(
        Service::Main,
        "get_connected_cameras",
        json!([
            {"name": "ZWO ASI120MM Mini", "chip_size": [1280, 960]},
            {"name": MAIN_CAMERA, "chip_size": [3840, 2160]},
        ]),
    )
    .on(
        Service::Main,
        "get_camera_state",
        json!({"state": "idle", "name": MAIN_CAMERA}),
    )
    .on(
        Service::Main,
        "get_camera_info",
        json!({"chip_size": [3840, 2160], "pixel_size_um": 2.9}),
    )
    .on(Service::Main, "get_control_value", json!({"value": 120}));
    for method in [
        "open_camera",
        "close_camera",
        "stop_exposure",
        "set_page",
        "set_camera_bin",
        "set_control_value",
        "start_exposure",
    ] {
        fake.on(Service::Main, method, json!(0));
    }
    frame_of(fake, 1);
}

async fn air() -> FakeAir {
    let fake = FakeAir::start().await;
    script(&fake);
    fake
}

struct Rig {
    camera: AsiairCamera,
    events: broadcast::Receiver<UnifiedEvent>,
}

/// A camera on `fake`, not yet connected. The main connection has no
/// keepalive, so that every request the fake sees is the camera's.
async fn camera_with(fake: &FakeAir, main: ControlConfig, image: ImageConfig) -> Rig {
    let main = ControlConnection::connect(fake.main_addr, main)
        .await
        .unwrap();
    let image = ImageConnection::connect(fake.image_addr, image)
        .await
        .unwrap();
    let bus = Arc::new(UnifiedEventBus::new(64));
    let events = bus.subscribe();
    let camera = AsiairCamera::new(
        CameraClient::new(main),
        Arc::new(image),
        &DeviceId::new("asiair:test"),
        bus,
    )
    .with_timing(quick());
    Rig { camera, events }
}

async fn camera_on(fake: &FakeAir) -> Rig {
    camera_with(fake, ControlConfig::default(), ImageConfig::default()).await
}

async fn connected(fake: &FakeAir) -> Rig {
    let rig = camera_on(fake).await;
    rig.camera.connect().await.expect("the camera connects");
    rig
}

fn count(fake: &FakeAir, method: &str) -> usize {
    fake.received_method(Service::Main, method).len()
}

/// The requests the main service has had, as (method, params).
fn requests(fake: &FakeAir) -> Vec<(String, Value)> {
    fake.received(Service::Main)
        .iter()
        .map(|request| {
            (
                request["method"].as_str().unwrap_or_default().to_string(),
                request.get("params").cloned().unwrap_or(Value::Null),
            )
        })
        .collect()
}

fn exposure(event: &str) -> Value {
    json!({"Event": "Exposure", "state": event})
}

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

/// Take one exposure to its end, and let the ASIAIR finish with the frame.
async fn expose(fake: &FakeAir, camera: &AsiairCamera) {
    camera
        .start_exposure(&ExposureSettings::new(0.05))
        .await
        .unwrap();
    fake.emit(Service::Main, exposure("start"));
    fake.emit(Service::Main, exposure("complete"));
    until(async || camera.image_ready().await.unwrap()).await;
    fake.emit(
        Service::Main,
        json!({"Event": "Annotate", "state": "complete"}),
    );
}

#[tokio::test]
async fn an_exposure_is_six_requests_in_order_with_the_time_in_microseconds() {
    let fake = air().await;
    let mut rig = connected(&fake).await;
    let before = requests(&fake).len();

    rig.camera
        .start_exposure(&ExposureSettings::new(2.5).with_gain(120))
        .await
        .unwrap();

    assert_eq!(
        requests(&fake)[before..],
        [
            ("stop_exposure".to_string(), Value::Null),
            ("set_page".to_string(), json!(["preview"])),
            ("set_camera_bin".to_string(), json!([1])),
            ("set_control_value".to_string(), json!(["Gain", 120])),
            (
                "set_control_value".to_string(),
                json!(["Exposure", 2_500_000])
            ),
            ("start_exposure".to_string(), Value::Null),
        ]
    );
    next_event(&mut rig.events, EventType::ExposureStarted).await;
    assert!(rig.camera.is_exposing().await.unwrap());

    // Without a gain, the camera's gain is left as it is.
    rig.camera.abort_exposure().await.unwrap();
    let before = requests(&fake).len();
    let mut binned = ExposureSettings::new(0.001);
    (binned.bin_x, binned.bin_y) = (2, 2);
    rig.camera.start_exposure(&binned).await.unwrap();
    let methods: Vec<String> = requests(&fake)[before..]
        .iter()
        .map(|(method, _)| method.clone())
        .collect();
    assert_eq!(
        methods,
        [
            "stop_exposure",
            "set_page",
            "set_camera_bin",
            "set_control_value",
            "start_exposure"
        ]
    );
    assert_eq!(requests(&fake)[before + 2].1, json!([2]));
    assert_eq!(requests(&fake)[before + 3].1, json!(["Exposure", 1000]));
}

#[tokio::test]
async fn a_setting_the_asiair_cannot_honour_is_refused_and_nothing_is_sent() {
    let fake = air().await;
    let rig = connected(&fake).await;
    let before = requests(&fake).len();

    let mut offset = ExposureSettings::new(1.0);
    offset.offset = Some(30);
    let mut uneven = ExposureSettings::new(1.0);
    uneven.bin_x = 2;
    let mut dark = ExposureSettings::new(1.0);
    dark.frame_type = FrameType::Dark;
    let mut mode = ExposureSettings::new(1.0);
    mode.readout_mode = Some("fast".into());
    for settings in [offset, uneven, dark, mode] {
        let error = rig.camera.start_exposure(&settings).await.unwrap_err();
        assert!(error.is_not_supported(), "{settings:?}: {error:?}");
    }
    let error = rig
        .camera
        .start_exposure(&ExposureSettings::new(-1.0))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ScopinatorError::InvalidArgument(_)),
        "{error:?}"
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(requests(&fake).len(), before, "nothing was sent");
    assert!(!rig.camera.is_exposing().await.unwrap());
}

#[tokio::test]
async fn an_image_is_ready_once_the_asiair_says_the_exposure_is_complete() {
    let fake = air().await;
    let mut rig = connected(&fake).await;
    assert!(!rig.camera.image_ready().await.unwrap());

    rig.camera
        .start_exposure(&ExposureSettings::new(0.05))
        .await
        .unwrap();
    assert!(!rig.camera.image_ready().await.unwrap());
    fake.emit(Service::Main, exposure("start"));
    fake.emit(Service::Main, exposure("downloading"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!rig.camera.image_ready().await.unwrap());
    assert!(rig.camera.is_exposing().await.unwrap());
    assert_eq!(
        rig.camera.get_camera_status().await.unwrap().state,
        scopinator::types::CameraState::Downloading
    );

    fake.emit(Service::Main, exposure("complete"));
    next_event(&mut rig.events, EventType::ImageReady).await;
    assert!(rig.camera.image_ready().await.unwrap());
    assert!(rig.camera.image_ready().await.unwrap(), "and stays ready");
    assert!(!rig.camera.is_exposing().await.unwrap());
    let status = rig.camera.get_camera_status().await.unwrap();
    assert_eq!(status.gain, Some(120));
}

#[tokio::test]
async fn an_exposure_that_fails_with_238_is_told_once_and_the_camera_is_reopened_once() {
    let fake = air().await;
    let mut rig = connected(&fake).await;
    let fail =
        json!({"Event": "Exposure", "state": "fail", "error": "exposure failed", "code": 238});

    rig.camera
        .start_exposure(&ExposureSettings::new(0.05))
        .await
        .unwrap();
    fake.emit(Service::Main, fail.clone());
    let failed = next_event(&mut rig.events, EventType::Error).await;
    let EventPayload::Error { code, kind, .. } = failed.payload else {
        panic!("not an error payload");
    };
    assert_eq!((code, kind.as_deref()), (238, Some("exposure")));

    let error = rig.camera.image_ready().await.unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("exposure failed") && text.contains("238"),
        "{text}"
    );
    assert!(text.contains("closed and opened again"), "{text}");
    assert!(!rig.camera.image_ready().await.unwrap());
    assert!(!rig.camera.is_exposing().await.unwrap());

    eventually(|| count(&fake, "close_camera") == 1 && count(&fake, "open_camera") == 1).await;
    assert_eq!(
        fake.received_method(Service::Main, "open_camera")[0]["params"],
        json!([MAIN_CAMERA])
    );

    // A second 238 in a row is told, and the camera is left alone.
    rig.camera
        .start_exposure(&ExposureSettings::new(0.05))
        .await
        .unwrap();
    fake.emit(Service::Main, fail);
    until(async || rig.camera.image_ready().await.is_err()).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(count(&fake, "close_camera"), 1);
}

#[tokio::test]
async fn a_new_exposure_waits_until_the_asiair_is_done_with_the_frame_before() {
    let fake = air().await;
    let rig = connected(&fake).await;
    rig.camera
        .start_exposure(&ExposureSettings::new(0.05))
        .await
        .unwrap();
    fake.emit(Service::Main, exposure("complete"));
    until(async || rig.camera.image_ready().await.unwrap()).await;
    fake.emit(
        Service::Main,
        json!({"Event": "PlateSolve", "state": "solving"}),
    );

    let camera = Arc::new(rig.camera);
    let second = tokio::spawn({
        let camera = Arc::clone(&camera);
        async move { camera.start_exposure(&ExposureSettings::new(0.05)).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!second.is_finished());
    assert_eq!(count(&fake, "start_exposure"), 1, "held back");
    assert_eq!(count(&fake, "stop_exposure"), 1, "all of it is held back");

    // The solve ending is not the end: the annotating follows it.
    fake.emit(
        Service::Main,
        json!({"Event": "PlateSolve", "state": "complete"}),
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(count(&fake, "start_exposure"), 1);

    fake.emit(
        Service::Main,
        json!({"Event": "Annotate", "state": "complete"}),
    );
    second.await.unwrap().unwrap();
    assert_eq!(count(&fake, "start_exposure"), 2);
}

#[tokio::test]
async fn a_solve_that_fails_or_a_limit_that_passes_lets_the_next_exposure_go() {
    let fake = air().await;
    let rig = camera_on(&fake).await;
    let camera = rig.camera.with_timing(AsiairCameraTiming {
        frame_work_limit: Duration::from_millis(300),
        ..quick()
    });
    camera.connect().await.unwrap();

    // The ASIAIR says nothing more about the frame: the limit decides.
    camera
        .start_exposure(&ExposureSettings::new(0.05))
        .await
        .unwrap();
    fake.emit(Service::Main, exposure("complete"));
    until(async || camera.image_ready().await.unwrap()).await;
    let started = tokio::time::Instant::now();
    camera
        .start_exposure(&ExposureSettings::new(0.05))
        .await
        .unwrap();
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(200), "{waited:?}");
    assert!(waited < Duration::from_millis(1500), "{waited:?}");

    // A solve that fails has no annotating after it.
    fake.emit(Service::Main, exposure("complete"));
    until(async || camera.image_ready().await.unwrap()).await;
    fake.emit(
        Service::Main,
        json!({"Event": "PlateSolve", "state": "fail", "error": "solve failed", "code": 207}),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = tokio::time::Instant::now();
    camera
        .start_exposure(&ExposureSettings::new(0.05))
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(count(&fake, "start_exposure"), 3);
}

#[tokio::test]
async fn an_exposure_the_asiair_accepts_and_drops_becomes_a_failure() {
    let fake = air().await;
    let rig = connected(&fake).await;
    rig.camera
        .start_exposure(&ExposureSettings::new(0.1))
        .await
        .unwrap();

    // Within the exposure time and the margin, it may still be coming.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!rig.camera.image_ready().await.unwrap());
    assert!(rig.camera.is_exposing().await.unwrap());

    tokio::time::sleep(Duration::from_millis(250)).await;
    let error = rig.camera.image_ready().await.unwrap_err();
    assert!(error.to_string().contains("reported nothing"), "{error}");
    assert!(!rig.camera.image_ready().await.unwrap(), "told once");
    assert!(!rig.camera.is_exposing().await.unwrap());

    // One it did start, and never ended, is a failure too, later.
    rig.camera
        .start_exposure(&ExposureSettings::new(0.1))
        .await
        .unwrap();
    fake.emit(Service::Main, exposure("start"));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !rig.camera.image_ready().await.unwrap(),
        "started: the longer margin"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    let error = rig.camera.image_ready().await.unwrap_err();
    assert!(
        error.to_string().contains("not reported the end"),
        "{error}"
    );
}

#[tokio::test]
async fn a_frame_that_is_the_one_before_is_refused() {
    let fake = air().await;
    let rig = connected(&fake).await;

    expose(&fake, &rig.camera).await;
    let first = rig.camera.fetch_frame().await.unwrap();
    assert_eq!(first.files[0].name, "raw_data");
    assert_eq!((first.header.width, first.header.height), (64, 48));
    // The same exposure's frame can be fetched again.
    rig.camera.fetch_frame().await.unwrap();

    // The next exposure, and the ASIAIR still serves the old frame.
    expose(&fake, &rig.camera).await;
    let stale = rig.camera.fetch_frame().await.unwrap_err();
    assert!(
        matches!(stale, ScopinatorError::InvalidState(_)),
        "{stale:?}"
    );
    assert!(stale.to_string().contains("earlier exposure"), "{stale}");

    // Once it has the new one, that is given.
    frame_of(&fake, 2);
    let second = rig.camera.fetch_frame().await.unwrap();
    assert_ne!(second.content_digest(), first.content_digest());
}

#[tokio::test]
async fn get_image_checks_the_frame_and_says_that_it_cannot_decode_it() {
    let fake = air().await;
    let rig = connected(&fake).await;
    expose(&fake, &rig.camera).await;

    let error = rig.camera.get_image().await.unwrap_err();
    assert!(error.is_not_supported(), "{error:?}");
    let text = error.to_string();
    assert!(
        text.contains("fetch_frame") && text.contains("raw_data"),
        "{text}"
    );
    assert!(text.contains("64x48"), "{text}");

    // An ASIAIR with no image says so, and the error says what to do.
    fake.set_image(
        "get_current_img",
        ImageHeader::error_text(),
        b"there is no image now".to_vec(),
    );
    let none = rig.camera.get_image().await.unwrap_err();
    assert!(
        matches!(none, ScopinatorError::Asiair(AsiairError::NoImage)),
        "{none:?}"
    );
    assert!(none.to_string().contains("stop_exposure"), "{none}");
}

#[tokio::test]
async fn a_long_exposure_keeps_both_connections_in_use() {
    let fake = air().await;
    // The intervals of a real ASIAIR are 4 s and 3 s against a 60 s
    // exposure; here they are scaled down with the time waited.
    let mut main = ControlConfig::default();
    main.keepalive = Some(Keepalive {
        method: "get_camera_state".to_string(),
        interval: Duration::from_millis(100),
    });
    let mut image = ImageConfig::default();
    image.heartbeat = Duration::from_millis(100);
    let rig = camera_with(&fake, main, image).await;
    rig.camera.connect().await.unwrap();

    rig.camera
        .start_exposure(&ExposureSettings::new(60.0))
        .await
        .unwrap();
    fake.emit(Service::Main, exposure("start"));
    let asked = count(&fake, "get_camera_state");
    let beats = fake
        .received_method(Service::Image, "test_connection")
        .len();

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(rig.camera.is_exposing().await.unwrap());
    assert!(!rig.camera.image_ready().await.unwrap());
    assert!(
        count(&fake, "get_camera_state") >= asked + 8,
        "keepalives on the main service"
    );
    assert!(
        fake.received_method(Service::Image, "test_connection")
            .len()
            >= beats + 8,
        "heartbeats on the image service"
    );
    assert_eq!(fake.connection_count(Service::Main), 1);
    assert_eq!(fake.connection_count(Service::Image), 1);
    assert!(rig.camera.is_connected());

    rig.camera.abort_exposure().await.unwrap();
    assert!(!rig.camera.is_exposing().await.unwrap());
}

#[tokio::test]
async fn the_wait_helper_waits_for_an_image() {
    let fake = air().await;
    let rig = connected(&fake).await;
    let options = WaitOptions {
        poll_interval: Duration::from_millis(20),
        ..WaitOptions::with_timeout(Duration::from_secs(5))
    };

    rig.camera
        .start_exposure(&ExposureSettings::new(0.2))
        .await
        .unwrap();
    let ending = async {
        fake.emit(Service::Main, exposure("start"));
        tokio::time::sleep(Duration::from_millis(250)).await;
        fake.emit(Service::Main, exposure("complete"));
    };
    let started = tokio::time::Instant::now();
    let (waited, ()) = tokio::join!(wait_for_image(&rig.camera, options), ending);
    waited.expect("the image is waited for");
    assert!(started.elapsed() >= Duration::from_millis(250));

    // A failure ends the wait with the failure.
    fake.emit(
        Service::Main,
        json!({"Event": "Annotate", "state": "complete"}),
    );
    rig.camera
        .start_exposure(&ExposureSettings::new(0.2))
        .await
        .unwrap();
    fake.emit(
        Service::Main,
        json!({"Event": "Exposure", "state": "fail", "error": "exposure failed", "code": 238}),
    );
    let error = wait_for_image(&rig.camera, options).await.unwrap_err();
    assert!(error.to_string().contains("exposure failed"), "{error}");
}

#[tokio::test]
async fn connecting_opens_the_camera_with_the_largest_sensor_unless_it_is_open() {
    let fake = air().await;
    fake.on(Service::Main, "get_camera_state", json!({"state": "close"}));
    let rig = camera_on(&fake).await;
    assert!(!rig.camera.is_connected());

    rig.camera.connect().await.unwrap();
    assert_eq!(
        fake.received_method(Service::Main, "open_camera")[0]["params"],
        json!([MAIN_CAMERA])
    );
    assert!(rig.camera.is_connected());
    let info = rig.camera.info();
    assert_eq!(info.id.to_string(), "asiair:test:camera");
    assert_eq!(info.name, MAIN_CAMERA);
    let capabilities = rig.camera.capabilities();
    assert!(capabilities.can_expose && capabilities.can_abort_exposure);
    assert_eq!(
        (capabilities.max_width, capabilities.max_height),
        (Some(3840), Some(2160))
    );
    assert_eq!(capabilities.pixel_size_x_um, Some(2.9));
    assert!(!capabilities.has_cooler);

    // That camera open already: left as it is.
    let fake = air().await;
    let rig = connected(&fake).await;
    assert_eq!(count(&fake, "open_camera"), 0);

    // A camera named by the user is the one opened, whatever is open.
    let named = camera_on(&fake).await.camera.with_name("ZWO ASI120MM Mini");
    named.connect().await.unwrap();
    assert_eq!(
        fake.received_method(Service::Main, "open_camera")[0]["params"],
        json!(["ZWO ASI120MM Mini"])
    );
    drop(rig);
}

#[tokio::test]
async fn an_asiair_that_says_a_capture_is_under_way_is_busy() {
    let fake = air().await;
    fake.on_error(Service::Main, "start_exposure", 206, "capture is active");
    let rig = connected(&fake).await;
    let error = rig
        .camera
        .start_exposure(&ExposureSettings::new(1.0))
        .await
        .unwrap_err();
    assert!(matches!(error, ScopinatorError::Busy(_)), "{error:?}");
    assert!(!rig.camera.is_exposing().await.unwrap());
    assert!(!rig.camera.image_ready().await.unwrap());
}

#[tokio::test]
async fn cooling_is_not_supported() {
    let fake = air().await;
    let rig = connected(&fake).await;
    assert!(
        rig.camera
            .set_cooler(true)
            .await
            .unwrap_err()
            .is_not_supported()
    );
    assert!(
        rig.camera
            .cooler_power()
            .await
            .unwrap_err()
            .is_not_supported()
    );
}

#[tokio::test]
async fn the_backend_hands_out_the_camera_and_stops_an_exposure_before_it_leaves() {
    let fake = air().await;
    let (key, public) = key_pair();
    fake.require_verification(&public);
    let config = asiair_common::config_for(&fake)
        .with_key(key)
        .with_camera_timing(quick());
    let backend = asiair_common::connect(config).await.unwrap();

    let cameras = backend.cameras().await.unwrap();
    assert_eq!(cameras.len(), 1);
    let camera = &cameras[0];
    assert_eq!(camera.id().to_string(), "asiair:127.0.0.1:camera");
    assert!(camera.is_connected());
    assert_eq!(backend.asiair_camera().unwrap().id(), camera.id());

    camera
        .start_exposure(&ExposureSettings::new(30.0))
        .await
        .unwrap();
    let stops = count(&fake, "stop_exposure");
    backend.disconnect().await.unwrap();
    assert_eq!(count(&fake, "stop_exposure"), stops + 1, "not left running");
    assert_eq!(count(&fake, "close_camera"), 0, "the camera is left open");
}
