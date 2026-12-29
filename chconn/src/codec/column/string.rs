//! `String` and `FixedString` columns.

use std::ops::Range;

use super::kinds::{Budget, Pick};
use super::{Column, StrLayout, fit};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::codec::write::put_uvarint;
use crate::error::{DecodeError, Error};

/// A `String` column. Read with the layout of revisions before 54492, it is
/// kept in its wire form: each row is a uvarint length followed by its
/// bytes, so decoding is one bulk copy plus a scan of the lengths, and
/// encoding in that layout is one bulk copy. Read with the layout of 54492
/// on, or built with [`push`](Self::push) from [`new`](Self::new), it is
/// kept as the rows' bytes back to back and their offsets, which
/// [`offsets_and_bytes`](Self::offsets_and_bytes) gives. Either form
/// writes in either layout; [`clear`](Column::clear) keeps the form.
#[derive(Debug, Clone)]
pub struct Str {
    /// The wire bytes, or in the offsets form the rows' bytes.
    pub(super) data: Wire,
    /// Each row's byte range in `data`, without its length prefix. `u32`
    /// halves their size; a column's data is at most 4 GiB. Empty in the
    /// offsets form.
    pub(super) spans: Vec<(u32, u32)>,
    /// The offsets form: 0, then each row's end in `data`. Empty in the
    /// wire form.
    pub(super) offsets: Vec<u64>,
    /// The spans of the whole rows a read that ran out of input found, in
    /// that input: [`read_more`](Column::read_more) goes on after them.
    /// `clear` keeps them, as block decoding clears such a column.
    found: Vec<(u32, u32)>,
    /// The bytes of a whole column that [`clear_for_more`](Column::clear_for_more)
    /// put aside, with its spans in `found` or, in the offsets form, its
    /// offsets in `found_offsets`: `read_more` takes it back.
    found_data: Option<Wire>,
    found_offsets: Vec<u64>,
    /// The layout reads take, from [`set_layout`](Column::set_layout).
    layout: StrLayout,
}

/// The wire bytes of a [`Str`]. A decoded column whose bytes are valid UTF-8
/// as a whole is kept as a `String`. A row of it is then valid UTF-8 exactly
/// when its span starts and ends on character boundaries, which `str::get`
/// checks, so `get_str` needs no per-row validation in the common case. A
/// span can miss a boundary: in `02 'a' C2 | 80 01 'x'×128` the two-byte
/// length `80 01` completes row 0's `C2`. `get_str` then falls back to
/// validating the row, which reports it invalid.
#[derive(Debug, Clone)]
pub(super) enum Wire {
    Bytes(Vec<u8>),
    Utf8(String),
    /// Bytes that are valid UTF-8 once their length prefixes of two bytes
    /// or more (a row of 128 bytes or more), which never are, are zeroed:
    /// they are, and the `Vec` keeps them, in order, for [`unmask`]. A
    /// zero is a character of its own, so each row is then valid UTF-8.
    Masked(String, Vec<u8>),
}

impl Default for Wire {
    fn default() -> Self {
        Wire::Bytes(Vec::new())
    }
}

impl Wire {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            Wire::Bytes(v) => v,
            Wire::Utf8(s) | Wire::Masked(s, _) => s.as_bytes(),
        }
    }

    /// The bytes as a `Vec`, giving up the UTF-8 mark; `spans` are the
    /// rows', which locate a masked length prefix.
    fn bytes_mut(&mut self, spans: &[(u32, u32)]) -> &mut Vec<u8> {
        if let Wire::Masked(_, prefixes) = self {
            let prefixes = std::mem::take(prefixes);
            let mut v = self.take();
            unmask(&mut v, spans, &prefixes);
            *self = Wire::Bytes(v);
        } else if let Wire::Utf8(_) = self {
            *self = Wire::Bytes(self.take());
        }
        match self {
            Wire::Bytes(v) => v,
            _ => unreachable!("converted above"),
        }
    }

    /// The allocation, for bytes that are about to be replaced.
    fn take(&mut self) -> Vec<u8> {
        match std::mem::take(self) {
            Wire::Bytes(v) => v,
            Wire::Utf8(s) | Wire::Masked(s, _) => s.into_bytes(),
        }
    }

    #[cfg(test)]
    pub(super) fn capacity(&self) -> usize {
        match self {
            Wire::Bytes(v) => v.capacity(),
            Wire::Utf8(s) | Wire::Masked(s, _) => s.capacity(),
        }
    }
}

