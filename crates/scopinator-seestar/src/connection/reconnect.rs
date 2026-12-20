//! Backoff between reconnection attempts. It is shared with other ZWO
//! devices and lives in [`scopinator_zwo::reconnect`].

pub use scopinator_zwo::reconnect::{DEFAULT_JITTER, ReconnectPolicy};
pub(crate) use scopinator_zwo::reconnect::{stopped, unless_stopped};
