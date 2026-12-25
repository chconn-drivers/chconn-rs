//! `Variant(T1, T2, …)`: a `UInt64` discriminators mode in the prefix, then
//! each member's prefix; as data one discriminator byte per row (255 is NULL,
//! otherwise the index of the member holding the row), then each member's
//! rows as a column of its own.

use super::kinds::{Budget, Pick, Rollback};
use super::{AnyColumn, BadEnum, Column, StrLayout, fit};
use crate::codec::reader::Reader;
use crate::codec::types::{ChType, oldest_spelling, parse, parse_sent};
use crate::error::{DecodeError, Error};

/// The discriminator of a NULL row.
const NULL: u8 = 255;
/// The server's `DiscriminatorsSerializationMode::BASIC`: one byte per row.
const BASIC_MODE: u64 = 0;
/// `COMPACT`, which servers write in MergeTree parts but not in Native.
const COMPACT_MODE: u64 = 1;

/// A `Variant(T1, T2, …)` column: each row is NULL or a value of one member
/// type. The members are in the order of its [`ChType::Variant`].
#[derive(Debug, Clone)]
pub struct Variant {
    discriminators: Vec<u8>,
    /// Each row's row within its member (0 for NULL).
    offsets: Vec<u32>,
    variants: Vec<AnyColumn>,
    /// Each member's type as [`ChType`]'s `Display` writes it.
    names: Vec<String>,
    /// Each member's type; `None` for a Dynamic's shared variant.
    types: Vec<Option<ChType>>,
}