/// `data`, the bytes of the rows at `spans`, as a [`Wire`]: `Utf8` when it
/// is valid UTF-8, `Masked` when its rows are, and `Bytes` otherwise.
/// `prefixes` is an allocation for the masked bytes.
fn wire(data: Vec<u8>, spans: &[(u32, u32)], mut prefixes: Vec<u8>) -> Wire {
    let mut data = match utf8(data) {
        Ok(s) => return Wire::Utf8(s),
        Err(data) => data,
    };
    prefixes.clear();
    let mut prev = 0;
    for &(start, end) in spans {
        if start as usize - prev > 1 {
            prefixes.extend_from_slice(&data[prev..start as usize]);
            data[prev..start as usize].fill(0);
        }
        prev = end as usize;
    }
    if prefixes.is_empty() {
        return Wire::Bytes(data);
    }
    match utf8(data) {
        Ok(s) => Wire::Masked(s, prefixes),
        Err(mut data) => {
            unmask(&mut data, spans, &prefixes);
            Wire::Bytes(data)
        }
    }
}

/// Room past the end of a write for [`copy_row`] to copy a short row whole.
const SLACK: usize = 16;

/// Copies `src[start..end]` to `w[at..]`. A short row is copied as
/// [`SLACK`] bytes when the source has them, one fixed-size move instead of
/// a call: the bytes past the row are written over by the next row, or cut
/// off at the end. `w` has `SLACK` bytes of room after the row.
#[inline(always)]
fn copy_row(w: &mut [u8], at: usize, src: &[u8], start: usize, end: usize) {
    if end - start <= SLACK && start + SLACK <= src.len() {
        w[at..at + SLACK].copy_from_slice(&src[start..start + SLACK]);
    } else {
        w[at..at + end - start].copy_from_slice(&src[start..end]);
    }
}

/// `data` as a `String` when it is valid UTF-8, checked with SIMD; the bytes
/// back otherwise.
fn utf8(data: Vec<u8>) -> Result<String, Vec<u8>> {
    if simdutf8::basic::from_utf8(&data).is_err() {
        return Err(data);
    }
    // SAFETY: `simdutf8` just checked that `data` is valid UTF-8.
    #[allow(unsafe_code)]
    Ok(unsafe { String::from_utf8_unchecked(data) })
}

/// Puts back into `data` the length prefixes [`wire`] zeroed.
fn unmask(data: &mut [u8], spans: &[(u32, u32)], mut prefixes: &[u8]) {
    let mut prev = 0;
    for &(start, end) in spans {
        let n = start as usize - prev;
        if n > 1 {
            data[prev..start as usize].copy_from_slice(&prefixes[..n]);
            prefixes = &prefixes[n..];
        }
        prev = end as usize;
    }
}

impl Default for Str {
    fn default() -> Self {
        Self::new()
    }
}

impl Str {
    /// An empty column in the offsets form.
    pub fn new() -> Self {
        Self {
            data: Wire::default(),
            spans: Vec::new(),
            offsets: vec![0],
            found: Vec::new(),
            found_data: None,
            found_offsets: Vec::new(),
            layout: StrLayout::default(),
        }
    }

    /// Row `i`'s byte range in `data`. Panics when `i >= len()`.
    #[inline(always)]
    fn range(&self, i: usize) -> Range<usize> {
        if self.offsets.is_empty() {
            let (start, end) = self.spans[i];
            start as usize..end as usize
        } else {
            self.offsets[i] as usize..self.offsets[i + 1] as usize
        }
    }

    /// Row `i` as raw bytes. Panics when `i >= len()`.
    #[inline(always)]
    pub fn get(&self, i: usize) -> &[u8] {
        &self.data.as_bytes()[self.range(i)]
    }

    /// Row `i` as UTF-8; invalid bytes are an [`Error::Corrupt`] naming the row.
    // Read once per value: with two forms to tell apart, `#[inline]` alone
    // left a call per row.
    #[inline(always)]
    pub fn get_str(&self, i: usize) -> Result<&str, Error> {
        if let Wire::Utf8(s) | Wire::Masked(s, _) = &self.data {
            // Valid UTF-8 as a whole, a row is valid when it starts and ends
            // on character boundaries, which `get` checks.
            if let Some(v) = s.get(self.range(i)) {
                return Ok(v);
            }
        }
        self.validate(i)
    }

