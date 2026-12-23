//! Custom serialization kinds of a column (revision 54454 on), and their
//! layouts. Sparse: the rows that hold a value other than the type's
//! default, then those values. Replicated: an index per row into the values,
//! then the values.

use super::{Column, read_part};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::DecodeError;

/// The most rows a block that may hold sparse columns can claim: a sparse
/// column takes a few bytes for any number of default rows. Also the most
/// values a replicated column can claim.
pub(crate) const MAX_ROWS: usize = 256 * 1024 * 1024;

/// The most bytes the sparse and replicated columns of a block may take
/// together once expanded, as the decoded columns hold them. A few bytes of
/// input can claim that much; a block sent dense is held to no such bound,
/// but every byte of it was sent.
#[cfg(not(test))]
pub(crate) const BLOCK_BUDGET: usize = 1 << 30;
/// Small, so the tests reach it cheaply.
#[cfg(test)]
pub(crate) const BLOCK_BUDGET: usize = 16 << 20;

/// What the expanded columns of the block being decoded have taken of
/// [`BLOCK_BUDGET`].
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Budget {
    pub(crate) spent: usize,
}

impl Budget {
    /// Takes `bytes` of the budget, before they are allocated.
    pub(crate) fn charge(&mut self, bytes: usize) -> Result<(), DecodeError> {
        let total = self.spent.saturating_add(bytes);
        if total > BLOCK_BUDGET {
            return Err(DecodeError::Limit {
                what: "bytes of a block's sparse and replicated columns",
                value: total as u64,
                max: BLOCK_BUDGET as u64,
            });
        }
        self.spent = total;
        Ok(())
    }

    /// Gives back what was charged for something no longer held.
    pub(crate) fn refund(&mut self, bytes: usize) {
        self.spent = self.spent.saturating_sub(bytes);
    }
}

/// Truncates its column to `rows` when dropped, so also when the push that
/// holds it panics; `mem::forget` keeps what was pushed.
pub(crate) struct Rollback<'a, C: Column> {
    pub(crate) col: &'a mut C,
    pub(crate) rows: usize,
}

impl<C: Column> Drop for Rollback<'_, C> {
    fn drop(&mut self) {
        self.col.truncate(self.rows);
    }
}

/// Rows `s..e` of a column, as `(s, e)`.
pub(crate) type Run = (usize, usize);

/// The rows a [`Column::take_rows`] keeps, in order. No variant holds an index
/// per row it does not have to.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Pick<'a> {
    /// Row `idx[i]`, for each `i`.
    Rows(&'a [u32]),
    /// Rows `s..e`, for each `(s, e)`.
    Runs(&'a [Run]),
    /// `rows` rows: row `at[j]` is row `j`, every other row is row `fill`.
    Sparse {
        at: &'a [u32],
        fill: usize,
        rows: usize,
    },
}

impl Pick<'_> {
    /// How many rows the take keeps.
    pub(crate) fn len(&self) -> usize {
        match self {
            Pick::Rows(idx) => idx.len(),
            Pick::Runs(runs) => runs.iter().map(|(s, e)| e - s).sum(),
            Pick::Sparse { rows, .. } => *rows,
        }
    }

    /// Calls `f` with each run of rows kept, `s..e`, in order.
    pub(crate) fn runs(&self, mut f: impl FnMut(usize, usize)) {
        match *self {
            Pick::Rows(idx) => idx.iter().for_each(|&i| f(i as usize, i as usize + 1)),
            Pick::Runs(runs) => runs.iter().for_each(|&(s, e)| f(s, e)),
            Pick::Sparse { at, fill, rows } => {
                let mut row = 0;
                for (j, &a) in at.iter().enumerate() {
                    (row..a as usize).for_each(|_| f(fill, fill + 1));
                    f(j, j + 1);
                    row = a as usize + 1;
                }
                (row..rows).for_each(|_| f(fill, fill + 1));
            }
        }
    }

    /// Calls `f` with each row kept, in order.
    pub(crate) fn each(&self, mut f: impl FnMut(usize)) {
        self.runs(|s, e| (s..e).for_each(&mut f));
    }

    /// The rows of `src` kept.
    pub(crate) fn gather<T: Copy>(&self, src: &[T]) -> Vec<T> {
        let mut out = Vec::with_capacity(self.len());
        match *self {
            Pick::Rows(idx) => out.extend(idx.iter().map(|&i| src[i as usize])),
            _ => self.runs(|s, e| out.extend_from_slice(&src[s..e])),
        }
        out
    }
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
    /// The values were read, or a read of them ran out of input: the next one
    /// goes on with [`Column::read_more`].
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

    /// Spreads the values [`read_values`] read into `col` over `rows` rows:
    /// value `j` to row `values[j]`, the default everywhere else.
    pub(crate) fn expand(
        &mut self,
        col: &mut dyn Column,
        rows: usize,
        budget: &mut Budget,
    ) -> Result<(), DecodeError> {
        self.values_more = false;
        let k = self.values.len();
        debug_assert_eq!(col.len(), k);
        if k < rows {
            col.push_sparse_default();
            let at = &self.values;
            col.take_rows(&Pick::Sparse { at, fill: k, rows }, budget)?;
        }
        release(&mut self.values);
        Ok(())
    }
}

