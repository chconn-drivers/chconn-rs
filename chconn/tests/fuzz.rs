//! The fuzz targets' checks on fixed inputs, on stable Rust without
//! cargo-fuzz: the committed seeds and every Native fixture, decoded in one
//! piece and fed to the stream decoder in several chunkings.

use chconn::__fuzz::{
    count_blocks, decode_block_bytes, decode_compressed_fragmented, decode_packet,
    decode_shared_value, decode_stream_fragmented, native_as_tcp,
};

const BLOCK_SEEDS: &[&[u8]] = &[
    include_bytes!("../fuzz/corpus/block_decode/lowcard_nullable_fixedstring0"),
    include_bytes!("../fuzz/corpus/block_decode/tuple"),
    include_bytes!("../fuzz/corpus/block_decode/map"),
    include_bytes!("../fuzz/corpus/block_decode/nothing"),
    include_bytes!("../fuzz/corpus/block_decode/wide_numbers"),
    include_bytes!("../fuzz/corpus/block_decode/variant"),
    include_bytes!("../fuzz/corpus/block_decode/dynamic_v1_shared"),
    include_bytes!("../fuzz/corpus/block_decode/dynamic_v2_shared"),
    include_bytes!("../fuzz/corpus/block_decode/json"),
    include_bytes!("../fuzz/corpus/block_decode/sparse"),
    include_bytes!("../fuzz/corpus/block_decode/replicated"),
];
const STREAM_SEEDS: &[&[u8]] = &[
    include_bytes!("../fuzz/corpus/stream_fragmented/lowcard_nullable_fixedstring0"),
    include_bytes!("../fuzz/corpus/stream_fragmented/sparse"),
    include_bytes!("../fuzz/corpus/stream_fragmented/replicated"),
];

const COMPRESSED_SEEDS: &[&[u8]] = &[
    include_bytes!("../fuzz/corpus/compressed_block/lz4_lowcard_nullable_fixedstring0"),
    include_bytes!("../fuzz/corpus/compressed_block/zstd_lowcard_nullable_fixedstring0"),
    include_bytes!("../fuzz/corpus/compressed_block/none_lowcard_nullable_fixedstring0"),
];

const PACKET_SEEDS: &[&[u8]] = &[
    include_bytes!("../fuzz/corpus/packet_decode/hello"),
    include_bytes!("../fuzz/corpus/packet_decode/exception_nested"),
    include_bytes!("../fuzz/corpus/packet_decode/progress"),
    include_bytes!("../fuzz/corpus/packet_decode/profile_info"),
    include_bytes!("../fuzz/corpus/packet_decode/table_columns"),
    include_bytes!("../fuzz/corpus/packet_decode/data_block"),
];

/// Valid shared values.
const SHARED_SEEDS: &[&[u8]] = &[
    include_bytes!("../fuzz/corpus/shared_value/array_nullable_int64"),
    include_bytes!("../fuzz/corpus/shared_value/map_string_uint8"),
    include_bytes!("../fuzz/corpus/shared_value/named_tuple"),
    include_bytes!("../fuzz/corpus/shared_value/lowcard_nullable_string"),
    include_bytes!("../fuzz/corpus/shared_value/variant"),
    include_bytes!("../fuzz/corpus/shared_value/dynamic_int64"),
    include_bytes!("../fuzz/corpus/shared_value/array_nullable_fixedstring"),
    include_bytes!("../fuzz/corpus/shared_value/json"),
];

/// The packet each seed holds, in `PACKET_SEEDS` order.
const PACKET_KINDS: &[&str] = &[
    "Hello",
    "Exception",
    "Progress",
    "ProfileInfo",
    "TableColumns",
    "Data",
];

/// Chunk descriptor sets for `decode_stream_fragmented`: none (the default
/// 128-byte chunks), single bytes, single bytes with idle marks, and mixed.
const CHUNKINGS: &[&[u8]] = &[&[], &[0x00], &[0x01], &[0x00, 0x07, 0x41, 0xff]];

