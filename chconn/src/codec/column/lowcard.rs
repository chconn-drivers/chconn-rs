//! `LowCardinality(T)`: a dictionary of distinct values plus per-row keys.

use std::collections::HashMap;

use foldhash::fast::RandomState;

use super::kinds::{Budget, Pick, Rollback};
use super::{AnyColumn, Column, Str, StrLayout, fit};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::codec::write::put_u64;
use crate::error::{DecodeError, Error};

const KEYS_VERSION: u64 = 1;
const NEED_GLOBAL_DICTIONARY: u64 = 1 << 8;
const HAS_ADDITIONAL_KEYS: u64 = 1 << 9;
const NEED_UPDATE_DICTIONARY: u64 = 1 << 10;

/// A `LowCardinality(T)` column. For `LowCardinality(Nullable(T))` the
/// dictionary is a `Nullable` column and key 0 is NULL.
///
/// Dictionaries shared between blocks are not supported.
#[derive(Debug, Clone, Default)]
pub struct LowCardinality<C: Column> {
    dict: C,
    keys: Vec<u32>,
    /// Value → key of the first `indexed` entries of `dict`, used by `push`,
    /// which indexes the rest when it misses a value.
    index: HashMap<Vec<u8>, u32, RandomState>,
    indexed: usize,
    /// Dictionary key of the default value pushed by `push_default`, if any.
    default_key: Option<u32>,
    /// The rows that added the last `added.len()` dictionary entries, which
    /// `truncate` drops with them.
    added: Vec<usize>,
}

impl<C: Column> LowCardinality<C> {
    pub fn new(mut dict: C) -> Self {
        // Written in the old layout whatever the revision.
        dict.set_layout(StrLayout::Inline);
        Self {
            dict,
            keys: Vec::new(),
            index: HashMap::default(),
            indexed: 0,
            default_key: None,
            added: Vec::new(),
        }
    }

    /// The dictionary: distinct values, except those
    /// [`push_value`](LowCardinality::push_value) added, one per row.
    pub fn dict(&self) -> &C {
        &self.dict
    }

    /// Row `i`'s index into [`dict`](Self::dict); 0 is NULL when the dictionary
    /// is `Nullable`. Panics when `i >= len()`.
    pub fn key(&self, i: usize) -> usize {
        self.keys[i] as usize
    }

    pub fn keys(&self) -> &[u32] {
        &self.keys
    }

    /// Appends a NULL row (key 0) when the dictionary is `Nullable`; `false`,
    /// with nothing appended, otherwise.
    pub fn push_null(&mut self) -> bool {
        if !self.dict.is_nullable() {
            return false;
        }
        self.push_default();
        true
    }

    /// Records the last dictionary entry as added by the row being pushed,
    /// and returns its key.
    fn add_last(&mut self) -> u32 {
        let k = u32::try_from(self.dict.len() - 1).expect("dictionary exceeds u32 keys");
        self.added.push(self.keys.len());
        k
    }

    /// The first entry of a dictionary of strings with value `v`. Indexes
    /// the entries not indexed yet when it is not among the others.
    fn find(&mut self, v: &[u8]) -> Option<u32> {
        if let Some(&k) = self.index.get(v) {
            return Some(k);
        }
        if self.indexed == self.dict.len() {
            return None;
        }
        self.index_rest();
        self.index.get(v).copied()
    }

    /// Indexes the entries not indexed yet.
    fn index_rest(&mut self) {
        let n = self.dict.len();
        for k in self.indexed..n {
            if let Some(v) = self.dict.dict_bytes(k) {
                self.index.entry(v.to_vec()).or_insert(k as u32);
            }
        }
        self.indexed = n;
    }

    /// How many entries are indexed.
    #[cfg(test)]
    pub(crate) fn indexed(&self) -> usize {
        self.indexed
    }

    /// The dictionary and the keys, for the row read to swap out a block's
    /// buffers and back (see [`crate::row::fast`]).
    pub(crate) fn parts_mut(&mut self) -> (&mut C, &mut Vec<u32>) {
        (&mut self.dict, &mut self.keys)
    }
}

