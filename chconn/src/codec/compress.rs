//! ClickHouse compressed frames: a 16-byte CityHash128 v1.0.2 checksum, a
//! method byte, the `u32` LE compressed size (counting the 9 header bytes from
//! the method byte on), the `u32` LE decompressed size, then the payload.

use bytes::{Buf, BytesMut};

use super::cityhash::cityhash128;
use super::stream::{StreamDecoder, grow};
use crate::error::DecodeError;

/// How Data blocks travel: as they are, or in compressed frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Compression {
    /// Blocks are sent and received as they are.
    #[default]
    None,
    /// LZ4 frames both ways. Needs the `lz4` feature.
    #[cfg(feature = "lz4")]
    Lz4,
    /// ZSTD frames both ways; `level` is the level of the blocks this client
    /// sends (ClickHouse's default is 1). Needs the `zstd` feature.
    #[cfg(feature = "zstd")]
    Zstd { level: i32 },
}

const CHECKSUM: usize = 16;
/// Method byte and both sizes.
const COMPRESS_HEADER: usize = 9;
/// Bytes needed to know a frame's length.
const HEADER: usize = CHECKSUM + COMPRESS_HEADER;

const METHOD_NONE: u8 = 0x02;
const METHOD_LZ4: u8 = 0x82;
const METHOD_ZSTD: u8 = 0x90;

/// Largest decompressed payload of one frame.
const MAX_DECOMPRESSED: usize = 256 * 1024 * 1024;
/// Largest compressed size (from the method byte on): LZ4's worst case for
/// [`MAX_DECOMPRESSED`], plus the header.
const MAX_COMPRESSED: usize = MAX_DECOMPRESSED + MAX_DECOMPRESSED / 255 + 16 + COMPRESS_HEADER;

/// Uncompressed bytes per frame sent (the server accepts any split).
const FRAME_DATA: usize = 1 << 20;

/// Buffers kept between blocks sent compressed, so that sending one neither
/// allocates nor zero-fills a compressor's worst-case output again.
#[derive(Default)]
pub(crate) struct FrameScratch {
    /// The block before framing.
    pub body: Vec<u8>,
    /// Compressor output.
    pub out: Vec<u8>,
}

/// Appends `data` as frames of at most 1 MiB each, compressed with `c`;
/// `out` is scratch space.
pub(crate) fn put_frames(w: &mut Vec<u8>, data: &[u8], c: Compression, out: &mut Vec<u8>) {
    for chunk in data.chunks(FRAME_DATA) {
        put_frame(w, chunk, c, out);
    }
}

/// Grows `out` to at least `n` bytes; zero-fills only what is new.
#[cfg(any(feature = "lz4", feature = "zstd"))]
fn at_least(out: &mut Vec<u8>, n: usize) -> &mut [u8] {
    if out.len() < n {
        out.resize(n, 0);
    }
    &mut out[..n]
}

/// Appends `data` as one frame; `out` is scratch space.
pub(crate) fn put_frame(w: &mut Vec<u8>, data: &[u8], c: Compression, out: &mut Vec<u8>) {
    #[cfg(not(any(feature = "lz4", feature = "zstd")))]
    let _ = out;
    let start = w.len();
    w.resize(start + HEADER, 0);
    let method = match c {
        Compression::None => {
            w.extend_from_slice(data);
            METHOD_NONE
        }
        #[cfg(feature = "lz4")]
        Compression::Lz4 => {
            let buf = at_least(out, lz4_flex::block::get_maximum_output_size(data.len()));
            let n = lz4_flex::block::compress_into(data, buf)
                .expect("the output holds LZ4's worst case");
            w.extend_from_slice(&buf[..n]);
            METHOD_LZ4
        }
        #[cfg(feature = "zstd")]
        Compression::Zstd { level } => {
            let buf = at_least(out, zstd::compress_bound(data.len()));
            let n = zstd::bulk::compress_to_buffer(data, buf, level)
                .expect("the output holds ZSTD's worst case");
            w.extend_from_slice(&buf[..n]);
            METHOD_ZSTD
        }
    };
    let compressed = (w.len() - start - CHECKSUM) as u32;
    let f = &mut w[start..];
    f[CHECKSUM] = method;
    f[CHECKSUM + 1..CHECKSUM + 5].copy_from_slice(&compressed.to_le_bytes());
    f[CHECKSUM + 5..HEADER].copy_from_slice(&(data.len() as u32).to_le_bytes());
    let (lo, hi) = cityhash128(&f[CHECKSUM..]);
    f[..8].copy_from_slice(&lo.to_le_bytes());
    f[8..CHECKSUM].copy_from_slice(&hi.to_le_bytes());
}

