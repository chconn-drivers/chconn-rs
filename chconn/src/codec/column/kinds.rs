//! Custom serialization kinds of a column (revision 54454 on), and their
//! layouts. Sparse: the rows that hold a value other than the type's
//! default, then those values. Replicated: an index per row into the values,
//! then the values.

use super::Column;
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::DecodeError;

/// The largest block a column with custom serialization may expand to, in
/// bytes of its default serialization: what a block decode buffers of one
/// column at most. Each part of a column (a `Nullable`'s null map, an
/// `Array`'s offsets and its elements, …) is held to it on its own.
pub(crate) const MAX_EXPANDED: usize = 256 * 1024 * 1024;

/// Fails when a part of a column that a sparse or replicated column expands
/// to would take more than [`MAX_EXPANDED`] bytes.
pub(crate) fn check_expanded(bytes: usize) -> Result<(), DecodeError> {
    if bytes > MAX_EXPANDED {
        return Err(DecodeError::Limit {
            what: "bytes of an expanded sparse or replicated column",
            value: bytes as u64,
            max: MAX_EXPANDED as u64,
        });
    }
    Ok(())
}

/// How a column of a block is laid out beyond its type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Kinds {
    /// Sparse: the rows holding a value, then the values.
    pub sparse: bool,
    /// Replicated: an index per row into the values.
    pub replicated: bool,
    /// A `Tuple`'s elements, each with kinds of its own; empty for every
    /// other type, and when no element has any.
    pub elements: Vec<Kinds>,
}

/// The kinds of a column without custom serialization.
pub(crate) static DEFAULT_KINDS: Kinds = Kinds {
    sparse: false,
    replicated: false,
    elements: Vec::new(),
};

// Kinds as the wire names them, in a kind stack.
const DEFAULT: u8 = 0;
const SPARSE: u8 = 1;
const DETACHED: u8 = 2;
const REPLICATED: u8 = 3;

/// The order kinds wrap each other in, innermost first: a stack is a
/// subsequence of it, starting with the default.
const CANONICAL: [u8; 4] = [DEFAULT, SPARSE, REPLICATED, DETACHED];

/// Reads a kind stack: one byte for the stacks the wire names (default,
/// sparse, detached, detached over sparse, replicated), or 5 and the kinds.
fn read_stack(r: &mut Reader<'_>) -> Result<Vec<u8>, DecodeError> {
    let stack = match r.u8()? {
        0 => vec![DEFAULT],
        1 => vec![DEFAULT, SPARSE],
        2 => vec![DEFAULT, DETACHED],
        3 => vec![DEFAULT, SPARSE, DETACHED],
        4 => vec![DEFAULT, REPLICATED],
        5 => {
            let n = r.uvarint()?;
            if n > CANONICAL.len() as u64 {
                return Err(DecodeError::Corrupt(format!(
                    "{n} serialization kinds in a kind stack"
                )));
            }
            let mut stack = Vec::with_capacity(n as usize);
            for _ in 0..n {
                match r.u8()? {
                    k @ (DEFAULT | SPARSE | DETACHED | REPLICATED) => stack.push(k),
                    k => {
                        return Err(DecodeError::Corrupt(format!(
                            "unknown serialization kind {k}"
                        )));
                    }
                }
            }
            stack
        }
        t => {
            return Err(DecodeError::Corrupt(format!(
                "unknown serialization kind stack {t}"
            )));
        }
    };
    if stack.first() != Some(&DEFAULT) {
        return Err(DecodeError::Corrupt(
            "serialization kind stack does not start with the default".into(),
        ));
    }
    let mut order = CANONICAL.iter();
    if !stack.iter().all(|k| order.any(|c| c == k)) {
        return Err(DecodeError::Corrupt(format!(
            "serialization kinds {stack:?} out of order"
        )));
    }
    Ok(stack)
}

