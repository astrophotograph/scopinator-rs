#![no_main]

use libfuzzer_sys::fuzz_target;
use scopinator_indi::protocol::parse::StreamParser;

// An INDI server's byte stream, cut into pieces at arbitrary places: the
// first byte says how large the pieces are. Whatever arrives, the parser
// gives messages or errors and keeps no more than its limit.
fuzz_target!(|data: &[u8]| {
    let Some((first, stream)) = data.split_first() else {
        return;
    };
    let piece = usize::from(*first) + 1;
    // A small limit, so that the fuzzer reaches the oversize path.
    let mut parser = StreamParser::with_max_element(4096);
    for chunk in stream.chunks(piece) {
        for message in parser.feed(chunk) {
            let _ = message;
        }
    }
    // Where the stream is cut makes no difference to what comes out of it,
    // unless an element is over the limit: that is an error either way, but
    // where the parser picks up again after it depends on how much of it had
    // arrived.
    let outcome = |parser: &mut StreamParser, bytes: &[u8]| -> Vec<String> {
        parser
            .feed(bytes)
            .into_iter()
            .map(|result| match result {
                Ok(message) => format!("{message:?}"),
                Err(error) => format!("error: {error}"),
            })
            .collect()
    };
    let too_large = |outcomes: &[String]| outcomes.iter().any(|o| o.contains("larger than"));
    let mut whole = StreamParser::with_max_element(4096);
    let at_once = outcome(&mut whole, stream);
    let mut again = StreamParser::with_max_element(4096);
    let mut in_pieces = Vec::new();
    for chunk in stream.chunks(piece) {
        in_pieces.extend(outcome(&mut again, chunk));
    }
    assert_eq!(too_large(&in_pieces), too_large(&at_once));
    if !too_large(&at_once) {
        assert_eq!(in_pieces, at_once);
    }
});
