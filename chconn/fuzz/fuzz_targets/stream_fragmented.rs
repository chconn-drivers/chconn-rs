#![no_main]

use libfuzzer_sys::fuzz_target;

// Blocks fed through the stream decoder in input-chosen chunks, with idle
// marks, must decode exactly as the payload does in one piece.
fuzz_target!(|data: &[u8]| {
    chconn::__fuzz::decode_stream_fragmented(data);
});
