//! Typed columns and their wire encoding.

mod any;
mod array;
mod dynamic;
mod json;
pub(crate) mod kinds;
mod lowcard;
mod map;
mod nothing;
mod nullable;
mod num;
mod shared;
mod state;
mod string;
mod tuple;
mod uuid;
mod variant;

pub use any::AnyColumn;
pub use array::Array;
pub use dynamic::{DynValue, Dynamic};
pub use json::{Json, JsonRow, JsonValue};
pub use lowcard::LowCardinality;
pub use map::Map;
pub use nothing::Nothing;
pub use nullable::Nullable;
pub use num::{FixedWidth, Num};
pub use shared::decode_shared;
pub use state::AggregateState;
#[cfg(test)]
pub(crate) use string::SCANNED;
pub use string::{FixedStr, Str};
pub(crate) use tuple::{Order, by_name};
pub use tuple::{Tuple, TupleColumns};
pub use uuid::Uuid;
pub use variant::Variant;

use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::{DecodeError, Error};
use kinds::{Budget, Kinds, Pick};

/// How a block lays out the values of its `String` columns, and of the
/// `String`s nested in its columns (but not those of a `LowCardinality`
/// dictionary or of JSON shared data).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum StrLayout {
    /// Each value as a uvarint length, then its bytes.
    #[default]
    Inline,
    /// From revision 54492 on: each value's end, a `UInt64` counted from
    /// the first value's start, then all the bytes.
    Sizes,
}

/// Takes each number that its Enum does not have: the row, the number and the
/// Enum's type.
pub(crate) type BadEnum<'a> = dyn FnMut(usize, i16, &ChType) -> Result<(), Error> + 'a;

/// A column of one ClickHouse type, decoded from and encoded to the native format.
///
/// The `read*`/`write*` methods are the crate's wire plumbing; use the typed
/// accessors on each column instead. Sealed in practice: it can only be
/// implemented inside chconn.
// The wire methods take the crate-internal `Reader`/`DecodeError`.
#[allow(private_interfaces)]
pub trait Column: Send + Sync {
    /// Reads bytes that precede the data (dictionaries, serialization state).
    #[doc(hidden)]
    fn read_prefix(&mut self, _r: &mut Reader<'_>) -> Result<(), DecodeError> {
        Ok(())
    }

    /// Replaces the contents with `rows` rows read from `r`.
    ///
    /// On error the reader position and the column contents are unspecified
    /// (block decoding clears the column); the caller must retry decoding
    /// from the start of the column.
    #[doc(hidden)]
    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError>;

    /// [`read`](Column::read) again, after a read of this column from the
    /// same place in shorter input ran out of it ([`DecodeError::NeedMore`]),
    /// with only `read_more` calls that ran out too and `clear` since. A
    /// column may go on from what those reads found rather than read it all
    /// again. A `read` forgets it, also in parts of the column it does not
    /// reach.
    #[doc(hidden)]
    fn read_more(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.read(r, rows)
    }

    /// Forgets what reads that ran out of input found for
    /// [`read_more`](Column::read_more).
    #[doc(hidden)]
    fn forget_more(&mut self) {}

    #[doc(hidden)]
    fn write_prefix(&self, _w: &mut Vec<u8>) {}

    /// Writes the rows with each `String` value laid out the old way, as
    /// [`write_layout`](Column::write_layout) with [`StrLayout::Inline`].
    #[doc(hidden)]
    fn write(&self, w: &mut Vec<u8>);

    /// Takes the layout of the `String` values in the block about to be
    /// read, for the column and the columns it holds.
    #[doc(hidden)]
    fn set_layout(&mut self, _layout: StrLayout) {}

    /// [`write`](Column::write), with the `String` values laid out as
    /// `layout` says, which follows the connection written to.
    #[doc(hidden)]
    fn write_layout(&self, w: &mut Vec<u8>, _layout: StrLayout) {
        self.write(w);
    }

    /// Reads a LowCardinality dictionary of `rows` values. A `Nullable` column
    /// holds its NULL at index 0 and puts no null map on the wire there.
    #[doc(hidden)]
    fn read_dict(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.read(r, rows)
    }

    /// [`read_more`](Column::read_more) for [`read_dict`](Column::read_dict);
    /// a column with a `read_dict` of its own has this too.
    #[doc(hidden)]
    fn read_dict_more(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.read_more(r, rows)
    }

    #[doc(hidden)]
    fn write_dict(&self, w: &mut Vec<u8>) {
        self.write(w);
    }

