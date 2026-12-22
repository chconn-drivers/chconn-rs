//! Turns arbitrarily fragmented input into decoded items without quadratic re-parsing.

use bytes::{Buf, BytesMut};

use super::reader::Reader;
use crate::error::{DecodeError, Error};

/// Largest undecodable prefix kept before giving up.
const MAX_PENDING: usize = 256 * 1024 * 1024;

/// A buffer grown past this is freed by [`StreamDecoder::shrink`].
pub(crate) const SHRINK_ABOVE: usize = 4 * 1024 * 1024;

/// Makes room in `buf` for `additional` more bytes. `BytesMut::reserve`
/// grows an allocation that still holds the consumed bytes in front of the
/// pending ones whenever they cannot be moved back in place (more pending
/// than consumed), doubling those too. This moves the pending bytes to an
/// allocation sized from them instead: 2 × pending + `additional`. Growth
/// stays geometric in what is actually kept, and once the allocation is
/// that large, later calls find room by moving the pending bytes back.
pub(crate) fn grow(buf: &mut BytesMut, additional: usize) {
    if buf.try_reclaim(additional) {
        return;
    }
    let len = buf.len();
    let mut grown = BytesMut::with_capacity(2 * len + additional);
    grown.extend_from_slice(buf);
    *buf = grown;
}

/// Buffers input and retries a decode only when it can make progress.
///
/// After a decode needs `N` more bytes at pending length `L`, the next attempt
/// waits until pending ≥ max(2·L, L+N), or until the transport calls
/// [`mark_idle`](Self::mark_idle) and pending ≥ L+N. Doubling keeps the total
/// re-parse work linear in the item size; the idle path keeps a complete item
/// from waiting for bytes that will not come. Past 256 MiB pending every
/// call attempts a decode.
pub(crate) struct StreamDecoder {
    buf: BytesMut,
    /// Pending length at which a throttled retry may run (0 after a success).
    retry_at: usize,
    /// Pending length below which no attempt can succeed (0 after a success).
    needed: usize,
    idle: bool,
}

