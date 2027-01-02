//! The direct row read `#[derive(Row)]` generates: each field is read from
//! its column without going through serde's struct visitor. A field whose
//! type has a direct read here ([`Field`]) is bound once per block to its
//! column when that column holds its type's values (also a
//! `LowCardinality(String)` one for text, and a `Nullable` one for an
//! `Option`), and reads rows straight from it; any other column (for the
//! whole block), and any other field type, goes through the same per-value
//! deserializer as the serde path ([`cell`]), so both paths accept the same
//! columns and fail the same way.
//! Not a public API: the derive is its only caller.

pub use serde::Deserialize;

use super::Row;
use super::de::{Cell, RowDe, str_at};
use crate::codec::column::{AnyColumn, Num, Str};
pub use crate::codec::types::ChType;
use crate::error::Result;

/// Reads rows of a block bound with [`Row::__bind`] into `T`: through serde
/// for the `()` block of a row read that way, or field by field for the
/// block `#[derive(Row)]` generates. The derive bounds its impl on each
/// field type's `Deserialize`, so a row with no `Deserialize` still derives
/// `Row` (and is written by inserts), only without this impl.
pub trait BlockRead<'a, T: Row + ?Sized> {
    /// Reads row `row`.
    fn read(&'a self, cols: &'a [AnyColumn], map: &'a [usize], row: usize) -> Result<T::Value<'a>>;
}

impl<'a, T: Row + ?Sized> BlockRead<'a, T> for ()
where
    T::Value<'a>: Deserialize<'a>,
{
    #[inline]
    fn read(&'a self, cols: &'a [AnyColumn], map: &'a [usize], row: usize) -> Result<T::Value<'a>> {
        serde_row::<T>(cols, map, row)
    }
}

/// Row `row` read through serde.
#[inline]
pub(crate) fn serde_row<'a, T: Row + ?Sized>(
    cols: &'a [AnyColumn],
    map: &'a [usize],
    row: usize,
) -> Result<T::Value<'a>>
where
    T::Value<'a>: Deserialize<'a>,
{
    let de = RowDe {
        cols,
        map,
        names: T::COLUMN_NAMES,
        row,
    };
    T::Value::deserialize(de).map_err(|e| e.0)
}

/// Row `row` of `col` read into `T` through serde; `name` is the field's
/// column, for errors.
#[inline]
pub fn cell<'a, T: Deserialize<'a>>(col: &'a AnyColumn, row: usize, name: &str) -> Result<T> {
    T::deserialize(Cell { col, row }).map_err(|e| e.at(name, row).0)
}

/// [`cell`] for a [`Field`] whose column has another type: kept out of line
/// so the direct reads stay small enough to inline.
#[cold]
#[inline(never)]
pub fn other<'a, T: Deserialize<'a>>(col: &'a AnyColumn, row: usize, name: &str) -> Result<T> {
    cell(col, row, name)
}

/// One field's column for the current block: `col` holds the block's values
/// when `direct` is set, and is spare storage otherwise.
#[derive(Default)]
pub struct Slot<C> {
    pub col: C,
    pub direct: bool,
}

impl<C> Slot<C> {
    /// Binds the slot to `col` for a new block (see [`Field::take`]).
    #[inline]
    pub fn bind<'a, F: Field<'a, Col = C>>(&mut self, col: &mut AnyColumn) {
        self.direct = F::take(col, &mut self.col);
    }
}

/// A field type read directly from a column of its own type.
///
/// Each block, [`take`](Field::take) swaps the column out of the block into
/// the field's [`Slot`] when it has the field's type; [`get`](Field::get)
/// then reads rows from the slot with no check of the column's type. The
/// swap leaves the slot's previous column (same type) in the block, so
/// taking again swaps the block's column back, for the next block to decode
/// into.
pub trait Field<'a>: Sized {
    /// The column type read directly.
    type Col: Default;

    /// Swaps `col`'s column with `slot` if it is a `Col`; `false` otherwise,
    /// leaving both as they are.
    fn take(col: &mut AnyColumn, slot: &mut Self::Col) -> bool;

    /// Row `row` of `col`; `name` is the field's column, for errors.
    fn get(col: &'a Self::Col, row: usize, name: &str) -> Result<Self>;

    /// Whether some value of a column of server type `t` reads into this
    /// type, directly or through [`cell`]: `false` means every row would
    /// fail, so `fetch` rejects the column before reading any.
    fn accepts(t: &ChType) -> bool;
}

