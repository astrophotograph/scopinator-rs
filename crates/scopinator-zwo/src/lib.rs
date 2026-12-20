//! Wire-level pieces shared by ZWO devices.
//!
//! A Seestar and an ASIAIR speak the same family of protocols: JSON objects,
//! one per line, on their control sockets, and an 80-byte header before every
//! reply on their image sockets. This crate holds what both need and nothing
//! that belongs to one of them: no method names, no firmware rules, no
//! device model.
//!
//! - [`frame`]: the 80-byte image-socket header.
//! - [`json_rpc`]: telling replies from events, and reading their fields.
//! - [`key`]: the interoperability key, and signing a device's challenge with it.
//! - [`registry`]: matching replies to the requests that are waiting for them.
//! - [`reconnect`]: backoff between reconnection attempts, and stopping.
//! - [`stall`]: turning a connection that has gone quiet into an I/O error.

pub mod frame;
pub mod json_rpc;
pub mod key;
pub mod reconnect;
pub mod registry;
pub mod stall;