    /// Whether every row is valid UTF-8.
    pub fn is_utf8(&self) -> bool {
        // Valid as a whole, the rows are valid when each starts at a
        // character's first byte, or at the end of the bytes.
        if let (Wire::Utf8(s), false) = (&self.data, self.offsets.is_empty()) {
            let bytes = s.as_bytes();
            return bytes.is_ascii()
                || self
                    .offsets
                    .iter()
                    .all(|&o| bytes.get(o as usize).is_none_or(|b| b & 0xc0 != 0x80));
        }
        (0..self.len()).all(|i| self.get_str(i).is_ok())
    }

    /// The rows as offsets and bytes: row `i` is
    /// `bytes[offsets[i]..offsets[i + 1]]`, and `offsets` starts at 0 and
    /// has one more entry than there are rows. `Some` for a column read
    /// with the `String` layout of protocol revision 54492 on, and for one
    /// built with [`push`](Self::push) from [`new`](Self::new). `None` for
    /// a column in its wire form: one read from an older server, also after
    /// [`clear`](Column::clear) and pushes.
    pub fn offsets_and_bytes(&self) -> Option<(&[u64], &[u8])> {
        if self.offsets.is_empty() {
            return None;
        }
        Some((&self.offsets, self.data.as_bytes()))
    }

    /// As [`offsets_and_bytes`](Self::offsets_and_bytes), taking the
    /// column's allocations: the column is then empty, in the same form. It
    /// is unchanged when this is `None`.
    pub fn take_offsets_and_bytes(&mut self) -> Option<(Vec<u64>, Vec<u8>)> {
        if self.offsets.is_empty() {
            return None;
        }
        let offsets = std::mem::replace(&mut self.offsets, vec![0]);
        Some((offsets, self.data.take()))
    }