/// A field's entry in [`Row::__TYPES`]: its Rust type as written and
/// whether a column of a server type can be read into it.
pub type FieldType = Option<(&'static str, fn(&ChType) -> bool)>;

/// The column a value of server type `t` is read from: the one `t` decodes
/// into, or its dictionary's for `LowCardinality` (as [`cell`] reads it).
/// `None` for a type with no column, which fails the query anyway.
fn read_column(t: &ChType) -> Option<AnyColumn> {
    match t {
        ChType::LowCardinality(inner) => read_column(inner),
        t => AnyColumn::for_type(t).ok(),
    }
}

/// Whether `t` is read from a column that `pred` accepts (any column when it
/// has none). A `Variant` is when one of its members is; a `Dynamic` or
/// `JSON` value's type is known only per row, so it is checked there.
fn reads_from(t: &ChType, pred: fn(&AnyColumn) -> bool) -> bool {
    match t {
        ChType::Dynamic { .. } | ChType::Json(_) => true,
        ChType::Variant(members) => members.iter().any(|m| reads_from(m, pred)),
        t => read_column(t).is_none_or(|c| pred(&c)),
    }
}

/// An integer column of up to 64 bits.
fn int64(c: &AnyColumn) -> bool {
    use AnyColumn as C;
    matches!(
        c,
        C::I8(_)
            | C::U8(_)
            | C::Bool(_)
            | C::I16(_)
            | C::U16(_)
            | C::I32(_)
            | C::U32(_)
            | C::I64(_)
            | C::U64(_)
    )
}

/// A 256-bit integer column: its values read into any integer type that
/// holds them, checked per row.
fn int256(c: &AnyColumn) -> bool {
    matches!(c, AnyColumn::I256(_) | AnyColumn::U256(_))
}

/// Integer columns up to 64 bits and 256-bit ones: serde reads any of them
/// into any integer type, checking the value's range per row.
fn integer(t: &ChType) -> bool {
    reads_from(t, |c| int64(c) || int256(c))
}

/// Every integer column: only `i128` and `u128` also read 128-bit ones.
fn integer128(t: &ChType) -> bool {
    reads_from(t, |c| {
        int64(c) || int256(c) || matches!(c, AnyColumn::I128(_) | AnyColumn::U128(_))
    })
}

/// Integer columns up to 64 bits and float columns.
fn float(t: &ChType) -> bool {
    reads_from(t, |c| {
        int64(c)
            || matches!(
                c,
                AnyColumn::F32(_) | AnyColumn::F64(_) | AnyColumn::Bf16(_)
            )
    })
}

macro_rules! num_field {
    ($($t:ty => $($variant:ident)|+, $accepts:ident);* $(;)?) => {$(
        impl<'a> Field<'a> for $t {
            type Col = Num<$t>;

            #[inline]
            fn take(col: &mut AnyColumn, slot: &mut Num<$t>) -> bool {
                match col {
                    $(AnyColumn::$variant(c))|+ => {
                        std::mem::swap(c, slot);
                        true
                    }
                    _ => false,
                }
            }

            #[inline]
            fn get(col: &'a Num<$t>, row: usize, _name: &str) -> Result<Self> {
                Ok(col.values()[row])
            }

            fn accepts(t: &ChType) -> bool {
                $accepts(t)
            }
        }
    )*};
}

num_field! {
    i8 => I8, integer; u8 => U8 | Bool, integer; i16 => I16, integer; u16 => U16, integer;
    i32 => I32, integer; u32 => U32, integer; i64 => I64, integer; u64 => U64, integer;
    i128 => I128, integer128; u128 => U128, integer128; f32 => F32, float; f64 => F64, float;
}

/// A text field's column: a `String` column's values, or a
/// `LowCardinality(String)` column's dictionary and keys.
#[derive(Default)]
pub struct Text {
    values: Str,
    keys: Vec<u32>,
    /// `values` is a dictionary indexed by `keys`.
    dict: bool,
}

impl Text {
    #[inline]
    fn take(col: &mut AnyColumn, slot: &mut Text) -> bool {
        match col {
            AnyColumn::Str(c) => {
                std::mem::swap(c, &mut slot.values);
                slot.dict = false;
                true
            }
            AnyColumn::LowCardinality(c) => match c.parts_mut() {
                (AnyColumn::Str(dict), keys) => {
                    std::mem::swap(dict, &mut slot.values);
                    std::mem::swap(keys, &mut slot.keys);
                    slot.dict = true;
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }

    #[inline]
    fn get(&self, row: usize, name: &str) -> Result<&str> {
        let i = if self.dict {
            self.keys[row] as usize
        } else {
            row
        };
        str_at(&self.values, i).map_err(|e| e.at(name, row).0)
    }
}

impl<'a> Field<'a> for &'a str {
    type Col = Text;

    #[inline]
    fn take(col: &mut AnyColumn, slot: &mut Text) -> bool {
        Text::take(col, slot)
    }

    #[inline]
    fn get(col: &'a Text, row: usize, name: &str) -> Result<Self> {
        col.get(row, name)
    }

    /// `String`, and `FixedString` bytes that are UTF-8.
    fn accepts(t: &ChType) -> bool {
        reads_from(t, |c| {
            matches!(c, AnyColumn::Str(_) | AnyColumn::FixedStr(_))
        })
    }
}

impl<'a> Field<'a> for String {
    type Col = Text;

    #[inline]
    fn take(col: &mut AnyColumn, slot: &mut Text) -> bool {
        Text::take(col, slot)
    }

    #[inline]
    fn get(col: &'a Text, row: usize, name: &str) -> Result<Self> {
        col.get(row, name).map(str::to_owned)
    }

    /// `String`, and `FixedString` or `UUID` bytes that are UTF-8.
    fn accepts(t: &ChType) -> bool {
        reads_from(t, |c| {
            matches!(
                c,
                AnyColumn::Str(_) | AnyColumn::FixedStr(_) | AnyColumn::Uuid(_)
            )
        })
    }
}

/// An `Option` field's column: a `Nullable` column's null map and values.
#[derive(Default)]
pub struct OptCol<C> {
    nulls: Vec<u8>,
    values: C,
}

/// An `Option` of a directly read type, read directly from a `Nullable`
/// column of that type.
impl<'a, T: Field<'a>> Field<'a> for Option<T> {
    type Col = OptCol<T::Col>;

    #[inline]
    fn take(col: &mut AnyColumn, slot: &mut OptCol<T::Col>) -> bool {
        match col {
            AnyColumn::Nullable(c) => {
                let (nulls, values) = c.parts_mut();
                if !T::take(values, &mut slot.values) {
                    return false;
                }
                std::mem::swap(nulls, &mut slot.nulls);
                true
            }
            _ => false,
        }
    }

    #[inline]
    fn get(col: &'a OptCol<T::Col>, row: usize, name: &str) -> Result<Self> {
        if col.nulls[row] != 0 {
            Ok(None)
        } else {
            T::get(&col.values, row, name).map(Some)
        }
    }

    /// Any nullable column (a NULL reads as `None`), and whatever `T` accepts.
    fn accepts(t: &ChType) -> bool {
        match t {
            ChType::Nullable(_) | ChType::Variant(_) => true,
            ChType::LowCardinality(inner) if matches!(**inner, ChType::Nullable(_)) => true,
            t => T::accepts(t),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::column::Column;
    use crate::codec::types::parse;

    /// Appends one row that every type the column can be read into accepts:
    /// zero, `"a"`, or a zero UUID. `width` is a `FixedString`'s.
    fn push_one(col: &mut AnyColumn, width: usize) {
        match col {
            AnyColumn::I8(c) => c.push(0),
            AnyColumn::U8(c) => c.push(0),
            AnyColumn::Bool(c) => c.push(0),
            AnyColumn::I16(c) => c.push(0),
            AnyColumn::U16(c) => c.push(0),
            AnyColumn::I32(c) => c.push(0),
            AnyColumn::U32(c) => c.push(0),
            AnyColumn::I64(c) => c.push(0),
            AnyColumn::U64(c) => c.push(0),
            AnyColumn::I128(c) => c.push(0),
            AnyColumn::U128(c) => c.push(0),
            AnyColumn::I256(c) => c.push(crate::types::I256::from(0)),
            AnyColumn::U256(c) => c.push(crate::types::U256::from(0)),
            AnyColumn::Bf16(c) => c.push(crate::types::Bf16(0)),
            AnyColumn::F32(c) => c.push(0.0),
            AnyColumn::F64(c) => c.push(0.0),
            AnyColumn::Str(c) => c.push_str("a"),
            AnyColumn::FixedStr(c) => c.push(&vec![b'a'; width]),
            AnyColumn::Uuid(c) => c.push([0; 16]),
            AnyColumn::Nothing(c) => c.push(),
            AnyColumn::Nullable(c) => c.push_with(|c| push_one(c, width)),
            AnyColumn::LowCardinality(c) => assert!(c.push_bytes(b"a")),
            AnyColumn::Array(c) => {
                c.push_with(|c| push_one(c, width));
            }
            AnyColumn::Map(c) => {
                push_one(c.keys_mut(), width);
                push_one(c.values_mut(), width);
                c.push_row(1);
            }
            AnyColumn::Tuple(c) => {
                for i in 0..c.columns().len() {
                    push_one(&mut c.columns_mut()[i], width);
                }
            }
            // A row of each member.
            AnyColumn::Variant(c) => {
                for d in 0..c.names().len() {
                    c.push_at(d, |c| {
                        push_one(c, width);
                        Ok(())
                    })
                    .unwrap();
                }
            }
            // An Int64, a String and a Float64 row.
            AnyColumn::Dynamic(c) => {
                c.push("Int64", |c| {
                    push_one(c, width);
                    Ok(())
                })
                .unwrap();
                c.push("String", |c| {
                    push_one(c, width);
                    Ok(())
                })
                .unwrap();
                c.push("Float64", |c| {
                    push_one(c, width);
                    Ok(())
                })
                .unwrap();
            }
            AnyColumn::Json(c) => c.push_row(|_| Ok(())).unwrap(),
            AnyColumn::AggregateState(c) => c.push(b"a").unwrap(),
        }
    }

    /// A one-row column of server type `ty`.
    fn one_row(ty: &str) -> (ChType, AnyColumn) {
        let t = parse(ty).unwrap();
        let width = match t {
            ChType::FixedString(n) => n,
            ChType::Ipv6 => 16,
            _ => 0,
        };
        let mut col = AnyColumn::for_type(&t).unwrap();
        push_one(&mut col, width);
        assert!(!col.is_empty(), "{ty}");
        (t, col)
    }

    /// `F::accepts` says yes exactly for the server types whose value the
    /// read (direct, or the serde fallback) takes.
    fn agrees<F: for<'a> Field<'a> + for<'a> Deserialize<'a>>(name: &str) {
        agrees_by(name, F::accepts, |col, row| {
            cell::<F>(col, row, "v").is_ok()
        });
    }

    /// [`agrees`] for a type that borrows: `accepts` against `reads`, whether
    /// row `row` of a column reads into it.
    fn agrees_by(
        name: &str,
        accepts: fn(&ChType) -> bool,
        reads: impl Fn(&AnyColumn, usize) -> bool,
    ) {
        for ty in [
            "Int8",
            "UInt8",
            "Int16",
            "UInt16",
            "Int32",
            "UInt32",
            "Int64",
            "UInt64",
            "Int128",
            "UInt128",
            "Int256",
            "UInt256",
            "Decimal(76, 2)",
            "BFloat16",
            "Time",
            "Time64(3)",
            "IntervalDay",
            "Float32",
            "Float64",
            "Bool",
            "Date",
            "Date32",
            "DateTime('UTC')",
            "DateTime64(3)",
            "Decimal(9, 2)",
            "Decimal(18, 2)",
            "Decimal(38, 2)",
            "Enum8('a' = 1)",
            "Enum16('a' = 1)",
            "IPv4",
            "IPv6",
            "String",
            "FixedString(3)",
            "UUID",
            "Nullable(UInt64)",
            "Nullable(String)",
            "LowCardinality(String)",
            "LowCardinality(Nullable(String))",
            "Array(UInt8)",
            "Array(String)",
            "Nothing",
            "Nullable(Nothing)",
            "Array(Nothing)",
            "Tuple(UInt8, String)",
            "Map(String, UInt8)",
            "Variant(String, UInt64)",
            "Variant(Array(UInt8), String)",
            "Variant(Float64, Tuple(UInt8))",
            "Variant(LowCardinality(String), UInt8)",
            "Dynamic",
        ] {
            let (t, mut col) = one_row(ty);
            // A column that holds NULL also gets a NULL row, which an
            // `Option` reads.
            match &mut col {
                AnyColumn::Nullable(c) => c.push_null(),
                AnyColumn::LowCardinality(c) if c.dict().is_nullable() => c.push_default(),
                AnyColumn::Variant(c) => c.push_null(),
                AnyColumn::Dynamic(c) => c.push_null(),
                _ => {}
            }
            let read = (0..col.len()).any(|row| reads(&col, row));
            assert_eq!(accepts(&t), read, "{name} from {ty}");
        }
        // A JSON value is a map, which none of these reads; but its paths'
        // types are known only per row, so the check is left to the read.
        let (t, col) = one_row("JSON");
        assert!(accepts(&t), "{name} from JSON");
        assert!(!reads(&col, 0), "{name} from JSON");
    }

    #[test]
    fn accepts_agrees_with_the_read() {
        agrees::<i8>("i8");
        agrees::<u8>("u8");
        agrees::<i16>("i16");
        agrees::<u16>("u16");
        agrees::<i32>("i32");
        agrees::<u32>("u32");
        agrees::<i64>("i64");
        agrees::<u64>("u64");
        agrees::<i128>("i128");
        agrees::<u128>("u128");
        agrees::<f32>("f32");
        agrees::<f64>("f64");
        agrees::<String>("String");
    }

    /// A column of server type `ty` holding `rows`, `None` being NULL.
    fn column(ty: &str, rows: &[Option<&str>]) -> AnyColumn {
        fn push(col: &mut AnyColumn, v: &str) {
            match col {
                AnyColumn::U64(c) => c.push(v.parse().unwrap()),
                AnyColumn::Str(c) => c.push_str(v),
                AnyColumn::LowCardinality(c) => assert!(c.push_bytes(v.as_bytes())),
                _ => unreachable!("not a test column"),
            }
        }
        let mut col = AnyColumn::for_type(&parse(ty).unwrap()).unwrap();
        for v in rows {
            match (&mut col, v) {
                (AnyColumn::Nullable(c), None) => c.push_null(),
                (AnyColumn::Nullable(c), Some(v)) => c.push_with(|c| push(c, v)),
                (c, Some(v)) => push(c, v),
                (_, None) => unreachable!("NULL in a non-Nullable column"),
            }
        }
        col
    }

    /// Binds `col` to `F`'s slot and reads every row directly; each must
    /// equal what [`cell`] reads. Returns whether the column was bound.
    fn direct_agrees<F, C: Default>(ty: &str, rows: &[Option<&str>]) -> bool
    where
        F: for<'a> Field<'a, Col = C> + for<'a> Deserialize<'a> + PartialEq + std::fmt::Debug,
    {
        let want = column(ty, rows);
        let mut col = want.clone();
        let mut slot = Slot::<C>::default();
        slot.bind::<F>(&mut col);
        if slot.direct {
            for row in 0..rows.len() {
                let got = <F as Field<'_>>::get(&slot.col, row, "v").unwrap();
                assert_eq!(got, cell::<F>(&want, row, "v").unwrap(), "{ty} row {row}");
            }
        }
        slot.direct
    }

    #[test]
    fn direct_reads_agree_with_cell() {
        let text = [Some("a"), Some("é"), Some("a")];
        let nulls = [Some("1"), None, Some("3")];
        assert!(direct_agrees::<String, _>("String", &text));
        assert!(direct_agrees::<String, _>("LowCardinality(String)", &text));
        assert!(direct_agrees::<Option<String>, _>(
            "Nullable(String)",
            &nulls
        ));
        assert!(direct_agrees::<Option<u64>, _>("Nullable(UInt64)", &nulls));
        // Read through `cell`.
        assert!(!direct_agrees::<Option<u64>, _>("UInt64", &[Some("1")]));
        assert!(!direct_agrees::<Option<u32>, _>("Nullable(UInt64)", &nulls));
        assert!(!direct_agrees::<String, _>(
            "LowCardinality(Nullable(String))",
            &text
        ));
    }

    #[test]
    fn direct_str_reads_agree_with_cell() {
        let want = column("LowCardinality(String)", &[Some("a"), Some("é")]);
        let mut col = want.clone();
        let mut slot = Slot::default();
        slot.bind::<&str>(&mut col);
        assert!(slot.direct);
        for row in 0..2 {
            let got = <&str as Field<'_>>::get(&slot.col, row, "v").unwrap();
            assert_eq!(got, cell::<&str>(&want, row, "v").unwrap());
        }
        let want = column("Nullable(String)", &[None, Some("é")]);
        let mut col = want.clone();
        let mut slot = Slot::default();
        slot.bind::<Option<&str>>(&mut col);
        assert!(slot.direct);
        for row in 0..2 {
            let got = <Option<&str> as Field<'_>>::get(&slot.col, row, "v").unwrap();
            assert_eq!(got, cell::<Option<&str>>(&want, row, "v").unwrap());
        }
    }

    /// Binding a slot again gives its column back, so the next block decodes
    /// into the same buffers and a block's columns are held once.
    #[test]
    fn binding_again_gives_the_column_back() {
        /// Binds `ty` twice to `F`'s slot: the column is out of the block in
        /// between, and back as it was after.
        fn rebind<F: for<'a> Field<'a, Col = C>, C: Default>(ty: &str) {
            let want = column(ty, &[Some("1"), Some("2")]);
            let mut col = want.clone();
            let mut slot = Slot::<C>::default();
            slot.bind::<F>(&mut col);
            assert!(slot.direct, "{ty}");
            assert_eq!(col.len(), 0, "{ty}");
            slot.bind::<F>(&mut col);
            assert_eq!(format!("{col:?}"), format!("{want:?}"), "{ty}");
        }
        rebind::<u64, _>("UInt64");
        rebind::<String, _>("String");
        rebind::<String, _>("LowCardinality(String)");
        rebind::<Option<String>, _>("Nullable(String)");
    }

    #[test]
    fn accepts_agrees_with_the_read_option() {
        agrees::<Option<u64>>("Option<u64>");
        agrees::<Option<f64>>("Option<f64>");
        agrees::<Option<String>>("Option<String>");
        agrees_by(
            "Option<&str>",
            <Option<&str> as Field<'_>>::accepts,
            |col, row| cell::<Option<&str>>(col, row, "v").is_ok(),
        );
    }

    #[test]
    fn accepts_agrees_with_the_read_str() {
        for ty in [
            "String",
            "FixedString(3)",
            "UUID",
            "UInt64",
            "LowCardinality(String)",
            "Int256",
            "BFloat16",
            "Nothing",
            "Tuple(String)",
            "Map(String, String)",
            "Variant(String, UInt64)",
            "Variant(UInt64, UInt8)",
        ] {
            let (t, col) = one_row(ty);
            let read = cell::<&str>(&col, 0, "v").is_ok();
            assert_eq!(<&str as Field<'_>>::accepts(&t), read, "&str from {ty}");
        }
    }
}