    /// The bytes of entry `k` of a dictionary, unless it is NULL or not of strings
    /// or fixed-size values.
    #[doc(hidden)]
    fn dict_bytes(&self, _k: usize) -> Option<&[u8]> {
        None
    }

    /// Whether this column is `Nullable` (its LowCardinality dictionary then keeps NULL at index 0).
    #[doc(hidden)]
    fn is_nullable(&self) -> bool {
        false
    }

    /// Appends one default value (zero, empty, an Enum's lowest, or NULL for
    /// `Nullable`).
    #[doc(hidden)]
    fn push_default(&mut self);

    /// Appends the value of the rows that a sparse column leaves out, and of
    /// a NULL: as [`push_default`](Column::push_default), but 0 for an Enum.
    #[doc(hidden)]
    fn push_zero(&mut self) {
        self.push_default();
    }

    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops the rows but keeps the allocated capacity.
    fn clear(&mut self);

    /// [`clear`](Column::clear) after a read that ran out of input, keeping
    /// what it and the reads of the parts before found, for
    /// [`read_more`](Column::read_more).
    #[doc(hidden)]
    fn clear_for_more(&mut self) {
        self.clear();
    }

    /// Drops every row from `rows` on; nothing if there are no more than
    /// `rows`. Rolls back a row only partly appended (by the row insert).
    #[doc(hidden)]
    fn truncate(&mut self, rows: usize);

    /// About how many bytes a write (with the prefix) would produce: exact
    /// for fixed-width columns and for a `String` column in the layout of
    /// its form (the wire form in the old one, the offsets form in that of
    /// 54492), never short by more than a few bytes per row plus a constant
    /// (a `LowCardinality` dictionary's bookkeeping). Sizes the row
    /// insert's blocks.
    #[doc(hidden)]
    fn encoded_len(&self) -> usize;

    /// Whether the parts of this column agree on the row count (a `Tuple`'s
    /// elements, a `Nullable`'s null map and values). The insert checks it
    /// before writing.
    #[doc(hidden)]
    fn consistent(&self) -> bool {
        true
    }

    /// Fails when a nested column is not of its type, or a server of version
    /// `server` (major, minor) would take the values for others, or fail on
    /// them. The insert checks it before writing a block, and a shared value
    /// is checked with no server; other output has no such check.
    #[doc(hidden)]
    fn check_write(&self, _server: Option<(u64, u64)>) -> Result<(), Error> {
        Ok(())
    }

    /// Calls `bad` for each number that its Enum in `t`, a type this column
    /// [`accepts`](Column::accepts), does not have: a server stores it and
    /// then fails every read of the row. Not for the value under a NULL. The
    /// insert checks it before writing a block.
    #[doc(hidden)]
    fn check_values(&self, _t: &ChType, _bad: &mut BadEnum<'_>) -> Result<(), Error> {
        Ok(())
    }

    /// Whether this column can hold values of the server-declared type `t`.
    fn accepts(&self, t: &ChType) -> bool;

    /// Name used in schema-mismatch errors, e.g. `Num<u64>`.
    fn type_name(&self) -> String;

    /// Takes the custom serialization kinds of a block's column for the
    /// parts the column reads itself: a `Tuple`'s elements. The block reads
    /// the column's own kinds.
    #[doc(hidden)]
    fn set_kinds(&mut self, _kinds: &Kinds) {}

    /// Reads the `rows` values of a sparse column, as
    /// [`read`](Column::read), or with `more` as
    /// [`read_more`](Column::read_more). A `Nullable` column's are its
    /// values that are not NULL, without a null map.
    #[doc(hidden)]
    fn read_sparse_values(
        &mut self,
        r: &mut Reader<'_>,
        rows: usize,
        more: bool,
    ) -> Result<(), DecodeError> {
        read_part(self, r, rows, more)
    }

    /// Spreads the values of the sparse elements of a `Tuple` over its `rows`
    /// rows, after a read of the whole column: a read that runs out of input
    /// in a later element then has only the values to keep.
    #[doc(hidden)]
    fn expand_elements(&mut self, _rows: usize, _budget: &mut Budget) -> Result<(), DecodeError> {
        Ok(())
    }

    /// Replaces the rows with the rows `pick` names of the current ones, in
    /// that order; each is below [`len`](Column::len). Charges `budget` what
    /// the new rows take before allocating them.
    #[doc(hidden)]
    fn take_rows(&mut self, _pick: &Pick<'_>, _budget: &mut Budget) -> Result<(), DecodeError> {
        Err(DecodeError::Unsupported(format!(
            "{} in a sparse or replicated column",
            self.type_name()
        )))
    }
}

