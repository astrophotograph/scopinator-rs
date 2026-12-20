//! The camera and focuser clients against the fake ASIAIR's main service,
//! verified as a real one must be.

mod common;

use std::time::Duration;

use common::{FakeAir, Service, eventually, key_pair};
use scopinator_asiair::camera::{CameraClient, Page};
use scopinator_asiair::connection::{ControlConfig, ControlConnection};
use scopinator_asiair::event::{ExposureState, MainEvent, StageState};
use scopinator_asiair::focuser::FocuserClient;
use scopinator_asiair::{AirErrorCode, AsiairError};
use serde_json::{Value, json};
use std::sync::Arc;

/// A verified connection to the fake's main service.
async fn connect(air: &FakeAir) -> Arc<ControlConnection> {
    let (key, public) = key_pair();
    air.require_verification(&public);
    let mut config = ControlConfig::default();
    config.key = Some(key);
    config.request_timeout = Duration::from_millis(500);
    Arc::new(
        ControlConnection::connect(air.main_addr, config)
            .await
            .unwrap(),
    )
}

/// The params of every request for `method`, in order.
fn all_params(air: &FakeAir, method: &str) -> Vec<Value> {
    air.received_method(Service::Main, method)
        .iter()
        .map(|request| request["params"].clone())
        .collect()
}

/// The methods sent after the handshake, in order.
fn methods_sent(air: &FakeAir) -> Vec<String> {
    air.received(Service::Main)
        .iter()
        .filter_map(|request| request["method"].as_str().map(str::to_string))
        .filter(|method| {
            !["get_verify_str", "verify_client", "pi_is_verified"].contains(&method.as_str())
        })
        .collect()
}

fn accept(air: &FakeAir, methods: &[&str]) {
    for method in methods {
        air.on(Service::Main, method, json!(0));
    }
}

#[tokio::test]
async fn the_capture_sequence_sends_what_the_reference_sends() {
    let air = FakeAir::start().await;
    accept(
        &air,
        &[
            "stop_exposure",
            "set_page",
            "set_camera_bin",
            "set_control_value",
            "start_exposure",
        ],
    );
    let camera = CameraClient::new(connect(&air).await);

    camera.stop_exposure().await.unwrap();
    camera.set_page(Page::Preview).await.unwrap();
    camera.set_bin(2).await.unwrap();
    camera
        .set_exposure(Duration::from_millis(2500))
        .await
        .unwrap();
    camera.set_gain(252).await.unwrap();
    camera.start_exposure().await.unwrap();

    assert_eq!(
        methods_sent(&air),
        [
            "stop_exposure",
            "set_page",
            "set_camera_bin",
            "set_control_value",
            "set_control_value",
            "start_exposure"
        ]
    );
    assert_eq!(all_params(&air, "set_page"), [json!(["preview"])]);
    assert_eq!(all_params(&air, "set_camera_bin"), [json!([2])]);
    // Exposure in microseconds, as a whole number.
    assert_eq!(
        all_params(&air, "set_control_value"),
        [json!(["Exposure", 2_500_000]), json!(["Gain", 252])]
    );
    // On the preview page start_exposure takes nothing.
    for method in ["start_exposure", "stop_exposure"] {
        let request = &air.received_method(Service::Main, method)[0];
        assert!(request.get("params").is_none(), "{request}");
    }
    camera.connection().shutdown().await;
}

#[tokio::test]
async fn every_page_is_sent_by_its_name() {
    let air = FakeAir::start().await;
    accept(&air, &["set_page"]);
    let camera = CameraClient::new(connect(&air).await);
    for page in [
        Page::Preview,
        Page::Focus,
        Page::Autosave,
        Page::PolarAlign,
        Page::Plan,
        Page::Stack,
        Page::Rtmp,
    ] {
        camera.set_page(page).await.unwrap();
    }
    assert_eq!(
        all_params(&air, "set_page"),
        [
            "preview", "focus", "autosave", "pa", "plan", "stack", "rtmp"
        ]
        .map(|name| json!([name]))
    );
    camera.connection().shutdown().await;
}