impl Variant {
    /// A column for the members of `Variant(members)`, in the order given.
    pub(crate) fn new(members: &[ChType]) -> Result<Self, Error> {
        if members.is_empty() || members.len() > usize::from(NULL) {
            return Err(Error::Usage(format!(
                "a Variant needs 1 to {NULL} members, not {}",
                members.len()
            )));
        }
        let variants = members
            .iter()
            .map(AnyColumn::for_type)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            discriminators: Vec::new(),
            offsets: Vec::new(),
            variants,
            types: members.iter().cloned().map(Some).collect(),
            names: members.iter().map(ToString::to_string).collect(),
        })
    }

    /// Row `i`'s member index into [`variant`](Self::variant), `None` for
    /// NULL. Panics when `i >= len()`.
    pub fn discriminator(&self, i: usize) -> Option<u8> {
        let d = self.discriminators[i];
        (d != NULL).then_some(d)
    }

    /// Member `d`'s column, holding the rows whose discriminator is `d`.
    /// Panics when there is no member `d`.
    pub fn variant(&self, d: u8) -> &AnyColumn {
        &self.variants[usize::from(d)]
    }

    /// Row `i`'s row within its member's column; 0 for NULL. Panics when
    /// `i >= len()`.
    pub fn offset(&self, i: usize) -> usize {
        self.offsets[i] as usize
    }

    /// Appends a row of member type `type_name` (fastest as `ChType`'s
    /// `Display` writes it, e.g. `Array(UInt8)`): `f` pushes exactly one
    /// value to that member's column. [`Error::Usage`] when there is no such
    /// member or `f` pushes some other number of values; when `f` fails (or
    /// pushes the wrong number) the member is rolled back.
    pub fn push(
        &mut self,
        type_name: &str,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let spelled = || {
            let find = |f: &dyn Fn(&ChType) -> bool| {
                self.types.iter().position(|t| t.as_ref().is_some_and(f))
            };
            let sent = parse_sent(type_name).ok();
            if let Some(d) = sent.and_then(|sent| find(&|t| *t == sent)) {
                return Some(d);
            }
            let ty = parse(type_name).ok()?;
            find(&|t| *t == ty)
                // The server may have a nested Variant's members in another order.
                .or_else(|| find(&|t| parse(&t.to_string()).is_ok_and(|t| t == ty)))
        };
        let Some(d) = self.position(type_name).or_else(spelled) else {
            return Err(Error::Usage(format!(
                "Variant({}) has no member {type_name}",
                self.names.join(", ")
            )));
        };
        self.push_at(d, f)
    }

    /// [`push`](Self::push) to member `d`.
    pub(crate) fn push_at(
        &mut self,
        d: usize,
        f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let offset = push_one(&self.names[d], &mut self.variants[d], f)?;
        self.discriminators.push(d as u8);
        self.offsets.push(offset);
        Ok(())
    }

    /// Appends a row of a new member whose column `col` holds the row's value
    /// alone. The member is added at its place by name; the rows of the
    /// members after it keep their values. Returns its index.
    pub(crate) fn push_new(&mut self, name: String, ty: ChType, col: AnyColumn) -> usize {
        let sorted = self.names.is_sorted();
        let d = self.names.partition_point(|n| match sorted {
            true => *n < name,
            false => oldest_spelling(n) < name,
        });
        let at = d as u8;
        for x in &mut self.discriminators {
            *x += u8::from(*x != NULL && *x >= at);
        }
        self.names.insert(d, name);
        self.types.insert(d, Some(ty));
        self.variants.insert(d, col);
        self.discriminators.push(at);
        self.offsets.push(0);
        d
    }

    /// Appends a NULL row.
    pub fn push_null(&mut self) {
        self.discriminators.push(NULL);
        self.offsets.push(0);
    }

    /// Puts `n` NULL rows before the others.
    pub(crate) fn lead_nulls(&mut self, n: usize) {
        let rows = n + self.len();
        let mut discriminators = Vec::with_capacity(rows + 1);
        discriminators.resize(n, NULL);
        discriminators.append(&mut self.discriminators);
        self.discriminators = discriminators;
        let mut offsets = Vec::with_capacity(rows + 1);
        offsets.resize(n, 0);
        offsets.append(&mut self.offsets);
        self.offsets = offsets;
    }

    /// A Variant of `members` already in the server's order, each `(name,
    /// type, column)`; for Dynamic, whose shared variant is a member named
    /// `SharedVariant` with no type.
    pub(crate) fn from_sorted(members: Vec<(String, Option<ChType>, AnyColumn)>) -> Self {
        let mut names = Vec::with_capacity(members.len());
        let mut types = Vec::with_capacity(members.len());
        let mut variants = Vec::with_capacity(members.len());
        for (n, t, c) in members {
            names.push(n);
            types.push(t);
            variants.push(c);
        }
        Self {
            discriminators: Vec::new(),
            offsets: Vec::new(),
            variants,
            names,
            types,
        }
    }

    /// The member named `name`.
    pub(crate) fn position(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|n| n == name)
    }

    pub(crate) fn names(&self) -> &[String] {
        &self.names
    }

    /// Each member's type, as [`names`](Self::names); `None` for a
    /// Dynamic's shared variant.
    pub(crate) fn types(&self) -> &[Option<ChType>] {
        &self.types
    }

    /// Drops the members for which `keep` is false; they must hold no rows.
    pub(crate) fn retain_members(&mut self, keep: &[bool]) {
        debug_assert_eq!(keep.len(), self.variants.len());
        // Each member's new index; NULL stays.
        let mut to = [NULL; 256];
        for (new, d) in (0..keep.len()).filter(|&d| keep[d]).enumerate() {
            to[d] = new as u8;
        }
        for x in &mut self.discriminators {
            *x = to[usize::from(*x)];
        }
        let mut it = keep.iter();
        self.names.retain(|_| *it.next().unwrap());
        let mut it = keep.iter();
        self.types.retain(|_| *it.next().unwrap());
        let mut it = keep.iter();
        self.variants.retain(|_| *it.next().unwrap());
    }

    /// How many of the first `rows` rows each member holds.
    fn counts(&self, rows: usize) -> Vec<usize> {
        let mut counts = vec![0; self.variants.len()];
        for &d in &self.discriminators[..rows] {
            if let Some(c) = counts.get_mut(usize::from(d)) {
                *c += 1;
            }
        }
        counts
    }
}