    /// Bytes the column's buffers have allocated.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.data.capacity() + self.spans.capacity() * 8 + self.offsets.capacity() * 8
    }

    /// Row `i` checked as UTF-8: out of line, so `get_str` stays small
    /// enough to inline.
    #[inline(never)]
    fn validate(&self, i: usize) -> Result<&str, Error> {
        #[cfg(test)]
        VALIDATED.with(|n| n.set(n.get() + self.get(i).len()));
        std::str::from_utf8(self.get(i)).map_err(|e| utf8_error(i, e))
    }

    /// Appends a row.
    ///
    /// # Panics
    ///
    /// If the column's bytes would pass 4 GiB; the column is then unchanged.
    pub fn push(&mut self, s: &[u8]) {
        if !self.offsets.is_empty() {
            let data = self.data.bytes_mut(&[]);
            assert!(
                data.len() + s.len() <= u32::MAX as usize,
                "a Str column holds at most 4 GiB"
            );
            data.extend_from_slice(s);
            self.offsets.push(data.len() as u64);
            return;
        }
        // The length prefix is one byte per 7 bits of the length.
        let prefix = (u64::BITS - (s.len() as u64 | 1).leading_zeros()).div_ceil(7) as usize;
        let start = self.data.as_bytes().len() + prefix;
        let span = (u32::try_from(start), u32::try_from(start + s.len()));
        let (Ok(start), Ok(end)) = span else {
            panic!("a Str column holds at most 4 GiB");
        };
        let data = self.data.bytes_mut(&self.spans);
        put_uvarint(data, s.len() as u64);
        data.extend_from_slice(s);
        debug_assert_eq!(data.len(), end as usize);
        self.spans.push((start, end));
    }

    pub fn push_str(&mut self, s: &str) {
        self.push(s.as_bytes());
    }

    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.len()).map(|i| self.get(i))
    }

    /// Reads `rows` rows in the layout of revision 54492 on: their ends,
    /// then their bytes. Every attempt reads from the start: the ends say
    /// how much input the whole column takes.
    /// On error the column is left empty, keeping its allocations.
    fn read_sized(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.forget_more();
        self.spans.clear();
        let mut offsets = std::mem::take(&mut self.offsets);
        fit(&mut offsets, rows + 1);
        let bytes = match Self::read_ends(r, rows, &mut offsets) {
            Ok(bytes) => bytes,
            Err(e) => {
                // Empty in the wire form; `offsets` keeps its allocation.
                offsets.clear();
                self.offsets = offsets;
                self.clear();
                return Err(e);
            }
        };
        let mut data = self.data.take();
        fit(&mut data, bytes.len());
        fit(&mut self.spans, 0);
        data.extend_from_slice(bytes);
        self.data = match utf8(data) {
            Ok(s) => Wire::Utf8(s),
            Err(data) => Wire::Bytes(data),
        };
        self.offsets = offsets;
        Ok(())
    }

    /// Reads the ends of `rows` rows into `offsets` after a 0, and checks
    /// them; the rows' bytes, which follow. Nothing is copied until the
    /// whole column is in `r`.
    fn read_ends<'a>(
        r: &mut Reader<'a>,
        rows: usize,
        offsets: &mut Vec<u64>,
    ) -> Result<&'a [u8], DecodeError> {
        let Some(n) = rows.checked_mul(8) else {
            return Err(DecodeError::Corrupt("row count × width overflows".into()));
        };
        let ends = r
            .bytes(n)?
            .as_chunks::<8>()
            .0
            .iter()
            .map(|b| u64::from_le_bytes(*b));
        let total = ends.clone().next_back().unwrap_or(0);
        if total > u64::from(u32::MAX) {
            return Err(DecodeError::Limit {
                what: "String column bytes",
                value: total,
                max: u64::from(u32::MAX),
            });
        }
        let bytes = r.bytes(total as usize)?;
        offsets.reserve_exact(rows + 1);
        offsets.push(0);
        offsets.extend(ends);
        if offsets.windows(2).any(|w| w[0] > w[1]) {
            return Err(DecodeError::Corrupt(
                "String offsets are not non-decreasing".into(),
            ));
        }
        Ok(bytes)
    }

    /// Reads `rows` rows from `r`, going on after those `spans` holds.
    fn read_rows(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        fit(&mut self.offsets, 0);
        #[cfg(test)]
        let before = self.spans.len();
        // Every row takes at least its one-byte length.
        let scanned = if rows > r.remaining() {
            Err(DecodeError::NeedMore(rows - r.remaining()))
        } else {
            scan(&mut self.spans, r.rest(), rows)
        };
        #[cfg(test)]
        SCANNED.with(|n| n.set(n.get() + self.spans.len() - before));
        let pos = match scanned {
            Ok(pos) => pos,
            Err(e) => {
                // The spans point into the input, not `data`. A read of
                // more of it goes on after the whole rows they hold.
                if let DecodeError::NeedMore(_) = e {
                    self.found = std::mem::take(&mut self.spans);
                }
                self.clear();
                return Err(e);
            }
        };
        let prefixes = match &mut self.data {
            Wire::Masked(_, p) => std::mem::take(p),
            _ => Vec::new(),
        };
        let mut data = self.data.take();
        fit(&mut data, pos);
        data.extend_from_slice(r.bytes(pos)?);
        self.data = wire(data, &self.spans, prefixes);
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    /// The bytes [`Str::validate`] checked on this thread.
    pub(super) static VALIDATED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The rows [`scan`] found on this thread.
    pub(crate) static SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cold]
fn utf8_error(i: usize, e: std::str::Utf8Error) -> Error {
    Error::Corrupt(format!("row {i}: String is not valid UTF-8: {e}"))
}

/// Fills `spans` with the ranges of `rows` length-prefixed rows at the start
/// of `src`, after those it already holds; returns the bytes they take. Rows
/// ending past `u32::MAX` are [`DecodeError::Limit`], found from the lengths
/// alone. Out of input, `spans` keeps the whole rows found.
fn scan(spans: &mut Vec<(u32, u32)>, src: &[u8], rows: usize) -> Result<usize, DecodeError> {
    let mut pos = spans.last().map_or(0, |&(_, end)| end as usize);
    spans.reserve(rows.saturating_sub(spans.len()));
    for _ in spans.len()..rows {
        let (len, n) = match src.get(pos) {
            Some(&b) if b < 0x80 => (usize::from(b), 1),
            _ => {
                let mut lr = Reader::new(&src[pos..]);
                let len = lr.uvarint()?;
                let len = usize::try_from(len)
                    .map_err(|_| DecodeError::Corrupt("string length does not fit usize".into()))?;
                (len, lr.position())
            }
        };
        let start = pos + n;
        let end = start.saturating_add(len);
        let (Ok(start32), Ok(end32)) = (u32::try_from(start), u32::try_from(end)) else {
            return Err(DecodeError::Limit {
                what: "String column bytes",
                value: u64::try_from(end).unwrap_or(u64::MAX),
                max: u64::from(u32::MAX),
            });
        };
        if end > src.len() {
            return Err(DecodeError::NeedMore(end - src.len()));
        }
        spans.push((start32, end32));
        pos = end;
    }
    Ok(pos)
}