#[tokio::test]
async fn the_camera_is_opened_by_name_and_never_without_one() {
    let air = FakeAir::start().await;
    accept(&air, &["open_camera", "close_camera"]);
    air.on(
        Service::Main,
        "get_connected_cameras",
        json!([
            {"name": "ZWO ASI120MM Mini", "id": 0, "chip_size": [1280, 960]},
            {"name": "ZWO ASI585MC Air", "id": 1, "chip_size": [3840, 2160], "new": true}
        ]),
    );
    let camera = CameraClient::new(connect(&air).await);

    let cameras = camera.connected_cameras().await.unwrap();
    assert_eq!(cameras.len(), 2);
    assert_eq!(cameras[1].name.as_deref(), Some("ZWO ASI585MC Air"));
    assert_eq!(cameras[1].chip_size, Some((3840, 2160)));
    assert_eq!(cameras[1].raw["new"], true);

    camera.open("ZWO ASI585MC Air").await.unwrap();
    camera.close().await.unwrap();
    // A bare open_camera would open the guide sensor.
    let error = camera.open("").await.unwrap_err();
    assert!(
        matches!(error, AsiairError::InvalidArgument(_)),
        "{error:?}"
    );

    assert_eq!(
        all_params(&air, "open_camera"),
        [json!(["ZWO ASI585MC Air"])]
    );
    assert!(
        air.received_method(Service::Main, "close_camera")[0]
            .get("params")
            .is_none()
    );
    camera.connection().shutdown().await;
}

#[tokio::test]
async fn camera_replies_parse_with_fields_extra_and_missing() {
    let air = FakeAir::start().await;
    air.on(
        Service::Main,
        "get_camera_state",
        json!({"state": "idle", "name": "ZWO ASI585MC Air", "path": "/dev/x"}),
    );
    air.on(
        Service::Main,
        "get_camera_info",
        json!({"chip_size": [3840, 2160], "pixel_size_um": 2.9, "bayer_pattern": "RGGB"}),
    );
    air.on(
        Service::Main,
        "get_control_value",
        json!({"name": "Exposure", "value": 2500000, "min": 32}),
    );
    air.on(
        Service::Main,
        "get_device_state",
        json!({"device": {"focal_len": 250}}),
    );
    air.on(
        Service::Main,
        "get_camera_exp_and_bin",
        json!({"anything": 1}),
    );
    air.on(Service::Main, "get_controls", json!([{"name": "Gain"}]));
    let camera = CameraClient::new(connect(&air).await);

    let state = camera.state().await.unwrap();
    assert_eq!(state.is_open(), Some(true));
    assert_eq!(state.name.as_deref(), Some("ZWO ASI585MC Air"));
    assert_eq!(state.raw["path"], "/dev/x");

    let info = camera.info().await.unwrap();
    assert_eq!(info.chip_size, Some((3840, 2160)));
    assert_eq!(info.pixel_size_um, Some(2.9));
    assert_eq!(info.raw["bayer_pattern"], "RGGB");

    let value = camera.control_value("Exposure").await.unwrap();
    assert_eq!(value.value, Some(2_500_000.0));
    assert_eq!(all_params(&air, "get_control_value"), [json!(["Exposure"])]);
    assert_eq!(
        camera.exposure().await.unwrap(),
        Some(Duration::from_millis(2500))
    );

    assert_eq!(
        camera.device_state().await.unwrap()["device"]["focal_len"],
        250
    );
    assert_eq!(
        camera.exposure_and_bin().await.unwrap(),
        json!({"anything": 1})
    );
    assert_eq!(camera.controls().await.unwrap(), json!([{"name": "Gain"}]));

    // No camera open, and replies with nothing in them.
    air.on(Service::Main, "get_camera_state", json!({"state": "close"}));
    air.on(Service::Main, "get_camera_info", json!({}));
    air.on(Service::Main, "get_control_value", json!({}));
    let closed = camera.state().await.unwrap();
    assert_eq!(closed.is_open(), Some(false));
    assert_eq!(closed.name, None);
    let empty = camera.info().await.unwrap();
    assert_eq!(empty.chip_size, None);
    assert_eq!(empty.pixel_size_um, None);
    assert_eq!(camera.exposure().await.unwrap(), None);
    camera.connection().shutdown().await;
}

