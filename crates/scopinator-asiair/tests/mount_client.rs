//! The mount client against the fake ASIAIR: what each request sends, and
//! how each reply and event is read.

mod common;

use std::time::Duration;

use common::{FakeAir, Service, eventually};
use scopinator_asiair::connection::{ControlConfig, ControlConnection};
use scopinator_asiair::event::{MountEvent, ProgressState};
use scopinator_asiair::mount::{Direction, EquatorialOfDate, MountClient, Site, TrackMode};
use scopinator_asiair::{AirErrorCode, AsiairError};
use serde_json::{Value, json};

async fn client(air: &FakeAir) -> MountClient {
    let mut config = ControlConfig::default();
    config.request_timeout = Duration::from_millis(500);
    let connection = ControlConnection::connect(air.mount_addr, config)
        .await
        .unwrap();
    MountClient::new(connection)
}

/// The one request for `method` the fake has seen.
fn sent(air: &FakeAir, method: &str) -> Value {
    let requests = air.received_method(Service::Mount, method);
    assert_eq!(requests.len(), 1, "{method} sent {} times", requests.len());
    requests[0].clone()
}

/// The params of every request for `method`, in order.
fn all_params(air: &FakeAir, method: &str) -> Vec<Value> {
    air.received_method(Service::Mount, method)
        .iter()
        .map(|request| request["params"].clone())
        .collect()
}

