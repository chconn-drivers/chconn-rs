#![no_main]

use libfuzzer_sys::fuzz_target;

// Arbitrary bytes as a Native file and as TCP Data blocks: decoding must
// return, never panic.
fuzz_target!(|data: &[u8]| {
    chconn::__fuzz::decode_block_bytes(data, false);
    chconn::__fuzz::decode_block_bytes(data, true);
});