#[tokio::test]
async fn values_that_cannot_be_right_are_never_sent() {
    let air = FakeAir::start().await;
    accept(&air, &["set_control_value", "set_camera_bin"]);
    air.on(Service::Main, "get_camera_state", json!({"state": "idle"}));
    let camera = CameraClient::new(connect(&air).await);

    for error in [
        camera.set_exposure(Duration::ZERO).await.unwrap_err(),
        camera.set_bin(0).await.unwrap_err(),
    ] {
        assert!(
            matches!(error, AsiairError::InvalidArgument(_)),
            "{error:?}"
        );
    }
    camera.state().await.unwrap();
    assert_eq!(methods_sent(&air), ["get_camera_state"]);
    camera.connection().shutdown().await;
}

#[tokio::test]
async fn the_focuser_is_opened_by_id_and_moved_by_position() {
    let air = FakeAir::start().await;
    accept(
        &air,
        &[
            "open_focuser",
            "close_focuser",
            "move_focuser",
            "stop_focuser",
        ],
    );
    air.on(Service::Main, "get_focuser_position", json!(5120));
    air.on(
        Service::Main,
        "get_focuser_state",
        json!({"state": "idle", "x": 1}),
    );
    air.on(
        Service::Main,
        "get_focuser_info",
        json!({"max_step": 100000, "backlash": 0, "temperature": 11.5, "name": "EAF"}),
    );
    let focuser = FocuserClient::new(connect(&air).await);

    focuser.open(0).await.unwrap();
    focuser.move_to(5000).await.unwrap();
    focuser.stop().await.unwrap();
    focuser.close().await.unwrap();

    assert_eq!(all_params(&air, "open_focuser"), [json!([0])]);
    assert_eq!(all_params(&air, "move_focuser"), [json!([5000])]);
    for method in ["stop_focuser", "close_focuser"] {
        let request = &air.received_method(Service::Main, method)[0];
        assert!(request.get("params").is_none(), "{request}");
    }

    assert_eq!(focuser.position().await.unwrap(), 5120);
    let state = focuser.state().await.unwrap();
    assert_eq!(state.is_open(), Some(true));
    assert_eq!(state.is_idle(), Some(true));
    let info = focuser.info().await.unwrap();
    assert_eq!(info.max_step, Some(100_000));
    assert_eq!(info.backlash, Some(0));
    assert_eq!(info.temperature_c, Some(11.5));
    assert_eq!(info.raw["name"], "EAF");

    // Closed, moving, and replies with nothing in them.
    air.on(
        Service::Main,
        "get_focuser_state",
        json!({"state": "close"}),
    );
    let closed = focuser.state().await.unwrap();
    assert_eq!(closed.is_open(), Some(false));
    assert_eq!(closed.is_idle(), Some(false));
    air.on(
        Service::Main,
        "get_focuser_state",
        json!({"state": "moving"}),
    );
    assert_eq!(focuser.state().await.unwrap().is_idle(), Some(false));
    air.on(Service::Main, "get_focuser_state", json!({}));
    assert_eq!(focuser.state().await.unwrap().is_open(), None);
    air.on(Service::Main, "get_focuser_info", json!({}));
    assert_eq!(focuser.info().await.unwrap().max_step, None);
    // A position that is not a number is an error, not a zero.
    air.on(Service::Main, "get_focuser_position", json!("far"));
    assert!(matches!(
        focuser.position().await.unwrap_err(),
        AsiairError::UnexpectedReply { .. }
    ));
    focuser.connection().shutdown().await;
}