/// Gives back a large list of rows, done with; a small one is kept for the
/// next block.
fn release(v: &mut Vec<u32>) {
    if v.capacity().saturating_mul(size_of::<u32>()) > crate::codec::stream::SHRINK_ABOVE {
        *v = Vec::new();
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
    read_values(col, r, rows, st, more)?;
    st.expand(col, rows, &mut r.budget)
}

/// [`read_sparse`] up to the values, which [`SparseState::expand`] spreads.
pub(crate) fn read_values(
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
    // Read again, when what follows runs out of input, from what was found.
    st.values_more = true;
    Ok(())
}

fn too_large(rows: usize) -> DecodeError {
    DecodeError::Limit {
        what: "rows of a sparse or replicated column",
        value: rows as u64,
        max: u64::from(u32::MAX),
    }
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
    expand: bool,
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
            if n > MAX_ROWS as u64 {
                return Err(DecodeError::Limit {
                    what: "values of a replicated column",
                    value: n,
                    max: MAX_ROWS as u64,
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
    let before = r.budget.spent;
    let read = if sparse && expand {
        read_sparse(col, r, n, &mut st.sparse, st.values_more)
    } else if sparse {
        read_values(col, r, n, &mut st.sparse, st.values_more)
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
    if !expand {
        return Ok(());
    }
    if !sparse {
        col.expand_elements(n, &mut r.budget)?;
    }
    // The values expanded are held only until the rows are taken from them.
    let values = r.budget.spent - before;
    col.take_rows(&Pick::Rows(&st.idx), &mut r.budget)?;
    r.budget.refund(values);
    release(&mut st.idx);
    Ok(())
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
/// Without `expand`, for a column that is skipped, the values are read and
/// checked but not spread over the rows.
pub(crate) fn read_rows(
    col: &mut dyn Column,
    r: &mut Reader<'_>,
    rows: usize,
    kinds: &Kinds,
    st: &mut KindsState,
    more: bool,
    expand: bool,
) -> Result<(), DecodeError> {
    if kinds.replicated {
        read_replicated(col, r, rows, kinds.sparse, &mut st.replicated, more, expand)
    } else if kinds.sparse && expand {
        read_sparse(col, r, rows, &mut st.sparse, more)
    } else if kinds.sparse {
        read_values(col, r, rows, &mut st.sparse, more)
    } else {
        read_part(col, r, rows, more)?;
        if expand {
            col.expand_elements(rows, &mut r.budget)?;
        }
        Ok(())
    }
}

/// For [`Column::take_rows`] of an `Array` or `Map` with cumulative end offsets
/// `ends`: the new end offsets, charged to `budget`, and the runs of
/// elements the inner columns keep. The runs are charged too, for
/// [`refund_runs`] once the inner columns took them.
pub(crate) fn take_ranges(
    ends: &[u64],
    pick: &Pick<'_>,
    budget: &mut Budget,
) -> Result<(Vec<u64>, Vec<Run>), DecodeError> {
    let n = pick.len();
    budget.charge(n.saturating_mul(8))?;
    // Counted first: as many as the rows, they can outweigh the ends.
    let (mut count, mut last) = (0usize, None);
    pick.runs(|s, e| {
        let (start, end) = (if s == 0 { 0 } else { ends[s - 1] }, ends[e - 1]);
        if start != end {
            count += usize::from(last != Some(start));
            last = Some(end);
        }
    });
    budget.charge(count.saturating_mul(size_of::<Run>()))?;
    let mut new_ends = Vec::with_capacity(n);
    let mut runs: Vec<Run> = Vec::with_capacity(count);
    let mut total = 0u64;
    pick.runs(|s, e| {
        let start = if s == 0 { 0 } else { ends[s - 1] };
        for &end in &ends[s..e] {
            new_ends.push(total.saturating_add(end - start));
        }
        let end = ends[e - 1];
        total = total.saturating_add(end - start);
        let (a, b) = (start as usize, end as usize);
        match runs.last_mut() {
            _ if a == b => {}
            Some(last) if last.1 == a => last.1 = b,
            _ => runs.push((a, b)),
        }
    });
    // The elements are counted as `usize`, which 32 bits do not always hold.
    if usize::try_from(total).is_err() || total == u64::MAX {
        return Err(DecodeError::Limit {
            what: "elements of a sparse or replicated column",
            value: total,
            max: usize::MAX as u64,
        });
    }
    debug_assert_eq!(runs.len(), count);
    Ok((new_ends, runs))
}

/// Refunds what [`take_ranges`] charged for `runs`, which are dropped.
pub(crate) fn refund_runs(runs: Vec<Run>, budget: &mut Budget) {
    budget.refund(runs.len() * size_of::<Run>());
}
