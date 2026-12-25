//! `JSON(...)`: an object per row, stored as typed paths (declared in the
//! type, a column each), dynamic paths (a [`Dynamic`] each, listed per block
//! in the prefix) and shared data (`Map(String, String)`: per row, paths past
//! `max_dynamic_paths` and their values, each a binary type then a binary
//! value; see [`decode_shared`](super::decode_shared)).
//!
//! The prefix gives the serialization version: V1 (`0`) writes
//! `max_dynamic_paths` then the dynamic paths, V2 (`2`) only the paths; then
//! the typed paths' prefixes, the dynamic paths' prefixes and the shared
//! data's. The data follows in the same order.

use std::borrow::Cow;
use std::collections::HashSet;

use super::any::TypeDefault;
use super::kinds::{Budget, Pick, Rollback};
use super::shared::{SharedWriters, encode_shared, write_value, write_value_type};
use super::variant::replaced;
use super::{AnyColumn, BadEnum, Column, DynValue, Dynamic, Map, Str, StrLayout};
use crate::codec::reader::Reader;
use crate::codec::types::{ChType, DEFAULT_DYNAMIC_PATHS, JsonParams, MAX_DYNAMIC_PATHS, MAX_LEN};
use crate::codec::write::{put_string, put_uvarint};
use crate::error::{DecodeError, Error};

const V1: u64 = 0;
const STRING: u64 = 1;
const V2: u64 = 2;
const FLATTENED: u64 = 3;
const V3: u64 = 4;

/// The value of a path in a row of a [`Json`] column.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum JsonValue<'a> {
    /// The row has no value for the path.
    Null,
    /// Row `row` of `col`, a column of type `ty`.
    Typed {
        ty: &'a ChType,
        col: &'a AnyColumn,
        row: usize,
    },
    /// A value of the shared data or of a dynamic path's shared variant,
    /// still binary-encoded with its type;
    /// [`decode_shared`](super::decode_shared) decodes it.
    Shared(&'a [u8]),
}

impl<'a> From<DynValue<'a>> for JsonValue<'a> {
    fn from(v: DynValue<'a>) -> Self {
        match v {
            DynValue::Null => JsonValue::Null,
            DynValue::Typed { ty, col, row } => JsonValue::Typed { ty, col, row },
            DynValue::Shared(b) => JsonValue::Shared(b),
        }
    }
}

/// A `JSON` column.
///
/// Values read from the server are in typed paths, dynamic paths (listed per
/// block) or shared data. [`push_row`](Self::push_row) adds a dynamic path
/// for each new path name until the block has the type's
/// `max_dynamic_paths`, or any shared data; the paths first pushed are the
/// dynamic ones, and any other path goes to each row's shared data, as the
/// server keeps it.
/// The first push after [`clear`](Column::clear) starts the dynamic paths
/// over.
#[derive(Debug, Clone)]
pub struct Json {
    params: JsonParams,
    /// A column per typed path, in `params.typed_paths` order.
    typed: Vec<AnyColumn>,
    /// The default of each typed path.
    defaults: Vec<TypeDefault>,
    /// Sorted by path bytes, as the server lists them.
    dynamic: Vec<DynPath>,
    shared: Map<Str, Str>,
    /// The layout reads take, for the dynamic paths of the next block too.
    layout: StrLayout,
    /// The types of values given for the shared data.
    writers: SharedWriters,
}

/// A dynamic path and its column.
#[derive(Debug, Clone)]
struct DynPath {
    /// The path, with `U+FFFD` for bytes that are not UTF-8.
    name: String,
    /// The path's bytes when they are not UTF-8; written back as they came.
    raw: Option<Vec<u8>>,
    /// The row whose push added it; 0 for one of the block read. Until that
    /// row is whole, `col` holds its value alone.
    added: usize,
    col: Dynamic,
}

impl DynPath {
    fn bytes(&self) -> &[u8] {
        self.raw.as_deref().unwrap_or(self.name.as_bytes())
    }
}