/// Reads the kinds of a column of type `t` that has custom serialization:
/// its kind stack and, for a `Tuple`, each element's in turn. `element`: `t`
/// is a `Tuple` element, which is never replicated or detached.
pub(crate) fn read_kinds(
    r: &mut Reader<'_>,
    t: &ChType,
    element: bool,
) -> Result<Kinds, DecodeError> {
    let stack = read_stack(r)?;
    if element && stack.iter().any(|&k| k == REPLICATED || k == DETACHED) {
        return Err(DecodeError::Corrupt(format!(
            "serialization kinds {stack:?} of a Tuple element"
        )));
    }
    if stack.contains(&DETACHED) {
        // Only a server's secondary query sends these.
        return Err(DecodeError::Unsupported("detached serialization".into()));
    }
    let t = t.resolved();
    let elements = match &*t {
        ChType::Tuple(elems) => elems
            .iter()
            .map(|(_, e)| read_kinds(r, e, true))
            .collect::<Result<_, _>>()?,
        _ => Vec::new(),
    };
    Ok(Kinds {
        // The server ignores sparse where its type cannot be: a Tuple's own
        // (its elements have theirs), and on any type that does not support it.
        sparse: stack.contains(&SPARSE) && can_be_sparse(&t),
        replicated: stack.contains(&REPLICATED),
        elements,
    })
}

/// Whether a column of type `t` is read sparse when its kinds say so, as
/// the server decides it.
fn can_be_sparse(t: &ChType) -> bool {
    match t {
        // Kept for the elements.
        ChType::Tuple(_) => false,
        ChType::Nullable(inner) => {
            let inner = inner.resolved();
            !matches!(&*inner, ChType::Tuple(_)) && supports_sparse(&inner)
        }
        t => supports_sparse(t),
    }
}

/// Whether the server's type `t` has a sparse serialization: a type with no
/// subtypes, a `Tuple`, or a `Nullable` of such a type; not a
/// `LowCardinality`, `Variant`, `Dynamic`, `JSON` or aggregate state.
fn supports_sparse(t: &ChType) -> bool {
    match &*t.resolved() {
        ChType::Tuple(_) => true,
        ChType::Nullable(inner) => supports_sparse(inner),
        ChType::Array(_)
        | ChType::Map(..)
        | ChType::LowCardinality(_)
        | ChType::Variant(_)
        | ChType::Dynamic { .. }
        | ChType::Json(_)
        | ChType::Other(_) => false,
        _ => true,
    }
}

/// A group size with this bit set is the last: the defaults after the last
/// value.
const END_OF_GRANULE: u64 = 1 << 62;

/// Where a read of a sparse column that ran out of input stopped.
#[derive(Debug, Default, Clone)]
pub(crate) struct SparseState {
    /// The rows that hold a value, from the groups read so far.
    values: Vec<u32>,
    /// Rows the groups read so far account for.
    rows: usize,
    /// Bytes of the groups read so far.
    len: usize,
    /// The last group was read: the values follow.
    done: bool,
    /// A read of the values ran out of input: the next one goes on with
    /// [`Column::read_more`].
    values_more: bool,
}

impl SparseState {
    /// Forgets a read, keeping the allocation.
    pub(crate) fn reset(&mut self) {
        self.values.clear();
        self.rows = 0;
        self.len = 0;
        self.done = false;
        self.values_more = false;
    }
}