impl LowCardinality<Str> {
    /// Row `i` as raw bytes. Panics when `i >= len()`.
    pub fn get(&self, i: usize) -> &[u8] {
        self.dict.get(self.keys[i] as usize)
    }

    /// Appends a row, adding `v` to the dictionary the first time it is seen.
    pub fn push(&mut self, v: &[u8]) {
        if let Some(k) = self.find(v) {
            self.keys.push(k);
            return;
        }
        let k = u32::try_from(self.dict.len()).expect("dictionary exceeds u32 keys");
        self.dict.push(v);
        self.index.insert(v.to_vec(), k);
        self.indexed = self.dict.len();
        self.added.push(self.keys.len());
        self.keys.push(k);
    }
}

/// Whether a dictionary is a `String` or `Nullable(String)` one.
fn has_str_dict(dict: &AnyColumn) -> bool {
    match dict {
        AnyColumn::Str(_) => true,
        AnyColumn::Nullable(n) => matches!(n.inner(), AnyColumn::Str(_)),
        _ => false,
    }
}

impl LowCardinality<AnyColumn> {
    /// [`push_value`](Self::push_value) for an `f` that pushes one value, which
    /// is added to the dictionary the first time it is seen.
    pub(crate) fn push_one<E>(
        &mut self,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), E>,
    ) -> Result<(), E> {
        let last = self.push_to_dict(f)?;
        let first = |c: &Self| c.index.get(c.dict.dict_bytes(last)?).copied();
        let k = first(self).or_else(|| {
            self.index_rest();
            first(self)
        });
        match k {
            Some(k) if (k as usize) < last => {
                self.dict.truncate(last);
                self.indexed = self.indexed.min(last);
                self.keys.push(k);
            }
            _ => {
                let k = self.add_last();
                self.keys.push(k);
            }
        }
        Ok(())
    }

    /// Appends the value `f` pushes to the dictionary, for a `Nullable` one to
    /// its inner column, and returns its entry. On an error nothing is appended.
    fn push_to_dict<E>(
        &mut self,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), E>,
    ) -> Result<usize, E> {
        let dict = Rollback {
            rows: self.dict.len(),
            col: &mut self.dict,
        };
        match &mut *dict.col {
            AnyColumn::Nullable(n) => {
                // Key 0 of a Nullable dictionary is NULL.
                if n.is_empty() {
                    n.push_null();
                }
                n.try_push_with(f)
            }
            d => f(d),
        }?;
        std::mem::forget(dict);
        Ok(self.dict.len() - 1)
    }

    /// Appends a `String` row, or a non-NULL row when the dictionary is
    /// `Nullable(String)`, adding `v` to the dictionary the first time it is
    /// seen.
    ///
    /// `false`, with nothing appended, when the dictionary is of another
    /// type (such as `FixedString`): this is how a column built by
    /// [`AnyColumn::for_type`] for `LowCardinality(String)` or
    /// `LowCardinality(Nullable(String))` is filled.
    pub fn push_bytes(&mut self, v: &[u8]) -> bool {
        if !has_str_dict(&self.dict) {
            return false;
        }
        if let Some(k) = self.find(v) {
            self.keys.push(k);
            return true;
        }
        match &mut self.dict {
            AnyColumn::Nullable(n) => {
                // Key 0 of a Nullable dictionary is NULL.
                if n.is_empty() {
                    n.push_null();
                }
                n.push_with(|c| {
                    if let AnyColumn::Str(s) = c {
                        s.push(v);
                    }
                });
            }
            AnyColumn::Str(s) => s.push(v),
            _ => return false,
        }
        self.indexed = self.dict.len();
        let k = u32::try_from(self.indexed - 1).expect("dictionary exceeds u32 keys");
        self.index.insert(v.to_vec(), k);
        self.added.push(self.keys.len());
        self.keys.push(k);
        true
    }
}

