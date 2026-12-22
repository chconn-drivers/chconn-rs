//! Entry points for the fuzz targets in `chconn/fuzz`. Not a public API.

use crate::codec::block::{
    BlockOpts, ColumnHeader, Partial, decode_block_any, decode_block_any_resume, encode_block,
};
use bytes::BytesMut;

use crate::codec::cityhash::cityhash128;
use crate::codec::column::{AnyColumn, Column, ColumnSet, decode_shared};
use crate::codec::compress::{Compression, inflate, put_frame, take_frame};
use crate::codec::reader::Reader;
use crate::codec::stream::StreamDecoder;
use crate::error::{DecodeError, Error};
use crate::protocol::{CLIENT_REVISION, ServerPacket, decode_packet_head};

fn opts(with_info: bool) -> BlockOpts {
    BlockOpts {
        revision: if with_info { CLIENT_REVISION } else { 0 },
        with_info,
    }
}

/// A decoded block as rows plus its re-encoding.
type Decoded = (usize, Vec<u8>);

fn snapshot(
    o: BlockOpts,
    rows: usize,
    schema: &Option<Vec<ColumnHeader>>,
    cols: &dyn ColumnSet,
) -> Decoded {
    let mut out = Vec::new();
    if let Some(s) = schema {
        encode_block(&mut out, o, s, cols);
    }
    (rows, out)
}

/// The blocks a Native file decodes to, re-encoded as the TCP protocol at
/// [`CLIENT_REVISION`] frames them (in its `String` layout), for the
/// targets that take `with_info`. Panics unless all of `native` decodes.
pub fn native_as_tcp(native: &[u8]) -> Vec<u8> {
    let (blocks, end) = one_shot(native, opts(false));
    assert!(matches!(end, End::Complete), "{end:?}");
    let mut out = Vec::new();
    let mut r = Reader::new(native);
    let (mut cols, mut schema) = (Vec::new(), None);
    for _ in &blocks {
        let no_columns = matches!(Reader::new(&native[r.position()..]).uvarint(), Ok(0));
        decode_block_any(&mut r, opts(false), &mut cols, &mut schema).unwrap();
        if no_columns {
            // It leaves the schema as it was.
            encode_block(&mut out, opts(true), &[], &Vec::<AnyColumn>::new());
        } else {
            encode_block(&mut out, opts(true), schema.as_ref().unwrap(), &cols);
        }
    }
    out
}

/// Decodes blocks from `data` until it is used up or a decode fails,
/// re-encoding each decoded block. Must never panic.
pub fn decode_block_bytes(data: &[u8], with_info: bool) {
    one_shot(data, opts(with_info));
}

/// How many blocks `data` holds, when all of it decodes.
pub fn count_blocks(data: &[u8], with_info: bool) -> Option<usize> {
    match one_shot(data, opts(with_info)) {
        (blocks, End::Complete) => Some(blocks.len()),
        _ => None,
    }
}

#[derive(Debug)]
enum End {
    Complete,
    Truncated,
    Failed(String),
}

fn one_shot(payload: &[u8], o: BlockOpts) -> (Vec<Decoded>, End) {
    let mut r = Reader::new(payload);
    let (mut cols, mut schema) = (Vec::new(), None);
    let mut blocks = Vec::new();
    while r.remaining() > 0 {
        match decode_block_any(&mut r, o, &mut cols, &mut schema) {
            Ok(rows) => blocks.push(snapshot(o, rows, &schema, &cols)),
            Err(DecodeError::NeedMore(_)) => return (blocks, End::Truncated),
            Err(e) => return (blocks, End::Failed(Error::from(e).to_string())),
        }
    }
    (blocks, End::Complete)
}

fn drain(
    d: &mut StreamDecoder,
    o: BlockOpts,
    cols: &mut Vec<AnyColumn>,
    schema: &mut Option<Vec<ColumnHeader>>,
    partial: &mut Option<Partial>,
    blocks: &mut Vec<Decoded>,
) -> Result<(), Error> {
    while let Some(rows) = d.try_decode(|r| decode_block_any_resume(r, o, cols, schema, partial))? {
        blocks.push(snapshot(o, rows, schema, cols));
    }
    // As a connection does: the finished columns leave the buffer.
    if let Some(p) = partial.as_mut() {
        d.commit(p.commit());
    }
    Ok(())
}

