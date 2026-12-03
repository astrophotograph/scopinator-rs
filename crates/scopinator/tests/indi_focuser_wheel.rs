//! An INDI focuser and filter wheel through the neutral traits, against a
//! scripted server.
#![cfg(feature = "indi")]

#[path = "../../scopinator-indi/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeIndi, describe, member};
use scopinator::backend::indi::{IndiFilterWheel, IndiFocuser};
use scopinator::{Device, FilterWheel, Focuser, ScopinatorError};
use scopinator_indi::protocol::property::PropertyState;
use scopinator_indi::{IndiClient, IndiClientConfig, IndiDevice};
use scopinator_types::{DeviceId, DeviceKind};

const FOCUSER: &str = "Focuser";
const WHEEL: &str = "Wheel";

fn connection(device: &str) -> String {
    format!(
        r#"<defSwitchVector device="{device}" name="CONNECTION" state="Idle" perm="rw" rule="OneOfMany"><defSwitch name="CONNECT">Off</defSwitch><defSwitch name="DISCONNECT">On</defSwitch></defSwitchVector>"#
    )
}

fn connected(device: &str) -> String {
    format!(
        r#"<setSwitchVector device="{device}" name="CONNECTION" state="Ok"><oneSwitch name="CONNECT">On</oneSwitch><oneSwitch name="DISCONNECT">Off</oneSwitch></setSwitchVector>"#
    )
}

/// A number vector with one member.
fn number_def(device: &str, name: &str, member: &str, value: f64, min: f64, max: f64) -> String {
    format!(
        r#"<defNumberVector device="{device}" name="{name}" state="Ok" perm="rw"><defNumber name="{member}" format="%g" min="{min}" max="{max}" step="1">{value}</defNumber></defNumberVector>"#
    )
}