/// Pushes the one value of `f` to `col`, the member of type `type_name`, and
/// returns its row there. The member is rolled back when `f` fails, panics
/// or pushes some other number of values.
pub(super) fn push_one(
    type_name: &str,
    col: &mut AnyColumn,
    f: impl FnOnce(&mut AnyColumn) -> Result<(), Error>,
) -> Result<u32, Error> {
    let before = col.len();
    let offset = u32::try_from(before)
        .map_err(|_| Error::Usage("a Variant member holds at most 2^32 rows".into()))?;
    let member = Rollback { col, rows: before };
    f(member.col)?;
    let after = member.col.len();
    if after != before + 1 {
        return Err(Error::Usage(format!(
            "a Variant row of {type_name} must push 1 value; \
             the member went from {before} to {after}"
        )));
    }
    std::mem::forget(member);
    Ok(offset)
}

/// A callback given the column of `what` put `c` in its place.
pub(super) fn replaced(what: &str, c: &AnyColumn) -> Error {
    Error::Usage(format!(
        "the column of {what} was replaced by a {}, not of its type",
        c.type_name()
    ))
}

#[allow(private_interfaces)]
impl Column for Variant {
    fn read_prefix(&mut self, r: &mut Reader<'_>) -> Result<(), DecodeError> {
        match r.u64()? {
            BASIC_MODE => {}
            COMPACT_MODE => {
                return Err(DecodeError::Unsupported(
                    "compact Variant discriminators are not supported \
                     (servers send the basic mode in Native)"
                        .into(),
                ));
            }
            m => {
                return Err(DecodeError::Corrupt(format!(
                    "unknown Variant discriminators mode {m}"
                )));
            }
        }
        for c in &mut self.variants {
            c.read_prefix(r)?;
        }
        Ok(())
    }

