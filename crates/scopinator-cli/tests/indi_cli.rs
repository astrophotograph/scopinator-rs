//! The `scopinator` binary against a fake INDI server.

#[path = "../../scopinator-indi/tests/common/mod.rs"]
mod common;

use std::process::Output;

use common::{FakeIndi, member};

/// A server with one telescope: connected when asked, at 6.5 h, +20
/// degrees, not parked, with a site and a clock.
async fn mount_server() -> FakeIndi {
    let fake = FakeIndi::start().await;
    fake.define(r#"<defSwitchVector device="Scope" name="CONNECTION" state="Idle" perm="rw" rule="OneOfMany"><defSwitch name="CONNECT">Off</defSwitch><defSwitch name="DISCONNECT">On</defSwitch></defSwitchVector>"#)
        .define(r#"<defTextVector device="Scope" name="DRIVER_INFO" state="Idle" perm="ro"><defText name="DRIVER_NAME">Fake Scope</defText><defText name="DRIVER_VERSION">1.0</defText><defText name="DRIVER_INTERFACE">1</defText></defTextVector>"#)
        .define(r#"<defNumberVector device="Scope" name="EQUATORIAL_EOD_COORD" state="Ok" perm="rw"><defNumber name="RA" format="%g" min="0" max="24" step="0">6.5</defNumber><defNumber name="DEC" format="%g" min="-90" max="90" step="0">20</defNumber></defNumberVector>"#)
        .define(r#"<defSwitchVector device="Scope" name="ON_COORD_SET" state="Idle" perm="rw" rule="OneOfMany"><defSwitch name="TRACK">On</defSwitch><defSwitch name="SLEW">Off</defSwitch><defSwitch name="SYNC">Off</defSwitch></defSwitchVector>"#)
        .define(r#"<defSwitchVector device="Scope" name="TELESCOPE_PARK" state="Ok" perm="rw" rule="OneOfMany"><defSwitch name="PARK">Off</defSwitch><defSwitch name="UNPARK">On</defSwitch></defSwitchVector>"#)
        .define(r#"<defSwitchVector device="Scope" name="TELESCOPE_TRACK_STATE" state="Ok" perm="rw" rule="OneOfMany"><defSwitch name="TRACK_ON">On</defSwitch><defSwitch name="TRACK_OFF">Off</defSwitch></defSwitchVector>"#)
        .define(r#"<defNumberVector device="Scope" name="GEOGRAPHIC_COORD" state="Ok" perm="rw"><defNumber name="LAT" format="%g" min="-90" max="90" step="0">41.88</defNumber><defNumber name="LONG" format="%g" min="0" max="360" step="0">272.37</defNumber><defNumber name="ELEV" format="%g" min="-200" max="10000" step="0">180</defNumber></defNumberVector>"#)
        .define(r#"<defTextVector device="Scope" name="TIME_UTC" state="Ok" perm="rw"><defText name="UTC">2026-11-15T17:18:54</defText><defText name="OFFSET">-6</defText></defTextVector>"#)
        .on_new(
            "Scope",
            "CONNECTION",
            r#"<setSwitchVector device="Scope" name="CONNECTION" state="Ok"><oneSwitch name="CONNECT">On</oneSwitch><oneSwitch name="DISCONNECT">Off</oneSwitch></setSwitchVector>"#,
        );
    fake
}

/// Run the binary with `args`, with `SCOPINATOR_BACKEND` unset.
async fn scopinator(args: &[&str]) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_scopinator"))
        .args(args)
        .env_remove("SCOPINATOR_BACKEND")
        .env_remove("SEESTAR_INTEROP_PEM")
        .output()
        .await
        .expect("run scopinator")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn url(fake: &FakeIndi) -> String {
    format!("indi://{}", fake.addr)
}

#[tokio::test(flavor = "multi_thread")]
async fn status_describes_an_indi_mount() {
    let fake = mount_server().await;
    let output = scopinator(&["status", "--host", &url(&fake)]).await;
    let text = stdout(&output);
    assert!(output.status.success(), "{text}\n{}", stderr(&output));
    assert!(text.contains("(indi)"), "{text}");
    assert!(text.contains("Mount:      Scope"), "{text}");
    assert!(text.contains("Driver:   Fake Scope 1.0"), "{text}");
    assert!(text.contains("State:    tracking"), "{text}");
    // Where it points, as the mount gives it (of date) and in J2000.
    assert!(text.contains("Position: RA 6h 30m"), "{text}");
    // A longitude of 272.37 east is 87.63 west.
    assert!(text.contains("Site:     41.8800, -87.6300"), "{text}");
    assert!(text.contains("Clock:    2026-11-15 17:18:54 UTC"), "{text}");
    // Looking does not disconnect the mount for other clients.
    let connection = fake.received_new("Scope", "CONNECTION");
    assert_eq!(connection.len(), 1, "{connection:?}");
    assert_eq!(
        member(&connection[0], "oneSwitch", "CONNECT").as_deref(),
        Some("On")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_backend_option_and_port_work_like_the_url() {
    let fake = mount_server().await;
    let port = fake.addr.port().to_string();
    let output = scopinator(&[
        "--backend",
        "indi",
        "--port",
        &port,
        "status",
        "--host",
        "127.0.0.1",
    ])
    .await;
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("Mount:      Scope"));
}

#[tokio::test(flavor = "multi_thread")]
async fn goto_sends_the_target_and_reports_arrival() {
    let fake = mount_server().await;
    // The mount "arrives" at once: it answers that it is there.
    fake.on_new(
        "Scope",
        "EQUATORIAL_EOD_COORD",
        r#"<setNumberVector device="Scope" name="EQUATORIAL_EOD_COORD" state="Ok"><oneNumber name="RA">5.5</oneNumber><oneNumber name="DEC">-5.4</oneNumber></setNumberVector>"#,
    );
    let output = scopinator(&[
        "goto",
        "--host",
        &url(&fake),
        "--ra",
        "5.5",
        "--dec=-5.4",
        "--jnow",
    ])
    .await;
    let text = stdout(&output);
    assert!(output.status.success(), "{text}\n{}", stderr(&output));
    assert!(text.contains("Slewing to"), "{text}");
    assert!(text.contains("Arrived at RA 5h 30m"), "{text}");

    let slew = &fake.received_new("Scope", "EQUATORIAL_EOD_COORD")[0];
    // Given as of date, and INDI works in that: sent as they are.
    let number = |name: &str| -> f64 { member(slew, "oneNumber", name).unwrap().parse().unwrap() };
    assert!((number("RA") - 5.5).abs() < 1e-9);
    assert!((number("DEC") + 5.4).abs() < 1e-9);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_is_not_there_is_said_so() {
    let output = scopinator(&["status", "--host", "indi://127.0.0.1:1"]).await;
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(
        text.contains("could not connect to the INDI server at 127.0.0.1:1"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backend_option_that_contradicts_the_address_is_refused() {
    let output = scopinator(&[
        "--backend",
        "seestar",
        "status",
        "--host",
        "indi://127.0.0.1:1",
    ])
    .await;
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(text.contains("indi") && text.contains("seestar"), "{text}");
    assert!(!text.contains("could not connect"), "{text}");

    // And `raw` is a Seestar's.
    let output = scopinator(&["raw", "--host", "indi://127.0.0.1:1", "get_device_state"]).await;
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("no INDI form"),
        "{}",
        stderr(&output)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_help_names_the_indi_address() {
    for args in [&["--help"][..], &["status", "--help"], &["goto", "--help"]] {
        let output = scopinator(args).await;
        assert!(output.status.success());
        assert!(stdout(&output).contains("indi://"), "{args:?}");
    }
}
