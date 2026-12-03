#![no_main]

use libfuzzer_sys::fuzz_target;
use scopinator_seestar::rpc1::{Session, Side};

// A line from a telescope on an encrypted connection: anything that is not
// a record of this session, sealed with its keys, is refused. Nothing the
// fuzzer makes up can be one, so nothing may open.
fuzz_target!(|data: &[u8]| {
    let Ok(line) = std::str::from_utf8(data) else {
        return;
    };
    let secret: [u8; 48] = std::array::from_fn(|index| index as u8);
    let (_, mut opener) = Session::from_secret(&secret, Side::Client).split();
    assert!(opener.open(line).is_err());
    let prefixed = format!("rpc1:{line}");
    assert!(opener.open(&prefixed).is_err());
});