#[allow(private_interfaces)]
impl Column for Str {
    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        if self.layout == StrLayout::Sizes {
            return self.read_sized(r, rows);
        }
        fit(&mut self.spans, rows);
        self.forget_more();
        self.read_rows(r, rows)
    }

    fn read_more(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        if self.layout == StrLayout::Sizes {
            if !self.found_offsets.is_empty()
                && let Some(data) = self.found_data.take()
            {
                // The whole column, read before: skipped, not copied again.
                let offsets = std::mem::take(&mut self.found_offsets);
                debug_assert_eq!(offsets.len(), rows + 1);
                r.bytes(rows * 8 + data.as_bytes().len())?;
                self.spans.clear();
                (self.offsets, self.data) = (offsets, data);
                return Ok(());
            }
            return self.read_sized(r, rows);
        }
        self.offsets.clear();
        self.spans = std::mem::take(&mut self.found);
        if let Some(data) = self.found_data.take() {
            // The whole column, read before: its bytes are already in `data`.
            r.bytes(data.as_bytes().len())?;
            self.data = data;
            return Ok(());
        }
        self.read_rows(r, rows)
    }

    fn forget_more(&mut self) {
        self.found = Vec::new();
        self.found_data = None;
        self.found_offsets = Vec::new();
    }

    // In the offsets form, only a column read whole is put aside.
    fn clear_for_more(&mut self) {
        if self.offsets.len() > 1 {
            self.found_offsets = std::mem::take(&mut self.offsets);
            self.found_data = Some(std::mem::take(&mut self.data));
        } else if self.spans.is_empty() {
            self.clear();
        } else {
            self.found = std::mem::take(&mut self.spans);
            self.found_data = Some(std::mem::take(&mut self.data));
        }
    }

    fn write(&self, w: &mut Vec<u8>) {
        self.write_layout(w, StrLayout::Inline);
    }

    /// An empty column also takes the form of `layout`, which its pushes
    /// then build.
    fn set_layout(&mut self, layout: StrLayout) {
        self.layout = layout;
        if self.is_empty() && self.found_data.is_none() && self.found.is_empty() {
            match layout {
                StrLayout::Inline => fit(&mut self.offsets, 0),
                StrLayout::Sizes if self.offsets.is_empty() => self.offsets.push(0),
                StrLayout::Sizes => {}
            }
        }
    }

    fn write_layout(&self, w: &mut Vec<u8>, layout: StrLayout) {
        match (layout, self.offsets.is_empty()) {
            (StrLayout::Inline, true) => {
                let at = w.len();
                w.extend_from_slice(self.data.as_bytes());
                if let Wire::Masked(_, prefixes) = &self.data {
                    unmask(&mut w[at..], &self.spans, prefixes);
                }
            }
            // One pass into room made up front: each row's length, then
            // its bytes.
            (StrLayout::Inline, false) => {
                let (src, o) = (self.data.as_bytes(), &self.offsets);
                let prefix = |n: u64| (u64::BITS - (n | 1).leading_zeros()).div_ceil(7) as usize;
                let size: usize = o.windows(2).map(|r| prefix(r[1] - r[0])).sum();
                let mut at = w.len();
                w.resize(at + size + src.len() + SLACK, 0);
                for r in o.windows(2) {
                    let (start, end) = (r[0] as usize, r[1] as usize);
                    let mut n = end - start;
                    // The common case in one fixed-size move.
                    if n < SLACK && start + SLACK <= src.len() {
                        w[at] = n as u8;
                        w[at + 1..at + 1 + SLACK].copy_from_slice(&src[start..start + SLACK]);
                        at += 1 + n;
                        continue;
                    }
                    while n >= 0x80 {
                        w[at] = n as u8 | 0x80;
                        n >>= 7;
                        at += 1;
                    }
                    w[at] = n as u8;
                    at += 1;
                    copy_row(w, at, src, start, end);
                    at += end - start;
                }
                w.truncate(at);
            }
            // One pass into room made up front: the ends, then the bytes
            // without their length prefixes.
            (StrLayout::Sizes, true) => {
                let src = self.data.as_bytes();
                let ends_at = w.len();
                w.resize(ends_at + self.spans.len() * 8, 0);
                let mut end = 0u64;
                for (e, &(start, stop)) in w[ends_at..]
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(&self.spans)
                {
                    end += u64::from(stop - start);
                    e.copy_from_slice(&end.to_le_bytes());
                }
                let mut at = w.len();
                w.resize(at + end as usize + SLACK, 0);
                for &(start, stop) in &self.spans {
                    copy_row(w, at, src, start as usize, stop as usize);
                    at += (stop - start) as usize;
                }
                w.truncate(at);
            }
            (StrLayout::Sizes, false) => {
                #[cfg(target_endian = "little")]
                w.extend_from_slice(bytemuck::cast_slice(&self.offsets[1..]));
                #[cfg(target_endian = "big")]
                for x in &self.offsets[1..] {
                    w.extend_from_slice(&x.to_le_bytes());
                }
                w.extend_from_slice(self.data.as_bytes());
            }
        }
    }

    fn push_default(&mut self) {
        self.push(b"");
    }

    fn len(&self) -> usize {
        if self.offsets.is_empty() {
            self.spans.len()
        } else {
            self.offsets.len() - 1
        }
    }

    fn dict_bytes(&self, k: usize) -> Option<&[u8]> {
        Some(self.get(k))
    }

    /// Keeps the form, empty.
    fn clear(&mut self) {
        if let Wire::Masked(s, prefixes) = &mut self.data {
            // Empty, it is still validly masked, and keeps the buffer of
            // masked prefixes for the next read.
            s.clear();
            prefixes.clear();
        } else {
            let mut data = self.data.take();
            data.clear();
            self.data = Wire::Bytes(data);
        }
        self.spans.clear();
        self.offsets.truncate(1);
    }

    // The bytes past the last kept row even when no row is dropped.
    fn truncate(&mut self, rows: usize) {
        let end = if self.offsets.is_empty() {
            self.spans.truncate(rows);
            // The next row's length prefix starts where the last kept row ends.
            self.spans.last().map_or(0, |&(_, end)| end as usize)
        } else {
            self.offsets.truncate(rows.saturating_add(1));
            self.offsets[self.offsets.len() - 1] as usize
        };
        if end < self.data.as_bytes().len() {
            self.data.bytes_mut(&self.spans).truncate(end);
        }
    }

    /// In the layout of the form.
    fn encoded_len(&self) -> usize {
        self.data.as_bytes().len() + (self.offsets.len().saturating_sub(1)) * 8
    }

    /// Charged the bytes and an offset or span per row, as held. The
    /// budget keeps the bytes below 2^32, as `push` and the spans need.
    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        let n = pick.len();
        // Before the rows are visited: they can be far more than the input.
        budget.charge(n.saturating_mul(8))?;
        let src = self.data.as_bytes();
        if !self.offsets.is_empty() {
            let o = &self.offsets;
            let mut total = 0usize;
            pick.runs(|s, e| total = total.saturating_add((o[e] - o[s]) as usize));
            budget.charge(total)?;
            let mut data = Vec::with_capacity(total);
            let mut offsets = Vec::with_capacity(n + 1);
            offsets.push(0);
            pick.runs(|s, e| {
                let base = data.len() as u64;
                offsets.extend(o[s + 1..=e].iter().map(|&end| base + (end - o[s])));
                data.extend_from_slice(&src[o[s] as usize..o[e] as usize]);
            });
            self.data = match utf8(data) {
                Ok(s) => Wire::Utf8(s),
                Err(data) => Wire::Bytes(data),
            };
            self.offsets = offsets;
            return Ok(());
        }
        let prefix = |n: usize| (u64::BITS - (n as u64 | 1).leading_zeros()).div_ceil(7) as usize;
        let (mut total, mut masked) = (0usize, 0usize);
        pick.each(|i| {
            let (start, end) = self.spans[i];
            let len = (end - start) as usize;
            total = total.saturating_add(prefix(len) + len);
            // [`wire`] may keep a second copy of these.
            if len >= 0x80 {
                masked = masked.saturating_add(prefix(len));
            }
        });
        budget.charge(total.saturating_add(masked))?;
        let mut data = Vec::with_capacity(total);
        let mut spans = Vec::with_capacity(n);
        pick.each(|i| {
            let (start, end) = self.spans[i];
            put_uvarint(&mut data, u64::from(end - start));
            let at = data.len() as u32;
            data.extend_from_slice(&src[start as usize..end as usize]);
            spans.push((at, data.len() as u32));
        });
        self.data = wire(data, &spans, Vec::new());
        self.spans = spans;
        Ok(())
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::String)
    }

    fn type_name(&self) -> String {
        "Str".into()
    }
}

