//! One INDI server as a `Backend`, against a scripted server.
#![cfg(feature = "indi")]

#[path = "../../scopinator-indi/tests/common/mod.rs"]
mod common;
mod indi_common;

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use common::{FakeIndi, member};
use scopinator::backend::indi::{IndiBackend, IndiConfig};
use scopinator::discovery::Discovered;
use scopinator::{Backend, DeviceManager, ScopinatorError, UnifiedEventBus};

fn quick() -> IndiConfig {
    IndiConfig::default()
        .with_settle_time(Duration::from_millis(150))
        .with_device_timeout(Duration::from_secs(5))
}

async fn connect(fake: &FakeIndi, config: IndiConfig) -> Result<IndiBackend, ScopinatorError> {
    IndiBackend::connect(
        Ipv4Addr::LOCALHOST,
        fake.addr.port(),
        config,
        Arc::new(UnifiedEventBus::new(64)),
    )
    .await
}

#[tokio::test]
async fn a_server_hands_out_each_kind_of_device_it_has() {
    let fake = FakeIndi::start().await;
    indi_common::observatory(&fake);
    let backend = connect(&fake, quick()).await.expect("the backend connects");
    let prefix = format!("indi:127.0.0.1:{}", fake.addr.port());
    assert_eq!(backend.id().to_string(), prefix);
    assert_eq!(backend.kind(), "indi");

    let mount = backend.mount().expect("a mount");
    assert_eq!(mount.id().to_string(), format!("{prefix}:telescope:Scope"));
    assert!(mount.is_connected());
    // Every camera, by name.
    let cameras = backend.cameras().await.unwrap();
    let ids: Vec<String> = cameras
        .iter()
        .map(|camera| camera.id().to_string())
        .collect();
    assert_eq!(
        ids,
        [
            format!("{prefix}:camera:Guide Cam"),
            format!("{prefix}:camera:Main Cam")
        ]
    );
    assert!(cameras.iter().all(|camera| camera.is_connected()));
    assert_eq!(
        backend.focuser().expect("a focuser").id().to_string(),
        format!("{prefix}:focuser:Focuser")
    );
    assert_eq!(
        backend.filter_wheel().expect("a wheel").id().to_string(),
        format!("{prefix}:filterwheel:Wheel")
    );
    assert!(backend.switch().is_none());
    assert!(backend.observer().is_none());
    assert!(backend.as_any().downcast_ref::<IndiBackend>().is_some());
    // The weather station was left alone.
    assert!(fake.received_new("Weather", "CONNECTION").is_empty());
}

#[tokio::test]
async fn the_configuration_names_the_devices_to_use() {
    let fake = FakeIndi::start().await;
    indi_common::observatory(&fake);
    indi_common::telescope(&fake, "Second Scope");
    let backend = connect(
        &fake,
        quick()
            .with_telescope("Second Scope")
            .with_cameras(["Main Cam"]),
    )
    .await
    .expect("the backend connects");
    assert!(
        backend
            .mount()
            .unwrap()
            .id()
            .to_string()
            .ends_with(":telescope:Second Scope")
    );
    let cameras = backend.cameras().await.unwrap();
    assert_eq!(cameras.len(), 1);
    assert!(cameras[0].id().to_string().ends_with(":camera:Main Cam"));
    // The ones not chosen were not connected.
    assert!(fake.received_new("Scope", "CONNECTION").is_empty());
    assert!(fake.received_new("Guide Cam", "CONNECTION").is_empty());

    // A name the server does not have, and one that is not of that kind.
    for config in [
        quick().with_telescope("Nope"),
        quick().with_telescope("Main Cam"),
        quick().with_cameras(["Main Cam", "Scope"]),
        quick().with_focuser("Wheel"),
        quick().with_filter_wheel("Focuser"),
    ] {
        let error = match connect(&fake, config.clone()).await {
            Err(error) => error,
            Ok(_) => panic!("{config:?} was accepted"),
        };
        assert!(
            matches!(error, ScopinatorError::InvalidArgument(_)),
            "{error}"
        );
    }
    let error = connect(&fake, quick().with_telescope("Nope"))
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("Second Scope"), "{error}");
    assert!(error.to_string().contains("\"Scope\""), "{error}");
}

