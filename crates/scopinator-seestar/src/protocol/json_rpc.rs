//! Ports and ids of the Seestar control protocol. The line framing itself
//! (telling replies from events, [`MAX_LINE_BYTES`]) is shared with other ZWO
//! devices and lives in [`scopinator_zwo::json_rpc`]; it is re-exported here.

pub use scopinator_zwo::json_rpc::*;

/// Default control port.
pub const CONTROL_PORT: u16 = 4700;

/// Default imaging port.
pub const IMAGING_PORT: u16 = 4800;

/// Control port of the wide camera's own imager process on two-camera
/// models. It has the same methods and its own verification gate.
pub const WIDE_CONTROL_PORT: u16 = 4702;

/// Image port of the wide camera on two-camera models.
pub const WIDE_IMAGING_PORT: u16 = 4804;

/// Default discovery port (UDP).
pub const DISCOVERY_PORT: u16 = 4720;

/// Starting ID for command correlation (high offset to avoid collision
/// with hardcoded IDs like 21/23 used on the imaging port).
pub const INITIAL_COMMAND_ID: u64 = 100_000;