/// The same property as the driver sends it again.
fn number_set(
    device: &str,
    name: &str,
    member: &str,
    value: f64,
    state: &str,
    message: &str,
) -> String {
    let message = if message.is_empty() {
        String::new()
    } else {
        format!(r#" message="{message}""#)
    };
    format!(
        r#"<setNumberVector device="{device}" name="{name}" state="{state}"{message}><oneNumber name="{member}">{value}</oneNumber></setNumberVector>"#
    )
}

const MOTION: &str = r#"<defSwitchVector device="Focuser" name="FOCUS_MOTION" state="Ok" perm="rw" rule="OneOfMany"><defSwitch name="FOCUS_INWARD">Off</defSwitch><defSwitch name="FOCUS_OUTWARD">On</defSwitch></defSwitchVector>"#;
const ABORT: &str = r#"<defSwitchVector device="Focuser" name="FOCUS_ABORT_MOTION" state="Idle" perm="rw" rule="AtMostOne"><defSwitch name="ABORT">Off</defSwitch></defSwitchVector>"#;

async fn client_for(fake: &FakeIndi) -> Arc<IndiClient> {
    Arc::new(
        IndiClient::connect(fake.addr, IndiClientConfig::default())
            .await
            .expect("connect"),
    )
}

/// A focuser that knows its position: at 5000 of 0 to 60000 (the driver
/// could be set to as much as 100000), with a temperature and an abort.
async fn absolute_focuser() -> (FakeIndi, Arc<IndiClient>, IndiFocuser) {
    let fake = FakeIndi::start().await;
    fake.define(&connection(FOCUSER))
        .define(&number_def(
            FOCUSER,
            "ABS_FOCUS_POSITION",
            "FOCUS_ABSOLUTE_POSITION",
            5000.0,
            0.0,
            100_000.0,
        ))
        .define(&number_def(
            FOCUSER,
            "REL_FOCUS_POSITION",
            "FOCUS_RELATIVE_POSITION",
            0.0,
            0.0,
            100_000.0,
        ))
        .define(&number_def(
            FOCUSER,
            "FOCUS_MAX",
            "FOCUS_MAX_VALUE",
            60_000.0,
            1000.0,
            1_000_000.0,
        ))
        .define(&number_def(
            FOCUSER,
            "FOCUS_TEMPERATURE",
            "TEMPERATURE",
            11.5,
            -50.0,
            70.0,
        ))
        .define(MOTION)
        .define(ABORT)
        .on_new(FOCUSER, "CONNECTION", &connected(FOCUSER))
        .on_new(
            FOCUSER,
            "ABS_FOCUS_POSITION",
            &number_set(
                FOCUSER,
                "ABS_FOCUS_POSITION",
                "FOCUS_ABSOLUTE_POSITION",
                5000.0,
                "Busy",
                "",
            ),
        );
    let client = client_for(&fake).await;
    let focuser = IndiFocuser::new(
        IndiDevice::new(Arc::clone(&client), FOCUSER),
        &DeviceId::new(format!("indi:127.0.0.1:{}", fake.addr.port())),
    );
    focuser.connect().await.expect("the focuser connects");
    (fake, client, focuser)
}

/// A focuser that only moves by amounts, at most 500 steps at a time, and
/// cannot be stopped.
async fn relative_focuser() -> (FakeIndi, Arc<IndiClient>, IndiFocuser) {
    let fake = FakeIndi::start().await;
    fake.define(&connection(FOCUSER))
        .define(&number_def(
            FOCUSER,
            "REL_FOCUS_POSITION",
            "FOCUS_RELATIVE_POSITION",
            0.0,
            0.0,
            500.0,
        ))
        .define(MOTION)
        .on_new(FOCUSER, "CONNECTION", &connected(FOCUSER))
        .on_new(
            FOCUSER,
            "REL_FOCUS_POSITION",
            &number_set(
                FOCUSER,
                "REL_FOCUS_POSITION",
                "FOCUS_RELATIVE_POSITION",
                50.0,
                "Busy",
                "",
            ),
        );
    let client = client_for(&fake).await;
    let focuser = IndiFocuser::new(
        IndiDevice::new(Arc::clone(&client), FOCUSER),
        &DeviceId::new("indi:test"),
    );
    focuser.connect().await.expect("the focuser connects");
    (fake, client, focuser)
}

/// A wheel of five slots at slot 3. `named` is whether the driver names
/// its filters.
async fn wheel(named: bool) -> (FakeIndi, Arc<IndiClient>, IndiFilterWheel) {
    let fake = FakeIndi::start().await;
    fake.define(&connection(WHEEL))
        .define(&number_def(
            WHEEL,
            "FILTER_SLOT",
            "FILTER_SLOT_VALUE",
            3.0,
            1.0,
            5.0,
        ))
        .on_new(WHEEL, "CONNECTION", &connected(WHEEL))
        .on_new(
            WHEEL,
            "FILTER_SLOT",
            &number_set(WHEEL, "FILTER_SLOT", "FILTER_SLOT_VALUE", 3.0, "Busy", ""),
        );
    if named {
        fake.define(
            r#"<defTextVector device="Wheel" name="FILTER_NAME" state="Idle" perm="rw"><defText name="FILTER_SLOT_NAME_1">Red</defText><defText name="FILTER_SLOT_NAME_2">Green</defText><defText name="FILTER_SLOT_NAME_3">Blue</defText><defText name="FILTER_SLOT_NAME_4">Luminance</defText><defText name="FILTER_SLOT_NAME_5">H-alpha</defText></defTextVector>"#,
        );
    }
    let client = client_for(&fake).await;
    let wheel = IndiFilterWheel::new(
        IndiDevice::new(Arc::clone(&client), WHEEL),
        &DeviceId::new(format!("indi:127.0.0.1:{}", fake.addr.port())),
    );
    wheel.connect().await.expect("the wheel connects");
    (fake, client, wheel)
}

/// Wait until the fake has received `count` requests for `property`.
async fn requests(fake: &FakeIndi, device: &str, property: &str, count: usize) -> Vec<String> {
    for _ in 0..400 {
        let got = fake.received_new(device, property);
        if got.len() >= count {
            assert_eq!(
                got.len(),
                count,
                "more requests for {property} than expected"
            );
            return got;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{count} requests for {property} never came");
}

/// Every property a request was received for, in order, but `CONNECTION`.
fn requested(fake: &FakeIndi) -> Vec<String> {
    fake.received()
        .iter()
        .filter_map(|element| {
            let (name, attributes) = describe(element);
            let property = attributes.get("name")?.clone();
            (name.starts_with("new") && property != "CONNECTION").then_some(property)
        })
        .collect()
}

async fn state_is(client: &IndiClient, device: &str, property: &str, state: PropertyState) {
    client
        .wait_for(device, property, Duration::from_secs(2), |p| {
            p.state == state
        })
        .await
        .expect("the state arrives");
}

fn number(request: &str, name: &str) -> f64 {
    member(request, "oneNumber", name)
        .unwrap_or_else(|| panic!("no {name} in {request}"))
        .parse()
        .unwrap()
}

#[tokio::test]
async fn an_absolute_focuser_goes_where_it_is_sent_within_its_travel() {
    let (fake, client, focuser) = absolute_focuser().await;
    assert_eq!(
        focuser.id().to_string(),
        format!("indi:127.0.0.1:{}:focuser:Focuser", fake.addr.port())
    );
    assert_eq!(focuser.info().kind, DeviceKind::Focuser);
    let caps = Focuser::capabilities(&focuser);
    assert!(caps.absolute && caps.has_temperature);
    // The travel the driver is set to, not the most it could be set to.
    assert_eq!(caps.max_position, Some(60_000));
    assert_eq!(caps.max_increment, Some(100_000));
    let position = focuser.focuser_position().await.unwrap();
    assert_eq!(position.position, 5000);
    assert_eq!(position.max_position, Some(60_000));
    assert_eq!(position.temperature, Some(11.5));
    assert!(!position.is_moving);
    assert!(!focuser.is_moving().await.unwrap());

    for position in [-1, 60_001, i32::MAX] {
        let error = focuser.move_to(position).await.expect_err("out of travel");
        assert!(matches!(error, ScopinatorError::OutOfRange(_)), "{error}");
    }
    let error = focuser
        .move_relative(i32::MAX)
        .await
        .expect_err("past the end of the numbers");
    assert!(matches!(error, ScopinatorError::OutOfRange(_)), "{error}");
    let error = focuser.move_relative(-5001).await.expect_err("below zero");
    assert!(matches!(error, ScopinatorError::OutOfRange(_)), "{error}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(requested(&fake).is_empty(), "{:?}", requested(&fake));

    focuser.move_to(7000).await.unwrap();
    let sent = requests(&fake, FOCUSER, "ABS_FOCUS_POSITION", 1).await;
    assert_eq!(number(&sent[0], "FOCUS_ABSOLUTE_POSITION"), 7000.0);
    assert!(focuser.is_moving().await.unwrap());
    assert!(focuser.focuser_position().await.unwrap().is_moving);

    // It arrives; a relative move is a move to where it is plus the offset.
    fake.send(&number_set(
        FOCUSER,
        "ABS_FOCUS_POSITION",
        "FOCUS_ABSOLUTE_POSITION",
        5000.0,
        "Ok",
        "",
    ));
    state_is(&client, FOCUSER, "ABS_FOCUS_POSITION", PropertyState::Ok).await;
    assert!(!focuser.is_moving().await.unwrap());
    focuser.move_relative(-100).await.unwrap();
    let sent = requests(&fake, FOCUSER, "ABS_FOCUS_POSITION", 2).await;
    assert_eq!(number(&sent[1], "FOCUS_ABSOLUTE_POSITION"), 4900.0);
    assert_eq!(
        requested(&fake),
        ["ABS_FOCUS_POSITION", "ABS_FOCUS_POSITION"]
    );
}

#[tokio::test]
async fn a_focuser_move_that_fails_is_told_once_and_a_halt_is_not_a_failure() {
    let (fake, client, focuser) = absolute_focuser().await;
    focuser.move_to(7000).await.unwrap();
    fake.send(&number_set(
        FOCUSER,
        "ABS_FOCUS_POSITION",
        "FOCUS_ABSOLUTE_POSITION",
        5200.0,
        "Alert",
        "Motor stalled",
    ));
    state_is(&client, FOCUSER, "ABS_FOCUS_POSITION", PropertyState::Alert).await;
    let error = focuser.is_moving().await.expect_err("it failed");
    assert!(error.to_string().contains("Motor stalled"), "{error}");
    assert!(!focuser.is_moving().await.unwrap());

    // Refused outright: the error comes from the move itself.
    fake.on_new(
        FOCUSER,
        "ABS_FOCUS_POSITION",
        &number_set(
            FOCUSER,
            "ABS_FOCUS_POSITION",
            "FOCUS_ABSOLUTE_POSITION",
            5200.0,
            "Alert",
            "Focuser is locked",
        ),
    );
    let error = focuser.move_to(8000).await.expect_err("refused");
    assert!(error.to_string().contains("Focuser is locked"), "{error}");
    assert!(!focuser.is_moving().await.unwrap());

    // Halted: the abort goes out, and the `Alert` some drivers end a halted
    // move with is not told as a failure.
    fake.on_new(
        FOCUSER,
        "ABS_FOCUS_POSITION",
        &number_set(
            FOCUSER,
            "ABS_FOCUS_POSITION",
            "FOCUS_ABSOLUTE_POSITION",
            5200.0,
            "Busy",
            "",
        ),
    );
    focuser.move_to(9000).await.unwrap();
    assert!(focuser.is_moving().await.unwrap());
    focuser.halt().await.unwrap();
    let abort = requests(&fake, FOCUSER, "FOCUS_ABORT_MOTION", 1).await;
    assert_eq!(
        member(&abort[0], "oneSwitch", "ABORT").as_deref(),
        Some("On")
    );
    fake.send(&number_set(
        FOCUSER,
        "ABS_FOCUS_POSITION",
        "FOCUS_ABSOLUTE_POSITION",
        6000.0,
        "Alert",
        "Aborted",
    ));
    state_is(&client, FOCUSER, "ABS_FOCUS_POSITION", PropertyState::Alert).await;
    client
        .wait_for(FOCUSER, "ABS_FOCUS_POSITION", Duration::from_secs(2), |p| {
            p.number("FOCUS_ABSOLUTE_POSITION") == Some(6000.0)
        })
        .await
        .unwrap();
    assert!(!focuser.is_moving().await.unwrap());
}

#[tokio::test]
async fn a_relative_focuser_moves_inward_for_a_negative_offset() {
    let (fake, client, focuser) = relative_focuser().await;
    let caps = Focuser::capabilities(&focuser);
    assert!(!caps.absolute && !caps.has_temperature);
    assert_eq!(caps.max_position, None);
    assert_eq!(caps.max_increment, Some(500));
    assert_eq!(focuser.focuser_position().await.unwrap().position, 0);

    let error = focuser.move_to(100).await.expect_err("no positions");
    assert!(error.is_not_supported(), "{error}");
    let error = focuser.move_relative(501).await.expect_err("too far");
    assert!(matches!(error, ScopinatorError::OutOfRange(_)), "{error}");
    let error = focuser.move_relative(-501).await.expect_err("too far");
    assert!(matches!(error, ScopinatorError::OutOfRange(_)), "{error}");
    // No abort on this one.
    assert!(focuser.halt().await.unwrap_err().is_not_supported());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(requested(&fake).is_empty(), "{:?}", requested(&fake));

    focuser.move_relative(-50).await.unwrap();
    let motion = requests(&fake, FOCUSER, "FOCUS_MOTION", 1).await;
    assert_eq!(
        member(&motion[0], "oneSwitch", "FOCUS_INWARD").as_deref(),
        Some("On")
    );
    assert_eq!(
        member(&motion[0], "oneSwitch", "FOCUS_OUTWARD").as_deref(),
        Some("Off")
    );
    let sent = requests(&fake, FOCUSER, "REL_FOCUS_POSITION", 1).await;
    assert_eq!(number(&sent[0], "FOCUS_RELATIVE_POSITION"), 50.0);
    // The direction first, then the amount.
    assert_eq!(requested(&fake), ["FOCUS_MOTION", "REL_FOCUS_POSITION"]);
    assert!(focuser.is_moving().await.unwrap());

    fake.send(&number_set(
        FOCUSER,
        "REL_FOCUS_POSITION",
        "FOCUS_RELATIVE_POSITION",
        50.0,
        "Ok",
        "",
    ));
    state_is(&client, FOCUSER, "REL_FOCUS_POSITION", PropertyState::Ok).await;
    assert!(!focuser.is_moving().await.unwrap());

    focuser.move_relative(30).await.unwrap();
    let motion = requests(&fake, FOCUSER, "FOCUS_MOTION", 2).await;
    assert_eq!(
        member(&motion[1], "oneSwitch", "FOCUS_OUTWARD").as_deref(),
        Some("On")
    );
    assert_eq!(
        member(&motion[1], "oneSwitch", "FOCUS_INWARD").as_deref(),
        Some("Off")
    );
    let sent = requests(&fake, FOCUSER, "REL_FOCUS_POSITION", 2).await;
    assert_eq!(number(&sent[1], "FOCUS_RELATIVE_POSITION"), 30.0);
}

#[tokio::test]
async fn a_wheel_counts_from_zero_where_indi_counts_from_one() {
    let (fake, client, wheel) = wheel(true).await;
    assert_eq!(
        wheel.id().to_string(),
        format!("indi:127.0.0.1:{}:filterwheel:Wheel", fake.addr.port())
    );
    assert_eq!(wheel.info().kind, DeviceKind::FilterWheel);
    assert_eq!(FilterWheel::capabilities(&wheel).slot_count, 5);
    assert_eq!(
        wheel.get_filter_names().await.unwrap(),
        ["Red", "Green", "Blue", "Luminance", "H-alpha"]
    );
    // Slot 3 is position 2, the third filter.
    let now = wheel.filter_position().await.unwrap().unwrap();
    assert_eq!(now.position, 2);
    assert_eq!(now.name.as_deref(), Some("Blue"));
    assert!(!wheel.is_moving().await.unwrap());

    let error = wheel.set_filter_position(5).await.expect_err("no sixth");
    assert!(matches!(error, ScopinatorError::OutOfRange(_)), "{error}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(requested(&fake).is_empty());

    wheel.set_filter_position(0).await.unwrap();
    let sent = requests(&fake, WHEEL, "FILTER_SLOT", 1).await;
    assert_eq!(number(&sent[0], "FILTER_SLOT_VALUE"), 1.0);
    // Turning: no filter is in the light path.
    assert!(wheel.is_moving().await.unwrap());
    assert_eq!(wheel.filter_position().await.unwrap(), None);

    fake.send(&number_set(
        WHEEL,
        "FILTER_SLOT",
        "FILTER_SLOT_VALUE",
        1.0,
        "Ok",
        "",
    ));
    state_is(&client, WHEEL, "FILTER_SLOT", PropertyState::Ok).await;
    assert!(!wheel.is_moving().await.unwrap());
    let now = wheel.filter_position().await.unwrap().unwrap();
    assert_eq!((now.position, now.name.as_deref()), (0, Some("Red")));

    // The last position is slot 5.
    wheel.set_filter_position(4).await.unwrap();
    let sent = requests(&fake, WHEEL, "FILTER_SLOT", 2).await;
    assert_eq!(number(&sent[1], "FILTER_SLOT_VALUE"), 5.0);

    // A turn that fails is told once.
    fake.send(&number_set(
        WHEEL,
        "FILTER_SLOT",
        "FILTER_SLOT_VALUE",
        1.0,
        "Alert",
        "Wheel is jammed",
    ));
    state_is(&client, WHEEL, "FILTER_SLOT", PropertyState::Alert).await;
    let error = wheel.is_moving().await.expect_err("it failed");
    assert!(error.to_string().contains("Wheel is jammed"), "{error}");
    assert!(!wheel.is_moving().await.unwrap());
}

#[tokio::test]
async fn a_wheel_that_does_not_name_its_filters_gets_numbered_names() {
    let (_fake, _client, wheel) = wheel(false).await;
    assert_eq!(
        wheel.get_filter_names().await.unwrap(),
        ["Filter 1", "Filter 2", "Filter 3", "Filter 4", "Filter 5"]
    );
    let now = wheel.filter_position().await.unwrap().unwrap();
    assert_eq!((now.position, now.name.as_deref()), (2, Some("Filter 3")));
}

#[tokio::test]
async fn devices_that_are_not_connected_say_so() {
    let fake = FakeIndi::start().await;
    fake.define(&connection(FOCUSER)).define(&connection(WHEEL));
    let client = client_for(&fake).await;
    client
        .wait_for(WHEEL, "CONNECTION", Duration::from_secs(2), |_| true)
        .await
        .unwrap();
    let id = DeviceId::new("indi:test");
    let focuser = IndiFocuser::new(IndiDevice::new(Arc::clone(&client), FOCUSER), &id);
    let wheel = IndiFilterWheel::new(IndiDevice::new(Arc::clone(&client), WHEEL), &id);
    assert!(!focuser.is_connected() && !wheel.is_connected());
    for error in [
        focuser.move_to(10).await.unwrap_err(),
        focuser.move_relative(10).await.unwrap_err(),
        focuser.is_moving().await.map(|_| ()).unwrap_err(),
        focuser.halt().await.unwrap_err(),
        focuser.focuser_position().await.map(|_| ()).unwrap_err(),
        wheel.set_filter_position(0).await.unwrap_err(),
        wheel.filter_position().await.map(|_| ()).unwrap_err(),
        wheel.is_moving().await.map(|_| ()).unwrap_err(),
        wheel.get_filter_names().await.map(|_| ()).unwrap_err(),
    ] {
        assert!(matches!(error, ScopinatorError::NotConnected), "{error}");
    }
}
