//! The `Native` format in memory.

use crate::codec::block::{BlockOpts, ColumnHeader, decode_block_any};
use crate::codec::column::AnyColumn;
use crate::codec::reader::Reader;
use crate::error::Result;

const FORMAT: BlockOpts = BlockOpts {
    revision: 0,
    with_info: false,
};

/// Reads data in ClickHouse's `Native` format from memory, without a server:
/// a file written with `INTO OUTFILE ... FORMAT Native`, or what
/// `clickhouse-local` or chDB give for a query.
///
/// It is used as a [`Select`](crate::Select) of any columns is: call
/// [`next`](Self::next) until it returns `false`.
///
/// ```
/// # fn main() -> chconn::Result<()> {
/// use chconn::NativeReader;
/// use chconn::codec::column::AnyColumn;
///
/// // SELECT 7::UInt8 AS n FORMAT Native
/// let data = b"\x01\x01\x01n\x05UInt8\x07";
/// let mut r = NativeReader::new(data);
/// while r.next()? {
///     if let AnyColumn::U8(n) = &r.columns()[0] {
///         assert_eq!(n.values(), [7]);
///     }
/// }
/// # Ok(())
/// # }
/// ```
pub struct NativeReader<'a> {
    data: &'a [u8],
    cols: Vec<AnyColumn>,
    schema: Option<Vec<ColumnHeader>>,
}

impl<'a> NativeReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        NativeReader {
            data,
            cols: Vec::new(),
            schema: None,
        }
    }

    /// Moves to the next block with rows. `true`: the columns hold it;
    /// `false`: the data has ended. Data that ends inside a block, or is no
    /// `Native`, is an error, which every later call gives again.
    #[allow(clippy::should_implement_trait)] // As `Select::next`.
    pub fn next(&mut self) -> Result<bool> {
        while !self.data.is_empty() {
            let mut r = Reader::new(self.data);
            let rows = decode_block_any(&mut r, FORMAT, &mut self.cols, &mut self.schema)?;
            self.data = &self.data[r.position()..];
            if rows > 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The block that [`next`](Self::next) moved to. Only of use after it
    /// returned `true`.
    pub fn columns(&self) -> &[AnyColumn] {
        &self.cols
    }

    pub fn columns_mut(&mut self) -> &mut [AnyColumn] {
        &mut self.cols
    }

    /// The columns' names and types; `None` until [`next`](Self::next) read a
    /// block. A result without rows may be no data at all, and then has none.
    pub fn schema(&self) -> Option<&[ColumnHeader]> {
        self.schema.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use crate::codec::block::encode_block;
    use crate::codec::column::{Column, LowCardinality, Num, Str};

    fn header(name: &str, ty: &str) -> ColumnHeader {
        ColumnHeader {
            name: name.into(),
            type_name: ty.into(),
            ty: crate::codec::types::parse(ty).unwrap(),
        }
    }

    fn block(rows: std::ops::Range<u64>) -> Vec<u8> {
        let (mut n, mut s, mut l) = (Num::new(), Str::new(), LowCardinality::new(Str::new()));
        for i in rows {
            n.push(i);
            s.push(format!("s{i}").as_bytes());
            l.push(format!("{}", i % 2).as_bytes());
        }
        let h = [
            header("n", "UInt64"),
            header("s", "String"),
            header("l", "LowCardinality(String)"),
        ];
        let mut out = Vec::new();
        encode_block(&mut out, FORMAT, &h, &(&mut n, &mut s, &mut l));
        out
    }

    #[test]
    fn reads_every_block() {
        let data = [block(0..3), block(3..3), block(3..5)].concat();
        let mut r = NativeReader::new(&data);
        assert!(r.schema().is_none());
        let (mut rows, mut blocks) = (Vec::new(), 0);
        while r.next().unwrap() {
            blocks += 1;
            let [
                AnyColumn::U64(n),
                AnyColumn::Str(s),
                AnyColumn::LowCardinality(l),
            ] = r.columns()
            else {
                panic!("{:?}", r.columns())
            };
            assert_eq!((s.len(), l.len()), (n.len(), n.len()));
            rows.extend(n.values().iter().zip(0..).map(|(&n, i)| {
                assert_eq!(s.get_str(i).unwrap(), format!("s{n}"));
                n
            }));
        }
        assert_eq!((rows, blocks), (vec![0, 1, 2, 3, 4], 2));
        assert_eq!(r.schema().unwrap()[2].type_name, "LowCardinality(String)");
        assert!(!r.next().unwrap());
    }

    #[test]
    fn no_data_and_no_rows() {
        let mut r = NativeReader::new(b"");
        assert!(!r.next().unwrap() && r.schema().is_none());
        let data = block(0..0);
        let mut r = NativeReader::new(&data);
        assert!(!r.next().unwrap());
        assert_eq!(r.schema().unwrap().len(), 3);
    }

    #[test]
    fn data_that_is_cut_or_not_native_is_an_error() {
        let first = block(0..3);
        let data = [first.clone(), block(3..5)].concat();
        for end in 1..data.len() {
            let mut r = NativeReader::new(&data[..end]);
            if end >= first.len() {
                assert!(r.next().unwrap(), "{end}");
            }
            if end == first.len() {
                assert!(!r.next().unwrap());
                continue;
            }
            for _ in 0..2 {
                let e = r.next().unwrap_err();
                assert!(matches!(e, Error::Corrupt(_)), "{end}: {e}");
            }
        }
        assert!(NativeReader::new(b"id,name\n1,a\n").next().is_err());
        let other = {
            let mut out = Vec::new();
            let mut n = Num::<u8>::new();
            n.push(1);
            encode_block(&mut out, FORMAT, &[header("n", "UInt8")], &(&mut n,));
            out
        };
        let data = [first, other].concat();
        let mut r = NativeReader::new(&data);
        assert!(r.next().unwrap());
        assert!(matches!(r.next(), Err(Error::Schema { .. })));
    }
}