impl Json {
    pub(crate) fn new(params: &JsonParams) -> Result<Self, Error> {
        let typed = params
            .typed_paths
            .iter()
            .map(|(_, t)| AnyColumn::for_type(t))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            params: params.clone(),
            typed,
            defaults: params
                .typed_paths
                .iter()
                .map(|(_, t)| TypeDefault::of(t))
                .collect(),
            dynamic: Vec::new(),
            // Written in the old layout whatever the revision.
            shared: {
                let mut shared = Map::new(Str::new(), Str::new());
                shared.set_layout(StrLayout::Inline);
                shared
            },
            layout: StrLayout::Inline,
            writers: SharedWriters::default(),
        })
    }

    /// The typed paths, then the dynamic paths of the block, in wire order.
    /// Paths only in the shared data are not listed.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        let typed = self.params.typed_paths.iter().map(|(p, _)| p.as_str());
        typed.chain(self.dynamic.iter().map(|p| p.name.as_str()))
    }

    /// The paths and values of row `i`'s shared data, as bytes. Panics when
    /// `i >= len()`.
    pub fn shared(&self, i: usize) -> impl Iterator<Item = (&[u8], &[u8])> {
        self.shared
            .range(i)
            .map(|j| (self.shared.keys().get(j), self.shared.values().get(j)))
    }

    /// The value of `path` in row `i`: from a typed path, else a dynamic
    /// path, else the row's shared data. [`JsonValue::Null`] when the row
    /// has none. Panics when `i >= len()`.
    pub fn get(&self, path: &str, i: usize) -> JsonValue<'_> {
        assert!(i < self.len(), "row {i} out of range ({} rows)", self.len());
        if let Some(k) = self.typed_index(path) {
            return JsonValue::Typed {
                ty: &self.params.typed_paths[k].1,
                col: &self.typed[k],
                row: i,
            };
        }
        if let Ok(k) = self.dynamic_index(path) {
            return self.dynamic[k].col.get(i).into();
        }
        // A path that is not UTF-8 matches its name with U+FFFD.
        self.shared(i)
            .find(|(p, _)| {
                *p == path.as_bytes()
                    || (std::str::from_utf8(p).is_err() && String::from_utf8_lossy(p) == path)
            })
            .map_or(JsonValue::Null, |(_, v)| JsonValue::Shared(v))
    }

    /// Appends a row: `f` gives the row's values through [`JsonRow`]. Typed
    /// paths it leaves out get their type's default, other paths are
    /// absent. On error the column is unchanged; a [`JsonRow`] call that
    /// fails leaves the row as it was before it.
    pub fn push_row(
        &mut self,
        f: impl FnOnce(&mut JsonRow<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        // An empty column starts a block: its paths are those pushed from now.
        let old = self.is_empty().then(|| std::mem::take(&mut self.dynamic));
        let rows = self.len();
        let mut row = JsonRow {
            rows,
            typed_seen: vec![false; self.typed.len()],
            shared: Vec::new(),
            json: self,
            old,
            whole: false,
        };
        f(&mut row)?;
        // The server keeps a row's shared data sorted by path.
        row.shared.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if let Some(w) = row.shared.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(Error::Usage(format!("JSON path {} is given twice", w[0].0)));
        }
        row.whole = true;
        let typed_seen = std::mem::take(&mut row.typed_seen);
        let shared = std::mem::take(&mut row.shared);
        drop(row);
        for ((c, default), seen) in self.typed.iter_mut().zip(&self.defaults).zip(typed_seen) {
            if !seen {
                // A callback may have put another column in the place.
                c.set_default(default);
                c.push_default();
            }
        }
        for p in &mut self.dynamic {
            if p.added == rows && rows > 0 {
                p.col.lead_nulls(rows);
            } else if p.col.len() == rows {
                p.col.push_null();
            }
        }
        for (path, value) in &shared {
            self.shared.keys_mut().push(path.as_bytes());
            self.shared.values_mut().push(value);
        }
        self.shared.push_row(shared.len());
        Ok(())
    }

    /// The dynamic paths and the shared data to write, when the block has more
    /// paths than the type's `max_dynamic_paths`, as one read may: several
    /// such blocks make a server before 26.8 fail or stop. Those past the
    /// limit go to the shared data of their rows, and first any path that some
    /// row has there already.
    #[allow(clippy::type_complexity)]
    fn limited(&self) -> Result<Option<(Vec<&DynPath>, Map<Str, Str>)>, Error> {
        let max = self.max_paths();
        if self.dynamic.len() <= max {
            return Ok(None);
        }
        let in_shared: HashSet<&[u8]> = (0..self.shared.keys().len())
            .map(|j| self.shared.keys().get(j))
            .collect();
        let (mut kept, mut moved) = (Vec::new(), Vec::new());
        for p in &self.dynamic {
            if kept.len() < max && !in_shared.contains(p.bytes()) {
                kept.push(p);
            } else {
                moved.push(p);
            }
        }
        let mut shared = Map::new(Str::default(), Str::default());
        for i in 0..self.len() {
            let mut row: Vec<(&[u8], Cow<'_, [u8]>)> =
                self.shared(i).map(|(p, v)| (p, v.into())).collect();
            for p in &moved {
                let value = match p.col.get(i) {
                    DynValue::Null => continue,
                    DynValue::Shared(b) => b.into(),
                    DynValue::Typed { ty, col, row } => p
                        .col
                        .check_shareable(i)
                        .and_then(|()| encode_shared(ty, col, row))
                        .map_err(|e| {
                            e.at(format_args!(
                                "JSON path {}, past max_dynamic_paths={max}",
                                p.name
                            ))
                        })?
                        .into(),
                };
                row.push((p.bytes(), value));
            }
            // The server looks a path up in a sorted row.
            row.sort_by_key(|(p, _)| *p);
            if let Some(w) = row.windows(2).find(|w| w[0].0 == w[1].0) {
                return Err(Error::Usage(format!(
                    "JSON path {} is twice in row {i}",
                    String::from_utf8_lossy(w[0].0)
                )));
            }
            for (path, value) in &row {
                shared.keys_mut().push(path);
                shared.values_mut().push(value);
            }
            shared.push_row(row.len());
        }
        Ok(Some((kept, shared)))
    }

    /// The dynamic paths past which a push adds no more: the type's
    /// `max_dynamic_paths`. A block read may have more, see
    /// [`limited`](Self::limited).
    fn max_paths(&self) -> usize {
        self.params
            .max_dynamic_paths
            .unwrap_or(DEFAULT_DYNAMIC_PATHS)
            .min(MAX_DYNAMIC_PATHS) as usize
    }

    /// Writes row `i` in binary (RowBinary) encoding: the number of paths,
    /// then each path and its value; a typed path's value in its type, any
    /// other as a binary type and a value of it. The server's order: typed
    /// paths, dynamic paths that are not NULL, then the shared data.
    pub(crate) fn write_binary(&self, i: usize, w: &mut Vec<u8>) -> Result<(), Error> {
        let set: Vec<&DynPath> = self
            .dynamic
            .iter()
            .filter(|p| !matches!(p.col.get(i), DynValue::Null))
            .collect();
        let shared = self.shared.range(i);
        put_uvarint(w, (self.typed.len() + set.len() + shared.len()) as u64);
        for ((path, ty), col) in self.params.typed_paths.iter().zip(&self.typed) {
            put_string(w, path.as_bytes());
            write_value(ty, col, i, w)?;
        }
        for p in set {
            put_string(w, p.bytes());
            match p.col.get(i) {
                DynValue::Typed { ty, col, row } => {
                    p.col
                        .check_shareable(i)
                        .and_then(|()| write_value_type(ty, w))
                        .map_err(|e| e.at(format_args!("JSON path {}", p.name)))?;
                    write_value(ty, col, row, w)?;
                }
                DynValue::Shared(b) => w.extend_from_slice(b),
                DynValue::Null => unreachable!("NULL paths are left out"),
            }
        }
        for j in shared {
            put_string(w, self.shared.keys().get(j));
            w.extend_from_slice(self.shared.values().get(j));
        }
        Ok(())
    }

    /// The column's type parameters.
    pub(crate) fn params(&self) -> &JsonParams {
        &self.params
    }

    fn typed_index(&self, path: &str) -> Option<usize> {
        self.params
            .typed_paths
            .binary_search_by(|(p, _)| p.as_str().cmp(path))
            .ok()
    }

    /// The dynamic path named `path` (by its bytes, or by its name when its
    /// bytes are not UTF-8), else where a path of these bytes would go.
    fn dynamic_index(&self, path: &str) -> Result<usize, usize> {
        self.dynamic
            .binary_search_by(|p| p.bytes().cmp(path.as_bytes()))
            .or_else(|at| {
                self.dynamic
                    .iter()
                    .position(|p| p.raw.is_some() && p.name == path)
                    .ok_or(at)
            })
    }
}

