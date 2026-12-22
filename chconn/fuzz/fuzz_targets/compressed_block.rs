#![no_main]

use libfuzzer_sys::fuzz_target;

// Compressed frames fed in input-chosen chunks must decompress and decode as
// they do in one piece, and corrupt frames must fail cleanly.
fuzz_target!(|data: &[u8]| {
    chconn::__fuzz::decode_compressed_fragmented(data);
});