impl LowCardinality<AnyColumn> {
    /// Appends a row whose value `f` pushes, as exactly one value, to the
    /// dictionary, of any type: for a `Nullable` dictionary, to its inner
    /// column. Each row so pushed adds a dictionary entry; [`push_bytes`]
    /// adds a `String` once. On an error nothing is appended.
    ///
    /// [`push_bytes`]: Self::push_bytes
    pub fn push_value(
        &mut self,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.push_to_dict(|c| {
            let before = c.len();
            f(c)?;
            if c.len() == before + 1 {
                Ok(())
            } else {
                Err(Error::Usage(
                    "push_value must push exactly one value".into(),
                ))
            }
        })?;
        let k = self.add_last();
        self.keys.push(k);
        Ok(())
    }
}

/// Key width code ClickHouse (and chconn) write: `floor(log2(n) / 8)`, so UInt8
/// below 256 keys, UInt16 below 65 536, else UInt32.
fn key_kind(dict_len: usize) -> u64 {
    match dict_len {
        0..=255 => 0,
        256..=65_535 => 1,
        _ => 2,
    }
}

impl<C: Column> LowCardinality<C> {
    /// [`Column::read`], or with `more` [`Column::read_more`].
    fn read_rows(
        &mut self,
        r: &mut Reader<'_>,
        rows: usize,
        more: bool,
    ) -> Result<(), DecodeError> {
        self.index.clear();
        self.indexed = 0;
        self.default_key = None;
        self.added.clear();
        if rows == 0 {
            self.keys.clear();
            self.dict.clear();
            return Ok(());
        }
        let flags = r.u64()?;
        if flags & NEED_GLOBAL_DICTIONARY != 0 {
            return Err(DecodeError::Unsupported(
                "LowCardinality global dictionaries".into(),
            ));
        }
        if flags & HAS_ADDITIONAL_KEYS == 0 {
            return Err(DecodeError::Unsupported(
                "LowCardinality block without additional keys".into(),
            ));
        }
        let kind = flags & 0xff;
        if kind > 3 {
            return Err(DecodeError::Corrupt(format!(
                "invalid LowCardinality key type {kind}"
            )));
        }
        let key_count = r.u64()?;
        if key_count > u64::from(u32::MAX) {
            return Err(DecodeError::Corrupt(format!(
                "LowCardinality key count {key_count} too large"
            )));
        }
        // Every dictionary entry takes at least one byte (the parser rejects
        // the one zero-width type, FixedString(0)), so a larger claim cannot
        // be satisfied yet; checking it here keeps the claim from sizing
        // anything, such as a Nullable dictionary's null map.
        let key_count = key_count as usize;
        if key_count > r.remaining() {
            return Err(DecodeError::NeedMore(key_count - r.remaining()));
        }
        if more {
            self.dict.read_dict_more(r, key_count)?;
        } else {
            self.dict.read_dict(r, key_count)?;
        }
        let count = r.u64()?;
        if count != rows as u64 {
            return Err(DecodeError::Corrupt(format!(
                "LowCardinality index count {count} does not match {rows} rows"
            )));
        }
        let width = 1usize << kind;
        let Some(n) = rows.checked_mul(width) else {
            return Err(DecodeError::Corrupt("row count × width overflows".into()));
        };
        let src = r.bytes(n)?;
        fit(&mut self.keys, rows);
        self.keys.reserve(rows);
        match kind {
            0 => self.keys.extend(src.iter().map(|&b| u32::from(b))),
            1 => self.keys.extend(
                src.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u32::from(u16::from_le_bytes(c))),
            ),
            2 => self.keys.extend(
                src.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&c| u32::from_le_bytes(c)),
            ),
            _ => {
                for &c in src.as_chunks::<8>().0 {
                    let k = u64::from_le_bytes(c);
                    let k = u32::try_from(k).map_err(|_| {
                        DecodeError::Corrupt(format!("LowCardinality index {k} too large"))
                    })?;
                    self.keys.push(k);
                }
            }
        }
        if let Some(&bad) = self.keys.iter().find(|&&k| k as usize >= key_count) {
            return Err(DecodeError::Corrupt(format!(
                "LowCardinality index {bad} out of range for {key_count} keys"
            )));
        }
        Ok(())
    }
}