/// A `FixedString(n)` column (also backs `IPv6` with `n = 16`).
#[derive(Debug, Clone)]
pub struct FixedStr {
    n: usize,
    rows: usize,
    pub(super) data: Vec<u8>,
}

impl FixedStr {
    /// An empty column of `n`-byte rows.
    ///
    /// # Panics
    /// When `n` is 0: a zero-width column has no bytes to tell its rows by.
    pub fn new(n: usize) -> Self {
        assert!(n > 0, "FixedString width must be at least 1");
        Self {
            n,
            rows: 0,
            data: Vec::new(),
        }
    }

    /// Row `i`, always `n` bytes. Panics when `i >= len()`.
    pub fn get(&self, i: usize) -> &[u8] {
        assert!(i < self.rows, "row {i} out of range ({} rows)", self.rows);
        &self.data[i * self.n..(i + 1) * self.n]
    }

    /// Appends a row. Panics unless `s.len() == n`: passing another width is a caller bug.
    pub fn push(&mut self, s: &[u8]) {
        assert_eq!(
            s.len(),
            self.n,
            "FixedString({}) row must be {} bytes",
            self.n,
            self.n
        );
        self.data.extend_from_slice(s);
        self.rows += 1;
    }

    /// Appends `s` padded with zero bytes to `n`, as ClickHouse stores a
    /// shorter value; `false` (and nothing appended) when `s` is longer.
    pub(crate) fn push_padded(&mut self, s: &[u8]) -> bool {
        if s.len() > self.n {
            return false;
        }
        self.data.extend_from_slice(s);
        self.data.resize(self.data.len() + self.n - s.len(), 0);
        self.rows += 1;
        true
    }
}