#[tokio::test]
async fn the_codes_these_requests_meet_have_names() {
    let air = FakeAir::start().await;
    air.on_error(Service::Main, "start_exposure", 206, "capture is active");
    air.on_error(Service::Main, "set_page", 207, "fail to operate");
    air.on_error(
        Service::Main,
        "get_camera_info",
        318,
        "device not connected",
    );
    air.on_error(Service::Main, "open_focuser", 524, "open focuser failed");
    let connection = connect(&air).await;
    let camera = CameraClient::new(Arc::clone(&connection));
    let focuser = FocuserClient::new(Arc::clone(&connection));

    let code = |error: AsiairError| error.device_code();
    assert_eq!(
        code(camera.start_exposure().await.unwrap_err()),
        Some(AirErrorCode::CaptureActive)
    );
    assert_eq!(
        code(camera.set_page(Page::Focus).await.unwrap_err()),
        Some(AirErrorCode::FailToOperate)
    );
    assert_eq!(
        code(camera.info().await.unwrap_err()),
        Some(AirErrorCode::DeviceNotConnected)
    );
    assert_eq!(
        code(focuser.open(0).await.unwrap_err()),
        Some(AirErrorCode::WrongDeviceArgument)
    );
    assert_eq!(AirErrorCode::from_code(238), AirErrorCode::ExposureFailed);
    connection.shutdown().await;
}

#[tokio::test]
async fn an_exposure_is_followed_by_its_events_and_the_solve_after_it() {
    let air = FakeAir::start().await;
    accept(&air, &["start_exposure"]);
    let camera = CameraClient::new(connect(&air).await);
    let mut events = camera.events();
    eventually(|| air.connection_count(Service::Main) == 1).await;

    camera.start_exposure().await.unwrap();
    for event in [
        json!({"Event": "Exposure", "state": "start"}),
        json!({"Event": "PiStatus", "is_undervolt": false, "temp": 48.0}),
        json!({"Event": "Exposure", "state": "downloading"}),
        json!({"Event": "Exposure", "state": "complete"}),
        json!({"Event": "PlateSolve", "state": "start"}),
        json!({"Event": "PlateSolve", "state": "complete"}),
        json!({"Event": "Annotate", "state": "complete"}),
        json!({"Event": "FocuserMove", "state": "complete", "position": 5000}),
        json!({"Event": "SomethingNew", "x": 1}),
        json!({"Event": "Exposure", "state": "fail", "error": "exposure failed", "code": 238}),
    ] {
        air.emit(Service::Main, event);
    }

    let mut seen = Vec::new();
    for _ in 0..10 {
        seen.push(
            tokio::time::timeout(Duration::from_secs(2), events.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert!(matches!(
        seen[0],
        MainEvent::Exposure {
            state: ExposureState::Start,
            ..
        }
    ));
    assert!(matches!(
        seen[1],
        MainEvent::PiStatus {
            undervolt: Some(false),
            ..
        }
    ));
    assert!(matches!(
        seen[2],
        MainEvent::Exposure {
            state: ExposureState::Downloading,
            ..
        }
    ));
    assert!(matches!(
        seen[3],
        MainEvent::Exposure {
            state: ExposureState::Complete,
            ..
        }
    ));
    assert_eq!(seen[4].frame_work(), Some(true));
    assert!(matches!(
        seen[5],
        MainEvent::PlateSolve {
            state: StageState::Complete,
            ..
        }
    ));
    assert_eq!(seen[6].frame_work(), Some(false));
    assert!(matches!(seen[7], MainEvent::FocuserMove { .. }));
    match &seen[8] {
        MainEvent::Other { name, .. } => assert_eq!(name, "SomethingNew"),
        other => panic!("{other:?}"),
    }
    match &seen[9] {
        MainEvent::Exposure { state, .. } => assert_eq!(
            *state,
            ExposureState::Failed {
                code: Some(238),
                error: Some("exposure failed".to_string())
            }
        ),
        other => panic!("{other:?}"),
    }
    camera.connection().shutdown().await;
}