fn fixtures() -> Vec<Vec<u8>> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/native");
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "native"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty());
    paths
        .into_iter()
        .map(|p| std::fs::read(p).unwrap())
        .collect()
}

#[test]
fn block_decode_seeds() {
    for seed in BLOCK_SEEDS {
        decode_block_bytes(seed, false);
        decode_block_bytes(seed, true);
    }
}

#[test]
fn stream_fragmented_seeds() {
    for seed in STREAM_SEEDS {
        decode_stream_fragmented(seed);
    }
}

#[test]
fn compressed_block_seeds() {
    for seed in COMPRESSED_SEEDS {
        decode_compressed_fragmented(seed);
    }
}

/// Every seed at every revision the target covers, framed or not, and cut
/// short at every length: a decode ends in a value or an error, never a panic.
#[test]
fn packet_decode_seeds() {
    for (seed, kind) in PACKET_SEEDS.iter().zip(PACKET_KINDS) {
        assert_eq!(seed[0], 64, "seeds are at revision 54464");
        assert_eq!(decode_packet(seed).as_deref(), Some(*kind));
        let body = &seed[2..];
        for rev in 0..=u8::MAX {
            for flags in [0u8, 1] {
                for end in 0..=body.len() {
                    let mut input = vec![rev, flags];
                    input.extend_from_slice(&body[..end]);
                    let _ = decode_packet(&input);
                }
            }
        }
    }
}

#[test]
fn fixtures_decode_and_fragment_alike() {
    for native in fixtures() {
        decode_block_bytes(&native, false);
        for chunks in CHUNKINGS {
            let mut input = vec![chunks.len() as u8];
            input.extend_from_slice(chunks);
            input.extend_from_slice(&native);
            decode_stream_fragmented(&input);
            // Framed by the target with each method, 1, 64 and 256 bytes a frame.
            for (mode, f) in [(2u8, 0u8), (2, 63), (3, 255)] {
                let mut input = vec![chunks.len() as u8 | mode << 5];
                input.extend_from_slice(chunks);
                input.push(f);
                input.extend_from_slice(&native);
                decode_compressed_fragmented(&input);
            }
        }
    }
}

/// The fixtures as the TCP protocol frames them at the client's revision,
/// with the `String` layout of 54492.
#[test]
fn fixtures_over_tcp_fragment_alike() {
    let mut malformed = 0;
    for native in fixtures() {
        let Some(blocks) = count_blocks(&native, false) else {
            malformed += 1;
            continue;
        };
        assert!(blocks > 0);
        let tcp = native_as_tcp(&native);
        assert_eq!(count_blocks(&tcp, true), Some(blocks));
        for chunks in CHUNKINGS {
            let mut input = vec![chunks.len() as u8 | 0x10];
            input.extend_from_slice(chunks);
            input.extend_from_slice(&tcp);
            decode_stream_fragmented(&input);
        }
    }
    // lc_all_null.go and multi_block, which an old writer left malformed.
    assert_eq!(malformed, 2);
}

/// Blocks without columns, first and after a data block, stay without.
#[test]
fn blocks_without_columns_over_tcp() {
    let block = b"\x01\x01\x01n\x05UInt8\x07";
    let native = [b"\0\0".as_slice(), block, b"\x80\0\0", block].concat();
    let tcp = native_as_tcp(&native);
    assert_eq!(count_blocks(&tcp, true), Some(4));
    assert_eq!(tcp.windows(5).filter(|w| w == b"UInt8").count(), 2);
}

/// Every seed decodes, and cut short at every length it is an error, never
/// a panic.
#[test]
fn shared_value_seeds() {
    for seed in SHARED_SEEDS {
        assert!(decode_shared_value(seed), "{seed:?}");
        for end in 0..seed.len() {
            assert!(!decode_shared_value(&seed[..end]), "{:?}", &seed[..end]);
        }
    }
}