#[allow(private_interfaces)]
impl Column for FixedStr {
    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        let Some(bytes) = rows.checked_mul(self.n) else {
            return Err(DecodeError::Corrupt("row count × width overflows".into()));
        };
        let src = r.bytes(bytes)?;
        fit(&mut self.data, bytes);
        self.data.extend_from_slice(src);
        self.rows = rows;
        Ok(())
    }

    fn write(&self, w: &mut Vec<u8>) {
        w.extend_from_slice(&self.data);
    }

    fn push_default(&mut self) {
        self.data.resize(self.data.len() + self.n, 0);
        self.rows += 1;
    }

    fn dict_bytes(&self, k: usize) -> Option<&[u8]> {
        Some(self.get(k))
    }

    fn len(&self) -> usize {
        self.rows
    }

    fn clear(&mut self) {
        self.data.clear();
        self.rows = 0;
    }

    fn truncate(&mut self, rows: usize) {
        self.rows = self.rows.min(rows);
        self.data.truncate(self.rows * self.n);
    }

    fn encoded_len(&self) -> usize {
        self.data.len()
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        let (n, rows) = (self.n, pick.len());
        budget.charge(rows.saturating_mul(n))?;
        let mut data = Vec::with_capacity(rows.saturating_mul(n));
        pick.runs(|s, e| data.extend_from_slice(&self.data[s * n..e * n]));
        self.data = data;
        self.rows = rows;
        Ok(())
    }

    fn accepts(&self, t: &ChType) -> bool {
        match &*t.resolved() {
            ChType::FixedString(n) => *n == self.n,
            ChType::Ipv6 => self.n == 16,
            _ => false,
        }
    }

    fn type_name(&self) -> String {
        format!("FixedStr({})", self.n)
    }
}
