//! `Tuple(A, B, …)`: on the wire each element's prefix in order, then each
//! element's data, one whole column after another.

use std::borrow::Cow;
use std::sync::OnceLock;

use super::kinds::{Budget, DEFAULT_KINDS, Kinds, Pick, SparseState, read_values};
use super::{AnyColumn, BadEnum, Column, StrLayout, read_part};
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::{DecodeError, Error};

/// The element columns of a [`Tuple`]: an owned tuple of up to 16 columns, or
/// a `Vec<AnyColumn>`. `element` and `element_mut` panic when `i >= element_count()`.
pub trait TupleColumns: Send + Sync {
    /// The number of elements.
    fn element_count(&self) -> usize;
    /// Element `i`.
    fn element(&self, i: usize) -> &dyn Column;
    /// Element `i`, mutably.
    fn element_mut(&mut self, i: usize) -> &mut dyn Column;
}

macro_rules! tuple_columns {
    ($n:expr; $(($idx:tt, $c:ident)),+) => {
        impl<$($c: Column),+> TupleColumns for ($($c,)+) {
            fn element_count(&self) -> usize {
                $n
            }

            fn element(&self, i: usize) -> &dyn Column {
                match i {
                    $($idx => &self.$idx,)+
                    _ => panic!("element {i} out of range ({} elements)", $n),
                }
            }

            fn element_mut(&mut self, i: usize) -> &mut dyn Column {
                match i {
                    $($idx => &mut self.$idx,)+
                    _ => panic!("element {i} out of range ({} elements)", $n),
                }
            }
        }
    };
}

tuple_columns!(1; (0, C0));
tuple_columns!(2; (0, C0), (1, C1));
tuple_columns!(3; (0, C0), (1, C1), (2, C2));
tuple_columns!(4; (0, C0), (1, C1), (2, C2), (3, C3));
tuple_columns!(5; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4));
tuple_columns!(6; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5));
tuple_columns!(7; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6));
tuple_columns!(8; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7));
tuple_columns!(9; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8));
tuple_columns!(10; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8), (9, C9));
tuple_columns!(11; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8), (9, C9), (10, C10));
tuple_columns!(12; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8), (9, C9), (10, C10), (11, C11));
tuple_columns!(13; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8), (9, C9), (10, C10), (11, C11), (12, C12));
tuple_columns!(14; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8), (9, C9), (10, C10), (11, C11), (12, C12), (13, C13));
tuple_columns!(15; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8), (9, C9), (10, C10), (11, C11), (12, C12), (13, C13), (14, C14));
tuple_columns!(16; (0, C0), (1, C1), (2, C2), (3, C3), (4, C4), (5, C5), (6, C6), (7, C7), (8, C8), (9, C9), (10, C10), (11, C11), (12, C12), (13, C13), (14, C14), (15, C15));

impl TupleColumns for Vec<AnyColumn> {
    fn element_count(&self) -> usize {
        self.len()
    }

    fn element(&self, i: usize) -> &dyn Column {
        &self[i]
    }

    fn element_mut(&mut self, i: usize) -> &mut dyn Column {
        &mut self[i]
    }
}

/// A `Tuple(A, B, …)` column: one column per element, all of the same length.
///
/// Append to the elements through [`columns_mut`](Self::columns_mut); a row is
/// complete only once every element has it. Every element must end up the same
/// length: an insert of a tuple whose elements differ is [`Error::Usage`](crate::Error::Usage).
///
/// The elements are the server's by position, whatever their names: only a
/// struct in a [`Row`](crate::Row) goes by name.
#[derive(Debug, Clone, Default)]
pub struct Tuple<S: TupleColumns> {
    columns: S,
    /// Per element, from the block being read: whether it is sparse, and
    /// where a read of it that ran out of input stopped. Empty when no
    /// element is sparse.
    sparse: Vec<(bool, SparseState)>,
    /// The elements' names and types; empty when they have no names.
    names: Vec<String>,
    types: Vec<ChType>,
    /// The first struct to read this column, by its fields, and how.
    read_as: OnceLock<(Fields, Order<Box<[usize]>>)>,
    /// The fields of the struct last written, each with its element.
    written: Vec<(&'static str, usize)>,
}

/// A struct's field names, as serde gives them.
type Fields = &'static [&'static str];

/// Which element each field of a struct reads.
#[derive(Debug, Clone)]
pub(crate) enum Order<T> {
    /// Field `i` reads element `i`.
    Position,
    /// Field `i` reads element `.0[i]`.
    Names(T),
    /// Field `.0` has the name of an element at another position, but the
    /// names are not all the same: neither rule is safe.
    Moved(usize),
}

