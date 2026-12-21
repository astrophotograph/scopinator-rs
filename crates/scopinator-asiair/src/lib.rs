//! The ZWO ASIAIR's own network protocol.
//!
//! An ASIAIR (a standalone Mini, Plus or Pro, or a camera with one built in)
//! is driven by its phone app over four TCP services, and this crate speaks
//! to the same ones:
//!
//! | Port | Verification | What it serves |
//! |---:|---|---|
//! | 4700 | RSA challenge | main camera, focuser, filter wheel, plate solving, settings |
//! | 4400 | none | mount and guiding |
//! | 4800 | none | the main camera's images |
//! | 4500 | none | the guide camera's image stream |
//!
//! The two control services (4700, 4400) carry one JSON object per line, and
//! the image services answer with an 80-byte header and a payload: the wire
//! family the Seestar uses, whose shared pieces are in the `scopinator-zwo` crate.
//! The method names, the events and the device model are the ASIAIR's own.
//!
//! What is known about the protocol comes from
//! <https://github.com/cpius/air-control> (MIT), which documents it from the
//! app and from one rig (firmware 43.97).

pub mod camera;
pub mod connection;
pub mod error;
pub mod event;
pub mod focuser;
pub mod mount;

pub use error::{AirErrorCode, AsiairError};
/// The key the main service is verified with: each user supplies their own.
pub use scopinator_zwo::key::InteropKey;
