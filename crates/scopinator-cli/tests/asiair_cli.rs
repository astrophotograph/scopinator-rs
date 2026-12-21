//! The `scopinator` binary's handling of an ASIAIR address.
//!
//! An ASIAIR is reached on fixed ports and the fake one listens on ports
//! of its own choosing, so no command is run against it from here: the
//! backend's own tests (`crates/scopinator/tests/asiair_*.rs`) do that.

use std::process::{Command, Output};

/// Run the binary with `args`, with its environment options unset.
fn scopinator(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scopinator"))
        .args(args)
        .env_remove("SCOPINATOR_BACKEND")
        .env_remove("SEESTAR_INTEROP_PEM")
        .output()
        .expect("run scopinator")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn an_asiair_address_and_the_asiair_backend_parse() {
    let output = scopinator(&["status", "--host", "asiair://127.0.0.1", "--help"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("asiair://HOST"),
        "{}",
        stdout(&output)
    );

    let output = scopinator(&[
        "--backend",
        "asiair",
        "status",
        "--host",
        "127.0.0.1",
        "--help",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));

    let output = scopinator(&["--help"]);
    assert!(stdout(&output).contains("asiair"), "{}", stdout(&output));
}

#[test]
fn a_port_on_an_asiair_address_is_refused_before_anything_is_connected() {
    for args in [
        &["status", "--host", "asiair://127.0.0.1:4700"][..],
        &[
            "--backend",
            "asiair",
            "--port",
            "4700",
            "status",
            "--host",
            "127.0.0.1",
        ][..],
    ] {
        let output = scopinator(args);
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("fixed ports"),
            "{}",
            stderr(&output)
        );
        assert!(
            !stdout(&output).contains("Connecting"),
            "{}",
            stdout(&output)
        );
    }
}

#[test]
fn raw_has_no_asiair_form() {
    let output = scopinator(&["raw", "--host", "asiair://127.0.0.1", "get_device_state"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("no ASIAIR form"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn an_asiair_contradicted_by_the_backend_option_is_refused() {
    let output = scopinator(&[
        "--backend",
        "seestar",
        "status",
        "--host",
        "asiair://127.0.0.1",
    ]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("asiair"), "{}", stderr(&output));
}
