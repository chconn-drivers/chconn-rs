//! `AggregateFunction` columns: the states of an aggregate function.

use super::kinds::{Budget, Pick};
use super::{Column, fit};
use crate::codec::reader::Reader;
use crate::codec::types::{ChType, parse};
use crate::error::{DecodeError, Error};

/// An `AggregateFunction(f, T...)` column. Each row is the bytes of a state,
/// those `CAST(state AS String)` gives, so the states of a table can be kept
/// and inserted again.
///
/// The server writes states one after another with no lengths. A column of
/// any function can be inserted, but only one of a function that tells where
/// its states end can be read: `count`, `sum`, `avg`, `min`, `max`, `any` and
/// `anyLast` of numbers, dates, strings and other fixed-size values. Any other is an
/// [`Error::Unsupported`]: select `CAST(state AS String)` for the state, or
/// `finalizeAggregation(state)` for its result.
#[derive(Debug, Clone)]
pub struct AggregateState {
    /// The type as the server writes it.
    ty: String,
    size: Option<Size>,
    data: Vec<u8>,
    /// Each row's end in `data`.
    ends: Vec<u64>,
    /// The ends of the rows a read found before its input ran out:
    /// [`read_more`](Column::read_more) goes on after them.
    found: Vec<u64>,
    /// The bytes of a whole column that
    /// [`clear_for_more`](Column::clear_for_more) put aside.
    found_data: Vec<u8>,
}

/// How long a state is.
#[derive(Debug, Clone, PartialEq)]
enum Size {
    Uvarint,
    Fixed(usize),
    /// So many bytes, then a uvarint.
    FixedUvarint(usize),
    /// A length of four bytes, negative for no value, then the string.
    Str,
    /// A byte, then the rest when that is not 0.
    Flag(Box<Size>),
}

impl Size {
    /// The size of the states of the function and arguments `args`, `None`
    /// when it is not known.
    fn of(args: &str) -> Option<Size> {
        let (function, arg) = match args.split_once(',') {
            Some((function, arg)) => (function.trim(), Some(arg.trim())),
            None => (args.trim(), None),
        };
        if function == "count" {
            return Some(Size::Uvarint);
        }
        if !matches!(function, "sum" | "avg" | "min" | "max" | "any" | "anyLast") {
            return None;
        }
        // Two arguments are not one type.
        Size::of_argument(function, &parse(arg?).ok()?)
    }

    fn of_argument(function: &str, arg: &ChType) -> Option<Size> {
        let arg = &*arg.resolved();
        match (function, arg) {
            (_, ChType::LowCardinality(t)) => Self::of_argument(function, t),
            // Whether there was a value that is not NULL.
            (_, ChType::Nullable(t)) => Some(Size::Flag(Box::new(Self::of_argument(function, t)?))),
            ("sum", t) => Some(Size::Fixed(sum_size(t)?)),
            ("avg", t) => Some(Size::FixedUvarint(sum_size(t)?)),
            (_, ChType::String) => Some(Size::Str),
            (_, t) => Some(Size::Flag(Box::new(Size::Fixed(value_size(t)?)))),
        }
    }

    /// How many bytes the state that `b` starts with has at least; all of
    /// them when that many are in `b`. `None` when `b` starts with no state.
    fn in_bytes(&self, b: &[u8]) -> Option<usize> {
        Some(match self {
            // The tenth byte has the last of 64 bits.
            Size::Uvarint
                if b.get(9).is_some_and(|&x| x > 1) && b[..9].iter().all(|&x| x >= 0x80) =>
            {
                return None;
            }
            Size::Uvarint => {
                let end = b.iter().position(|&x| x < 0x80);
                end.map_or(b.len() + 1, |i| i + 1)
            }
            Size::Fixed(n) => *n,
            Size::FixedUvarint(n) => n + Size::Uvarint.in_bytes(b.get(*n..).unwrap_or_default())?,
            Size::Str => match b.first_chunk::<4>() {
                Some(n) => 4 + usize::try_from(i32::from_le_bytes(*n)).unwrap_or(0),
                None => 4,
            },
            Size::Flag(rest) => match b.split_first() {
                None | Some((0, _)) => 1,
                Some((_, b)) => 1 + rest.in_bytes(b)?,
            },
        })
    }
}

