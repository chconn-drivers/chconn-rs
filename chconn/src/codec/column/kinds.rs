//! Custom serialization kinds of a column (revision 54454 on), and the sparse
//! layout: the rows that hold a value other than the type's default, then
//! those values.

use super::Column;
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::DecodeError;

/// The largest block a column with custom serialization may expand to, in
/// bytes of its default serialization: what a block decode buffers of one
/// column at most.
pub(crate) const MAX_EXPANDED: usize = 256 * 1024 * 1024;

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
    let total = (rows - k).saturating_mul(default).saturating_add(values);
    if total > MAX_EXPANDED {
        return Err(DecodeError::Limit {
            what: "bytes of an expanded sparse column",
            value: total as u64,
            max: MAX_EXPANDED as u64,
        });
    }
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