impl Order<Vec<usize>> {
    /// For a struct of as many `fields` as there are `names`; a Tuple
    /// without names has none.
    pub(crate) fn of(names: &[String], fields: Fields) -> Self {
        match by_name(names, fields) {
            Some(order) if order.is_sorted() => Order::Position,
            Some(order) => Order::Names(order),
            None => {
                let moved = |(i, f): (usize, &&str)| names.iter().position(|n| n == f) != Some(i);
                let known = |(_, f): &(usize, &&str)| names.iter().any(|n| n == *f);
                match fields.iter().enumerate().filter(known).find(|&x| moved(x)) {
                    Some((i, _)) => Order::Moved(i),
                    None => Order::Position,
                }
            }
        }
    }
}

/// The element of `names` for each of `fields`, when the names of both are
/// the same.
pub(crate) fn by_name(names: &[impl AsRef<str>], fields: &[impl AsRef<str>]) -> Option<Vec<usize>> {
    if names.len() != fields.len() {
        return None;
    }
    let mut free = vec![true; names.len()];
    let find = |f: &str| names.iter().position(|n| n.as_ref() == f);
    fields
        .iter()
        .map(|f| find(f.as_ref()).filter(|&i| std::mem::replace(&mut free[i], false)))
        .collect()
}

impl<S: TupleColumns> Tuple<S> {
    pub fn new(columns: S) -> Self {
        Self {
            columns,
            sparse: Vec::new(),
            names: Vec::new(),
            types: Vec::new(),
            read_as: OnceLock::new(),
            written: Vec::new(),
        }
    }

    pub fn columns(&self) -> &S {
        &self.columns
    }

    pub fn columns_mut(&mut self) -> &mut S {
        &mut self.columns
    }
}

impl<S: TupleColumns> Tuple<S> {
    /// [`Column::read`], or with `more` [`Column::read_more`].
    fn read_rows(
        &mut self,
        r: &mut Reader<'_>,
        rows: usize,
        more: bool,
    ) -> Result<(), DecodeError> {
        for i in 0..self.columns.element_count() {
            let col = self.columns.element_mut(i);
            match self.sparse.get_mut(i) {
                Some((true, st)) => read_values(col, r, rows, st, more)?,
                _ => read_part(col, r, rows, more)?,
            }
        }
        Ok(())
    }
}

impl Tuple<Vec<AnyColumn>> {
    /// The column of a Tuple of `elems`.
    pub(super) fn for_elements(elems: &[(Option<String>, ChType)]) -> Result<Self, Error> {
        let columns = elems.iter().map(|(_, t)| AnyColumn::for_type(t));
        let mut c = Self::new(columns.collect::<Result<_, _>>()?);
        if elems.iter().all(|(n, _)| n.is_some()) {
            c.names = elems.iter().filter_map(|(n, _)| n.clone()).collect();
            c.types = elems.iter().map(|(_, t)| t.clone()).collect();
        }
        Ok(c)
    }

    pub(crate) fn names(&self) -> &[String] {
        &self.names
    }

    /// The type of a Tuple with names.
    #[cold]
    pub(crate) fn named_type(&self) -> ChType {
        let names = self.names.iter().cloned().map(Some);
        ChType::Tuple(names.zip(self.types.iter().cloned()).collect())
    }

    /// The element each of a struct's `fields` (as many as elements) reads.
    #[inline]
    pub(crate) fn order(&self, fields: Fields) -> Order<Cow<'_, [usize]>> {
        if self.names.is_empty() {
            return Order::Position;
        }
        let (found, order) = self.read_as.get_or_init(|| {
            let order = match Order::of(&self.names, fields) {
                Order::Position => Order::Position,
                Order::Names(o) => Order::Names(o.into_boxed_slice()),
                Order::Moved(i) => Order::Moved(i),
            };
            (fields, order)
        });
        if std::ptr::eq(*found, fields) || *found == fields {
            return match order {
                Order::Position => Order::Position,
                Order::Names(o) => Order::Names(Cow::Borrowed(o)),
                Order::Moved(i) => Order::Moved(*i),
            };
        }
        // A second struct that reads the same column: only the first one is
        // kept, so this is worked out for each row.
        match Order::of(&self.names, fields) {
            Order::Position => Order::Position,
            Order::Names(o) => Order::Names(Cow::Owned(o)),
            Order::Moved(i) => Order::Moved(i),
        }
    }

    /// The element that field `pos`, named `name`, of a struct goes to:
    /// `None` when there is none, or it has a value for row `row` already.
    #[inline]
    pub(crate) fn field(
        &mut self,
        pos: usize,
        name: &'static str,
        row: usize,
    ) -> Option<&mut AnyColumn> {
        let i = match self.written.get(pos) {
            Some(&(n, i)) if std::ptr::eq(n, name) => i,
            _ => self.find_field(pos, name, row)?,
        };
        Some(&mut self.columns[i])
    }

    /// [`field`](Self::field) for another struct than the last one.
    #[cold]
    fn find_field(&mut self, pos: usize, name: &'static str, row: usize) -> Option<usize> {
        self.written.truncate(pos);
        let i = match self.names.is_empty() {
            true => pos,
            false => self.names.iter().position(|n| n == name)?,
        };
        if self.columns.get(i)?.len() != row {
            return None;
        }
        self.written.push((name, i));
        Some(i)
    }
}