/// The size of a sum of values of `t`.
fn sum_size(t: &ChType) -> Option<usize> {
    let least = match t {
        ChType::Decimal(..) | ChType::DateTime64(..) | ChType::Time64(_) => 16,
        _ => 8,
    };
    value_size(t).map(|n| n.max(least))
}

/// The size of a value of `t`, when that is fixed.
fn value_size(t: &ChType) -> Option<usize> {
    use ChType as T;
    Some(match t {
        T::Int8 | T::UInt8 | T::Bool | T::Enum8(_) => 1,
        T::Int16 | T::UInt16 | T::BFloat16 | T::Date | T::Enum16(_) => 2,
        T::Int32 | T::UInt32 | T::Float32 | T::Date32 | T::DateTime(_) | T::Time | T::Ipv4 => 4,
        T::Int64 | T::UInt64 | T::Float64 | T::DateTime64(..) | T::Time64(_) | T::Interval(_) => 8,
        T::Int128 | T::UInt128 | T::Uuid | T::Ipv6 => 16,
        T::Int256 | T::UInt256 => 32,
        T::Decimal(p, _) => match p {
            ..=9 => 4,
            10..=18 => 8,
            19..=38 => 16,
            _ => 32,
        },
        // The largest a server has, so that no sum with it overflows.
        T::FixedString(n) if *n <= 0xFF_FFFF => *n,
        _ => return None,
    })
}

/// The function and arguments of the type `AggregateFunction(...)`.
fn arguments(ty: &str) -> Option<&str> {
    ty.strip_prefix("AggregateFunction(")?.strip_suffix(')')
}

impl AggregateState {
    /// An empty column of the type `ty`, as the server writes it:
    /// `AggregateFunction(uniq, UInt64)`. [`Error::Usage`] when that is
    /// another type.
    pub fn new(ty: &str) -> Result<Self, Error> {
        let Some(args) = arguments(ty) else {
            return Err(Error::Usage(format!("{ty} is not an AggregateFunction")));
        };
        Ok(Self {
            ty: ty.to_owned(),
            size: Size::of(args),
            data: Vec::new(),
            ends: Vec::new(),
            found: Vec::new(),
            found_data: Vec::new(),
        })
    }

    /// The bytes of the state in row `i`. Panics when `i >= len()`.
    pub fn get(&self, i: usize) -> &[u8] {
        let start = i.checked_sub(1).map_or(0, |i| self.ends[i]);
        &self.data[start as usize..self.ends[i] as usize]
    }

    /// Appends a state. [`Error::Usage`] when `state` is empty, or for a
    /// function of known states is not one of them: the server would take
    /// what follows it as a part of it.
    pub fn push(&mut self, state: &[u8]) -> Result<(), Error> {
        let bad = |what: String| Err(Error::Usage(format!("{what} for {}", self.ty)));
        if state.is_empty() {
            return bad("an empty state".into());
        }
        if let Some(size) = &self.size {
            let Some(n) = size.in_bytes(state) else {
                return bad("bytes that are not a state".into());
            };
            if n != state.len() {
                let least = if n > state.len() { "at least " } else { "" };
                return bad(format!("a state of {} bytes, not {least}{n},", state.len()));
            }
        }
        self.data.extend_from_slice(state);
        self.ends.push(self.data.len() as u64);
        Ok(())
    }

