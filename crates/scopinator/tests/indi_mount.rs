//! An INDI telescope through the neutral `Mount` trait, against a scripted
//! server.
#![cfg(feature = "indi")]

#[path = "../../scopinator-indi/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{FakeIndi, describe, member};
use scopinator::backend::indi::IndiMount;
use scopinator::{Device, Mount, ScopinatorError};
use scopinator_indi::protocol::property::PropertyState;
use scopinator_indi::{IndiClient, IndiClientConfig, IndiDevice};
use scopinator_types::{
    Coordinates, DecDegrees, DeviceId, DeviceKind, Epoch, GuideDirection, MountAxis, PierSide,
    RaDegrees, SiteLocation, SlewState, TrackingRate,
};

const SCOPE: &str = "Scope";

fn switches(name: &str, rule: &str, perm: &str, members: &[(&str, bool)]) -> String {
    let members: String = members
        .iter()
        .map(|(member, on)| {
            format!(
                r#"<defSwitch name="{member}">{}</defSwitch>"#,
                if *on { "On" } else { "Off" }
            )
        })
        .collect();
    format!(
        r#"<defSwitchVector device="{SCOPE}" name="{name}" state="Idle" perm="{perm}" rule="{rule}">{members}</defSwitchVector>"#
    )
}

fn numbers(name: &str, members: &[(&str, f64, f64, f64)]) -> String {
    let members: String = members
        .iter()
        .map(|(member, value, min, max)| {
            format!(
                r#"<defNumber name="{member}" format="%g" min="{min}" max="{max}" step="0">{value}</defNumber>"#
            )
        })
        .collect();
    format!(
        r#"<defNumberVector device="{SCOPE}" name="{name}" state="Idle" perm="rw">{members}</defNumberVector>"#
    )
}

