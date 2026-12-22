#![no_main]

use libfuzzer_sys::fuzz_target;

// Arbitrary bytes as one shared value of a Dynamic or JSON column (a binary
// type, then a value of it): decoding must return, never panic.
fuzz_target!(|data: &[u8]| {
    chconn::__fuzz::decode_shared_value(data);
});