/// Input layout: byte 0 = `n` (low 4 bits) and `with_info` (bit 4); the next
/// `n` bytes are chunk descriptors, used in turn: length `(b >> 1) + 1`, then
/// `mark_idle` when `b & 1`. The rest is the payload. Feeding the payload
/// through a `StreamDecoder` in those chunks must give the same blocks and the
/// same outcome as decoding it in one piece. Panics on a difference.
pub fn decode_stream_fragmented(data: &[u8]) {
    let Some((&head, rest)) = data.split_first() else {
        return;
    };
    let o = opts(head & 0x10 != 0);
    let (chunks, payload) = rest.split_at(usize::from(head & 0x0f).min(rest.len()));
    let (want, want_end) = one_shot(payload, o);

    let mut d = StreamDecoder::new();
    let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
    let mut got = Vec::new();
    let mut res = Ok(());
    let mut off = 0;
    for &b in chunks.iter().chain(std::iter::once(&0xfe)).cycle() {
        if off == payload.len() || res.is_err() {
            break;
        }
        let len = (usize::from(b >> 1) + 1).min(payload.len() - off);
        d.buffer_mut().extend_from_slice(&payload[off..off + len]);
        off += len;
        if b & 1 != 0 {
            d.mark_idle();
        }
        res = drain(&mut d, o, &mut cols, &mut schema, &mut partial, &mut got);
    }
    if res.is_ok() {
        d.mark_idle();
        res = drain(&mut d, o, &mut cols, &mut schema, &mut partial, &mut got);
    }

    assert_eq!(got, want, "blocks differ ({want_end:?}, {res:?})");
    // Bytes of a block cut short may have left the buffer with its
    // finished columns; the block is still open.
    let pending = d.buffer_mut().len() + usize::from(partial.is_some());
    match (&want_end, &res) {
        (End::Complete, Ok(())) if pending == 0 => {}
        (End::Truncated, Ok(())) if pending > 0 => {}
        (End::Truncated, Err(Error::Limit { .. })) => {}
        (End::Failed(m), Err(e)) if *m == e.to_string() => {}
        _ => panic!("one-shot ended {want_end:?}, stream {res:?} with {pending} pending"),
    }
}

/// The compression the target frames a payload with, by mode.
fn method(mode: u8) -> Compression {
    match mode {
        #[cfg(feature = "lz4")]
        2 => Compression::Lz4,
        #[cfg(feature = "zstd")]
        3 => Compression::Zstd { level: 1 },
        _ => Compression::None,
    }
}

/// Rewrites the checksum of every whole frame of `raw` to match its bytes.
fn fix_checksums(raw: &mut [u8]) {
    let mut off = 0;
    while let Some(h) = raw.get(off..off + 25) {
        let compressed = u32::from_le_bytes(h[17..21].try_into().unwrap()) as usize;
        let Some(end) = (off + 16).checked_add(compressed) else {
            return;
        };
        if compressed < 9 || end > raw.len() {
            return;
        }
        let (lo, hi) = cityhash128(&raw[off + 16..end]);
        raw[off..off + 8].copy_from_slice(&lo.to_le_bytes());
        raw[off + 8..off + 16].copy_from_slice(&hi.to_le_bytes());
        off = end;
    }
}

