//! The connections to an ASIAIR's services.

pub mod control;
pub mod image;

pub use control::{ControlConfig, ControlConnection, Keepalive, LinkState};
pub use image::{AirFile, AirFrame, ImageConfig, ImageConnection};