/// Moves the frame at the front of `raw`, decompressed, to the end of `out`.
/// `Ok(false)`: `raw` does not hold a whole frame yet (nothing changes). A
/// header that cannot be valid fails as soon as it is buffered.
pub(crate) fn take_frame(raw: &mut BytesMut, out: &mut BytesMut) -> Result<bool, DecodeError> {
    let Some(h) = raw.get(..HEADER) else {
        return Ok(false);
    };
    let method = h[CHECKSUM];
    let le32 = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().expect("4 bytes")) as usize;
    let (compressed, size) = (le32(CHECKSUM + 1), le32(CHECKSUM + 5));
    if compressed < COMPRESS_HEADER {
        return Err(DecodeError::Corrupt(format!(
            "invalid compressed frame size {compressed}"
        )));
    }
    if compressed > MAX_COMPRESSED {
        return Err(DecodeError::Limit {
            what: "compressed frame size",
            value: compressed as u64,
            max: MAX_COMPRESSED as u64,
        });
    }
    if size > MAX_DECOMPRESSED {
        return Err(DecodeError::Limit {
            what: "decompressed frame size",
            value: size as u64,
            max: MAX_DECOMPRESSED as u64,
        });
    }
    // Each LZ4 input byte yields at most 255 output bytes.
    // In u64: on a 32-bit target 255 × a large payload overflows usize.
    let payload_len = (compressed - COMPRESS_HEADER) as u64;
    let lz4_max = 255 * payload_len + 16;
    if method == METHOD_LZ4 && size as u64 > lz4_max {
        return Err(DecodeError::Corrupt(format!(
            "LZ4 frame claims {size} decompressed bytes, but {payload_len} compressed bytes \
             expand to at most {lz4_max}"
        )));
    }
    let Some(frame) = raw.get(..CHECKSUM + compressed) else {
        return Ok(false);
    };
    let (lo, hi) = cityhash128(&frame[CHECKSUM..]);
    let (want_lo, want_hi) = (
        u64::from_le_bytes(frame[..8].try_into().expect("8 bytes")),
        u64::from_le_bytes(frame[8..CHECKSUM].try_into().expect("8 bytes")),
    );
    if (lo, hi) != (want_lo, want_hi) {
        return Err(DecodeError::Corrupt(format!(
            "compressed frame checksum mismatch: frame says {want_lo:016x}:{want_hi:016x}, \
             data hashes to {lo:016x}:{hi:016x} (low:high)"
        )));
    }
    let payload = &frame[HEADER..];
    grow(out, size);
    let start = out.len();
    let got = match method {
        METHOD_NONE => {
            if payload.len() != size {
                return Err(DecodeError::Corrupt(format!(
                    "uncompressed frame holds {} bytes but claims {size}",
                    payload.len()
                )));
            }
            out.extend_from_slice(payload);
            Ok(size)
        }
        #[cfg(feature = "lz4")]
        METHOD_LZ4 => {
            out.resize(start + size, 0);
            lz4_flex::block::decompress_into(payload, &mut out[start..])
                .map_err(|e| format!("lz4: {e}"))
        }
        #[cfg(feature = "zstd")]
        METHOD_ZSTD => {
            out.resize(start + size, 0);
            zstd::bulk::decompress_to_buffer(payload, &mut out[start..])
                .map_err(|e| format!("zstd: {e}"))
        }
        #[cfg(not(feature = "lz4"))]
        METHOD_LZ4 => Err("the server sent an LZ4 frame; enable the `lz4` feature".into()),
        #[cfg(not(feature = "zstd"))]
        METHOD_ZSTD => Err("the server sent a ZSTD frame; enable the `zstd` feature".into()),
        m => Err(format!("unknown compression method 0x{m:02x}")),
    };
    let fail = |out: &mut BytesMut, m: String| {
        out.truncate(start);
        Err(DecodeError::Corrupt(m))
    };
    match got {
        Ok(n) if n == size => {}
        Ok(n) => {
            return fail(
                out,
                format!("frame decompressed to {n} bytes but claims {size}"),
            );
        }
        Err(m) => return fail(out, m),
    }
    raw.advance(CHECKSUM + compressed);
    Ok(true)
}

