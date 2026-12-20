//! The connections to an ASIAIR's services.

pub mod control;

pub use control::{ControlConfig, ControlConnection, Keepalive, LinkState};