/// Empties `v` for a read of `need` elements. An allocation over
/// [`SHRINK_ABOVE`](crate::codec::stream::SHRINK_ABOVE) bytes and more than
/// twice `need` is given back: what a sparse or replicated block expanded,
/// which every later block would otherwise keep.
pub(crate) fn fit<T>(v: &mut Vec<T>, need: usize) {
    v.clear();
    let held = v.capacity().saturating_mul(size_of::<T>());
    if held > crate::codec::stream::SHRINK_ABOVE && v.capacity() / 2 > need {
        *v = Vec::new();
    }
}

/// `col`'s [`Column::read`], or with `more` its [`Column::read_more`].
fn read_part<C: Column + ?Sized>(
    col: &mut C,
    r: &mut Reader<'_>,
    rows: usize,
    more: bool,
) -> Result<(), DecodeError> {
    if more {
        col.read_more(r, rows)
    } else {
        col.read(r, rows)
    }
}

/// A fixed set of columns, as in a block's columns or a query's parameters.
///
/// Implemented for tuples of `&mut` columns (up to 16), `Vec<AnyColumn>`,
/// `[AnyColumn]` and `Vec<&mut dyn Column>`. `get` and `get_mut` panic when
/// `i >= count()`.
pub trait ColumnSet: Send + Sync {
    fn count(&self) -> usize;
    fn get(&self, i: usize) -> &dyn Column;
    fn get_mut(&mut self, i: usize) -> &mut dyn Column;
}

macro_rules! tuple_column_set {
    ($n:expr; $(($idx:tt, $c:ident)),+) => {
        impl<'a, $($c: Column),+> ColumnSet for ($(&'a mut $c,)+) {
            fn count(&self) -> usize {
                $n
            }

            fn get(&self, i: usize) -> &dyn Column {
                match i {
                    $($idx => &*self.$idx,)+
                    _ => panic!("column {i} out of range ({} columns)", $n),
                }
            }

            fn get_mut(&mut self, i: usize) -> &mut dyn Column {
                match i {
                    $($idx => &mut *self.$idx,)+
                    _ => panic!("column {i} out of range ({} columns)", $n),
                }
            }
        }
    };
}

tuple_column_set!(1; (0, C0));
tuple_column_set!(2; (0, C0), (1, C1));
tuple_column_set!(3; (0, C0), (1, C1), (2, C2));
tuple_column_set!(4; (0, C0), (1, C1), (2, C2), (3, C3));
tuple_column_set!(5; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4));
tuple_column_set!(6; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5));
tuple_column_set!(7; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6));
tuple_column_set!(8; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7));
tuple_column_set!(
    9; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8)
);
tuple_column_set!(
    10; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8),
    (9, C9)
);
tuple_column_set!(
    11; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8),
    (9, C9), (10, C10)
);
tuple_column_set!(
    12; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8),
    (9, C9), (10, C10), (11, C11)
);
tuple_column_set!(
    13; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8),
    (9, C9), (10, C10), (11, C11), (12, C12)
);
tuple_column_set!(
    14; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8),
    (9, C9), (10, C10), (11, C11), (12, C12), (13, C13)
);
tuple_column_set!(
    15; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8),
    (9, C9), (10, C10), (11, C11), (12, C12), (13, C13), (14, C14)
);
tuple_column_set!(
    16; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8),
    (9, C9), (10, C10), (11, C11), (12, C12), (13, C13), (14, C14), (15, C15)
);

impl ColumnSet for [AnyColumn] {
    fn count(&self) -> usize {
        self.len()
    }

    fn get(&self, i: usize) -> &dyn Column {
        &self[i]
    }

    fn get_mut(&mut self, i: usize) -> &mut dyn Column {
        &mut self[i]
    }
}

impl ColumnSet for Vec<AnyColumn> {
    fn count(&self) -> usize {
        self.len()
    }

    fn get(&self, i: usize) -> &dyn Column {
        &self[i]
    }

    fn get_mut(&mut self, i: usize) -> &mut dyn Column {
        &mut self[i]
    }
}

impl ColumnSet for Vec<&mut dyn Column> {
    fn count(&self) -> usize {
        self.len()
    }

    fn get(&self, i: usize) -> &dyn Column {
        &*self[i]
    }

    fn get_mut(&mut self, i: usize) -> &mut dyn Column {
        &mut *self[i]
    }
}

#[cfg(test)]
pub(crate) mod test_util;
#[cfg(test)]
mod tests;