/// The values of a row being pushed by [`Json::push_row`].
pub struct JsonRow<'a> {
    json: &'a mut Json,
    rows: usize,
    typed_seen: Vec<bool>,
    /// The row's paths past the dynamic ones, each with its binary type
    /// and value.
    shared: Vec<(String, Vec<u8>)>,
    /// The dynamic paths of the block before, when this row starts one.
    old: Option<Vec<DynPath>>,
    /// Whether the column keeps the row.
    whole: bool,
}

/// Rolls back a row that failed, or whose push panicked.
impl Drop for JsonRow<'_> {
    fn drop(&mut self) {
        if !self.whole {
            self.json.truncate(self.rows);
            if let Some(old) = self.old.take() {
                self.json.dynamic = old;
            }
        }
    }
}

impl JsonRow<'_> {
    /// The column's type parameters.
    pub(crate) fn params(&self) -> &JsonParams {
        &self.json.params
    }

    /// Sets typed path `path`: `f` pushes exactly one value to its column.
    ///
    /// [`Error::Schema`] when the type has no typed path `path`;
    /// [`Error::Usage`] when it is given twice or `f` pushes some other
    /// number of values.
    pub fn typed(
        &mut self,
        path: &str,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Some(k) = self.json.typed_index(path) else {
            return Err(Error::Schema {
                column: path.into(),
                expected: format!("typed path {path}"),
                got: self.json.type_name(),
            });
        };
        if self.typed_seen[k] {
            return Err(Error::Usage(format!("JSON path {path} is given twice")));
        }
        let rows = self.rows;
        let value = Rollback {
            col: &mut self.json.typed[k],
            rows,
        };
        f(value.col)?;
        let n = value.col.len();
        if n != rows + 1 {
            return Err(Error::Usage(format!(
                "a JSON row must push 1 value to path {path}; it went from {rows} to {n}"
            )));
        }
        std::mem::forget(value);
        self.typed_seen[k] = true;
        Ok(())
    }

    /// Sets dynamic path `path` to a value of type `type_name`, as
    /// [`Dynamic::push`] does. A path new to a block that already has
    /// `max_dynamic_paths` dynamic paths, or shared data, goes to the row's
    /// shared data.
    ///
    /// [`Error::Usage`] when `path` is a typed path or is given twice (for a
    /// path of the shared data, from [`Json::push_row`] once the row is
    /// whole), or as `Dynamic::push`.
    ///
    /// The server takes shared data without a look at its types, and then
    /// fails on every read of a value whose type it does not know. So for a
    /// value bound for the shared data it is also [`Error::Usage`] when no
    /// server has the type (`Array(Nullable(Array(Int8)))`, a Tuple with an
    /// element name twice, `JSON(a IntervalDay)`), or when
    /// [`decode_shared`](super::decode_shared) would refuse the value, and
    /// [`Error::Unsupported`] when the type has no binary encoding
    /// (`SimpleAggregateFunction`). Not checked, so for the caller to get
    /// right: that a time zone exists, that a `SKIP REGEXP` compiles and
    /// matches no typed path, and that the server's version has the type:
    /// `BFloat16`, `Time` and `Time64` are not in 24.8, `Nullable(Tuple(..))`
    /// not in 25.8, a `JSON` of more than 1,000 typed paths not in 26.3 and
    /// 26.8, a Tuple element named `null` not in 26.8. And 26.3 reads a type
    /// of more than 1,000 parts, such as a `JSON` of 1,000 typed paths, only
    /// with a higher `input_format_binary_max_type_complexity`.
    pub fn dynamic(
        &mut self,
        path: &str,
        type_name: &str,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.json.typed_index(path).is_some() {
            return Err(Error::Usage(format!(
                "JSON path {path} is a typed path of {}",
                self.json.type_name()
            )));
        }
        let k = match self.json.dynamic_index(path) {
            Ok(k)
                if self.json.dynamic[k].col.len() > self.rows
                    || (self.json.dynamic[k].added == self.rows && self.rows > 0) =>
            {
                return Err(Error::Usage(format!("JSON path {path} is given twice")));
            }
            Ok(k) => k,
            // The rows the column has may hold the path in their shared data.
            Err(_)
                if self.json.dynamic.len() >= self.json.max_paths()
                    || !self.json.shared.keys().is_empty() =>
            {
                return self.shared(path, type_name, f);
            }
            Err(k) => {
                let mut d = Dynamic::new(self.json.params.max_dynamic_types);
                d.set_layout(self.json.layout);
                d.push(type_name, f)?;
                self.json.dynamic.insert(
                    k,
                    DynPath {
                        name: path.into(),
                        raw: None,
                        added: self.rows,
                        col: d,
                    },
                );
                return Ok(());
            }
        };
        self.json.dynamic[k].col.push(type_name, f)
    }

    /// Puts `path` in the row's shared data: the value `f` pushes, as a
    /// binary type and a value of it.
    fn shared(
        &mut self,
        path: &str,
        type_name: &str,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let value = self.json.writers.write(type_name, f)?;
        self.shared.push((path.into(), value));
        Ok(())
    }
}

