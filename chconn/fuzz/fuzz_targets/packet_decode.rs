#![no_main]

use libfuzzer_sys::fuzz_target;

// A server packet at any revision, and the block after it, must decode or
// fail cleanly, never panic.
fuzz_target!(|data: &[u8]| {
    chconn::__fuzz::decode_packet(data);
});
