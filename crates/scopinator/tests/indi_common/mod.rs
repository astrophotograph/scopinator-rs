//! Scripted INDI devices for the backend and event tests.
#![allow(dead_code)]

use crate::common::FakeIndi;

/// `DRIVER_INTERFACE` bits.
pub const TELESCOPE: u32 = 1;
pub const CCD: u32 = 2;
pub const FOCUSER: u32 = 8;
pub const FILTER: u32 = 16;

pub fn connection_is(device: &str, connected: bool) -> String {
    let (on, off) = if connected {
        ("On", "Off")
    } else {
        ("Off", "On")
    };
    format!(
        r#"<setSwitchVector device="{device}" name="CONNECTION" state="Ok"><oneSwitch name="CONNECT">{on}</oneSwitch><oneSwitch name="DISCONNECT">{off}</oneSwitch></setSwitchVector>"#
    )
}

/// What every driver defines, and a server that lets it connect.
fn driver(fake: &FakeIndi, device: &str, interfaces: u32) {
    fake.define(&format!(
        r#"<defSwitchVector device="{device}" name="CONNECTION" state="Idle" perm="rw" rule="OneOfMany"><defSwitch name="CONNECT">Off</defSwitch><defSwitch name="DISCONNECT">On</defSwitch></defSwitchVector>"#
    ))
    .define(&format!(
        r#"<defTextVector device="{device}" name="DRIVER_INFO" state="Idle" perm="ro"><defText name="DRIVER_NAME">{device}</defText><defText name="DRIVER_VERSION">1.0</defText><defText name="DRIVER_INTERFACE">{interfaces}</defText></defTextVector>"#
    ))
    .on_new(device, "CONNECTION", &connection_is(device, true));
}

fn telescope_properties(fake: &FakeIndi, device: &str) {
    fake.define(&format!(
        r#"<defNumberVector device="{device}" name="EQUATORIAL_EOD_COORD" state="Idle" perm="rw"><defNumber name="RA" format="%g" min="0" max="24" step="0">6.5</defNumber><defNumber name="DEC" format="%g" min="-90" max="90" step="0">20</defNumber></defNumberVector>"#
    ))
    .define(&format!(
        r#"<defSwitchVector device="{device}" name="TELESCOPE_PARK" state="Idle" perm="rw" rule="OneOfMany"><defSwitch name="PARK">Off</defSwitch><defSwitch name="UNPARK">On</defSwitch></defSwitchVector>"#
    ))
    .define(&format!(
        r#"<defSwitchVector device="{device}" name="TELESCOPE_TRACK_STATE" state="Idle" perm="rw" rule="OneOfMany"><defSwitch name="TRACK_ON">Off</defSwitch><defSwitch name="TRACK_OFF">On</defSwitch></defSwitchVector>"#
    ));
}

fn camera_properties(fake: &FakeIndi, device: &str) {
    fake.define(&format!(
        r#"<defNumberVector device="{device}" name="CCD_EXPOSURE" state="Idle" perm="rw"><defNumber name="CCD_EXPOSURE_VALUE" format="%g" min="0.01" max="3600" step="1">1</defNumber></defNumberVector>"#
    ))
    .define(&format!(
        r#"<defBLOBVector device="{device}" name="CCD1" state="Idle" perm="ro"><defBLOB name="CCD1" label="Image"/></defBLOBVector>"#
    ));
}

fn wheel_properties(fake: &FakeIndi, device: &str) {
    fake.define(&format!(
        r#"<defNumberVector device="{device}" name="FILTER_SLOT" state="Ok" perm="rw"><defNumber name="FILTER_SLOT_VALUE" format="%g" min="1" max="3" step="1">1</defNumber></defNumberVector>"#
    ))
    .define(&format!(
        r#"<defTextVector device="{device}" name="FILTER_NAME" state="Idle" perm="rw"><defText name="FILTER_SLOT_NAME_1">Red</defText><defText name="FILTER_SLOT_NAME_2">Green</defText><defText name="FILTER_SLOT_NAME_3">Blue</defText></defTextVector>"#
    ));
}

pub fn telescope(fake: &FakeIndi, device: &str) {
    driver(fake, device, TELESCOPE);
    telescope_properties(fake, device);
}

pub fn camera(fake: &FakeIndi, device: &str) {
    driver(fake, device, CCD);
    camera_properties(fake, device);
}

/// A camera with a filter wheel built in.
pub fn camera_with_wheel(fake: &FakeIndi, device: &str) {
    driver(fake, device, CCD | FILTER);
    camera_properties(fake, device);
    wheel_properties(fake, device);
}

pub fn focuser(fake: &FakeIndi, device: &str) {
    driver(fake, device, FOCUSER);
    fake.define(&format!(
        r#"<defNumberVector device="{device}" name="ABS_FOCUS_POSITION" state="Ok" perm="rw"><defNumber name="FOCUS_ABSOLUTE_POSITION" format="%g" min="0" max="100000" step="1">5000</defNumber></defNumberVector>"#
    ));
}

pub fn wheel(fake: &FakeIndi, device: &str) {
    driver(fake, device, FILTER);
    wheel_properties(fake, device);
}

/// A driver for something this library has no device for.
pub fn weather(fake: &FakeIndi, device: &str) {
    driver(fake, device, 1 << 7);
}

/// A telescope, two cameras, a focuser and a filter wheel.
pub fn observatory(fake: &FakeIndi) {
    telescope(fake, "Scope");
    camera(fake, "Main Cam");
    camera(fake, "Guide Cam");
    focuser(fake, "Focuser");
    wheel(fake, "Wheel");
    weather(fake, "Weather");
}