#[tokio::test]
async fn attaching_wraps_its_object_in_a_list() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "set_connected", json!(0));
    let mount = client(&air).await;

    mount.set_connected(true).await.unwrap();
    mount.set_connected(false).await.unwrap();

    assert_eq!(
        all_params(&air, "set_connected"),
        [json!([{"mount": true}]), json!([{"mount": false}])]
    );
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn requests_without_params_send_none() {
    let air = FakeAir::start().await;
    for method in ["scope_park", "scope_abort_slew"] {
        air.on(Service::Mount, method, json!(0));
    }
    let mount = client(&air).await;

    mount.park().await.unwrap();
    mount.abort_slew().await.unwrap();

    // As the app sends them: {"id": N, "method": "scope_park"}.
    for method in ["scope_park", "scope_abort_slew"] {
        let request = sent(&air, method);
        assert!(request.get("params").is_none(), "{request}");
    }
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn goto_and_sync_send_hours_then_degrees() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_goto", json!(0));
    air.on(Service::Mount, "scope_sync", json!(0));
    let mount = client(&air).await;

    // M42: 5.5881 hours (83.82 degrees), -5.39 degrees.
    let m42 = EquatorialOfDate::new(5.5881, -5.39).unwrap();
    mount.goto(m42).await.unwrap();
    mount.sync(m42).await.unwrap();

    assert_eq!(sent(&air, "scope_goto")["params"], json!([5.5881, -5.39]));
    assert_eq!(sent(&air, "scope_sync")["params"], json!([5.5881, -5.39]));
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn a_target_out_of_range_is_never_sent() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_goto", json!(0));
    air.on(Service::Mount, "scope_sync", json!(0));
    air.on(Service::Mount, "scope_set_location", json!(0));
    air.on(Service::Mount, "scope_set_time", json!(0));
    air.on(Service::Mount, "scope_get_track_state", json!(true));
    let mount = client(&air).await;

    // A right ascension in degrees, built without the check.
    let in_degrees = EquatorialOfDate {
        ra_hours: 83.82,
        dec_degrees: -5.39,
    };
    for error in [
        mount.goto(in_degrees).await.unwrap_err(),
        mount.sync(in_degrees).await.unwrap_err(),
        mount
            .set_location(Site {
                latitude_degrees: 155.0,
                longitude_degrees: 12.0,
            })
            .await
            .unwrap_err(),
        mount.set_time("yesterday", 1.0).await.unwrap_err(),
        mount
            .set_time("2026-10-03T18:02:52", f64::NAN)
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(error, AsiairError::InvalidArgument(_)),
            "{error:?}"
        );
    }

    // A request that does go out, so that "nothing was sent" is not a race.
    mount.tracking().await.unwrap();
    let received = air.received(Service::Mount);
    assert_eq!(received.len(), 1, "{received:?}");
    assert_eq!(received[0]["method"], "scope_get_track_state");
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn tracking_takes_a_bool_and_the_mode_a_name() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_set_track_state", json!(0));
    air.on(Service::Mount, "scope_set_track_mode", json!(0));
    air.on(Service::Mount, "scope_get_track_state", json!(false));
    air.on(
        Service::Mount,
        "scope_get_track_mode",
        json!({"list": ["Sidereal", "Solar", "Lunar"], "index": 1}),
    );
    let mount = client(&air).await;

    mount.set_tracking(true).await.unwrap();
    mount.set_tracking(false).await.unwrap();
    assert_eq!(
        all_params(&air, "scope_set_track_state"),
        [json!([true]), json!([false])]
    );

    for mode in [TrackMode::Sidereal, TrackMode::Solar, TrackMode::Lunar] {
        mount.set_track_mode(mode).await.unwrap();
    }
    // The name as a string: a number is refused with 105.
    assert_eq!(
        all_params(&air, "scope_set_track_mode"),
        [json!(["Sidereal"]), json!(["Solar"]), json!(["Lunar"])]
    );

    assert!(!mount.tracking().await.unwrap());
    let modes = mount.track_mode().await.unwrap();
    assert_eq!(modes.list, ["Sidereal", "Solar", "Lunar"]);
    assert_eq!(modes.current(), Some(TrackMode::Solar));
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn moving_takes_a_direction_with_or_without_a_speed_and_none_stops() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_move", json!(0));
    let mount = client(&air).await;

    mount.move_toward(Direction::North, None).await.unwrap();
    mount.move_toward(Direction::South, Some(3)).await.unwrap();
    mount.move_toward(Direction::East, None).await.unwrap();
    mount.move_toward(Direction::West, None).await.unwrap();
    mount.stop_moving().await.unwrap();

    assert_eq!(
        all_params(&air, "scope_move"),
        [
            json!(["north"]),
            json!(["south", 3]),
            json!(["east"]),
            json!(["west"]),
            json!(["none"])
        ]
    );
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn the_site_is_latitude_then_longitude_both_ways() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_set_location", json!(0));
    air.on(
        Service::Mount,
        "scope_get_location",
        json!([55.6897, 12.5553]),
    );
    let mount = client(&air).await;

    let site = mount.location().await.unwrap();
    assert_eq!(site.latitude_degrees, 55.6897);
    assert_eq!(site.longitude_degrees, 12.5553);
    assert!(!site.is_zeroed());

    mount.set_location(site).await.unwrap();
    assert_eq!(
        sent(&air, "scope_set_location")["params"],
        json!([55.6897, 12.5553])
    );

    // What a restart leaves behind.
    air.on(Service::Mount, "scope_get_location", json!([0.0, -0.0]));
    assert!(mount.location().await.unwrap().is_zeroed());
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn the_clock_is_set_with_the_time_and_a_two_decimal_offset() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_set_time", json!(0));
    air.on(Service::Mount, "scope_get_time", json!({"whatever": 1}));
    let mount = client(&air).await;

    mount.set_time("2026-10-03T18:02:52", 1.0).await.unwrap();
    mount.set_time("2026-10-03T18:02:52", -5.5).await.unwrap();

    assert_eq!(
        all_params(&air, "scope_set_time"),
        [
            json!(["2026-10-03T18:02:52", "1.00"]),
            json!(["2026-10-03T18:02:52", "-5.50"])
        ]
    );
    // The reply's shape is not known: it comes back as it is.
    assert_eq!(mount.time().await.unwrap(), json!({"whatever": 1}));
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn pointing_replies_are_read_in_their_units() {
    let air = FakeAir::start().await;
    air.on(
        Service::Mount,
        "scope_get_ra_dec",
        json!([5.5881, -5.39, 4.75]),
    );
    air.on(
        Service::Mount,
        "scope_get_horiz_coord",
        json!([31.2, 170.5]),
    );
    air.on(
        Service::Mount,
        "scope_get_cap",
        json!(["goto", "sync", "park", "move"]),
    );
    let mount = client(&air).await;

    let pointing = mount.pointing().await.unwrap();
    assert_eq!(pointing.ra_hours, 5.5881);
    assert_eq!(pointing.dec_degrees, -5.39);
    assert_eq!(pointing.sidereal_hours, 4.75);

    let horizontal = mount.horizontal().await.unwrap();
    assert_eq!(horizontal.altitude_degrees, 31.2);
    assert_eq!(horizontal.azimuth_degrees, 170.5);

    assert_eq!(
        mount.capabilities().await.unwrap(),
        ["goto", "sync", "park", "move"]
    );
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn info_parses_with_fields_extra_and_missing() {
    let air = FakeAir::start().await;
    air.on(
        Service::Mount,
        "scope_get_info",
        json!({"RA": 5.5881, "Dec": -5.39, "Alt": 31.2, "Az": 170.5, "Lat": 55.6897,
            "move_status": "none", "is_enable_track": true, "input_voltage": 12150,
            "sidereal_time": 4.75, "never_seen_before": [1, 2, 3]}),
    );
    air.on(
        Service::Mount,
        "get_connected_mount_info",
        json!({"model": "ZWO AM5N", "fw_ver": "1.8.6", "sn": "abc", "ble_name": "AM5N_abc"}),
    );
    air.on(
        Service::Mount,
        "get_connected",
        json!({"mount": true, "mount_name": "ZWO AM5N"}),
    );
    let mount = client(&air).await;

    let info = mount.info().await.unwrap();
    assert_eq!(info.ra_hours, Some(5.5881));
    assert_eq!(info.dec_degrees, Some(-5.39));
    assert_eq!(info.latitude_degrees, Some(55.6897));
    assert_eq!(info.longitude_degrees, None);
    assert_eq!(info.is_idle(), Some(true));
    assert_eq!(info.tracking, Some(true));
    assert_eq!(info.input_millivolts, Some(12150.0));
    assert_eq!(info.pier_side, None);
    assert_eq!(info.raw["never_seen_before"], json!([1, 2, 3]));

    let model = mount.mount_info().await.unwrap();
    assert_eq!(model.model.as_deref(), Some("ZWO AM5N"));
    assert_eq!(model.firmware.as_deref(), Some("1.8.6"));

    let connected = mount.connected().await.unwrap();
    assert!(connected.mount_attached());
    assert_eq!(connected.mount_name(), Some("ZWO AM5N"));

    // With no mount attached the field is not there at all.
    air.on(Service::Mount, "get_connected", json!({}));
    assert!(!mount.connected().await.unwrap().mount_attached());
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn a_reply_of_the_wrong_shape_is_an_error_that_shows_it() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_get_ra_dec", json!([5.5, "north"]));
    air.on(Service::Mount, "scope_get_info", json!(0));
    let mount = client(&air).await;

    match mount.pointing().await.unwrap_err() {
        AsiairError::UnexpectedReply { method, reply } => {
            assert_eq!(method, "scope_get_ra_dec");
            assert!(reply.contains("north"), "{reply}");
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        mount.info().await.unwrap_err(),
        AsiairError::UnexpectedReply { .. }
    ));
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn the_asiairs_codes_have_names() {
    let air = FakeAir::start().await;
    // Nothing registered: the fake answers 103, as a real ASIAIR does a
    // mount method sent to the wrong port.
    air.on_error(
        Service::Mount,
        "scope_goto",
        268,
        "operation is in progress",
    );
    let mount = client(&air).await;

    let error = mount.park().await.unwrap_err();
    assert_eq!(error.device_code(), Some(AirErrorCode::MethodNotFound));

    let busy = mount
        .goto(EquatorialOfDate::new(1.0, 2.0).unwrap())
        .await
        .unwrap_err();
    assert_eq!(busy.device_code(), Some(AirErrorCode::OperationInProgress));
    mount.connection().shutdown().await;
}

#[tokio::test]
async fn a_goto_is_followed_by_its_events() {
    let air = FakeAir::start().await;
    air.on(Service::Mount, "scope_goto", json!(0));
    let mount = client(&air).await;
    let mut events = mount.events();
    eventually(|| air.connection_count(Service::Mount) == 1).await;

    mount
        .goto(EquatorialOfDate::new(5.5881, -5.39).unwrap())
        .await
        .unwrap();
    air.emit(
        Service::Mount,
        json!({"Event": "ScopeGoto", "state": "working", "lapse_ms": 1200, "RA": 5.2, "Dec": -3.0}),
    );
    air.emit(
        Service::Mount,
        json!({"Event": "GuidingDithered", "dx": 1.0}),
    );
    air.emit(
        Service::Mount,
        json!({"Event": "ScopeGoto", "state": "complete", "lapse_ms": 14400, "RA": 5.5881, "Dec": -5.39}),
    );
    air.emit(
        Service::Mount,
        json!({"Event": "ScopeGoto", "state": "fail", "error": "internal error", "code": 300}),
    );

    let wait = Duration::from_secs(2);
    let mut next = async || {
        tokio::time::timeout(wait, events.recv())
            .await
            .unwrap()
            .unwrap()
    };
    match next().await {
        MountEvent::Goto(progress) => {
            assert_eq!(progress.state, ProgressState::Working);
            assert_eq!(progress.ra_hours, Some(5.2));
            assert_eq!(progress.dec_degrees, Some(-3.0));
        }
        other => panic!("{other:?}"),
    }
    match next().await {
        MountEvent::Other { name, .. } => assert_eq!(name, "GuidingDithered"),
        other => panic!("{other:?}"),
    }
    match next().await {
        MountEvent::Goto(progress) => assert_eq!(progress.state, ProgressState::Complete),
        other => panic!("{other:?}"),
    }
    match next().await {
        MountEvent::Goto(progress) => assert_eq!(
            progress.state,
            ProgressState::Failed {
                code: Some(300),
                error: Some("internal error".to_string())
            }
        ),
        other => panic!("{other:?}"),
    }
    mount.connection().shutdown().await;
}