/// The dynamic paths to write: those of [`Json::limited`], else `all`.
fn paths<'a>(
    limited: &'a Option<(Vec<&'a DynPath>, Map<Str, Str>)>,
    all: &'a [DynPath],
) -> impl Iterator<Item = &'a DynPath> {
    let (kept, all) = match limited {
        Some((kept, _)) => (&kept[..], &[][..]),
        None => (&[][..], all),
    };
    kept.iter().copied().chain(all)
}

/// A path's bytes, their length bounded as a type string's.
fn path_bytes<'a>(r: &mut Reader<'a>) -> Result<&'a [u8], DecodeError> {
    let len = r.uvarint()?;
    if len > MAX_LEN as u64 {
        return Err(DecodeError::Limit {
            what: "JSON path length",
            value: len,
            max: MAX_LEN as u64,
        });
    }
    r.bytes(len as usize)
}

#[allow(private_interfaces)]
impl Column for Json {
    fn read_prefix(&mut self, r: &mut Reader<'_>) -> Result<(), DecodeError> {
        let unsupported = |what: &str, setting: &str| {
            Err(DecodeError::Unsupported(format!(
                "the {what} JSON serialization ({setting})"
            )))
        };
        // V1 gives the block's max_dynamic_paths, which may pass the type's
        // (a block this crate wrote); V2 gives none, and a block may then
        // hold more paths than the type's.
        let max = match r.u64()? {
            V1 => {
                let max = r.uvarint()?;
                if max > u64::from(MAX_DYNAMIC_PATHS) {
                    return Err(DecodeError::Limit {
                        what: "JSON max_dynamic_paths",
                        value: max,
                        max: u64::from(MAX_DYNAMIC_PATHS),
                    });
                }
                max
            }
            V2 => u64::from(MAX_DYNAMIC_PATHS),
            STRING => return unsupported("String", "output_format_native_write_json_as_string"),
            FLATTENED => {
                return unsupported(
                    "flattened",
                    "output_format_native_use_flattened_dynamic_and_json_serialization",
                );
            }
            V3 => return unsupported("V3", "object_serialization_version"),
            v => {
                return Err(DecodeError::Corrupt(format!(
                    "unknown JSON serialization version {v}"
                )));
            }
        };
        let n = r.uvarint()?;
        if n > max {
            return Err(DecodeError::Corrupt(format!(
                "JSON lists {n} dynamic paths, more than its max_dynamic_paths {max}"
            )));
        }
        let mut dynamic: Vec<DynPath> = Vec::new();
        for _ in 0..n {
            let bytes = path_bytes(r)?;
            let name = String::from_utf8_lossy(bytes);
            if dynamic.last().is_some_and(|p| p.bytes() >= bytes) {
                return Err(DecodeError::Corrupt(format!(
                    "JSON dynamic path {name} is out of order or repeated"
                )));
            }
            if self.typed_index(&name).is_some() {
                return Err(DecodeError::Corrupt(format!(
                    "JSON dynamic path {name} is also a typed path"
                )));
            }
            let mut col = Dynamic::new(self.params.max_dynamic_types);
            col.set_layout(self.layout);
            dynamic.push(DynPath {
                raw: (name.as_bytes() != bytes).then(|| bytes.to_vec()),
                name: name.into_owned(),
                added: 0,
                col,
            });
        }
        // Paths that are not UTF-8 must not read as another path.
        if dynamic.iter().any(|p| p.raw.is_some()) {
            let mut names: Vec<&str> = dynamic.iter().map(|p| p.name.as_str()).collect();
            names.sort_unstable();
            if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
                return Err(DecodeError::Corrupt(format!(
                    "JSON dynamic paths that are not UTF-8 read as the same path {}",
                    w[0]
                )));
            }
        }
        for c in &mut self.typed {
            c.read_prefix(r)?;
        }
        for p in &mut dynamic {
            p.col.read_prefix(r)?;
        }
        self.shared.read_prefix(r)?;
        self.dynamic = dynamic;
        Ok(())
    }

    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        for c in &mut self.typed {
            c.read(r, rows)?;
        }
        for p in &mut self.dynamic {
            p.col.read(r, rows)?;
        }
        self.shared.read(r, rows)
    }

    /// V1; as the server writes it, `max_dynamic_paths` is the number of
    /// dynamic paths.
    fn write_prefix(&self, w: &mut Vec<u8>) {
        // `check_write` gave the error.
        let limited = self.limited().ok().flatten();
        let dynamic = || paths(&limited, &self.dynamic);
        let n = dynamic().count() as u64;
        w.extend_from_slice(&V1.to_le_bytes());
        put_uvarint(w, n);
        put_uvarint(w, n);
        for p in dynamic() {
            put_string(w, p.bytes());
        }
        self.typed.iter().for_each(|c| c.write_prefix(w));
        dynamic().for_each(|p| p.col.write_prefix(w));
        self.shared.write_prefix(w);
    }

    fn write(&self, w: &mut Vec<u8>) {
        self.write_layout(w, StrLayout::Inline);
    }

    /// Not for the shared data, which keeps the old layout.
    fn set_layout(&mut self, layout: StrLayout) {
        self.layout = layout;
        self.typed.iter_mut().for_each(|c| c.set_layout(layout));
        self.dynamic
            .iter_mut()
            .for_each(|p| p.col.set_layout(layout));
    }

    fn write_layout(&self, w: &mut Vec<u8>, layout: StrLayout) {
        let limited = self.limited().ok().flatten();
        self.typed.iter().for_each(|c| c.write_layout(w, layout));
        paths(&limited, &self.dynamic).for_each(|p| p.col.write_layout(w, layout));
        limited.as_ref().map_or(&self.shared, |(_, s)| s).write(w);
    }

    /// An empty object.
    fn push_default(&mut self) {
        let _ = self.push_row(|_| Ok(()));
    }

    fn len(&self) -> usize {
        self.shared.len()
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        for c in &mut self.typed {
            c.take_rows(pick, budget)?;
        }
        for p in &mut self.dynamic {
            p.added = 0;
            p.col.take_rows(pick, budget)?;
        }
        self.shared.take_rows(pick, budget)
    }

    /// Keeps the dynamic paths until the next push.
    fn clear(&mut self) {
        self.typed.iter_mut().for_each(Column::clear);
        self.dynamic.iter_mut().for_each(|p| p.col.clear());
        self.shared.clear();
    }

    // The typed paths even when no row is dropped: one may hold part of a
    // value. A Dynamic rolls its own back.
    fn truncate(&mut self, rows: usize) {
        let rows = rows.min(self.len());
        self.typed.iter_mut().for_each(|c| c.truncate(rows));
        self.dynamic.retain_mut(|p| {
            // One the row being pushed added may have fewer rows.
            if p.col.len() <= rows && (rows == 0 || p.added < rows) {
                return true;
            }
            p.col.truncate(rows);
            p.added < rows
        });
        self.shared.truncate(rows);
    }

    fn consistent(&self) -> bool {
        let n = self.len();
        self.typed.iter().all(|c| c.len() == n && c.consistent())
            && self
                .dynamic
                .iter()
                .all(|p| p.col.len() == n && p.col.consistent())
            && self.shared.consistent()
    }

    fn check_write(&self, server: Option<(u64, u64)>) -> Result<(), Error> {
        for ((path, t), c) in self.params.typed_paths.iter().zip(&self.typed) {
            if !c.accepts(t) {
                return Err(replaced(&format!("JSON path {path}"), c));
            }
            c.check_write(server)?;
        }
        for p in &self.dynamic {
            p.col
                .check_write(server)
                .map_err(|e| e.at(format_args!("JSON path {}", p.name)))?;
        }
        // A shared value has all paths in it.
        if server.is_some() {
            self.limited()?;
        }
        Ok(())
    }

    /// Not the shared data: a push checks its own.
    fn check_values(&self, t: &ChType, bad: &mut BadEnum<'_>) -> Result<(), Error> {
        for ((_, t), c) in self.params.typed_paths.iter().zip(&self.typed) {
            c.check_values(t, bad)?;
        }
        self.dynamic
            .iter()
            .try_for_each(|p| p.col.check_values(t, bad))
    }

    fn encoded_len(&self) -> usize {
        let paths: usize = self.dynamic.iter().map(|p| p.bytes().len() + 10).sum();
        let typed: usize = self.typed.iter().map(Column::encoded_len).sum();
        let dynamic: usize = self.dynamic.iter().map(|p| p.col.encoded_len()).sum();
        8 + 20 + paths + typed + dynamic + self.shared.encoded_len()
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::Json(p) if *p == self.params)
    }

    fn type_name(&self) -> String {
        ChType::Json(self.params.clone()).to_string()
    }
}