/// Reads `rows` rows of a sparse column into `col`: each value's row as the
/// defaults before it, the defaults after the last value, then the values.
/// With `more`, goes on from where the last read, which ran out of input,
/// left `st`; otherwise starts over.
pub(crate) fn read_sparse(
    col: &mut dyn Column,
    r: &mut Reader<'_>,
    rows: usize,
    st: &mut SparseState,
    more: bool,
) -> Result<(), DecodeError> {
    if u32::try_from(rows).is_err() {
        return Err(too_large(rows));
    }
    if !more {
        st.reset();
    }
    let start = r.position();
    r.seek(start + st.len)?;
    while !st.done {
        let at = r.position();
        let group = r.uvarint().inspect_err(|_| st.len = at - start)?;
        let end = group & END_OF_GRANULE != 0;
        let group = usize::try_from(group & !END_OF_GRANULE)
            .map_err(|_| DecodeError::Corrupt("sparse group does not fit usize".into()))?;
        let total = st.rows.saturating_add(group);
        if end {
            if total != rows {
                return Err(DecodeError::Corrupt(format!(
                    "sparse column holds {total} of its {rows} rows"
                )));
            }
            st.done = true;
        } else {
            if total >= rows {
                return Err(DecodeError::Corrupt(format!(
                    "sparse value at row {total} of {rows}"
                )));
            }
            let row = u32::try_from(total).map_err(|_| too_large(rows))?;
            st.values.push(row);
            st.rows = total + 1;
        }
    }
    st.len = r.position() - start;
    let k = st.values.len();
    if let Err(e) = col.read_sparse_values(r, k, st.values_more) {
        st.values_more = matches!(e, DecodeError::NeedMore(_));
        return Err(e);
    }
    st.values_more = false;
    expand(col, &st.values, rows)
}

fn too_large(rows: usize) -> DecodeError {
    DecodeError::Limit {
        what: "rows of a sparse or replicated column",
        value: rows as u64,
        max: u64::from(u32::MAX),
    }
}

/// Spreads the values `col` holds over `rows` rows: value `j` to row
/// `at[j]`, the default everywhere else. Expanded, the column may not pass
/// [`MAX_EXPANDED`] bytes.
fn expand(col: &mut dyn Column, at: &[u32], rows: usize) -> Result<(), DecodeError> {
    let k = at.len();
    debug_assert_eq!(col.len(), k);
    if k == rows {
        return Ok(());
    }
    let values = col.encoded_len();
    col.push_default();
    let default = col.encoded_len().saturating_sub(values).max(1);
    check_expanded((rows - k).saturating_mul(default).saturating_add(values))?;
    let fill = u32::try_from(k).map_err(|_| too_large(rows))?;
    let mut idx = Vec::with_capacity(rows);
    let mut next = 0;
    for row in 0..rows {
        if at.get(next) == Some(&(row as u32)) {
            idx.push(next as u32);
            next += 1;
        } else {
            idx.push(fill);
        }
    }
    col.take(&idx)
}

/// Where a read of a replicated column that ran out of input stopped.
#[derive(Debug, Default, Clone)]
pub(crate) struct ReplicatedState {
    /// Each row's index into the values, once read.
    idx: Vec<u32>,
    /// Bytes of the indexes and the value count, once read.
    len: usize,
    /// How many values there are, once read.
    values: Option<usize>,
    /// A read of the values ran out of input: the next one goes on with
    /// [`Column::read_more`].
    values_more: bool,
    /// Where a read of sparse values stopped.
    sparse: SparseState,
}

impl ReplicatedState {
    /// Forgets a read, keeping the allocation.
    pub(crate) fn reset(&mut self) {
        self.idx.clear();
        self.len = 0;
        self.values = None;
        self.values_more = false;
        self.sparse.reset();
    }
}