#[allow(private_interfaces)]
impl<C: Column> Column for LowCardinality<C> {
    fn read_prefix(&mut self, r: &mut Reader<'_>) -> Result<(), DecodeError> {
        let version = r.u64()?;
        if version != KEYS_VERSION {
            return Err(DecodeError::Unsupported(format!(
                "LowCardinality keys serialization version {version}"
            )));
        }
        self.dict.read_prefix(r)
    }

    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        // Parts this read does not reach keep nothing for `clear_for_more`
        // or `read_more`.
        self.clear();
        self.forget_more();
        self.read_rows(r, rows, false)
    }

    fn read_more(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.read_rows(r, rows, true)
    }

    fn forget_more(&mut self) {
        self.dict.forget_more();
    }

    fn write_prefix(&self, w: &mut Vec<u8>) {
        put_u64(w, KEYS_VERSION);
        self.dict.write_prefix(w);
    }

    fn write(&self, w: &mut Vec<u8>) {
        // A block with no rows carries no keys at all.
        if self.keys.is_empty() {
            return;
        }
        let kind = key_kind(self.dict.len());
        put_u64(w, HAS_ADDITIONAL_KEYS | NEED_UPDATE_DICTIONARY | kind);
        put_u64(w, self.dict.len() as u64);
        self.dict.write_dict(w);
        put_u64(w, self.keys.len() as u64);
        match kind {
            0 => w.extend(self.keys.iter().map(|&k| k as u8)),
            1 => {
                for &k in &self.keys {
                    w.extend_from_slice(&(k as u16).to_le_bytes());
                }
            }
            _ => {
                for &k in &self.keys {
                    w.extend_from_slice(&k.to_le_bytes());
                }
            }
        }
    }

    /// The dictionary keeps the old layout.
    fn set_layout(&mut self, _layout: StrLayout) {
        self.dict.set_layout(StrLayout::Inline);
    }

    // The dictionary stays as it is.
    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        budget.charge(pick.len().saturating_mul(size_of::<u32>()))?;
        self.keys = pick.gather(&self.keys);
        self.added.clear();
        Ok(())
    }

    // Nullable: key 0 (the NULL slot, created if missing). Otherwise one shared
    // default entry, added on first use.
    fn push_default(&mut self) {
        if self.dict.is_nullable() {
            if self.dict.is_empty() {
                self.dict.push_default();
            }
            self.keys.push(0);
            return;
        }
        let k = match self.default_key {
            Some(k) => k,
            None => {
                self.dict.push_default();
                let k = self.add_last();
                self.default_key = Some(k);
                k
            }
        };
        self.keys.push(k);
    }

    fn len(&self) -> usize {
        self.keys.len()
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.dict.clear();
        self.index.clear();
        self.indexed = 0;
        self.default_key = None;
        self.added.clear();
    }

    fn clear_for_more(&mut self) {
        self.dict.clear_for_more();
        self.clear();
    }

    // With the dictionary entries the dropped rows added.
    fn truncate(&mut self, rows: usize) {
        if rows >= self.keys.len() {
            return;
        }
        let mut end = self.dict.len();
        while self.added.pop_if(|row| *row >= rows).is_some() {
            end -= 1;
            // A value pushed twice is indexed by its first entry.
            if end < self.indexed
                && let Some(v) = self.dict.dict_bytes(end)
                && self.index.get(v) == Some(&(end as u32))
            {
                self.index.remove(v);
            }
        }
        if rows == 0 {
            self.clear();
            return;
        }
        if end < self.dict.len() {
            self.dict.truncate(end);
            self.indexed = self.indexed.min(end);
            self.default_key = self.default_key.filter(|&k| (k as usize) < end);
        }
        self.keys.truncate(rows);
    }

    // The keys at their width, the dictionary, and four u64 (version,
    // flags, dictionary and key counts); a Nullable dictionary writes no
    // null map, so this over-counts it by a byte per entry.
    fn encoded_len(&self) -> usize {
        let width = 1 << key_kind(self.dict.len());
        self.keys.len() * width + self.dict.encoded_len() + 32
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::LowCardinality(i) if self.dict.accepts(i))
    }

    fn type_name(&self) -> String {
        format!("LowCardinality<{}>", self.dict.type_name())
    }
}