#[allow(private_interfaces)]
impl<S: TupleColumns> Column for Tuple<S> {
    fn read_prefix(&mut self, r: &mut Reader<'_>) -> Result<(), DecodeError> {
        for i in 0..self.columns.element_count() {
            self.columns.element_mut(i).read_prefix(r)?;
        }
        Ok(())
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
        for i in 0..self.columns.element_count() {
            self.columns.element_mut(i).forget_more();
        }
        self.sparse.iter_mut().for_each(|(_, st)| st.reset());
    }

    fn set_kinds(&mut self, kinds: &Kinds) {
        let n = self.columns.element_count();
        let any = kinds.elements.iter().any(|k| k.sparse);
        if any {
            self.sparse.resize_with(n, Default::default);
        }
        for i in 0..n {
            let k = kinds.elements.get(i).unwrap_or(&DEFAULT_KINDS);
            if let Some((sparse, _)) = self.sparse.get_mut(i) {
                *sparse = k.sparse;
            }
            self.columns.element_mut(i).set_kinds(k);
        }
    }

    fn expand_elements(&mut self, rows: usize, budget: &mut Budget) -> Result<(), DecodeError> {
        for i in 0..self.columns.element_count() {
            let col = self.columns.element_mut(i);
            match self.sparse.get_mut(i) {
                Some((true, st)) => st.expand(col, rows, budget)?,
                _ => col.expand_elements(rows, budget)?,
            }
        }
        Ok(())
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        for i in 0..self.columns.element_count() {
            self.columns.element_mut(i).take_rows(pick, budget)?;
        }
        Ok(())
    }

    fn write_prefix(&self, w: &mut Vec<u8>) {
        for i in 0..self.columns.element_count() {
            self.columns.element(i).write_prefix(w);
        }
    }

    fn write(&self, w: &mut Vec<u8>) {
        self.write_layout(w, StrLayout::Inline);
    }

    fn set_layout(&mut self, layout: StrLayout) {
        for i in 0..self.columns.element_count() {
            self.columns.element_mut(i).set_layout(layout);
        }
    }

    fn write_layout(&self, w: &mut Vec<u8>, layout: StrLayout) {
        for i in 0..self.columns.element_count() {
            self.columns.element(i).write_layout(w, layout);
        }
    }

    fn push_default(&mut self) {
        for i in 0..self.columns.element_count() {
            self.columns.element_mut(i).push_default();
        }
    }

    fn push_zero(&mut self) {
        for i in 0..self.columns.element_count() {
            self.columns.element_mut(i).push_zero();
        }
    }

    /// The first element's length, 0 for a tuple without elements.
    fn len(&self) -> usize {
        if self.columns.element_count() == 0 {
            0
        } else {
            self.columns.element(0).len()
        }
    }

    fn clear(&mut self) {
        for i in 0..self.columns.element_count() {
            self.columns.element_mut(i).clear();
        }
    }

    fn clear_for_more(&mut self) {
        for i in 0..self.columns.element_count() {
            self.columns.element_mut(i).clear_for_more();
        }
    }

    fn truncate(&mut self, rows: usize) {
        for i in 0..self.columns.element_count() {
            self.columns.element_mut(i).truncate(rows);
        }
    }

    fn consistent(&self) -> bool {
        let n = self.len();
        (0..self.columns.element_count()).all(|i| {
            let c = self.columns.element(i);
            c.len() == n && c.consistent()
        })
    }

    fn check_write(&self, server: Option<(u64, u64)>) -> Result<(), Error> {
        (0..self.columns.element_count())
            .try_for_each(|i| self.columns.element(i).check_write(server))
    }

    fn check_values(&self, t: &ChType, bad: &mut BadEnum<'_>) -> Result<(), Error> {
        match &*t.resolved() {
            ChType::Tuple(elems) => elems
                .iter()
                .enumerate()
                .try_for_each(|(i, (_, t))| self.columns.element(i).check_values(t, bad)),
            _ => Ok(()),
        }
    }

    fn encoded_len(&self) -> usize {
        (0..self.columns.element_count())
            .map(|i| self.columns.element(i).encoded_len())
            .sum()
    }

    /// Element names are not checked: the server matches elements by position.
    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::Tuple(elems)
            if elems.len() == self.columns.element_count()
                && elems.iter().enumerate().all(|(i, (_, e))| self.columns.element(i).accepts(e)))
    }

    fn type_name(&self) -> String {
        let parts: Vec<String> = (0..self.columns.element_count())
            .map(|i| self.columns.element(i).type_name())
            .collect();
        format!("Tuple<{}>", parts.join(", "))
    }
}