    // Every discriminator comes before any member's rows, and only they say
    // how many rows each member has.
    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        let src = r.bytes(rows)?;
        if u32::try_from(rows).is_err() {
            return Err(DecodeError::Limit {
                what: "Variant rows in a block",
                value: rows as u64,
                max: u64::from(u32::MAX),
            });
        }
        let n = self.variants.len();
        let mut counts = vec![0u32; n];
        fit(&mut self.offsets, rows);
        self.offsets.reserve(rows);
        for &d in src {
            if d == NULL {
                self.offsets.push(0);
                continue;
            }
            let Some(c) = counts.get_mut(usize::from(d)) else {
                // Leave no offsets for rows whose discriminators are not kept.
                self.clear();
                return Err(DecodeError::Corrupt(format!(
                    "Variant discriminator {d} out of range for {n} members"
                )));
            };
            self.offsets.push(*c);
            *c += 1;
        }
        fit(&mut self.discriminators, rows);
        self.discriminators.extend_from_slice(src);
        for (c, &k) in self.variants.iter_mut().zip(&counts) {
            c.read(r, k as usize)?;
        }
        Ok(())
    }

    fn write_prefix(&self, w: &mut Vec<u8>) {
        w.extend_from_slice(&BASIC_MODE.to_le_bytes());
        for c in &self.variants {
            c.write_prefix(w);
        }
    }

    fn write(&self, w: &mut Vec<u8>) {
        self.write_layout(w, StrLayout::Inline);
    }

    fn set_layout(&mut self, layout: StrLayout) {
        for c in &mut self.variants {
            c.set_layout(layout);
        }
    }

    fn write_layout(&self, w: &mut Vec<u8>, layout: StrLayout) {
        w.extend_from_slice(&self.discriminators);
        for c in &self.variants {
            c.write_layout(w, layout);
        }
    }

    /// NULL, as the server's default for a Variant.
    fn push_default(&mut self) {
        self.push_null();
    }

    /// Charged the discriminator and member offset of each row, as held;
    /// the members charge their own.
    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        let n = pick.len();
        budget.charge(n.saturating_mul(1 + size_of::<u32>()))?;
        // The rows each member keeps: charged while they are held.
        let mut counts = vec![0usize; self.variants.len()];
        pick.each(|i| {
            if let Some(n) = counts.get_mut(usize::from(self.discriminators[i])) {
                *n += 1;
            }
        });
        let held = counts.iter().sum::<usize>() * size_of::<u32>();
        budget.charge(held)?;
        let mut members: Vec<Vec<u32>> = counts.into_iter().map(Vec::with_capacity).collect();
        let mut discriminators = Vec::with_capacity(n);
        let mut offsets = Vec::with_capacity(n);
        pick.each(|i| {
            let d = self.discriminators[i];
            discriminators.push(d);
            if d == NULL {
                offsets.push(0);
            } else {
                let m = &mut members[usize::from(d)];
                offsets.push(m.len() as u32);
                m.push(self.offsets[i]);
            }
        });
        for (c, m) in self.variants.iter_mut().zip(&members) {
            c.take_rows(&Pick::Rows(m), budget)?;
        }
        budget.refund(held);
        self.discriminators = discriminators;
        self.offsets = offsets;
        Ok(())
    }

    fn len(&self) -> usize {
        self.discriminators.len()
    }

    fn clear(&mut self) {
        self.discriminators.clear();
        self.offsets.clear();
        for c in &mut self.variants {
            c.clear();
        }
    }

    // Only the members of the dropped rows: `push_at` rolls back a value
    // whose row it does not append.
    fn truncate(&mut self, rows: usize) {
        for i in (rows..self.len()).rev() {
            if let Some(d) = self.discriminator(i) {
                self.variants[usize::from(d)].truncate(self.offsets[i] as usize);
            }
        }
        self.discriminators.truncate(rows);
        self.offsets.truncate(rows);
    }

    fn consistent(&self) -> bool {
        self.discriminators
            .iter()
            .all(|&d| d == NULL || usize::from(d) < self.variants.len())
            && self
                .variants
                .iter()
                .zip(self.counts(self.len()))
                .all(|(c, k)| c.len() == k && c.consistent())
    }

    fn check_write(&self, server: Option<(u64, u64)>) -> Result<(), Error> {
        for ((t, name), c) in self.types.iter().zip(&self.names).zip(&self.variants) {
            if t.as_ref().is_some_and(|t| !c.accepts(t)) {
                return Err(replaced(name, c));
            }
            c.check_write(server)?;
        }
        Ok(())
    }

    /// By the members' own types, which a Dynamic has too.
    fn check_values(&self, _t: &ChType, bad: &mut BadEnum<'_>) -> Result<(), Error> {
        for (d, (t, c)) in self.types.iter().zip(&self.variants).enumerate() {
            let Some(t) = t else { continue };
            // The member's rows, found once: a Nullable around it may ignore many.
            let mut rows = Vec::new();
            c.check_values(t, &mut |i, x, t| {
                if rows.is_empty() {
                    rows = vec![0; c.len()];
                    for (row, &m) in self.discriminators.iter().enumerate() {
                        if usize::from(m) == d {
                            rows[self.offset(row)] = row;
                        }
                    }
                }
                bad(rows[i], x, t)
            })?;
        }
        Ok(())
    }

    fn encoded_len(&self) -> usize {
        8 + self.discriminators.len() + self.variants.iter().map(Column::encoded_len).sum::<usize>()
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::Variant(members)
            if members.len() == self.variants.len()
                && members.iter().zip(&self.names).zip(&self.variants)
                    .all(|((m, name), c)| m.to_string() == *name && c.accepts(m)))
    }

    fn type_name(&self) -> String {
        let parts: Vec<String> = self.variants.iter().map(Column::type_name).collect();
        format!("Variant<{}>", parts.join(", "))
    }
}