/// Moves whole frames from `raw` into `plain`, one at a time, while a decode
/// attempt on `plain` cannot succeed. `Ok(true)`: one can now, so make it;
/// `Ok(false)`: `raw` holds no whole frame for it yet.
///
/// The bytes after a block's last frame are the next packet's head, so no
/// frame is taken once the block may be complete: `plain`'s throttle is
/// bypassed (marked idle), and a block costs a decode attempt per frame at
/// most. Decoders that resume at the column they stopped on keep that
/// linear, except that one String or Array column spanning many frames is
/// still re-read from its start on each attempt (bounded by `plain`'s
/// 256 MiB pending cap).
pub(crate) fn inflate(raw: &mut BytesMut, plain: &mut StreamDecoder) -> Result<bool, DecodeError> {
    while plain.short() {
        if !take_frame(raw, plain.buffer_mut())? {
            return Ok(false);
        }
    }
    plain.mark_idle();
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::block::{BlockOpts, Partial, decode_block_any, decode_block_any_resume};
    use crate::codec::column::test_util::multi_block_clean;
    use crate::error::Error;

    fn methods() -> Vec<Compression> {
        vec![
            Compression::None,
            #[cfg(feature = "lz4")]
            Compression::Lz4,
            #[cfg(feature = "zstd")]
            Compression::Zstd { level: 1 },
            #[cfg(feature = "zstd")]
            Compression::Zstd { level: 9 },
        ]
    }

    /// Decompresses every whole frame of `stream`; what is left over too.
    fn take_all(stream: &[u8]) -> (Vec<u8>, Result<usize, Error>) {
        let mut raw = BytesMut::from(stream);
        let mut out = BytesMut::new();
        let mut frames = 0;
        loop {
            match take_frame(&mut raw, &mut out) {
                Ok(true) => frames += 1,
                Ok(false) => return (out.to_vec(), Ok(frames)),
                Err(e) => return (out.to_vec(), Err(e.into())),
            }
        }
    }

    fn data(n: usize) -> Vec<u8> {
        (0..n)
            .map(|i| (i * 7 % 251) as u8 ^ (i >> 12) as u8)
            .collect()
    }

    #[test]
    fn frame_roundtrip_lz4_zstd() {
        for c in methods() {
            for n in [0, 1, 100, FRAME_DATA, 3 * FRAME_DATA + 5] {
                let d = data(n);
                let mut w = Vec::new();
                put_frames(&mut w, &d, c, &mut Vec::new());
                let (out, frames) = take_all(&w);
                assert_eq!(out, d, "{c:?} {n}");
                assert_eq!(frames.unwrap(), n.div_ceil(FRAME_DATA), "{c:?} {n}");
            }
        }
    }

    #[test]
    fn frame_header_layout() {
        let mut w = Vec::new();
        put_frame(&mut w, &[7; 1000], Compression::None, &mut Vec::new());
        assert_eq!(w.len(), 1025);
        assert_eq!(w[16], METHOD_NONE);
        assert_eq!(w[17..21], 1009u32.to_le_bytes());
        assert_eq!(w[21..25], 1000u32.to_le_bytes());
        #[cfg(feature = "lz4")]
        {
            w.clear();
            put_frame(&mut w, &[7; 1000], Compression::Lz4, &mut Vec::new());
            assert_eq!(w[16], METHOD_LZ4);
            assert_eq!(w[17..21], (w.len() as u32 - 16).to_le_bytes());
        }
        #[cfg(feature = "zstd")]
        {
            w.clear();
            put_frame(
                &mut w,
                &[7; 1000],
                Compression::Zstd { level: 1 },
                &mut Vec::new(),
            );
            assert_eq!(w[16], METHOD_ZSTD);
        }
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Frames written by Go chconn.
    #[test]
    fn decodes_go_frames() {
        let none = unhex(
            "126b0a176bc8d25acfc3c1bdebd91ace02190000001000000068656c6c6f20636c69636b686f757365",
        );
        assert_eq!(take_all(&none).0, b"hello clickhouse");
        let mut w = Vec::new();
        put_frame(
            &mut w,
            b"hello clickhouse",
            Compression::None,
            &mut Vec::new(),
        );
        assert_eq!(w, none);
        #[cfg(feature = "lz4")]
        {
            let lz4 = unhex(concat!(
                "7e0a295b67ade6706c8c0e4c87a7089b8234000000e8030000ff0268656c6c6f20636c69636b",
                "686f757365201100ffffffb400c90300c903b06c6f20636c69636b686f75"
            ));
            // 1000 bytes of the phrase repeated.
            let want: Vec<u8> = b"hello clickhouse "
                .iter()
                .copied()
                .cycle()
                .take(1000)
                .collect();
            assert_eq!(take_all(&lz4).0, want);
        }
    }

    #[test]
    fn bad_checksum_is_corrupt() {
        for c in methods() {
            let mut w = Vec::new();
            put_frame(&mut w, &data(5000), c, &mut Vec::new());
            let last = w.len() - 1;
            w[last] ^= 1;
            let e = take_all(&w).1.unwrap_err();
            assert!(
                matches!(&e, Error::Corrupt(m) if m.contains("checksum")),
                "{c:?}: {e:?}"
            );
        }
    }

    /// A frame with a valid checksum over `method`, `sizes` and `payload`.
    fn frame(method: u8, compressed: u32, decompressed: u32, payload: &[u8]) -> Vec<u8> {
        let mut w = vec![0; CHECKSUM];
        w.push(method);
        w.extend_from_slice(&compressed.to_le_bytes());
        w.extend_from_slice(&decompressed.to_le_bytes());
        w.extend_from_slice(payload);
        let (lo, hi) = cityhash128(&w[CHECKSUM..]);
        w[..8].copy_from_slice(&lo.to_le_bytes());
        w[8..16].copy_from_slice(&hi.to_le_bytes());
        w
    }

    #[test]
    fn bad_method_or_sizes_are_corrupt() {
        let cases = [
            ("unknown compression method", frame(0x42, 12, 3, b"abc")),
            ("holds 3 bytes", frame(METHOD_NONE, 12, 4, b"abc")),
            (
                "invalid compressed frame size",
                frame(METHOD_NONE, 8, 0, b""),
            ),
            ("expand to at most", frame(METHOD_LZ4, 10, 300, b"\0")),
        ];
        for (want, f) in cases {
            let e = take_all(&f).1.unwrap_err();
            assert!(
                matches!(&e, Error::Corrupt(m) if m.contains(want)),
                "{want}: {e:?}"
            );
        }
        #[cfg(feature = "lz4")]
        for (payload, want) in [
            (&b"\xff\xff\xff"[..], "lz4"),
            (b"\x10a", "decompressed to 1 bytes but claims 16"),
        ] {
            let f = frame(METHOD_LZ4, 9 + payload.len() as u32, 16, payload);
            let e = take_all(&f).1.unwrap_err();
            assert!(matches!(&e, Error::Corrupt(m) if m.contains(want)), "{e:?}");
        }
        #[cfg(feature = "zstd")]
        {
            let e = take_all(&frame(METHOD_ZSTD, 12, 3, b"abc")).1.unwrap_err();
            assert!(
                matches!(&e, Error::Corrupt(m) if m.contains("zstd")),
                "{e:?}"
            );
            // Decompresses to more than the header says.
            let z = zstd::bulk::compress(&[1; 100], 1).unwrap();
            let f = frame(METHOD_ZSTD, 9 + z.len() as u32, 99, &z);
            let e = take_all(&f).1.unwrap_err();
            assert!(
                matches!(&e, Error::Corrupt(m) if m.contains("zstd")),
                "{e:?}"
            );
        }
    }

    #[test]
    fn frame_claims_huge_size_is_limit() {
        // Only the header is buffered: the claim fails before any payload arrives.
        let f = frame(METHOD_NONE, u32::MAX, 16, b"");
        let e = take_all(&f[..HEADER]).1.unwrap_err();
        assert!(
            matches!(e, Error::Limit { what: "compressed frame size", value, .. } if value == u64::from(u32::MAX)),
            "{e:?}"
        );
        let f = frame(METHOD_LZ4, 1 << 20, (MAX_DECOMPRESSED + 1) as u32, b"");
        let e = take_all(&f[..HEADER]).1.unwrap_err();
        assert!(
            matches!(e, Error::Limit { what: "decompressed frame size", value, max }
                if value == MAX_DECOMPRESSED as u64 + 1 && max == MAX_DECOMPRESSED as u64),
            "{e:?}"
        );
    }

    #[test]
    fn partial_frame_waits_and_changes_nothing() {
        let mut w = Vec::new();
        put_frame(&mut w, &data(300), Compression::None, &mut Vec::new());
        let mut raw = BytesMut::from(&w[..w.len() - 1]);
        let mut out = BytesMut::from(&b"x"[..]);
        assert_eq!(take_frame(&mut raw, &mut out), Ok(false));
        assert_eq!(raw.len(), w.len() - 1);
        assert_eq!(&out[..], b"x");
    }

    const NATIVE: BlockOpts = BlockOpts {
        revision: 0,
        with_info: false,
    };

    /// Feeds `raw` in `chunk`-byte pieces the way a connection does (frames
    /// move to the decompressed stream only while a block decode needs more)
    /// and returns each block's row count and re-encoding.
    fn decode_framed(stream: &[u8], chunk: usize) -> Vec<(usize, Vec<u8>)> {
        let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
        let mut raw = BytesMut::new();
        let mut plain = StreamDecoder::new();
        let mut out = Vec::new();
        for piece in stream.chunks(chunk) {
            raw.extend_from_slice(piece);
            loop {
                let rows = plain
                    .try_decode(|r| {
                        decode_block_any_resume(r, NATIVE, &mut cols, &mut schema, &mut partial)
                    })
                    .unwrap();
                if let Some(rows) = rows {
                    let mut enc = Vec::new();
                    crate::codec::block::encode_block(
                        &mut enc,
                        NATIVE,
                        schema.as_ref().unwrap(),
                        &cols,
                    );
                    out.push((rows, enc));
                    continue;
                }
                if inflate(&mut raw, &mut plain).unwrap() {
                    continue;
                }
                plain.mark_idle();
                if !plain.should_retry() {
                    break;
                }
            }
        }
        assert!(raw.is_empty(), "frames left");
        assert!(plain.buffer_mut().is_empty(), "decompressed bytes left");
        out
    }

    /// The bytes after a framed block are the next packet's head, not a
    /// frame: they stay untouched however the stream arrives.
    #[test]
    fn inflate_stops_at_the_block_end() {
        let native = multi_block_clean();
        let mut r = crate::codec::reader::Reader::new(&native);
        let (mut cols, mut schema) = (Vec::new(), None);
        decode_block_any(&mut r, NATIVE, &mut cols, &mut schema).unwrap();
        let first = &native[..r.position()];
        let next_head = [0x05u8; 40];
        for c in methods() {
            for frame_data in [1, 7, 100] {
                let mut stream = Vec::new();
                for piece in first.chunks(frame_data) {
                    put_frame(&mut stream, piece, c, &mut Vec::new());
                }
                let framed = stream.len();
                stream.extend_from_slice(&next_head);
                for chunk in [1, 13, stream.len()] {
                    let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
                    let mut raw = BytesMut::new();
                    let mut plain = StreamDecoder::new();
                    let mut blocks = 0;
                    for piece in stream.chunks(chunk) {
                        raw.extend_from_slice(piece);
                        if blocks == 1 {
                            continue;
                        }
                        loop {
                            let rows = plain
                                .try_decode(|r| {
                                    decode_block_any_resume(
                                        r,
                                        NATIVE,
                                        &mut cols,
                                        &mut schema,
                                        &mut partial,
                                    )
                                })
                                .unwrap();
                            if rows.is_some() {
                                blocks += 1;
                                break;
                            }
                            if !inflate(&mut raw, &mut plain).unwrap() {
                                break;
                            }
                        }
                    }
                    assert_eq!(blocks, 1, "{c:?} {frame_data} {chunk}");
                    assert_eq!(
                        raw.len(),
                        stream.len() - framed,
                        "{c:?} {frame_data} {chunk}"
                    );
                }
            }
        }
    }

    /// Bytes a decode of a 4 MiB, 128-column block framed 4 KiB a frame
    /// could read over all its attempts: what each attempt finds buffered
    /// past where it starts, decoding as drain and exec do ([`discard`]).
    ///
    /// [`discard`]: crate::client::conn::discard
    fn framed_block_work() -> (usize, usize) {
        use crate::codec::block::ColumnHeader;
        use crate::codec::column::{Column, Num};
        use crate::codec::types::ChType;
        const COLS: usize = 128;
        const ROWS: u64 = 4096;
        let mut nums: Vec<Num<u64>> = (0..COLS)
            .map(|c| {
                let mut n = Num::new();
                for i in 0..ROWS {
                    n.push(i * c as u64);
                }
                n
            })
            .collect();
        let headers: Vec<ColumnHeader> = (0..COLS)
            .map(|c| ColumnHeader {
                name: format!("c{c}"),
                type_name: "UInt64".into(),
                ty: ChType::UInt64,
            })
            .collect();
        let set: Vec<&mut dyn Column> = nums.iter_mut().map(|n| n as &mut dyn Column).collect();
        let mut native = Vec::new();
        crate::codec::block::encode_block(&mut native, NATIVE, &headers, &set);
        let mut stream = Vec::new();
        for piece in native.chunks(4096) {
            put_frame(&mut stream, piece, Compression::None, &mut Vec::new());
        }
        let mut partial = None;
        let mut raw = BytesMut::new();
        let mut plain = StreamDecoder::new();
        let mut work = 0;
        for piece in stream.chunks(64 << 10) {
            raw.extend_from_slice(piece);
            loop {
                let start = partial.as_ref().map_or(0, Partial::pos);
                let rows = plain
                    .try_decode(|r| {
                        work += r.remaining() - start;
                        crate::client::conn::discard(r, NATIVE, &mut partial)
                    })
                    .unwrap();
                if rows.is_some() {
                    assert!(raw.is_empty());
                    return (work, native.len());
                }
                if !inflate(&mut raw, &mut plain).unwrap() {
                    break;
                }
            }
        }
        panic!("block not decoded");
    }

    /// Without resumption the same stream reads about 64 times the block.
    #[test]
    fn discarded_framed_block_is_linear() {
        let (work, size) = framed_block_work();
        assert!(
            work <= 3 * size,
            "{work} bytes over attempts for a {size}-byte block"
        );
    }

    #[test]
    fn compressed_stream_byte_by_byte() {
        let native = multi_block_clean();
        let (mut cols, mut schema) = (Vec::new(), None);
        let mut whole = Vec::new();
        let mut r = crate::codec::reader::Reader::new(&native);
        while r.remaining() > 0 {
            let rows = decode_block_any(&mut r, NATIVE, &mut cols, &mut schema).unwrap();
            let mut enc = Vec::new();
            crate::codec::block::encode_block(&mut enc, NATIVE, schema.as_ref().unwrap(), &cols);
            whole.push((rows, enc));
        }
        assert_eq!(whole.len(), 3);
        for c in methods() {
            // Small frames: a block spans several, and one frame holds the end
            // of one block and the start of the next.
            for frame_data in [7, 100, native.len()] {
                let mut stream = Vec::new();
                for piece in native.chunks(frame_data) {
                    put_frame(&mut stream, piece, c, &mut Vec::new());
                }
                assert_eq!(
                    decode_framed(&stream, stream.len()),
                    whole,
                    "{c:?} {frame_data}"
                );
                assert_eq!(
                    decode_framed(&stream, 1),
                    whole,
                    "{c:?} {frame_data} bytewise"
                );
                assert_eq!(
                    decode_framed(&stream, 13),
                    whole,
                    "{c:?} {frame_data} by 13"
                );
            }
        }
    }
}