impl StreamDecoder {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
            retry_at: 0,
            needed: 0,
            idle: false,
        }
    }

    /// The transport reads into this.
    pub fn buffer_mut(&mut self) -> &mut BytesMut {
        &mut self.buf
    }

    /// The buffer's capacity past the bytes already consumed.
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// Frees a buffer that grew past 4 MiB, keeping only the pending bytes
    /// (normally none, between queries). Readers reserve what they read
    /// into, so the buffer regrows only as far as the next query needs.
    pub fn shrink(&mut self) {
        let pending = self.buf.len();
        if pending >= SHRINK_ABOVE {
            return;
        }
        // `capacity` leaves out the consumed bytes still allocated in front.
        // Reclaiming them makes the check cover the whole allocation, but
        // they are reclaimed in place only when no more is pending than
        // consumed. So when the check fails with bytes pending, the
        // allocation's size cannot be told: they (under 4 MiB) move anyway.
        if self.buf.try_reclaim(SHRINK_ABOVE + 1 - pending) || pending > 0 {
            self.buf = BytesMut::from(&self.buf[..]);
        }
    }

    /// Drops the first `n` pending bytes, which a decode that ran out of
    /// input is done with (the finished columns of a block). The next attempt
    /// parses only the bytes that remain, so the throttle doubles those.
    pub fn commit(&mut self, n: usize) {
        self.buf.advance(n);
        self.needed = self.needed.saturating_sub(n);
        self.retry_at = self
            .retry_at
            .saturating_sub(n)
            .min(self.needed.max(self.buf.len().saturating_mul(2)));
    }

    /// Whether [`try_decode`](Self::try_decode) would call its closure.
    pub fn should_retry(&self) -> bool {
        let pending = self.buf.len();
        pending > MAX_PENDING
            || (pending > 0 && pending >= self.needed && (self.idle || pending >= self.retry_at))
    }

    /// Whether no decode attempt could succeed yet: nothing is pending, or
    /// less than the last attempt said it needs.
    pub fn short(&self) -> bool {
        let pending = self.buf.len();
        pending == 0 || pending < self.needed
    }

    /// The transport has no more immediately readable bytes.
    pub fn mark_idle(&mut self) {
        self.idle = true;
    }

    /// Runs `f` over the pending bytes when [`should_retry`](Self::should_retry).
    /// `Ok(Some)` consumes the bytes `f` read; `Ok(None)` means more input is
    /// needed. Clears the idle mark. Once pending exceeds 256 MiB an attempt is
    /// forced, and `Error::Limit` follows only if it still needs more; a
    /// `NeedMore` whose total would exceed 256 MiB is `Error::Limit` at once.
    pub fn try_decode<T>(
        &mut self,
        f: impl FnOnce(&mut Reader<'_>) -> Result<T, DecodeError>,
    ) -> Result<Option<T>, Error> {
        let attempt = self.should_retry();
        self.idle = false;
        if !attempt {
            return Ok(None);
        }
        let pending = self.buf.len();
        let mut r = Reader::new(&self.buf);
        match f(&mut r) {
            Ok(v) => {
                let used = r.position();
                self.buf.advance(used);
                self.retry_at = 0;
                self.needed = 0;
                Ok(Some(v))
            }
            Err(DecodeError::NeedMore(n)) => {
                self.needed = pending.saturating_add(n.max(1));
                self.retry_at = self.needed.max(pending.saturating_mul(2));
                // Over the limit, or bound to get there: fail now rather than
                // buffer up to the limit first.
                if self.needed > MAX_PENDING {
                    // Report what is buffered once over; otherwise what would be.
                    let value = if pending > MAX_PENDING {
                        pending
                    } else {
                        self.needed
                    };
                    return Err(Error::Limit {
                        what: "pending undecoded bytes",
                        value: value as u64,
                        max: MAX_PENDING as u64,
                    });
                }
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::block::{
        BlockOpts, ColumnHeader, decode_block_any, decode_block_any_resume, encode_block,
    };
    use crate::codec::column::test_util::{TestCol, multi_block_clean, render};
    use crate::codec::column::{AnyColumn, Column, Str};
    use crate::codec::types::ChType;
    use crate::error::{DecodeError, Error};

    const NATIVE: BlockOpts = BlockOpts {
        revision: 0,
        with_info: false,
    };

    type Rendered = Vec<Vec<String>>;

    fn render_block(schema: &[ColumnHeader], cols: &[AnyColumn], rows: usize) -> Rendered {
        schema
            .iter()
            .zip(cols)
            .map(|(h, c)| {
                let tc = TestCol {
                    ty: h.ty.clone(),
                    col: c.clone(),
                };
                (0..rows).map(|i| render(&tc, i)).collect()
            })
            .collect()
    }

    /// Feeds `chunks`, calling `mark_idle` after each when `idle`; returns the
    /// rendered blocks and the number of closure invocations.
    fn run<'a>(chunks: impl Iterator<Item = &'a [u8]>, idle: bool) -> (Vec<Rendered>, usize) {
        run_with(chunks, idle, false, false)
    }

    /// [`run`]; `resume` keeps a block's finished columns across attempts,
    /// and `commit` also drops them from the buffer, as a connection does.
    fn run_with<'a>(
        chunks: impl Iterator<Item = &'a [u8]>,
        idle: bool,
        resume: bool,
        commit: bool,
    ) -> (Vec<Rendered>, usize) {
        let mut d = StreamDecoder::new();
        let mut cols = Vec::new();
        let mut schema = None;
        let mut partial = None;
        let mut out = Vec::new();
        let mut calls = 0;
        let mut drain = |d: &mut StreamDecoder, out: &mut Vec<Rendered>| {
            while let Some(rows) = d
                .try_decode(|r| {
                    calls += 1;
                    if resume {
                        decode_block_any_resume(r, NATIVE, &mut cols, &mut schema, &mut partial)
                    } else {
                        decode_block_any(r, NATIVE, &mut cols, &mut schema)
                    }
                })
                .unwrap()
            {
                out.push(render_block(schema.as_ref().unwrap(), &cols, rows));
            }
            if let (true, Some(p)) = (commit, partial.as_mut()) {
                d.commit(p.commit());
            }
        };
        for c in chunks {
            d.buffer_mut().extend_from_slice(c);
            if idle {
                d.mark_idle();
            }
            drain(&mut d, &mut out);
        }
        d.mark_idle();
        drain(&mut d, &mut out);
        assert!(d.buffer_mut().is_empty(), "undecoded bytes left");
        (out, calls)
    }

    #[test]
    fn stream_decoder_byte_by_byte_matches_whole() {
        let native = multi_block_clean();
        let (whole, _) = run(std::iter::once(&native[..]), false);
        assert_eq!(whole.len(), 3);
        let (bytewise, _) = run(native.chunks(1), true);
        assert_eq!(bytewise, whole);
    }

    #[test]
    fn resumed_decode_byte_by_byte_matches_whole() {
        let native = multi_block_clean();
        let (whole, _) = run(std::iter::once(&native[..]), false);
        for chunk in [1, 2, 3, 7, 64] {
            let (got, _) = run_with(native.chunks(chunk), true, true, false);
            assert_eq!(got, whole, "chunks of {chunk}");
            let (got, _) = run_with(native.chunks(chunk), true, true, true);
            assert_eq!(got, whole, "chunks of {chunk}, committed");
        }
    }

    /// A 4 MiB block of 64 columns fed 4 KiB at a time, with an attempt
    /// after each piece: committing finished columns keeps the buffer near
    /// one column, and the bytes read over all attempts linear.
    #[test]
    fn committed_decode_holds_a_column_and_stays_linear() {
        use crate::codec::column::Num;
        const COLS: usize = 64;
        const ROWS: u64 = 8192; // 64 KiB a column
        let nums: Vec<AnyColumn> = (0..COLS as u64)
            .map(|k| {
                let mut n = Num::new();
                (0..ROWS).for_each(|i| n.push(i * k));
                AnyColumn::U64(n)
            })
            .collect();
        let header: Vec<ColumnHeader> = (0..COLS)
            .map(|c| ColumnHeader {
                name: format!("c{c}"),
                type_name: "UInt64".into(),
                ty: ChType::UInt64,
            })
            .collect();
        let mut bytes = Vec::new();
        encode_block(&mut bytes, NATIVE, &header, &nums);
        let mut d = StreamDecoder::new();
        let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
        let (mut work, mut most, mut done) = (0, 0, false);
        for piece in bytes.chunks(4096) {
            d.buffer_mut().extend_from_slice(piece);
            most = most.max(d.buffer_mut().len());
            d.mark_idle();
            let got = d
                .try_decode(|r| {
                    work += r.remaining();
                    decode_block_any_resume(r, NATIVE, &mut cols, &mut schema, &mut partial)
                })
                .unwrap();
            match got {
                Some(rows) => {
                    assert_eq!(rows, ROWS as usize);
                    done = true;
                }
                None => {
                    if let Some(p) = partial.as_mut() {
                        d.commit(p.commit());
                    }
                }
            }
        }
        assert!(done && d.buffer_mut().is_empty());
        assert_eq!(
            render_block(&header, &cols, ROWS as usize),
            render_block(&header, &nums, ROWS as usize)
        );
        let column = 8 * ROWS as usize;
        assert!(most <= column + 2 * 4096, "{most} bytes buffered");
        assert!(
            work <= 2 * bytes.len(),
            "{work} bytes read for {}",
            bytes.len()
        );
    }

    #[test]
    fn stream_decoder_is_linear() {
        const TOTAL: usize = 10 << 20;
        const CHUNK: usize = 1 << 10;
        let mut s = Str::new();
        let row = "x".repeat(99);
        while s.len() * 100 < TOTAL - 64 {
            s.push_str(&row);
        }
        let header = [ColumnHeader {
            name: "s".into(),
            type_name: "String".into(),
            ty: ChType::String,
        }];
        let mut bytes = Vec::new();
        encode_block(&mut bytes, NATIVE, &header, &(&mut s,));
        assert!(
            bytes.len() > TOTAL - 128 && bytes.len() <= TOTAL,
            "{}",
            bytes.len()
        );
        let (blocks, calls) = run(bytes.chunks(CHUNK), false);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0][0].len(), s.len());
        let bound = 2 * (TOTAL / CHUNK).ilog2() as usize + 2;
        assert!(calls <= bound, "{calls} decode attempts, bound {bound}");
    }

    /// Adds row `i` to a column.
    type Fill<'a> = &'a dyn Fn(&mut AnyColumn, usize);

    /// Rows of `String` scanned to decode a `ty` column of `rows` rows, with
    /// `fill` adding one row, fed in small pieces, idle after each as a
    /// connection that drains its socket is. With `skip`, the block is
    /// skipped, as a dropped select's rest is.
    fn idle_scanned(ty: &str, fill: Fill<'_>, rows: usize, skip: bool) -> usize {
        use crate::codec::block::skip_block_resume;
        use crate::codec::column::SCANNED;
        let ty = crate::codec::types::parse(ty).unwrap();
        let header = [ColumnHeader {
            name: "c".into(),
            type_name: ty.to_string(),
            ty: ty.clone(),
        }];
        let mut col = AnyColumn::for_type(&ty).unwrap();
        (0..rows).for_each(|i| fill(&mut col, i));
        let mut bytes = Vec::new();
        // The header block first, as a select gets it.
        let mut empty = AnyColumn::for_type(&ty).unwrap();
        encode_block(&mut bytes, NATIVE, &header, &(&mut empty,));
        encode_block(&mut bytes, NATIVE, &header, &(&mut col,));
        SCANNED.with(|n| n.set(0));
        if skip {
            let mut d = StreamDecoder::new();
            let mut partial = None;
            let mut done = 0;
            for piece in bytes.chunks(1024) {
                d.buffer_mut().extend_from_slice(piece);
                d.mark_idle();
                while d
                    .try_decode(|r| skip_block_resume(r, NATIVE, &mut partial))
                    .unwrap()
                    .is_some()
                {
                    done += 1;
                }
                if let Some(p) = partial.as_mut() {
                    d.commit(p.commit());
                }
            }
            assert_eq!(done, 2);
        } else {
            let (blocks, _) = run_with(bytes.chunks(1024), true, true, true);
            assert_eq!(blocks.len(), 2);
            assert_eq!(blocks[1][0].len(), rows);
        }
        SCANNED.with(|n| n.get())
    }

    /// Pushes `v` to a `String` column.
    fn push_str(c: &mut AnyColumn, v: &[u8]) {
        let AnyColumn::Str(s) = c else {
            panic!("not a String column")
        };
        s.push(v);
    }

    /// Checks that each attempt goes on from the rows of `String` the last
    /// one found, also inside other columns: twice the rows take about twice
    /// the scanning, not four times.
    fn check_scanned_once(skip: bool) {
        let fills: [(&str, Fill<'_>); 6] = [
            ("String", &|c, _| push_str(c, b"abcdefg")),
            ("Nullable(String)", &|c, _| {
                let AnyColumn::Nullable(n) = c else { panic!() };
                n.push_with(|s| push_str(s, b"abcdefg"));
            }),
            ("Array(String)", &|c, _| {
                let AnyColumn::Array(a) = c else { panic!() };
                a.push_with(|s| push_str(s, b"abcdefg"));
            }),
            ("Map(String, String)", &|c, _| {
                let AnyColumn::Map(m) = c else { panic!() };
                push_str(m.keys_mut(), b"abc");
                push_str(m.values_mut(), b"defg");
                m.push_row(1);
            }),
            ("Tuple(String, String)", &|c, _| {
                let AnyColumn::Tuple(t) = c else { panic!() };
                t.columns_mut().iter_mut().for_each(|s| push_str(s, b"abc"));
            }),
            ("LowCardinality(Nullable(String))", &|c, i| {
                let AnyColumn::LowCardinality(l) = c else {
                    panic!()
                };
                assert!(l.push_bytes(format!("{i:07}").as_bytes()));
            }),
        ];
        for (ty, fill) in fills {
            let one = idle_scanned(ty, fill, 20_000, skip);
            let two = idle_scanned(ty, fill, 40_000, skip);
            assert!(
                two as f64 / one as f64 <= 2.5,
                "{ty} (skipped: {skip}): {one} rows scanned for 20k rows, {two} for 40k"
            );
        }
    }

    #[test]
    fn idle_string_columns_are_scanned_once() {
        check_scanned_once(false);
    }

    #[test]
    fn idle_skipped_string_columns_are_scanned_once() {
        check_scanned_once(true);
    }

    #[test]
    fn throttles_until_needed_bytes_arrive_even_when_idle() {
        let mut d = StreamDecoder::new();
        d.buffer_mut().extend_from_slice(&[0; 10]);
        let mut calls = 0;
        let f = |calls: &mut usize| {
            *calls += 1;
            Err::<(), _>(DecodeError::NeedMore(5))
        };
        assert!(d.should_retry());
        assert_eq!(d.try_decode(|_| f(&mut calls)).unwrap(), None);
        // 10 pending, 5 more needed: nothing to gain until 15 (idle) or 20 (throttle).
        d.buffer_mut().extend_from_slice(&[0; 4]);
        d.mark_idle();
        assert!(!d.should_retry());
        assert_eq!(d.try_decode(|_| f(&mut calls)).unwrap(), None);
        assert_eq!(calls, 1);
        d.buffer_mut().extend_from_slice(&[0; 1]);
        assert!(!d.should_retry(), "15 bytes but not idle and below 2x");
        d.mark_idle();
        assert!(d.should_retry());
        assert_eq!(d.try_decode(|_| f(&mut calls)).unwrap(), None);
        assert_eq!(calls, 2);
        // The idle mark is used up by that attempt.
        d.buffer_mut().extend_from_slice(&[0; 20]);
        assert!(d.should_retry(), "35 >= 2 x 15");
    }

    #[test]
    fn success_consumes_only_what_was_read() {
        let mut d = StreamDecoder::new();
        d.buffer_mut().extend_from_slice(&[1, 2, 3, 4, 5]);
        assert_eq!(d.try_decode(|r| r.u8()).unwrap(), Some(1));
        assert_eq!(d.try_decode(|r| r.i32()).unwrap(), Some(0x0504_0302));
        assert!(d.buffer_mut().is_empty());
        assert!(!d.should_retry(), "nothing pending");
    }

    #[test]
    fn shrink_frees_a_large_buffer_and_keeps_pending_bytes() {
        let mut d = StreamDecoder::new();
        d.buffer_mut().resize(5 << 20, 7);
        // Everything but 3 bytes consumed: `capacity` no longer shows the
        // allocation, which is still 5 MiB.
        let n = (5 << 20) - 3;
        assert!(d.try_decode(|r| r.bytes(n).map(|_| ())).unwrap().is_some());
        assert!(d.capacity() < SHRINK_ABOVE);
        d.shrink();
        assert_eq!(d.buffer_mut()[..], [7, 7, 7]);
        // The 5 MiB allocation is gone: there is no room left to reclaim.
        assert!(!d.buffer_mut().try_reclaim(1 << 20));
        // An empty buffer under the bound is kept.
        d.buffer_mut().clear();
        d.buffer_mut().reserve(1 << 20);
        let cap = d.capacity();
        d.shrink();
        assert_eq!((d.capacity(), d.buffer_mut().len()), (cap, 0));
    }

    /// More pending than consumed: the consumed bytes cannot be reclaimed
    /// in place, so how large the allocation is cannot be told. The pending
    /// bytes move to an allocation of their own.
    #[test]
    fn shrink_frees_a_buffer_whose_pending_bytes_cannot_move_back() {
        const MIB: usize = 1 << 20;
        let mut d = StreamDecoder::new();
        d.buffer_mut().reserve(5 * MIB);
        d.buffer_mut().extend((0..5 * MIB).map(|i| i as u8));
        assert!(
            d.try_decode(|r| r.bytes(2 * MIB).map(|_| ()))
                .unwrap()
                .is_some()
        );
        d.shrink();
        let b = d.buffer_mut();
        assert_eq!(b.len(), 3 * MIB);
        assert!(b.iter().enumerate().all(|(i, &x)| x == (i + 2 * MIB) as u8));
        // With 1 MiB left pending, the old allocation could take 3 MiB more
        // in place; one of 3 MiB cannot.
        b.advance(2 * MIB);
        assert!(!b.try_reclaim(3 * MIB), "the 5 MiB allocation is gone");
    }

    /// Growing a buffer with a consumed prefix copies the pending bytes
    /// out rather than growing the allocation that still holds the prefix.
    #[test]
    fn grow_sizes_from_the_pending_bytes() {
        const MIB: usize = 1 << 20;
        let mut b = BytesMut::with_capacity(8 * MIB);
        b.extend((0..8 * MIB).map(|i| i as u8));
        b.advance(3 * MIB);
        grow(&mut b, MIB);
        // Twice the 5 MiB pending, plus 1 MiB; `reserve` would double the 8.
        assert!(
            b.capacity() >= 6 * MIB && b.capacity() <= 11 * MIB,
            "{}",
            b.capacity()
        );
        assert!(b.iter().enumerate().all(|(i, &x)| x == (i + 3 * MIB) as u8));
        // Room enough already: nothing moves.
        let cap = b.capacity();
        grow(&mut b, MIB);
        assert_eq!(b.capacity(), cap);
    }

    #[test]
    fn decode_error_is_returned() {
        let mut d = StreamDecoder::new();
        d.buffer_mut().extend_from_slice(&[1]);
        let e = d
            .try_decode(|_| Err::<(), _>(DecodeError::Corrupt("bad".into())))
            .unwrap_err();
        assert!(matches!(e, Error::Corrupt(m) if m == "bad"));
    }

    #[test]
    fn pending_over_256_mib_is_limit() {
        let mut d = StreamDecoder::new();
        d.buffer_mut().resize(256 * 1024 * 1024 + 1, 0);
        let e = d
            .try_decode(|_| Err::<(), _>(DecodeError::NeedMore(1)))
            .unwrap_err();
        assert!(
            matches!(e, Error::Limit { what: "pending undecoded bytes", value, max }
                if value == 256 * 1024 * 1024 + 1 && max == 256 * 1024 * 1024),
            "{e:?}"
        );
    }

    /// A length-prefixed record: u64 body length, then the body.
    fn record(r: &mut crate::codec::reader::Reader<'_>) -> Result<usize, DecodeError> {
        let n = r.u64()? as usize;
        r.bytes(n)?;
        Ok(n)
    }

    #[test]
    fn complete_block_past_throttle_decodes_before_the_limit() {
        const MIB: usize = 1024 * 1024;
        let mut d = StreamDecoder::new();
        d.buffer_mut().reserve(257 * MIB);
        d.buffer_mut()
            .extend_from_slice(&(200 * MIB as u64 - 8).to_le_bytes());
        d.buffer_mut().resize(150 * MIB, 0);
        assert_eq!(d.try_decode(record).unwrap(), None);
        // retry_at is now 300 MiB; the 200 MiB record is complete well before.
        d.buffer_mut().resize(257 * MIB, 0);
        assert!(d.should_retry(), "over the limit forces an attempt");
        assert_eq!(d.try_decode(record).unwrap(), Some(200 * MIB - 8));
        assert_eq!(d.buffer_mut().len(), 57 * MIB);
    }

    /// Input that never pauses: the retry threshold follows what a commit
    /// leaves pending, so it does not creep up from column to column.
    #[test]
    fn commits_keep_pending_near_a_column() {
        const COLUMN: usize = 1000;
        const CHUNK: usize = 370;
        let mut d = StreamDecoder::new();
        let mut most = 0;
        for _ in 0..1000 {
            d.buffer_mut().extend_from_slice(&[0; CHUNK]);
            let pending = d.buffer_mut().len();
            most = most.max(pending);
            if d.should_retry() {
                let short = DecodeError::NeedMore(COLUMN - pending % COLUMN);
                assert_eq!(d.try_decode(|_| Err::<(), _>(short)).unwrap(), None);
                d.commit(pending / COLUMN * COLUMN);
            }
        }
        assert!(most <= 2 * COLUMN + CHUNK, "{most} bytes pending");
    }

    #[test]
    fn claim_beyond_the_limit_fails_without_buffering() {
        let mut w = Vec::new();
        crate::codec::write::put_uvarint(&mut w, 1 << 40); // columns
        crate::codec::write::put_uvarint(&mut w, 1);
        let mut d = StreamDecoder::new();
        d.buffer_mut().extend_from_slice(&w);
        let (mut cols, mut schema) = (Vec::new(), None);
        let e = d
            .try_decode(|r| decode_block_any(r, NATIVE, &mut cols, &mut schema))
            .unwrap_err();
        assert!(
            matches!(
                e,
                Error::Limit {
                    what: "pending undecoded bytes",
                    ..
                }
            ),
            "{e:?}"
        );
    }
}