#[tokio::test]
async fn a_camera_with_a_wheel_built_in_is_both_unless_there_is_a_wheel_of_its_own() {
    let fake = FakeIndi::start().await;
    indi_common::camera_with_wheel(&fake, "Camera");
    let backend = connect(&fake, quick()).await.expect("the backend connects");
    assert!(backend.mount().is_none() && backend.focuser().is_none());
    let cameras = backend.cameras().await.unwrap();
    assert!(cameras[0].id().to_string().ends_with(":camera:Camera"));
    let wheel = backend.filter_wheel().expect("the camera's wheel");
    assert!(wheel.id().to_string().ends_with(":filterwheel:Camera"));
    assert_eq!(
        wheel.get_filter_names().await.unwrap(),
        ["Red", "Green", "Blue"]
    );

    // Beside a wheel that is only a wheel, that one is the wheel, though
    // the camera comes first by name.
    let fake = FakeIndi::start().await;
    indi_common::camera_with_wheel(&fake, "Camera");
    indi_common::wheel(&fake, "Wheel");
    let backend = connect(&fake, quick()).await.expect("the backend connects");
    assert!(
        backend
            .filter_wheel()
            .unwrap()
            .id()
            .to_string()
            .ends_with(":filterwheel:Wheel")
    );
    // Unless the camera's is asked for.
    let backend = connect(&fake, quick().with_filter_wheel("Camera"))
        .await
        .expect("the backend connects");
    assert!(
        backend
            .filter_wheel()
            .unwrap()
            .id()
            .to_string()
            .ends_with(":filterwheel:Camera")
    );
}

#[tokio::test]
async fn a_server_with_nothing_to_drive_is_an_error() {
    // Nothing at all.
    let fake = FakeIndi::start().await;
    let error = connect(
        &fake,
        quick().with_device_timeout(Duration::from_millis(400)),
    )
    .await
    .err()
    .expect("no devices");
    assert!(error.to_string().contains("no device"), "{error}");

    // Only something this library has no device for.
    let fake = FakeIndi::start().await;
    indi_common::weather(&fake, "Weather");
    let error = connect(&fake, quick()).await.err().expect("nothing driven");
    assert!(error.to_string().contains("Weather"), "{error}");

    // Nobody listening.
    let port = fake.addr.port();
    drop(fake);
    let gone = FakeIndi::start().await;
    let free = gone.addr.port();
    drop(gone);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let error = IndiBackend::connect(
        Ipv4Addr::LOCALHOST,
        if free == port { 1 } else { free },
        quick(),
        Arc::new(UnifiedEventBus::new(8)),
    )
    .await;
    assert!(error.is_err());
}

#[tokio::test]
async fn disconnecting_disconnects_every_driver() {
    let fake = FakeIndi::start().await;
    indi_common::observatory(&fake);
    let backend = connect(&fake, quick()).await.expect("the backend connects");
    let devices = ["Scope", "Main Cam", "Guide Cam", "Focuser", "Wheel"];
    for device in devices {
        fake.on_new(
            device,
            "CONNECTION",
            &indi_common::connection_is(device, false),
        );
    }
    backend.disconnect().await.unwrap();
    for device in devices {
        let sent = fake.received_new(device, "CONNECTION");
        assert_eq!(sent.len(), 2, "{device}: {sent:?}");
        assert_eq!(
            member(&sent[1], "oneSwitch", "DISCONNECT").as_deref(),
            Some("On"),
            "{device}"
        );
    }
    assert!(!backend.client().is_connected());
}

#[tokio::test]
async fn the_manager_adds_an_indi_server_once() {
    let fake = FakeIndi::start().await;
    indi_common::observatory(&fake);
    let manager = DeviceManager::new();
    let id = manager
        .add_indi_with_config(Ipv4Addr::LOCALHOST, fake.addr.port(), quick())
        .await
        .expect("added");
    assert_eq!(
        id.to_string(),
        format!("indi:127.0.0.1:{}", fake.addr.port())
    );
    let backend = manager.get(&id).expect("it is there");
    assert_eq!(backend.kind(), "indi");
    assert!(backend.mount().is_some());

    let again = manager
        .add_indi_with_config(Ipv4Addr::LOCALHOST, fake.addr.port(), quick())
        .await
        .expect_err("already there");
    assert!(matches!(again, ScopinatorError::InvalidState(_)), "{again}");

    // By address, as something found on the network would be added, with
    // the default configuration.
    let other = DeviceManager::new();
    let id = other
        .connect(&Discovered::new("indi", fake.addr))
        .await
        .expect("connected");
    assert_eq!(other.get(&id).unwrap().kind(), "indi");
}
