//! One ASIAIR as a `Backend`, against a scripted ASIAIR.
#![cfg(feature = "asiair")]

mod asiair_common;
#[path = "../../scopinator-asiair/tests/common/mod.rs"]
mod common;

use std::net::Ipv4Addr;
use std::time::Duration;

use asiair_common::{config_for, connect};
use common::{FakeAir, Service, eventually, key_pair};
use scopinator::backend::asiair::{AirService, AsiairBackend, AsiairConfig};
use scopinator::discovery::Discovered;
use scopinator::{Backend, DeviceManager, ScopinatorError};
use serde_json::{Value, json};

fn methods(received: &[Value]) -> Vec<&str> {
    received
        .iter()
        .filter_map(|request| request["method"].as_str())
        .collect()
}

/// A fake that asks for `key_pair`'s key and answers both keepalives.
async fn gated() -> (FakeAir, scopinator_zwo::key::InteropKey) {
    let fake = FakeAir::start().await;
    let (key, public) = key_pair();
    fake.require_verification(&public);
    fake.on(Service::Main, "get_camera_state", json!({"state": "idle"}));
    fake.on(Service::Mount, "scope_get_info", json!({}));
    (fake, key)
}

#[tokio::test]
async fn with_a_key_all_three_services_are_connected_and_the_main_one_is_verified_first() {
    let (fake, key) = gated().await;
    let backend = connect(config_for(&fake).with_key(key)).await.unwrap();

    assert_eq!(backend.id().to_string(), "asiair:127.0.0.1");
    assert_eq!(backend.kind(), "asiair");
    assert_eq!(backend.host(), Ipv4Addr::LOCALHOST);
    assert_eq!(backend.unavailable(), None);
    for service in [Service::Main, Service::Mount, Service::Image] {
        eventually(|| fake.connection_count(service) == 1).await;
    }

    let main = backend.main_connection().expect("the main service");
    let state = main.request("get_camera_state", None).await.unwrap();
    assert_eq!(state["state"], "idle");
    let received = fake.received(Service::Main);
    assert_eq!(
        methods(&received)[..3],
        ["get_verify_str", "verify_client", "pi_is_verified"],
        "nothing is asked before the connection is verified"
    );
    assert!(backend.image_connection().is_some());

    // The mount service is not asked to verify anything.
    backend
        .mount_connection()
        .request("scope_get_info", None)
        .await
        .unwrap();
    assert!(
        fake.received_method(Service::Mount, "get_verify_str")
            .is_empty()
    );

    backend.disconnect().await.unwrap();
}

#[tokio::test]
async fn without_a_key_there_is_the_mount_service_only_and_the_backend_says_why() {
    let (fake, _key) = gated().await;
    let backend = connect(config_for(&fake))
        .await
        .expect("no key is not an error");

    eventually(|| fake.connection_count(Service::Mount) == 1).await;
    // Long enough for a connection to the other two to have shown.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fake.connection_count(Service::Main), 0);
    assert_eq!(fake.connection_count(Service::Image), 0);
    assert!(backend.main_connection().is_none());
    assert!(backend.image_connection().is_none());

    assert!(backend.cameras().await.unwrap().is_empty());
    assert!(backend.focuser().is_none());
    assert!(backend.filter_wheel().is_none());
    let why = backend.unavailable().expect("a reason");
    assert!(why.contains("interop key"), "{why}");

    backend.disconnect().await.unwrap();
}

