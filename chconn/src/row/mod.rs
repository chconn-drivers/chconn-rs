//! Rows: structs read from results and written to inserts through serde.

pub(crate) mod de;
pub mod fast;
pub(crate) mod ser;

use serde::{Deserialize, Serialize};

use crate::codec::column::AnyColumn;
use fast::BlockRead;

/// A struct that maps to a row: a result row read into it, or an insert row
/// written from it. Derive it with `#[derive(Row)]` alongside
/// `serde::Deserialize` (to [`fetch`](crate::Query::fetch) it), `serde::Serialize`
/// (to [`insert_rows`](crate::Query::insert_rows) it), or both.
///
/// A field that is a struct reads and writes a `Tuple`: by name when the
/// elements have the struct's field names, in any order, and by position
/// when they have no names, as a Rust tuple always does. A `Tuple` with
/// other names is read by position too, unless a name of both is then at
/// another position, and is not written.
///
/// Within an enum that is `untagged` or has a `tag`, or a field with
/// `#[serde(flatten)]`, a `Tuple` with names is a map: a struct reads it
/// only by name, and a Rust tuple does not read it. Elements without a field
/// are then ignored, and an `Option` field without an element is `None`: in
/// an `untagged` enum, put the variant with more fields first, or give the
/// structs `#[serde(deny_unknown_fields)]`.
///
/// `Row` must be derived: its hidden items are not a stable API and may
/// change in any release, so a hand-written impl can break without notice.
///
/// A row may borrow from the result (`struct R<'a> { s: &'a str }`); such a
/// row lives until the cursor's next [`next`](crate::RowCursor::next).
pub trait Row {
    /// The columns the row maps to, in field order.
    const COLUMN_NAMES: &'static [&'static str];

    /// The row type with its lifetime set to `'a`: `Self` for an owned row,
    /// `R<'a>` for `R<'_>`.
    type Value<'a>;

    /// Per-block state of the direct read (see [`fast`]); `()` for a row
    /// read through serde.
    #[doc(hidden)]
    type __Block: Default;

    /// Per field, in order: its Rust type as written and whether a column
    /// of a server type can be read into it, checked once when the result's
    /// header arrives; `None` (or no entry) for a field checked only per row.
    #[doc(hidden)]
    const __TYPES: &'static [fast::FieldType] = &[];

    /// Prepares `block` for a new block of `cols`, field `i` being column
    /// `cols[map[i]]`, taking the columns it reads out of `cols`; binding the
    /// same columns again gives them back. The default does nothing.
    #[doc(hidden)]
    #[inline]
    fn __bind(block: &mut Self::__Block, cols: &mut [AnyColumn], map: &[usize]) {
        let _ = (block, cols, map);
    }
}

/// A [`Row`] that can be read from a result: its type implements
/// `Deserialize`. Implemented for every such row.
pub trait RowRead: for<'a> Row<Value<'a>: Deserialize<'a>, __Block: BlockRead<'a, Self>> {}

impl<T: ?Sized> RowRead for T where
    T: for<'a> Row<Value<'a>: Deserialize<'a>, __Block: BlockRead<'a, T>>
{
}

/// A [`Row`] that can be written to an insert: it implements `Serialize`.
/// Implemented for every such row.
pub trait RowWrite: Row + Serialize {}

impl<T: Row + Serialize + ?Sized> RowWrite for T {}
