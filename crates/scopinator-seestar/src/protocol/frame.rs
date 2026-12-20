//! The 80-byte header that precedes every reply on the image sockets (4800,
//! 4804) and the file socket (4801). It is shared with other ZWO devices and
//! lives in [`scopinator_zwo::frame`]; everything in it is re-exported here.

pub use scopinator_zwo::frame::*;