#[tokio::test]
async fn a_key_the_asiair_refuses_is_an_error_that_names_the_key_and_leaves_nothing_connected() {
    let (fake, _right) = gated().await;
    let (wrong, _) = key_pair();
    let Err(error) = connect(config_for(&fake).with_key(wrong)).await else {
        panic!("connected with a key the ASIAIR does not know");
    };
    assert!(
        matches!(
            error,
            ScopinatorError::Asiair(scopinator_asiair::AsiairError::AuthFailed(_))
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("key"), "{error}");
    for service in [Service::Main, Service::Mount, Service::Image] {
        eventually(|| fake.connection_count(service) == 0).await;
    }
}

#[tokio::test]
async fn an_asiair_that_is_not_there_is_an_error() {
    let fake = FakeAir::start().await;
    let config = config_for(&fake).with_ports(1, 1, 1);
    assert!(connect(config).await.is_err());
}

#[tokio::test]
async fn disconnect_leaves_no_connection_on_any_service() {
    let (fake, key) = gated().await;
    let backend = connect(config_for(&fake).with_key(key)).await.unwrap();
    for service in [Service::Main, Service::Mount, Service::Image] {
        eventually(|| fake.connection_count(service) == 1).await;
    }
    backend.disconnect().await.unwrap();
    for service in [Service::Main, Service::Mount, Service::Image] {
        eventually(|| fake.connection_count(service) == 0).await;
    }
    // A second time is harmless.
    backend.disconnect().await.unwrap();
}

#[tokio::test]
async fn a_service_that_comes_back_is_reported_once_for_each_time() {
    let (fake, key) = gated().await;
    let backend = connect(config_for(&fake).with_key(key)).await.unwrap();
    let mut restored = backend.restored();
    eventually(|| fake.connection_count(Service::Mount) == 1).await;

    fake.drop_connections(Service::Mount);
    let service = tokio::time::timeout(Duration::from_secs(5), restored.recv())
        .await
        .expect("the mount service comes back")
        .unwrap();
    assert_eq!(service, AirService::Mount);

    eventually(|| fake.connection_count(Service::Main) == 1).await;
    fake.drop_connections(Service::Main);
    let service = tokio::time::timeout(Duration::from_secs(5), restored.recv())
        .await
        .expect("the main service comes back")
        .unwrap();
    assert_eq!(service, AirService::Main);
    assert_eq!(
        fake.received_method(Service::Main, "verify_client").len(),
        2,
        "verified again on the new socket"
    );
    assert!(restored.try_recv().is_err(), "nothing was reported twice");

    backend.disconnect().await.unwrap();
}

#[tokio::test]
async fn the_manager_adds_an_asiair_under_its_id_and_refuses_a_second() {
    let (fake, key) = gated().await;
    let manager = DeviceManager::new();
    let config = config_for(&fake).with_key(key);
    let id = manager
        .add_asiair_with_config(Ipv4Addr::LOCALHOST, config.clone())
        .await
        .unwrap();
    assert_eq!(id.to_string(), "asiair:127.0.0.1");
    assert_eq!(id, AsiairBackend::id_for(Ipv4Addr::LOCALHOST));

    let backend = manager.get(&id).expect("just added");
    assert_eq!(backend.kind(), "asiair");
    assert!(backend.as_any().downcast_ref::<AsiairBackend>().is_some());

    let again = manager
        .add_asiair_with_config(Ipv4Addr::LOCALHOST, config)
        .await
        .unwrap_err();
    assert!(
        matches!(again, ScopinatorError::InvalidState(_)),
        "{again:?}"
    );
    // The refusal came before any connection was made.
    assert_eq!(fake.connection_count(Service::Mount), 1);

    manager.disconnect_all().await.unwrap();
    for service in [Service::Main, Service::Mount, Service::Image] {
        eventually(|| fake.connection_count(service) == 0).await;
    }
}

#[tokio::test]
async fn an_asiair_found_at_an_ipv6_address_is_an_invalid_argument() {
    let manager = DeviceManager::new();
    let found = Discovered::new("asiair", "[::1]:4700".parse().unwrap());
    let error = manager.connect(&found).await.unwrap_err();
    assert!(
        matches!(error, ScopinatorError::InvalidArgument(_)),
        "{error:?}"
    );
}

#[test]
fn the_default_configuration_is_the_asiairs_own_ports_and_no_key() {
    let config = AsiairConfig::default();
    assert_eq!(
        (config.main_port, config.mount_port, config.image_port),
        (4700, 4400, 4800)
    );
    assert!(config.key.is_none());
    assert!(config.site.is_none());
}