/// Input layout: byte 0 = `n` (low 4 bits), `with_info` (bit 4) and `mode`
/// (bits 5–6); the next `n` bytes are chunk descriptors, as for
/// [`decode_stream_fragmented`]. Mode 0: the rest is a stream of frames;
/// mode 1: the same, with every whole frame's checksum made valid; modes 2
/// and 3: one more byte `f`, then a Native payload the target frames, `f + 1`
/// bytes a frame, with LZ4 and ZSTD (no compression without the feature).
///
/// The frames are fed in those chunks the way a connection reads a framed
/// block (frames are decompressed only while a block decode needs more). The
/// blocks must be a prefix of those decoded from all frames decompressed in
/// one piece, an error must be one that decoding met, and a clean stream must
/// decode whole. Panics on a difference.
pub fn decode_compressed_fragmented(data: &[u8]) {
    let Some((&head, rest)) = data.split_first() else {
        return;
    };
    let o = opts(head & 0x10 != 0);
    let mode = (head >> 5) & 0x03;
    let (chunks, rest) = rest.split_at(usize::from(head & 0x0f).min(rest.len()));
    let mut raw = match mode {
        0 | 1 => rest.to_vec(),
        _ => {
            let Some((&f, payload)) = rest.split_first() else {
                return;
            };
            let mut w = Vec::new();
            for piece in payload.chunks(usize::from(f) + 1) {
                put_frame(&mut w, piece, method(mode), &mut Vec::new());
            }
            w
        }
    };
    if mode == 1 {
        fix_checksums(&mut raw);
    }

    // All whole frames at once, then the blocks they hold.
    let mut all = BytesMut::from(&raw[..]);
    let mut plain_all = BytesMut::new();
    let frames_end = loop {
        match take_frame(&mut all, &mut plain_all) {
            Ok(true) => {}
            Ok(false) => break Ok(all.len()),
            Err(e) => break Err(Error::from(e).to_string()),
        }
    };
    let (want, want_end) = one_shot(&plain_all, o);

    let mut buf = BytesMut::new();
    let mut plain = StreamDecoder::new();
    let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
    let mut got = Vec::new();
    let mut res: Result<(), Error> = Ok(());
    let mut off = 0;
    for &b in chunks.iter().chain(std::iter::once(&0xfe)).cycle() {
        if off == raw.len() || res.is_err() {
            break;
        }
        let len = (usize::from(b >> 1) + 1).min(raw.len() - off);
        buf.extend_from_slice(&raw[off..off + len]);
        off += len;
        res = (|| loop {
            let block = plain.try_decode(|r| {
                decode_block_any_resume(r, o, &mut cols, &mut schema, &mut partial)
            })?;
            if let Some(rows) = block {
                got.push(snapshot(o, rows, &schema, &cols));
                continue;
            }
            if let Some(p) = partial.as_mut() {
                plain.commit(p.commit());
            }
            if !inflate(&mut buf, &mut plain)? {
                return Ok(());
            }
        })();
    }

    assert!(
        got.len() <= want.len() && got[..] == want[..got.len()],
        "blocks differ ({want_end:?}, {res:?})"
    );
    match &res {
        Ok(()) => {
            let clean = frames_end == Ok(0) && matches!(want_end, End::Complete);
            if clean {
                assert_eq!(got.len(), want.len(), "a clean stream decodes whole");
                assert!(buf.is_empty() && plain.buffer_mut().is_empty());
            }
        }
        Err(Error::Limit { .. }) => {}
        Err(e) => {
            let e = e.to_string();
            let met = frames_end.as_ref().err() == Some(&e)
                || matches!(&want_end, End::Failed(m) if *m == e);
            assert!(
                met,
                "stream failed with {e}; one-shot: frames {frames_end:?}, blocks {want_end:?}"
            );
        }
    }
}

/// Input layout: byte 0 = the negotiated revision, `54400 + b` up to
/// [`CLIENT_REVISION`], wrapping; byte 1,
/// bit 0 = `compressed`; the rest is one server packet and, after a `Data`
/// head (or, when `compressed`, a `Totals` or `Extremes` head: the packets
/// whose block a connection reads next), that block. The block bytes are
/// those left after inflating: the frame layer is fuzzed by `compressed_block`.
/// Returns the packet's name when its head decodes. Must never panic.
pub fn decode_packet(data: &[u8]) -> Option<String> {
    let [rev, flags, rest @ ..] = data else {
        return None;
    };
    let revision = 54400 + u64::from(*rev) % (CLIENT_REVISION - 54399);
    let compressed = flags & 1 != 0;
    let mut r = Reader::new(rest);
    let packet = decode_packet_head(&mut r, revision, compressed).ok()?;
    let name = format!("{packet:?}");
    let name = name
        .split(['(', ' '])
        .next()
        .unwrap_or_default()
        .to_string();
    if matches!(packet, ServerPacket::Data)
        || (compressed && matches!(packet, ServerPacket::Totals | ServerPacket::Extremes))
    {
        let o = BlockOpts {
            revision,
            with_info: true,
        };
        let _ = decode_block_any(&mut r, o, &mut Vec::new(), &mut None);
    }
    Some(name)
}

/// Decodes `data` as one shared value of a Dynamic or JSON column and, when
/// it decodes, writes its column back out. Returns whether it decoded. Must
/// never panic.
pub fn decode_shared_value(data: &[u8]) -> bool {
    let Ok((_, col)) = decode_shared(data) else {
        return false;
    };
    let mut w = Vec::new();
    col.write_prefix(&mut w);
    col.write(&mut w);
    true
}