/// Reads `rows` rows of a replicated column into `col`: the row count, the
/// width of an index, an index per row, the value count, then the values
/// (sparse when `sparse`). With `more`, goes on from where the last read,
/// which ran out of input, left `st`; otherwise starts over.
pub(crate) fn read_replicated(
    col: &mut dyn Column,
    r: &mut Reader<'_>,
    rows: usize,
    sparse: bool,
    st: &mut ReplicatedState,
    more: bool,
) -> Result<(), DecodeError> {
    if u32::try_from(rows).is_err() {
        return Err(too_large(rows));
    }
    if !more {
        st.reset();
    }
    let start = r.position();
    r.seek(start + st.len)?;
    let n = match st.values {
        Some(n) => n,
        None => {
            let got = r.uvarint()?;
            if got != rows as u64 {
                return Err(DecodeError::Corrupt(format!(
                    "replicated column has {got} indexes for {rows} rows"
                )));
            }
            let width = r.u8()?;
            if !matches!(width, 1 | 2 | 4 | 8) {
                return Err(DecodeError::Corrupt(format!(
                    "replicated index width {width}"
                )));
            }
            let src = r.bytes(rows * usize::from(width))?;
            let n = r.uvarint()?;
            if n > MAX_EXPANDED as u64 {
                return Err(DecodeError::Limit {
                    what: "values of a replicated column",
                    value: n,
                    max: MAX_EXPANDED as u64,
                });
            }
            st.idx.clear();
            st.idx.reserve(rows);
            for b in src.chunks_exact(usize::from(width)) {
                let mut v = [0u8; 8];
                v[..b.len()].copy_from_slice(b);
                let i = u64::from_le_bytes(v);
                if i >= n {
                    return Err(DecodeError::Corrupt(format!(
                        "replicated index {i} of {n} values"
                    )));
                }
                st.idx.push(i as u32);
            }
            st.len = r.position() - start;
            st.values = Some(n as usize);
            n as usize
        }
    };
    let read = if sparse {
        read_sparse(col, r, n, &mut st.sparse, st.values_more)
    } else if st.values_more {
        col.read_more(r, n)
    } else {
        col.read(r, n)
    };
    if let Err(e) = read {
        st.values_more = matches!(e, DecodeError::NeedMore(_));
        return Err(e);
    }
    st.values_more = false;
    col.take(&st.idx)
}

/// Where a read of a column with custom serialization that ran out of
/// input stopped.
#[derive(Debug, Default, Clone)]
pub(crate) struct KindsState {
    sparse: SparseState,
    replicated: ReplicatedState,
}

/// Reads a column's `rows` rows as its `kinds` lay them out, going on from
/// where the last read, which ran out of input, left `st` when `more`.
pub(crate) fn read_rows(
    col: &mut dyn Column,
    r: &mut Reader<'_>,
    rows: usize,
    kinds: &Kinds,
    st: &mut KindsState,
    more: bool,
) -> Result<(), DecodeError> {
    if kinds.replicated {
        read_replicated(col, r, rows, kinds.sparse, &mut st.replicated, more)
    } else if kinds.sparse {
        read_sparse(col, r, rows, &mut st.sparse, more)
    } else if more {
        col.read_more(r, rows)
    } else {
        col.read(r, rows)
    }
}

/// For [`Column::take`] of an `Array` or `Map` with cumulative end offsets
/// `ends`: the new end offsets, and the elements' indexes for the inner
/// columns.
pub(crate) fn take_ranges(ends: &[u64], idx: &[u32]) -> Result<(Vec<u64>, Vec<u32>), DecodeError> {
    let range = |i: u32| {
        let i = i as usize;
        let start = if i == 0 { 0 } else { ends[i - 1] };
        start..ends[i]
    };
    let total = idx.iter().fold(0u64, |t, &i| {
        t.saturating_add(range(i).end - range(i).start)
    });
    let total = usize::try_from(total).unwrap_or(usize::MAX);
    check_expanded(idx.len().saturating_mul(8))?;
    check_expanded(total.saturating_mul(4))?;
    let all = ends.last().copied().unwrap_or(0);
    if all > u64::from(u32::MAX) {
        return Err(DecodeError::Limit {
            what: "elements of a sparse or replicated column",
            value: all,
            max: u64::from(u32::MAX),
        });
    }
    let mut new_ends = Vec::with_capacity(idx.len());
    let mut elems = Vec::with_capacity(total);
    for &i in idx {
        elems.extend(range(i).map(|e| e as u32));
        new_ends.push(elems.len() as u64);
    }
    Ok((new_ends, elems))
}