    /// Reads the rows after those in `ends`, and the bytes of all.
    fn read_rows(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        if rows == 0 {
            return Ok(());
        }
        let Some(size) = &self.size else {
            return Err(DecodeError::Unsupported(format!(
                "{} in a result: select CAST(column AS String) for the state, \
                 or finalizeAggregation(column) for its result",
                self.ty
            )));
        };
        let src = r.rest();
        let mut end = self.ends.last().map_or(0, |&end| end as usize);
        // Every state takes at least a byte.
        let least = end.saturating_add(rows - self.ends.len());
        if least > src.len() {
            self.found = std::mem::take(&mut self.ends);
            return Err(DecodeError::NeedMore(least - src.len()));
        }
        self.ends.reserve_exact(rows - self.ends.len());
        for left in (0..rows - self.ends.len()).rev() {
            let Some(n) = size.in_bytes(&src[end..]) else {
                self.ends.clear();
                return Err(DecodeError::Corrupt(format!("not a state of {}", self.ty)));
            };
            if end.saturating_add(n) > src.len() {
                let need = end.saturating_add(n).saturating_add(left);
                self.found = std::mem::take(&mut self.ends);
                return Err(DecodeError::NeedMore(need - src.len()));
            }
            end += n;
            self.ends.push(end as u64);
        }
        fit(&mut self.data, end);
        self.data.extend_from_slice(r.bytes(end)?);
        Ok(())
    }

    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.len()).map(|i| self.get(i))
    }
}

#[allow(private_interfaces)]
impl Column for AggregateState {
    fn read(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.data.clear();
        fit(&mut self.ends, rows);
        self.forget_more();
        self.read_rows(r, rows)
    }

    fn read_more(&mut self, r: &mut Reader<'_>, rows: usize) -> Result<(), DecodeError> {
        self.clear();
        self.ends = std::mem::take(&mut self.found);
        if !self.found_data.is_empty() {
            // The whole column, read before.
            r.bytes(self.found_data.len())?;
            self.data = std::mem::take(&mut self.found_data);
            return Ok(());
        }
        self.read_rows(r, rows)
    }

    fn forget_more(&mut self) {
        self.found = Vec::new();
        self.found_data = Vec::new();
    }

    fn clear_for_more(&mut self) {
        // With no rows, `found` has those of a read that ran out.
        if !self.ends.is_empty() {
            self.found = std::mem::take(&mut self.ends);
            self.found_data = std::mem::take(&mut self.data);
        }
    }

    fn write(&self, w: &mut Vec<u8>) {
        w.extend_from_slice(&self.data);
    }

    /// Of no bytes, which is not a state: `check_write` refuses it.
    fn push_default(&mut self) {
        self.ends.push(self.data.len() as u64);
    }

    fn len(&self) -> usize {
        self.ends.len()
    }

    fn clear(&mut self) {
        self.data.clear();
        self.ends.clear();
    }

    fn truncate(&mut self, rows: usize) {
        self.ends.truncate(rows);
        self.data
            .truncate(self.ends.last().map_or(0, |&end| end as usize));
    }

    fn encoded_len(&self) -> usize {
        self.data.len()
    }

    fn check_write(&self, _server: Option<(u64, u64)>) -> Result<(), Error> {
        match self.iter().position(<[u8]>::is_empty) {
            Some(i) => Err(Error::Usage(format!("no state of {} in row {i}", self.ty))),
            None => Ok(()),
        }
    }

    fn take_rows(&mut self, pick: &Pick<'_>, budget: &mut Budget) -> Result<(), DecodeError> {
        budget.charge(pick.len().saturating_mul(8))?;
        let mut total = 0usize;
        pick.each(|i| total = total.saturating_add(self.get(i).len()));
        budget.charge(total)?;
        let mut data = Vec::with_capacity(total);
        let mut ends = Vec::with_capacity(pick.len());
        pick.each(|i| {
            data.extend_from_slice(self.get(i));
            ends.push(data.len() as u64);
        });
        (self.data, self.ends) = (data, ends);
        Ok(())
    }