/// The coordinates as the driver sends them again.
fn position(state: &str, ra: f64, dec: f64, message: &str) -> String {
    let message = if message.is_empty() {
        String::new()
    } else {
        format!(r#" message="{message}""#)
    };
    format!(
        r#"<setNumberVector device="{SCOPE}" name="EQUATORIAL_EOD_COORD" state="{state}"{message}><oneNumber name="RA">{ra}</oneNumber><oneNumber name="DEC">{dec}</oneNumber></setNumberVector>"#
    )
}

const CONNECTED: &str = r#"<setSwitchVector device="Scope" name="CONNECTION" state="Ok"><oneSwitch name="CONNECT">On</oneSwitch><oneSwitch name="DISCONNECT">Off</oneSwitch></setSwitchVector>"#;

/// What `indi_simulator_telescope` defines, as far as the mount uses it,
/// without the properties named in `without`.
fn define_telescope(fake: &FakeIndi, without: &[&str]) {
    let definitions = [
        (
            "CONNECTION",
            switches(
                "CONNECTION",
                "OneOfMany",
                "rw",
                &[("CONNECT", false), ("DISCONNECT", true)],
            ),
        ),
        (
            "DRIVER_INFO",
            format!(
                r#"<defTextVector device="{SCOPE}" name="DRIVER_INFO" state="Idle" perm="ro"><defText name="DRIVER_NAME">Telescope Simulator</defText><defText name="DRIVER_VERSION">1.0</defText><defText name="DRIVER_INTERFACE">5</defText></defTextVector>"#
            ),
        ),
        (
            "EQUATORIAL_EOD_COORD",
            numbers(
                "EQUATORIAL_EOD_COORD",
                &[("RA", 6.5, 0.0, 24.0), ("DEC", -20.0, -90.0, 90.0)],
            ),
        ),
        (
            "ON_COORD_SET",
            switches(
                "ON_COORD_SET",
                "OneOfMany",
                "rw",
                &[("TRACK", false), ("SLEW", true), ("SYNC", false)],
            ),
        ),
        (
            "TELESCOPE_ABORT_MOTION",
            switches(
                "TELESCOPE_ABORT_MOTION",
                "AtMostOne",
                "rw",
                &[("ABORT", false)],
            ),
        ),
        (
            "TELESCOPE_PARK",
            switches(
                "TELESCOPE_PARK",
                "OneOfMany",
                "rw",
                &[("PARK", false), ("UNPARK", true)],
            ),
        ),
        (
            "TELESCOPE_TRACK_STATE",
            switches(
                "TELESCOPE_TRACK_STATE",
                "OneOfMany",
                "rw",
                &[("TRACK_ON", false), ("TRACK_OFF", true)],
            ),
        ),
        (
            "TELESCOPE_TRACK_MODE",
            switches(
                "TELESCOPE_TRACK_MODE",
                "OneOfMany",
                "rw",
                &[
                    ("TRACK_SIDEREAL", true),
                    ("TRACK_SOLAR", false),
                    ("TRACK_LUNAR", false),
                    ("TRACK_CUSTOM", false),
                ],
            ),
        ),
        (
            "TELESCOPE_MOTION_NS",
            switches(
                "TELESCOPE_MOTION_NS",
                "AtMostOne",
                "rw",
                &[("MOTION_NORTH", false), ("MOTION_SOUTH", false)],
            ),
        ),
        (
            "TELESCOPE_MOTION_WE",
            switches(
                "TELESCOPE_MOTION_WE",
                "AtMostOne",
                "rw",
                &[("MOTION_WEST", false), ("MOTION_EAST", false)],
            ),
        ),
        (
            "TELESCOPE_SLEW_RATE",
            switches(
                "TELESCOPE_SLEW_RATE",
                "OneOfMany",
                "rw",
                &[("1x", false), ("2x", false), ("3x", false), ("4x", true)],
            ),
        ),
        (
            "TELESCOPE_TIMED_GUIDE_NS",
            numbers(
                "TELESCOPE_TIMED_GUIDE_NS",
                &[
                    ("TIMED_GUIDE_N", 0.0, 0.0, 60000.0),
                    ("TIMED_GUIDE_S", 0.0, 0.0, 60000.0),
                ],
            ),
        ),
        (
            "TELESCOPE_TIMED_GUIDE_WE",
            numbers(
                "TELESCOPE_TIMED_GUIDE_WE",
                &[
                    ("TIMED_GUIDE_W", 0.0, 0.0, 60000.0),
                    ("TIMED_GUIDE_E", 0.0, 0.0, 60000.0),
                ],
            ),
        ),
        (
            "TELESCOPE_PIER_SIDE",
            switches(
                "TELESCOPE_PIER_SIDE",
                "AtMostOne",
                "ro",
                &[("PIER_WEST", false), ("PIER_EAST", true)],
            ),
        ),
        (
            "GEOGRAPHIC_COORD",
            numbers(
                "GEOGRAPHIC_COORD",
                &[
                    ("LAT", 0.0, -90.0, 90.0),
                    ("LONG", 0.0, 0.0, 360.0),
                    ("ELEV", 120.0, -200.0, 10000.0),
                ],
            ),
        ),
        (
            "TIME_UTC",
            format!(
                r#"<defTextVector device="{SCOPE}" name="TIME_UTC" state="Idle" perm="rw"><defText name="UTC">2026-11-27T05:06:07</defText><defText name="OFFSET">-6</defText></defTextVector>"#
            ),
        ),
    ];
    for (name, definition) in definitions {
        if !without.contains(&name) {
            fake.define(&definition);
        }
    }
    fake.on_new(SCOPE, "CONNECTION", CONNECTED);
}

/// A connected mount on a fake that has everything but `without`.
async fn mount_without(without: &[&str]) -> (FakeIndi, Arc<IndiClient>, IndiMount) {
    let fake = FakeIndi::start().await;
    define_telescope(&fake, without);
    let client = Arc::new(
        IndiClient::connect(fake.addr, IndiClientConfig::default())
            .await
            .expect("connect"),
    );
    let backend_id = DeviceId::new(format!("indi:127.0.0.1:{}", fake.addr.port()));
    let mount = IndiMount::new(IndiDevice::new(Arc::clone(&client), SCOPE), &backend_id);
    mount.connect().await.expect("the mount connects");
    (fake, client, mount)
}

async fn mount() -> (FakeIndi, Arc<IndiClient>, IndiMount) {
    mount_without(&[]).await
}

/// Wait until the fake has received `count` requests for `property`.
async fn requests(fake: &FakeIndi, property: &str, count: usize) -> Vec<String> {
    for _ in 0..400 {
        let got = fake.received_new(SCOPE, property);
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
    panic!(
        "{count} requests for {property} never came: {:?}",
        fake.received_new(SCOPE, property)
    );
}

/// Wait until the client has the coordinates in `state`.
async fn coordinates_are(client: &IndiClient, state: PropertyState) {
    client
        .wait_for(SCOPE, "EQUATORIAL_EOD_COORD", Duration::from_secs(2), |p| {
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

fn switch(request: &str, name: &str) -> String {
    member(request, "oneSwitch", name).unwrap_or_else(|| panic!("no {name} in {request}"))
}

fn j2000(ra_hours: f64, dec: f64) -> Coordinates {
    Coordinates::with_epoch(
        RaDegrees::from_hours(ra_hours).unwrap(),
        DecDegrees::new(dec).unwrap(),
        Epoch::J2000,
    )
}

#[tokio::test]
async fn the_mount_says_who_it_is_and_what_its_driver_has() {
    let (fake, _client, mount) = mount().await;
    assert_eq!(
        mount.id().to_string(),
        format!("indi:127.0.0.1:{}:telescope:Scope", fake.addr.port())
    );
    let info = mount.info();
    assert_eq!(info.kind, DeviceKind::Mount);
    assert_eq!(info.name, "Scope");
    assert_eq!(info.driver.as_deref(), Some("Telescope Simulator 1.0"));
    assert!(mount.is_connected());
    assert!(mount.get_status().await.unwrap().connected);

    let capabilities = Mount::capabilities(&mount);
    assert!(capabilities.can_slew && capabilities.can_sync);
    assert!(capabilities.can_park && capabilities.can_unpark);
    assert!(capabilities.can_track && capabilities.can_move_axis);
    assert!(capabilities.can_pulse_guide);
    assert!(capabilities.can_set_site && capabilities.can_set_time);
    assert!(!capabilities.can_slew_alt_az && !capabilities.can_find_home);
    assert!(capabilities.can_set_tracking_rate);
    assert_eq!(
        capabilities.tracking_rates,
        [
            TrackingRate::Sidereal,
            TrackingRate::Lunar,
            TrackingRate::Solar
        ]
    );
    assert_eq!(capabilities.equatorial_system, Epoch::JNow);
}

#[tokio::test]
async fn what_the_driver_has_not_defined_the_mount_cannot_do() {
    let (fake, _client, mount) = mount_without(&[
        "TELESCOPE_PARK",
        "TELESCOPE_TRACK_MODE",
        "TELESCOPE_MOTION_NS",
        "TELESCOPE_MOTION_WE",
        "TELESCOPE_TIMED_GUIDE_NS",
        "TELESCOPE_PIER_SIDE",
        "GEOGRAPHIC_COORD",
        "TIME_UTC",
    ])
    .await;
    let capabilities = Mount::capabilities(&mount);
    assert!(capabilities.can_slew);
    assert!(!capabilities.can_park && !capabilities.can_unpark);
    assert!(!capabilities.can_move_axis && !capabilities.can_pulse_guide);
    assert!(!capabilities.can_set_site && !capabilities.can_set_time);
    assert!(!capabilities.can_set_tracking_rate && capabilities.tracking_rates.is_empty());

    for result in [
        mount.park().await,
        mount.unpark().await,
        mount.move_axis(MountAxis::Primary, 0.5).await,
        mount.stop_motion().await,
        mount
            .pulse_guide(GuideDirection::North, Duration::from_millis(100))
            .await,
        mount.set_tracking_rate(TrackingRate::Lunar).await,
        mount.set_utc(chrono::Utc::now()).await,
        mount
            .set_site(&SiteLocation::new(30.0, -97.0).unwrap())
            .await,
    ] {
        let error = result.expect_err("no such property");
        assert!(error.is_not_supported(), "{error}");
    }
    assert!(mount.side_of_pier().await.unwrap_err().is_not_supported());
    assert!(mount.get_site().await.unwrap_err().is_not_supported());
    assert!(mount.get_utc().await.unwrap_err().is_not_supported());
    assert!(mount.get_alt_az().await.unwrap_err().is_not_supported());
    // A mount that cannot park is not parked.
    assert!(!mount.is_parked().await.unwrap());
    // Nothing was sent for any of it.
    let sent: Vec<String> = fake
        .received()
        .into_iter()
        .filter(|element| {
            let (name, attributes) = describe(element);
            name.starts_with("new")
                && attributes.get("name").map(String::as_str) != Some("CONNECTION")
        })
        .collect();
    assert!(sent.is_empty(), "{sent:?}");
}

#[tokio::test]
async fn a_j2000_target_is_sent_in_the_equinox_of_date_after_asking_to_track() {
    let (fake, _client, mount) = mount().await;
    fake.on_new(
        SCOPE,
        "EQUATORIAL_EOD_COORD",
        &position("Busy", 6.5, -20.0, ""),
    );
    let target = j2000(6.0, 20.0);
    let of_date = target.to_epoch(Epoch::JNow, chrono::Utc::now());
    mount.slew_to_coordinates(&target).await.unwrap();

    let sent = requests(&fake, "EQUATORIAL_EOD_COORD", 1).await;
    let (ra, dec) = (number(&sent[0], "RA"), number(&sent[0], "DEC"));
    assert!((ra - of_date.ra.as_hours()).abs() < 1e-6, "{ra}");
    assert!((dec - of_date.dec.as_degrees()).abs() < 1e-6, "{dec}");
    // Not the J2000 numbers: a quarter of a century of precession is
    // minutes of right ascension.
    assert!((ra - 6.0).abs() > 0.01, "{ra}");
    assert!(ra > 6.0, "right ascension grows with the years here: {ra}");

    // Asked to track afterwards, and before the coordinates were written.
    let mode = requests(&fake, "ON_COORD_SET", 1).await;
    assert_eq!(switch(&mode[0], "TRACK"), "On");
    assert_eq!(switch(&mode[0], "SLEW"), "Off");
    assert_eq!(switch(&mode[0], "SYNC"), "Off");
    let received = fake.received();
    let at = |wanted: &str| {
        received
            .iter()
            .position(|element| {
                let (name, attributes) = describe(element);
                name.starts_with("new")
                    && attributes.get("name").map(String::as_str) == Some(wanted)
            })
            .unwrap()
    };
    assert!(at("ON_COORD_SET") < at("EQUATORIAL_EOD_COORD"));

    // What the mount reports is labelled as of date too.
    let now = mount.get_coordinates().await.unwrap();
    assert_eq!(now.epoch, Epoch::JNow);
    assert!((now.ra.as_hours() - 6.5).abs() < 1e-9);
    assert!((now.dec.as_degrees() + 20.0).abs() < 1e-9);
}

#[tokio::test]
async fn slewing_follows_the_state_of_the_coordinates_and_a_failure_is_told_once() {
    let (fake, client, mount) = mount().await;
    assert!(!mount.is_slewing().await.unwrap());

    fake.on_new(
        SCOPE,
        "EQUATORIAL_EOD_COORD",
        &position("Busy", 6.5, -20.0, ""),
    );
    mount.slew_to_coordinates(&j2000(6.0, 20.0)).await.unwrap();
    assert!(mount.is_slewing().await.unwrap());
    assert_eq!(
        mount.get_mount_status().await.unwrap().slew_state,
        SlewState::Slewing
    );

    fake.send(&position("Ok", 6.02, 20.0, ""));
    coordinates_are(&client, PropertyState::Ok).await;
    assert!(!mount.is_slewing().await.unwrap());
    assert_eq!(
        mount.get_mount_status().await.unwrap().slew_state,
        SlewState::Idle
    );

    // The next one fails on the way.
    mount.slew_to_coordinates(&j2000(7.0, 20.0)).await.unwrap();
    assert!(mount.is_slewing().await.unwrap());
    fake.send(&position("Alert", 6.4, 20.0, "Slew limit reached"));
    coordinates_are(&client, PropertyState::Alert).await;
    let error = mount.is_slewing().await.expect_err("the slew failed");
    assert!(error.to_string().contains("Slew limit reached"), "{error}");
    assert!(!mount.is_slewing().await.unwrap());
    assert!(!mount.is_slewing().await.unwrap());
}

#[tokio::test]
async fn coordinates_the_driver_refuses_are_an_error_from_the_slew_itself() {
    let (fake, _client, mount) = mount().await;
    fake.on_new(
        SCOPE,
        "EQUATORIAL_EOD_COORD",
        &position("Alert", 6.5, -20.0, "Target is below the horizon"),
    );
    let error = mount
        .slew_to_coordinates(&j2000(6.0, -80.0))
        .await
        .expect_err("refused");
    assert!(
        error.to_string().contains("Target is below the horizon"),
        "{error}"
    );
    // It was told there and then, so it is not told again as a failed slew.
    assert!(!mount.is_slewing().await.unwrap());
}

#[tokio::test]
async fn an_aborted_slew_that_ends_in_alert_is_not_a_failure() {
    let (fake, client, mount) = mount().await;
    fake.on_new(
        SCOPE,
        "EQUATORIAL_EOD_COORD",
        &position("Busy", 6.5, -20.0, ""),
    );
    mount.slew_to_coordinates(&j2000(6.0, 20.0)).await.unwrap();
    mount.abort_slew().await.unwrap();
    let abort = requests(&fake, "TELESCOPE_ABORT_MOTION", 1).await;
    assert_eq!(switch(&abort[0], "ABORT"), "On");

    fake.send(&position("Alert", 6.3, 0.0, "Slew aborted"));
    coordinates_are(&client, PropertyState::Alert).await;
    assert!(!mount.is_slewing().await.unwrap());
}

#[tokio::test]
async fn a_sync_says_sync_and_puts_the_mount_back_to_slewing() {
    let (fake, _client, mount) = mount().await;
    let target = j2000(6.0, 20.0);
    let of_date = target.to_epoch(Epoch::JNow, chrono::Utc::now());
    // The mount is where it was told it is.
    fake.on_new(
        SCOPE,
        "EQUATORIAL_EOD_COORD",
        &position("Ok", of_date.ra.as_hours(), of_date.dec.as_degrees(), ""),
    );
    mount.sync_to_coordinates(&target).await.unwrap();

    let modes = requests(&fake, "ON_COORD_SET", 2).await;
    assert_eq!(switch(&modes[0], "SYNC"), "On");
    assert_eq!(switch(&modes[0], "TRACK"), "Off");
    assert_eq!(switch(&modes[1], "TRACK"), "On");
    assert_eq!(switch(&modes[1], "SYNC"), "Off");
    let sent = requests(&fake, "EQUATORIAL_EOD_COORD", 1).await;
    assert!((number(&sent[0], "RA") - of_date.ra.as_hours()).abs() < 1e-6);
    // A sync is not a slew: nothing to wait for and nothing to fail later.
    assert!(!mount.is_slewing().await.unwrap());
}

#[tokio::test]
async fn a_slew_while_parked_is_refused_and_sends_nothing() {
    let (fake, client, mount) = mount().await;
    fake.send(
        r#"<setSwitchVector device="Scope" name="TELESCOPE_PARK" state="Ok"><oneSwitch name="PARK">On</oneSwitch><oneSwitch name="UNPARK">Off</oneSwitch></setSwitchVector>"#,
    );
    client
        .wait_for(SCOPE, "TELESCOPE_PARK", Duration::from_secs(2), |p| {
            p.is_on("PARK")
        })
        .await
        .unwrap();
    assert!(mount.is_parked().await.unwrap());
    assert_eq!(
        mount.get_mount_status().await.unwrap().slew_state,
        SlewState::Parked
    );

    let error = mount
        .slew_to_coordinates(&j2000(6.0, 20.0))
        .await
        .expect_err("parked");
    assert!(matches!(error, ScopinatorError::Parked), "{error}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(fake.received_new(SCOPE, "EQUATORIAL_EOD_COORD").is_empty());
    assert!(fake.received_new(SCOPE, "ON_COORD_SET").is_empty());

    // On its way to the park position it is not parked yet.
    fake.send(
        r#"<setSwitchVector device="Scope" name="TELESCOPE_PARK" state="Busy"><oneSwitch name="PARK">On</oneSwitch><oneSwitch name="UNPARK">Off</oneSwitch></setSwitchVector>"#,
    );
    client
        .wait_for(SCOPE, "TELESCOPE_PARK", Duration::from_secs(2), |p| {
            p.state == PropertyState::Busy
        })
        .await
        .unwrap();
    assert!(!mount.is_parked().await.unwrap());

    mount.unpark().await.unwrap();
    mount.park().await.unwrap();
    let park = requests(&fake, "TELESCOPE_PARK", 2).await;
    assert_eq!(
        (switch(&park[0], "UNPARK"), switch(&park[0], "PARK")),
        ("On".into(), "Off".into())
    );
    assert_eq!(
        (switch(&park[1], "PARK"), switch(&park[1], "UNPARK")),
        ("On".into(), "Off".into())
    );
}

#[tokio::test]
async fn a_positive_speed_is_east_and_north_at_the_nearest_named_rate() {
    let (fake, _client, mount) = mount().await;

    // Half of the fastest of four rates: the second.
    mount.move_axis(MountAxis::Primary, 0.5).await.unwrap();
    let rate = requests(&fake, "TELESCOPE_SLEW_RATE", 1).await;
    assert_eq!(switch(&rate[0], "2x"), "On");
    for other in ["1x", "3x", "4x"] {
        assert_eq!(switch(&rate[0], other), "Off");
    }
    let we = requests(&fake, "TELESCOPE_MOTION_WE", 1).await;
    assert_eq!(switch(&we[0], "MOTION_EAST"), "On");
    assert_eq!(switch(&we[0], "MOTION_WEST"), "Off");

    mount.move_axis(MountAxis::Primary, -0.5).await.unwrap();
    let we = requests(&fake, "TELESCOPE_MOTION_WE", 2).await;
    assert_eq!(switch(&we[1], "MOTION_WEST"), "On");
    assert_eq!(switch(&we[1], "MOTION_EAST"), "Off");

    mount.move_axis(MountAxis::Primary, 0.0).await.unwrap();
    let we = requests(&fake, "TELESCOPE_MOTION_WE", 3).await;
    assert_eq!(switch(&we[2], "MOTION_WEST"), "Off");
    assert_eq!(switch(&we[2], "MOTION_EAST"), "Off");

    mount.move_axis(MountAxis::Secondary, 1.0).await.unwrap();
    let ns = requests(&fake, "TELESCOPE_MOTION_NS", 1).await;
    assert_eq!(switch(&ns[0], "MOTION_NORTH"), "On");
    assert_eq!(switch(&ns[0], "MOTION_SOUTH"), "Off");
    mount.move_axis(MountAxis::Secondary, -1.0).await.unwrap();
    let ns = requests(&fake, "TELESCOPE_MOTION_NS", 2).await;
    assert_eq!(switch(&ns[1], "MOTION_SOUTH"), "On");
    assert_eq!(switch(&ns[1], "MOTION_NORTH"), "Off");

    mount.stop_motion().await.unwrap();
    let we = requests(&fake, "TELESCOPE_MOTION_WE", 4).await;
    let ns = requests(&fake, "TELESCOPE_MOTION_NS", 3).await;
    for (request, name) in [
        (&we[3], "MOTION_WEST"),
        (&we[3], "MOTION_EAST"),
        (&ns[2], "MOTION_NORTH"),
        (&ns[2], "MOTION_SOUTH"),
    ] {
        assert_eq!(switch(request, name), "Off");
    }

    let error = mount
        .move_axis(MountAxis::Primary, 1.5)
        .await
        .expect_err("too fast");
    assert!(matches!(error, ScopinatorError::InvalidArgument(_)));
}

#[tokio::test]
async fn a_west_longitude_goes_out_as_degrees_east_and_comes_back_west() {
    let (fake, client, mount) = mount().await;
    fake.on_new(
        SCOPE,
        "GEOGRAPHIC_COORD",
        r#"<setNumberVector device="Scope" name="GEOGRAPHIC_COORD" state="Ok"><oneNumber name="LAT">30.25</oneNumber><oneNumber name="LONG">262.5</oneNumber><oneNumber name="ELEV">120</oneNumber></setNumberVector>"#,
    );
    mount
        .set_site(&SiteLocation::new(30.25, -97.5).unwrap())
        .await
        .unwrap();
    let sent = requests(&fake, "GEOGRAPHIC_COORD", 1).await;
    assert_eq!(number(&sent[0], "LAT"), 30.25);
    assert_eq!(number(&sent[0], "LONG"), 262.5);
    // No elevation was given: the mount's own goes back to it.
    assert_eq!(number(&sent[0], "ELEV"), 120.0);

    client
        .wait_for(SCOPE, "GEOGRAPHIC_COORD", Duration::from_secs(2), |p| {
            p.number("LONG") == Some(262.5)
        })
        .await
        .unwrap();
    let site = mount.get_site().await.unwrap();
    assert_eq!(site.latitude_deg(), 30.25);
    assert_eq!(site.longitude_deg(), -97.5);
    assert_eq!(site.elevation_m(), Some(120.0));
}

#[tokio::test]
async fn tracking_guiding_the_clock_and_the_pier_side() {
    let (fake, client, mount) = mount().await;

    assert!(!mount.is_tracking().await.unwrap());
    mount.set_tracking(true).await.unwrap();
    let track = requests(&fake, "TELESCOPE_TRACK_STATE", 1).await;
    assert_eq!(switch(&track[0], "TRACK_ON"), "On");
    assert_eq!(switch(&track[0], "TRACK_OFF"), "Off");
    fake.send(
        r#"<setSwitchVector device="Scope" name="TELESCOPE_TRACK_STATE" state="Ok"><oneSwitch name="TRACK_ON">On</oneSwitch><oneSwitch name="TRACK_OFF">Off</oneSwitch></setSwitchVector>"#,
    );
    client
        .wait_for(
            SCOPE,
            "TELESCOPE_TRACK_STATE",
            Duration::from_secs(2),
            |p| p.is_on("TRACK_ON"),
        )
        .await
        .unwrap();
    assert!(mount.is_tracking().await.unwrap());
    let status = mount.get_mount_status().await.unwrap();
    assert_eq!(status.slew_state, SlewState::Tracking);
    assert_eq!(status.tracking_rate, Some(TrackingRate::Sidereal));

    mount.set_tracking_rate(TrackingRate::Lunar).await.unwrap();
    let mode = requests(&fake, "TELESCOPE_TRACK_MODE", 1).await;
    assert_eq!(switch(&mode[0], "TRACK_LUNAR"), "On");
    assert_eq!(switch(&mode[0], "TRACK_SIDEREAL"), "Off");
    assert!(
        mount
            .set_tracking_rate(TrackingRate::King)
            .await
            .unwrap_err()
            .is_not_supported()
    );

    mount
        .pulse_guide(GuideDirection::East, Duration::from_millis(750))
        .await
        .unwrap();
    let guide = requests(&fake, "TELESCOPE_TIMED_GUIDE_WE", 1).await;
    assert_eq!(number(&guide[0], "TIMED_GUIDE_E"), 750.0);
    assert_eq!(number(&guide[0], "TIMED_GUIDE_W"), 0.0);
    mount
        .pulse_guide(GuideDirection::South, Duration::from_millis(200))
        .await
        .unwrap();
    let guide = requests(&fake, "TELESCOPE_TIMED_GUIDE_NS", 1).await;
    assert_eq!(number(&guide[0], "TIMED_GUIDE_S"), 200.0);
    assert_eq!(number(&guide[0], "TIMED_GUIDE_N"), 0.0);

    use chrono::TimeZone;
    assert_eq!(
        mount.get_utc().await.unwrap(),
        chrono::Utc.with_ymd_and_hms(2026, 11, 27, 5, 6, 7).unwrap()
    );
    mount
        .set_utc(
            chrono::Utc
                .with_ymd_and_hms(2026, 12, 3, 18, 30, 0)
                .unwrap(),
        )
        .await
        .unwrap();
    let clock = requests(&fake, "TIME_UTC", 1).await;
    assert_eq!(
        member(&clock[0], "oneText", "UTC").as_deref(),
        Some("2026-12-03T18:30:00")
    );
    // The mount's offset from UTC is sent back as it was.
    assert_eq!(
        member(&clock[0], "oneText", "OFFSET").as_deref(),
        Some("-6")
    );

    assert_eq!(mount.side_of_pier().await.unwrap(), PierSide::East);
}

#[tokio::test]
async fn a_mount_whose_driver_is_not_connected_says_so() {
    let fake = FakeIndi::start().await;
    define_telescope(&fake, &["EQUATORIAL_EOD_COORD", "TELESCOPE_PARK"]);
    let client = Arc::new(
        IndiClient::connect(fake.addr, IndiClientConfig::default())
            .await
            .expect("connect"),
    );
    client
        .wait_for(SCOPE, "CONNECTION", Duration::from_secs(2), |_| true)
        .await
        .unwrap();
    let mount = IndiMount::new(
        IndiDevice::new(Arc::clone(&client), SCOPE),
        &DeviceId::new("indi:test"),
    );
    assert!(!mount.is_connected());
    for error in [
        mount.get_coordinates().await.map(|_| ()).unwrap_err(),
        mount.is_slewing().await.map(|_| ()).unwrap_err(),
        mount
            .slew_to_coordinates(&j2000(6.0, 20.0))
            .await
            .unwrap_err(),
        mount.park().await.unwrap_err(),
    ] {
        assert!(matches!(error, ScopinatorError::NotConnected), "{error}");
    }
}