    fn accepts(&self, t: &ChType) -> bool {
        matches!(&*t.resolved(), ChType::Other(ty) if *ty == self.ty)
    }

    fn type_name(&self) -> String {
        format!("AggregateState({})", self.ty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::column::AnyColumn;

    fn hex(s: &str) -> Vec<u8> {
        let byte = |i| u8::from_str_radix(&s[i..i + 2], 16).unwrap();
        (0..s.len()).step_by(2).map(byte).collect()
    }

    /// States as the server writes them, for its types.
    fn states() -> Vec<(&'static str, Vec<Vec<u8>>)> {
        let long = format!("c9000000{}00", "79".repeat(200));
        let wide = "12".repeat(32);
        let all: [(&str, &[&str]); 15] = [
            ("count", &["00", "03", "ac02"]),
            ("count, Nullable(String)", &["03"]),
            ("sum, UInt8", &["1200000000000000", "0000000000000000"]),
            ("sum, Float32", &["0000000000001e40"]),
            ("sum, Decimal(9, 2)", &["58020000000000000000000000000000"]),
            ("sum, Int256", &[&wide]),
            ("sum, Nullable(UInt64)", &["00", "011200000000000000", "00"]),
            (
                "avg, UInt64",
                &["120000000000000003", "1200000000000000ac02"],
            ),
            (
                "avg, DateTime64(3)",
                &["3075000000000000000000000000000003"],
            ),
            (
                "avg, LowCardinality(Nullable(UInt8))",
                &["01050000000000000001", "00"],
            ),
            ("min, Enum8('a, (' = 1)", &["0101", "00"]),
            ("max, FixedString(3)", &["01616263", "00"]),
            ("max, IntervalDay", &["010200000000000000"]),
            (
                "any, String",
                &["020000007800", "ffffffff", "0100000000", &long],
            ),
            ("anyLast, Nullable(String)", &["00", "01020000007800"]),
        ];
        let bytes = |v: &[&str]| v.iter().map(|s| hex(s)).collect();
        all.iter().map(|(t, v)| (*t, bytes(v))).collect()
    }

    fn column(args: &str) -> AnyColumn {
        let ty = parse(&format!("AggregateFunction({args})")).unwrap();
        let col = AnyColumn::for_type(&ty).unwrap();
        assert!(col.accepts(&ty));
        col
    }

    fn rows(col: &AnyColumn) -> Vec<Vec<u8>> {
        let AnyColumn::AggregateState(c) = col else {
            panic!("{}", col.type_name())
        };
        c.iter().map(<[u8]>::to_vec).collect()
    }

    fn pushed(args: &str, states: &[&[u8]]) -> Result<AnyColumn, Error> {
        let AnyColumn::AggregateState(mut c) = column(args) else {
            panic!("not of states")
        };
        for s in states {
            c.push(s)?;
        }
        Ok(AnyColumn::AggregateState(c))
    }

    #[test]
    fn states_round_trip() {
        for (args, states) in states() {
            let refs: Vec<&[u8]> = states.iter().map(Vec::as_slice).collect();
            let col = pushed(args, &refs).unwrap();
            col.check_write(None).unwrap();
            let mut wire = Vec::new();
            col.write(&mut wire);
            assert_eq!(wire, states.concat(), "{args}");
            assert_eq!(col.encoded_len(), wire.len());

            let mut col = column(args);
            for n in 0..wire.len() {
                let got = col.read(&mut Reader::new(&wire[..n]), states.len());
                let Err(DecodeError::NeedMore(more)) = got else {
                    panic!("{args} cut to {n} bytes: {got:?}")
                };
                assert!(more > 0 && n + more <= wire.len(), "{args} {n} {more}");
            }
            // The same with what the reads before found, a byte at a time.
            let mut col = column(args);
            for n in 0..wire.len() {
                let got = col.read_more(&mut Reader::new(&wire[..n]), states.len());
                assert!(matches!(got, Err(DecodeError::NeedMore(_))), "{args} {n}");
                assert!(col.is_empty());
                col.clear_for_more();
            }
            let AnyColumn::AggregateState(c) = &col else {
                panic!("not of states")
            };
            assert_eq!(c.found.len(), states.len() - 1, "{args}");
            let end = wire.len();
            wire.push(7);
            for _ in 0..2 {
                let mut r = Reader::new(&wire);
                col.read_more(&mut r, states.len()).unwrap();
                assert_eq!(rows(&col), states, "{args}");
                assert_eq!(r.remaining(), 1);
                // A column after it ran out of input.
                col.clear_for_more();
                assert!(col.is_empty());
            }
            let mut r = Reader::new(&wire);
            col.read(&mut r, states.len()).unwrap();
            assert_eq!(rows(&col), states, "{args}");
            assert_eq!(r.remaining(), wire.len() - end);

            col.truncate(1);
            assert_eq!(rows(&col), states[..1]);
            let mut first = Vec::new();
            col.write(&mut first);
            assert_eq!(first, states[0]);
        }
    }

    #[test]
    fn refuses_what_is_not_a_state() {
        for (args, states) in states() {
            for s in &states {
                let long = [s.as_slice(), b"x"].concat();
                for bad in [&b""[..], &long, &s[..s.len() - 1]] {
                    let e = pushed(args, &[bad]).unwrap_err();
                    assert!(matches!(e, Error::Usage(_)), "{args} {bad:?}: {e}");
                }
            }
        }
        assert!(pushed("uniq, UInt8", &[b""]).is_err());
        let mut col = pushed("uniq, UInt8", &[b"ab"]).unwrap();
        col.push_default();
        assert!(col.check_write(None).is_err());
        assert!(AggregateState::new("UInt8").is_err());
    }

    #[test]
    fn corrupt_states() {
        let long = "80".repeat(10);
        let over = format!("{}02", "ff".repeat(9));
        let zeros = "00".repeat(8);
        for (args, state) in [
            ("count", &long),
            ("count", &over),
            ("avg, UInt64", &format!("{zeros}{long}")),
            ("avg, Nullable(UInt64)", &format!("01{zeros}{over}")),
        ] {
            let state = hex(state);
            assert!(pushed(args, &[&state]).is_err(), "{args}");
            let got = column(args).read(&mut Reader::new(&state), 1);
            assert!(
                matches!(got, Err(DecodeError::Corrupt(_))),
                "{args} {got:?}"
            );
        }
        pushed("count", &[&hex(&format!("{}01", "ff".repeat(9)))]).unwrap();
        for n in ["16777216", "18446744073709551615"] {
            let got =
                column(&format!("min, FixedString({n})")).read(&mut Reader::new(b"\x01ab"), 1);
            assert!(
                matches!(got, Err(DecodeError::Unsupported(_))),
                "{n} {got:?}"
            );
        }
    }

    #[test]
    fn unknown_sizes_are_only_written() {
        for args in [
            "uniq, UInt64",
            "quantiles(0.5, 0.9), UInt64",
            "1, sumMap, Array(UInt8), Array(UInt8)",
            "argMax, String, UInt64",
            "min, Array(UInt8)",
            "min, Tuple(UInt8)",
            "sumIf, UInt8, UInt8",
            "sum, Nullable(Nothing)",
        ] {
            let mut col = column(args);
            col.read(&mut Reader::new(b""), 0).unwrap();
            let e = col.read(&mut Reader::new(b"abcd"), 1).unwrap_err();
            assert!(
                matches!(&e, DecodeError::Unsupported(m) if m.contains("CAST(column AS String)")),
                "{args}: {e:?}"
            );
            let mut wire = Vec::new();
            pushed(args, &[b"ab", b"c"]).unwrap().write(&mut wire);
            assert_eq!(wire, b"abc");
        }
    }
}
