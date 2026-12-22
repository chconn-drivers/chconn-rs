//! Native blocks: header, BlockInfo and column data.

use super::column::{AnyColumn, Column, ColumnSet};
use super::reader::Reader;
use super::types::{ChType, parse};
use super::write::{put_i32, put_string, put_u8, put_uvarint};
use crate::error::{DecodeError, Error};

/// First revision whose column headers carry a custom-serialization byte.
const REVISION_WITH_CUSTOM_SERIALIZATION: u64 = 54454;

/// One column of a block header.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ColumnHeader {
    pub name: String,
    /// The type exactly as the server sent it.
    pub type_name: String,
    pub ty: ChType,
}

/// How a block is framed beyond the Native file format.
#[derive(Debug, Clone, Copy)]
pub struct BlockOpts {
    /// Negotiated protocol revision; 0 for a Native file.
    pub revision: u64,
    /// A BlockInfo field list precedes the block (TCP: true; Native file: false).
    pub with_info: bool,
}

impl BlockOpts {
    fn custom_serialization(self) -> bool {
        self.revision >= REVISION_WITH_CUSTOM_SERIALIZATION
    }
}

/// Where a block's columns come from.
enum Target<'a> {
    /// The caller's columns, checked with `accepts` on the first block.
    Bound(&'a mut dyn ColumnSet),
    /// Built from the header on the first block.
    Any(&'a mut Vec<AnyColumn>),
    /// Read and dropped, column by column; no schema is kept or checked.
    Skip,
}

/// Decodes one block into `cols`. If `cols.count() == 0` the caller wanted a
/// dynamic decode: use [`decode_block_any`].
///
/// On the first block (`schema` is None) fills `schema` and checks every
/// column's `accepts`; on later blocks compares the header to `schema` →
/// `DecodeError::Schema` on change. `schema` is only set by a successful decode.
#[cfg(test)]
pub(crate) fn decode_block(
    r: &mut Reader<'_>,
    o: BlockOpts,
    cols: &mut dyn ColumnSet,
    schema: &mut Option<Vec<ColumnHeader>>,
) -> Result<usize, DecodeError> {
    decode(r, o, Target::Bound(cols), schema, &mut None)
}

/// Like [`decode_block`], but an attempt that runs out of input records in
/// `resume` where it stopped, and the next attempt over the same, longer
/// input continues from there instead of decoding the finished columns again.
/// `resume` must be `None` at the start of each block and must not be reused
/// with other input.
pub(crate) fn decode_block_resume(
    r: &mut Reader<'_>,
    o: BlockOpts,
    cols: &mut dyn ColumnSet,
    schema: &mut Option<Vec<ColumnHeader>>,
    resume: &mut Option<Partial>,
) -> Result<usize, DecodeError> {
    decode(r, o, Target::Bound(cols), schema, resume)
}

/// Like [`decode_block`], but builds `cols` from the header on the first block.
pub(crate) fn decode_block_any(
    r: &mut Reader<'_>,
    o: BlockOpts,
    cols: &mut Vec<AnyColumn>,
    schema: &mut Option<Vec<ColumnHeader>>,
) -> Result<usize, DecodeError> {
    decode(r, o, Target::Any(cols), schema, &mut None)
}

/// Reads a block nobody uses, resuming as [`decode_block_resume`] does. It
/// can take over a `resume` left by another decoder of the same block (a
/// select abandoned mid-block, drained).
pub(crate) fn skip_block_resume(
    r: &mut Reader<'_>,
    o: BlockOpts,
    resume: &mut Option<Partial>,
) -> Result<usize, DecodeError> {
    decode(r, o, Target::Skip, &mut None, resume)
}

/// [`decode_block_any`] with [`decode_block_resume`]'s resumption.
pub(crate) fn decode_block_any_resume(
    r: &mut Reader<'_>,
    o: BlockOpts,
    cols: &mut Vec<AnyColumn>,
    schema: &mut Option<Vec<ColumnHeader>>,
    resume: &mut Option<Partial>,
) -> Result<usize, DecodeError> {
    decode(r, o, Target::Any(cols), schema, resume)
}

/// Where a block decode that ran out of input stopped: column `col` of
/// `ncols` (of `rows` rows each) starts at byte `pos`; `first` holds the
/// headers read so far of a first block. The block's head is not read again.
/// `more`: what it left of the column for the next attempt.
#[derive(Debug)]
pub(crate) struct Partial {
    pos: usize,
    col: usize,
    ncols: usize,
    rows: usize,
    first: Option<Vec<ColumnHeader>>,
    more: More,
}

/// What a decode that ran out of input in a column's rows leaves the next
/// attempt.
#[derive(Debug, Default)]
struct More {
    /// It stopped in the rows, which the next attempt reads with
    /// [`Column::read_more`].
    rows: bool,
    /// The column a skip was reading, which is nobody else's.
    skipped: Option<AnyColumn>,
}

impl Partial {
    /// Where the next attempt starts reading.
    #[cfg(test)]
    pub(crate) fn pos(&self) -> usize {
        self.pos
    }

    /// The bytes before column `col`, which the decode is done with: the
    /// caller drops them from its input, and the next attempt starts at
    /// the input's start.
    pub(crate) fn commit(&mut self) -> usize {
        std::mem::take(&mut self.pos)
    }
}

fn read_block_info(r: &mut Reader<'_>) -> Result<(), DecodeError> {
    loop {
        match r.uvarint()? {
            0 => return Ok(()),
            1 => {
                r.u8()?; // is_overflows
            }
            2 => {
                r.i32()?; // bucket_num
            }
            f => return Err(DecodeError::Corrupt(format!("unknown BlockInfo field {f}"))),
        }
    }
}

fn read_len(r: &mut Reader<'_>, what: &str) -> Result<usize, DecodeError> {
    usize::try_from(r.uvarint()?)
        .map_err(|_| DecodeError::Corrupt(format!("{what} does not fit usize")))
}

fn read_utf8(r: &mut Reader<'_>, what: &str) -> Result<String, DecodeError> {
    let b = r.string()?;
    String::from_utf8(b.to_vec())
        .map_err(|_| DecodeError::Corrupt(format!("{what} is not valid UTF-8")))
}

pub(crate) fn wire_error(e: Error) -> DecodeError {
    match e {
        Error::Limit { what, value, max } => DecodeError::Limit { what, value, max },
        Error::Unsupported(m) => DecodeError::Unsupported(m),
        Error::Corrupt(m) => DecodeError::Corrupt(m),
        other => DecodeError::Corrupt(other.to_string()),
    }
}

fn count_mismatch(expected: usize, got: usize) -> DecodeError {
    DecodeError::Schema {
        column: "(block)".into(),
        expected: format!("{expected} columns"),
        got: format!("{got} columns"),
    }
}

/// Reads a block's head: its info, and its column and row counts, checked
/// against the columns and the schema. An empty block (no columns, no rows,
/// as ends a result) clears the columns.
fn read_head(
    r: &mut Reader<'_>,
    o: BlockOpts,
    target: &mut Target<'_>,
    schema: &Option<Vec<ColumnHeader>>,
) -> Result<(usize, usize), DecodeError> {
    if o.with_info {
        read_block_info(r)?;
    }
    let ncols = read_len(r, "column count")?;
    let rows = read_len(r, "row count")?;
    // ClickHouse ends a result with an empty block; it has no header to check.
    if ncols == 0 && rows == 0 {
        match target {
            Target::Bound(c) => (0..c.count()).for_each(|i| c.get_mut(i).clear()),
            Target::Any(c) => c.iter_mut().for_each(Column::clear),
            Target::Skip => {}
        }
        return Ok((0, 0));
    }
    if ncols == 0 {
        return Err(DecodeError::Corrupt(format!(
            "a block of {rows} rows has no columns"
        )));
    }
    // Each column header takes at least two bytes and every column type at
    // least one byte per row, so larger claims cannot be satisfied yet.
    // Revisit the per-row bound for types that may take no bytes (empty Tuple()).
    if ncols > r.remaining() / 2 {
        return Err(DecodeError::NeedMore(
            ncols.saturating_mul(2) - r.remaining(),
        ));
    }
    if rows > r.remaining() {
        return Err(DecodeError::NeedMore(rows - r.remaining()));
    }
    let target_len = match &*target {
        Target::Bound(c) => Some(c.count()),
        Target::Any(c) => schema.is_some().then_some(c.len()),
        Target::Skip => None,
    };
    let schema_len = schema.as_ref().map(Vec::len);
    if let Some(n) = [schema_len, target_len]
        .into_iter()
        .flatten()
        .find(|&n| n != ncols)
    {
        return Err(count_mismatch(n, ncols));
    }
    Ok((ncols, rows))
}

fn decode(
    r: &mut Reader<'_>,
    o: BlockOpts,
    mut target: Target<'_>,
    schema: &mut Option<Vec<ColumnHeader>>,
    resume: &mut Option<Partial>,
) -> Result<usize, DecodeError> {
    let (ncols, rows, start, mut first, mut more) = match resume.take() {
        Some(p) => {
            r.seek(p.pos)?;
            // A skip takes over another decoder's place but not its headers.
            let first = if matches!(target, Target::Skip) {
                None
            } else {
                p.first
            };
            (p.ncols, p.rows, p.col, first, p.more)
        }
        None => {
            let (ncols, rows) = read_head(r, o, &mut target, schema)?;
            if ncols == 0 && rows == 0 {
                return Ok(0);
            }
            let first = if schema.is_none() && !matches!(target, Target::Skip) {
                if let Target::Any(c) = &mut target {
                    c.clear();
                }
                // No capacity hint: `ncols` is a claim, and headers grow
                // only as they are read.
                Some(Vec::new())
            } else {
                None
            };
            (ncols, rows, 0, first, More::default())
        }
    };
    for i in start..ncols {
        let pos = r.position();
        if let Err(e) = decode_column(r, o, &mut target, schema, &mut first, i, rows, &mut more) {
            if matches!(e, DecodeError::NeedMore(_)) {
                // Columns 0..i are done; the next attempt starts at column i.
                if let Some(headers) = &mut first {
                    headers.truncate(i);
                    if let Target::Any(c) = &mut target {
                        c.truncate(i);
                    }
                }
                *resume = Some(Partial {
                    pos,
                    col: i,
                    ncols,
                    rows,
                    first,
                    more,
                });
            }
            return Err(e);
        }
    }
    if let Some(headers) = first {
        *schema = Some(headers);
    }
    Ok(rows)
}

/// Decodes column `i` of a block: its name, type and `rows` rows. `more`
/// comes in with what the last attempt left, if it ran out of input in the
/// column's rows, and goes out with what this one leaves.
#[allow(clippy::too_many_arguments)]
fn decode_column(
    r: &mut Reader<'_>,
    o: BlockOpts,
    target: &mut Target<'_>,
    schema: &Option<Vec<ColumnHeader>>,
    first: &mut Option<Vec<ColumnHeader>>,
    i: usize,
    rows: usize,
    more: &mut More,
) -> Result<(), DecodeError> {
    let resumed = std::mem::take(&mut more.rows);
    let skipped = more.skipped.take();
    let name = read_utf8(r, "column name")?;
    let type_name = read_utf8(r, "column type")?;
    if o.custom_serialization() && r.u8()? != 0 {
        return Err(DecodeError::Unsupported(format!(
            "custom (sparse) serialization of column `{name}`"
        )));
    }
    if let Target::Skip = target {
        let mut col = match skipped {
            Some(col) if resumed => col,
            _ => {
                AnyColumn::for_type(&parse(&type_name).map_err(wire_error)?).map_err(wire_error)?
            }
        };
        if rows == 0 {
            return Ok(());
        }
        // Out of input in the prefix, the column has read no rows to keep.
        let mut in_rows = false;
        let read = col.read_prefix(r).and_then(|()| {
            in_rows = true;
            if resumed {
                col.read_more(r, rows)
            } else {
                col.read(r, rows)
            }
        });
        return read.map_err(|e| {
            if in_rows && matches!(e, DecodeError::NeedMore(_)) {
                // Kept, so the next attempt goes on where this one stopped.
                col.clear_for_more();
                *more = More {
                    rows: true,
                    skipped: Some(col),
                };
            }
            in_named_column(e, &name)
        });
    }
    let col: &mut dyn Column = match first {
        Some(headers) => {
            let ty = parse(&type_name).map_err(wire_error)?;
            let col: &mut dyn Column = match target {
                Target::Bound(c) => {
                    let col = c.get_mut(i);
                    if !col.accepts(&ty) {
                        return Err(DecodeError::Schema {
                            column: name,
                            expected: col.type_name(),
                            got: type_name,
                        });
                    }
                    col
                }
                Target::Any(c) => {
                    c.push(AnyColumn::for_type(&ty).map_err(wire_error)?);
                    &mut c[i]
                }
                Target::Skip => unreachable!("a skipped column returned above"),
            };
            headers.push(ColumnHeader {
                name,
                type_name,
                ty,
            });
            col
        }
        None => {
            let h = &schema.as_ref().expect("schema set when not first")[i];
            if h.name != name || h.type_name != type_name {
                return Err(DecodeError::Schema {
                    column: h.name.clone(),
                    expected: format!("{} {}", h.name, h.type_name),
                    got: format!("{name} {type_name}"),
                });
            }
            match target {
                Target::Bound(c) => c.get_mut(i),
                Target::Any(c) => &mut c[i],
                Target::Skip => unreachable!("a skipped column returned above"),
            }
        }
    };
    // ClickHouse writes no data, not even serialization prefixes, for a 0-row block.
    if rows == 0 {
        col.clear();
        return Ok(());
    }
    // Out of input in the prefix, the column still holds the last block's
    // rows, which `clear_for_more` would keep as this block's.
    let mut in_rows = false;
    col.read_prefix(r)
        .and_then(|()| {
            in_rows = true;
            if resumed {
                col.read_more(r, rows)
            } else {
                col.read(r, rows)
            }
        })
        .map_err(|e| {
            more.rows = in_rows && matches!(e, DecodeError::NeedMore(_));
            // A failed read can leave nested parts out of step (a null map
            // or offsets without their values); leave the column empty.
            if more.rows {
                col.clear_for_more();
            } else {
                col.clear();
            }
            in_column(e, schema, first, i)
        })
}

/// Prefixes a column error with the column's name.
fn in_column(
    e: DecodeError,
    schema: &Option<Vec<ColumnHeader>>,
    first: &Option<Vec<ColumnHeader>>,
    i: usize,
) -> DecodeError {
    let h = first.as_ref().or(schema.as_ref()).map(|h| &h[i]);
    in_named_column(e, h.map_or("?", |h| h.name.as_str()))
}

/// Prefixes a column error with `name`.
fn in_named_column(e: DecodeError, name: &str) -> DecodeError {
    match e {
        DecodeError::Corrupt(m) => DecodeError::Corrupt(format!("column `{name}`: {m}")),
        DecodeError::Unsupported(m) => DecodeError::Unsupported(format!("column `{name}`: {m}")),
        e => e,
    }
}

/// Encodes one block. `names_types` and `cols` must have the same length and
/// every column the same number of rows.
pub(crate) fn encode_block(
    w: &mut Vec<u8>,
    o: BlockOpts,
    names_types: &[ColumnHeader],
    cols: &dyn ColumnSet,
) {
    assert_eq!(
        names_types.len(),
        cols.count(),
        "header and column count differ"
    );
    let rows = if cols.count() == 0 {
        0
    } else {
        cols.get(0).len()
    };
    encode_block_head(w, o, names_types.len(), rows);
    for (i, h) in names_types.iter().enumerate() {
        encode_column(w, o, h, cols.get(i), rows);
    }
}

/// Encodes what comes before a block's columns: its info (with
/// `o.with_info`) and its column and row counts.
pub(crate) fn encode_block_head(w: &mut Vec<u8>, o: BlockOpts, columns: usize, rows: usize) {
    if o.with_info {
        put_uvarint(w, 1);
        put_u8(w, 0); // is_overflows
        put_uvarint(w, 2);
        put_i32(w, -1); // bucket_num
        put_uvarint(w, 0);
    }
    put_uvarint(w, columns as u64);
    put_uvarint(w, rows as u64);
}

/// Encodes one column of a block of `rows` rows; `col` must hold that many.
pub(crate) fn encode_column(
    w: &mut Vec<u8>,
    o: BlockOpts,
    h: &ColumnHeader,
    col: &dyn Column,
    rows: usize,
) {
    assert_eq!(
        col.len(),
        rows,
        "column `{}` has a different row count",
        h.name
    );
    put_string(w, h.name.as_bytes());
    put_string(w, h.type_name.as_bytes());
    if o.custom_serialization() {
        put_u8(w, 0);
    }
    if rows > 0 {
        col.write_prefix(w);
        col.write(w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::column::test_util::{
        Block, TestCol, check_blocks, encode, lc_all_null_full, load_fixture, multi_block_clean,
        walk,
    };
    use crate::codec::column::{Array, Column, LowCardinality, Nullable, Num, Str};
    use crate::codec::reader::Reader;
    use crate::codec::types::parse;
    use crate::codec::write::{put_string, put_u8, put_uvarint};
    use crate::error::DecodeError;

    const NATIVE: BlockOpts = BlockOpts {
        revision: 0,
        with_info: false,
    };
    const TCP: BlockOpts = BlockOpts {
        revision: 54464,
        with_info: true,
    };

    /// Decodes every block of a Native file; returns test blocks and the re-encoding.
    fn decode_all(native: &[u8]) -> Result<(Vec<Block>, Vec<u8>), DecodeError> {
        let mut r = Reader::new(native);
        let mut cols = Vec::new();
        let mut schema = None;
        let mut blocks = Vec::new();
        let mut out = Vec::new();
        while r.remaining() > 0 {
            let rows = decode_block_any(&mut r, NATIVE, &mut cols, &mut schema)?;
            let headers = schema.as_ref().unwrap();
            encode_block(&mut out, NATIVE, headers, &cols);
            let columns = headers
                .iter()
                .zip(&cols)
                .map(|(h, c)| {
                    let tc = TestCol {
                        ty: h.ty.clone(),
                        col: c.clone(),
                    };
                    (h.name.clone(), h.type_name.clone(), tc)
                })
                .collect();
            blocks.push(Block {
                ncols: cols.len(),
                rows,
                columns,
            });
        }
        Ok((blocks, out))
    }

    fn check(name: &str, native: &[u8]) {
        let (_, fixture) = load_fixture(name);
        let (blocks, out) = decode_all(native).unwrap();
        check_blocks(&blocks, &fixture, usize::MAX);
        assert_eq!(out, native, "{name} re-encodes byte-exact");
    }

    #[test]
    fn fixtures_decode_through_decode_block_any() {
        for name in [
            "numeric",
            "string_fixedstring",
            "datetime",
            "uuid_ip_enum",
            "low_cardinality",
            "composite",
            "wide_decimal",
        ] {
            let (native, _) = load_fixture(name);
            check(name, &native);
        }
        check("multi_block", &multi_block_clean());
        let (go, _) = load_fixture("lc_all_null.go");
        check("lc_all_null.go", &lc_all_null_full(&go));
    }

    fn headers(cols: &[(&str, &str)]) -> Vec<ColumnHeader> {
        cols.iter()
            .map(|(n, t)| ColumnHeader {
                name: (*n).into(),
                type_name: (*t).into(),
                ty: parse(t).unwrap(),
            })
            .collect()
    }

    fn u64_block(o: BlockOpts, name: &str, ty: &str, v: &[u64]) -> Vec<u8> {
        let mut c = Num::<u64>::new();
        v.iter().for_each(|x| c.push(*x));
        let mut w = Vec::new();
        encode_block(&mut w, o, &headers(&[(name, ty)]), &(&mut c,));
        w
    }

    #[test]
    fn schema_change_between_blocks_is_error() {
        let mut bytes = u64_block(NATIVE, "x", "UInt64", &[1, 2]);
        bytes.extend(u64_block(NATIVE, "x", "UInt32", &[3]));
        let mut r = Reader::new(&bytes);
        let mut c = Num::<u64>::new();
        let mut schema = None;
        assert_eq!(
            decode_block(&mut r, NATIVE, &mut (&mut c,), &mut schema),
            Ok(2)
        );
        assert_eq!(c.values(), &[1, 2]);
        let e = decode_block(&mut r, NATIVE, &mut (&mut c,), &mut schema).unwrap_err();
        assert!(
            matches!(&e, DecodeError::Schema { column, .. } if column == "x"),
            "{e:?}"
        );

        // A renamed column is a change too, and decode_block_any checks the same.
        let mut bytes = u64_block(NATIVE, "x", "UInt64", &[1]);
        bytes.extend(u64_block(NATIVE, "y", "UInt64", &[1]));
        let mut r = Reader::new(&bytes);
        let (mut cols, mut schema) = (Vec::new(), None);
        assert_eq!(
            decode_block_any(&mut r, NATIVE, &mut cols, &mut schema),
            Ok(1)
        );
        let e = decode_block_any(&mut r, NATIVE, &mut cols, &mut schema).unwrap_err();
        assert!(matches!(e, DecodeError::Schema { .. }), "{e:?}");
    }

    #[test]
    fn first_block_checks_accepts_and_column_count() {
        let bytes = u64_block(NATIVE, "x", "UInt32", &[1]);
        let mut c = Num::<u64>::new();
        let e =
            decode_block(&mut Reader::new(&bytes), NATIVE, &mut (&mut c,), &mut None).unwrap_err();
        assert!(
            matches!(&e, DecodeError::Schema { column, expected, got }
                if column == "x" && expected == "Num<u64>" && got == "UInt32"),
            "{e:?}"
        );

        let (mut a, mut b) = (Num::<u64>::new(), Num::<u64>::new());
        let e = decode_block(
            &mut Reader::new(&bytes),
            NATIVE,
            &mut (&mut a, &mut b),
            &mut None,
        )
        .unwrap_err();
        assert!(matches!(e, DecodeError::Schema { .. }), "{e:?}");
    }

    #[test]
    fn tcp_block_roundtrips_with_info_and_custom_byte() {
        let bytes = u64_block(TCP, "x", "UInt64", &[7, 8]);
        // BlockInfo: field 1 is_overflows, field 2 bucket_num -1, end.
        assert_eq!(bytes[..8], [1, 0, 2, 0xff, 0xff, 0xff, 0xff, 0]);
        let mut r = Reader::new(&bytes);
        let (mut cols, mut schema) = (Vec::new(), None);
        assert_eq!(decode_block_any(&mut r, TCP, &mut cols, &mut schema), Ok(2));
        assert_eq!(r.remaining(), 0);
        assert_eq!(schema.unwrap(), headers(&[("x", "UInt64")]));
        // Before revision 54454 there is no custom-serialization byte.
        let old = BlockOpts {
            revision: 54453,
            with_info: true,
        };
        let short = u64_block(old, "x", "UInt64", &[7, 8]);
        assert_eq!(short.len() + 1, bytes.len());
        assert_eq!(
            decode_block_any(&mut Reader::new(&short), old, &mut Vec::new(), &mut None),
            Ok(2)
        );
    }

    fn tcp_header(info: &[u8], name: &str, custom: u8) -> Vec<u8> {
        let mut w = info.to_vec();
        put_uvarint(&mut w, 1);
        put_uvarint(&mut w, 1);
        put_string(&mut w, name.as_bytes());
        put_string(&mut w, b"UInt8");
        put_u8(&mut w, custom);
        put_u8(&mut w, 5);
        w
    }

    #[test]
    fn custom_serialization_is_unsupported() {
        let bytes = tcp_header(&[0], "sparse_col", 1);
        let e = decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None)
            .unwrap_err();
        assert!(
            matches!(&e, DecodeError::Unsupported(m) if m.contains("sparse_col") && m.contains("custom")),
            "{e:?}"
        );
    }

    #[test]
    fn block_info_fields() {
        let bytes = tcp_header(&[1, 1, 2, 3, 0, 0, 0, 0], "a", 0);
        let mut cols = Vec::new();
        assert_eq!(
            decode_block_any(&mut Reader::new(&bytes), TCP, &mut cols, &mut None),
            Ok(1)
        );
        let bytes = tcp_header(&[9, 0], "a", 0);
        assert!(matches!(
            decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None),
            Err(DecodeError::Corrupt(m)) if m.contains("BlockInfo field 9")
        ));
    }

    #[test]
    fn empty_end_block_keeps_schema_and_columns() {
        let mut bytes = u64_block(NATIVE, "x", "UInt64", &[1]);
        bytes.extend([0, 0]);
        let mut r = Reader::new(&bytes);
        let mut c = Num::<u64>::new();
        let mut schema = None;
        assert_eq!(
            decode_block(&mut r, NATIVE, &mut (&mut c,), &mut schema),
            Ok(1)
        );
        assert_eq!(
            decode_block(&mut r, NATIVE, &mut (&mut c,), &mut schema),
            Ok(0)
        );
        assert_eq!(schema.unwrap().len(), 1);
    }

    #[test]
    fn rows_without_columns_are_corrupt() {
        let mut w = Vec::new();
        put_uvarint(&mut w, 0); // columns
        put_uvarint(&mut w, 5); // rows
        let e = decode_block_any(&mut Reader::new(&w), NATIVE, &mut Vec::new(), &mut None);
        assert!(matches!(e, Err(DecodeError::Corrupt(_))), "{e:?}");
    }

    #[test]
    fn huge_claims_need_more_without_allocating() {
        let mut w = Vec::new();
        put_uvarint(&mut w, 1 << 40); // columns
        put_uvarint(&mut w, 1);
        assert!(matches!(
            decode_block_any(&mut Reader::new(&w), NATIVE, &mut Vec::new(), &mut None),
            Err(DecodeError::NeedMore(_))
        ));
        let mut w = Vec::new();
        put_uvarint(&mut w, 1);
        put_uvarint(&mut w, 1 << 40); // rows
        put_string(&mut w, b"s");
        put_string(&mut w, b"String");
        assert!(matches!(
            decode_block_any(&mut Reader::new(&w), NATIVE, &mut Vec::new(), &mut None),
            Err(DecodeError::NeedMore(_))
        ));
    }

    /// 78 bytes that once sized a 4 GiB null map: a `FixedString(0)`
    /// dictionary read no bytes for its u32::MAX claimed keys.
    fn zero_width_lowcard_block() -> Vec<u8> {
        let mut w = Vec::new();
        put_uvarint(&mut w, 1);
        put_uvarint(&mut w, 1);
        put_string(&mut w, b"a");
        put_string(&mut w, b"LowCardinality(Nullable(FixedString(0)))");
        w.extend_from_slice(&1u64.to_le_bytes()); // keys version
        w.extend_from_slice(&(1u64 << 9).to_le_bytes()); // additional keys, UInt8 keys
        w.extend_from_slice(&u64::from(u32::MAX).to_le_bytes()); // key count
        w.extend_from_slice(&1u64.to_le_bytes()); // index count
        put_u8(&mut w, 0);
        w
    }

    #[test]
    fn fixed_string_zero_is_rejected() {
        let w = zero_width_lowcard_block();
        assert_eq!(w.len(), 78);
        let e =
            decode_block_any(&mut Reader::new(&w), NATIVE, &mut Vec::new(), &mut None).unwrap_err();
        assert!(
            matches!(&e, DecodeError::Corrupt(m) if m.contains("FixedString")),
            "{e:?}"
        );
    }

    /// A column count claim sizes nothing: after one column of a block that
    /// claims a million, the headers kept for the resume hold about one.
    #[test]
    fn column_count_claim_does_not_size_the_headers() {
        let ncols = 1 << 20;
        let mut w = Vec::new();
        put_uvarint(&mut w, ncols);
        put_uvarint(&mut w, 1);
        put_string(&mut w, b"a");
        put_string(&mut w, b"UInt8");
        put_u8(&mut w, 7);
        put_uvarint(&mut w, 4 << 20); // the next name: longer than the input
        w.resize(2 * ncols as usize + 64, 0);
        let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
        let e = decode_block_any_resume(
            &mut Reader::new(&w),
            NATIVE,
            &mut cols,
            &mut schema,
            &mut partial,
        );
        assert!(matches!(e, Err(DecodeError::NeedMore(_))), "{e:?}");
        let p = partial.expect("resume point");
        assert_eq!(p.col, 1);
        let headers = p.first.expect("first block headers");
        assert_eq!(headers.len(), 1);
        assert!(headers.capacity() < 1024, "{}", headers.capacity());
    }

    #[test]
    fn resume_continues_at_the_unfinished_column() {
        let (mut a, mut s, mut b) = (Num::<u64>::new(), Str::new(), Num::<u32>::new());
        for i in 0..50u32 {
            a.push(u64::from(i) << 33);
            s.push_str(&"é".repeat(i as usize % 7));
            b.push(i);
        }
        let h = headers(&[("a", "UInt64"), ("s", "String"), ("b", "UInt32")]);
        let mut bytes = Vec::new();
        for _ in 0..2 {
            encode_block(&mut bytes, TCP, &h, &(&mut a, &mut s, &mut b));
        }
        let (mut a2, mut s2, mut b2) = (Num::<u64>::new(), Str::new(), Num::<u32>::new());
        let (mut schema, mut partial) = (None, None);
        let (mut start, mut blocks) = (0, 0);
        for end in 0..=bytes.len() {
            let mut r = Reader::new(&bytes[start..end]);
            let cols = &mut (&mut a2, &mut s2, &mut b2);
            match decode_block_resume(&mut r, TCP, cols, &mut schema, &mut partial) {
                Ok(rows) => {
                    assert_eq!(rows, 50);
                    assert!(partial.is_none());
                    assert_eq!(a2.values(), a.values());
                    assert_eq!(s2.iter().collect::<Vec<_>>(), s.iter().collect::<Vec<_>>());
                    assert_eq!(b2.values(), b.values());
                    start += r.position();
                    blocks += 1;
                }
                Err(DecodeError::NeedMore(_)) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        assert_eq!((blocks, start), (2, bytes.len()));
        assert_eq!(schema.unwrap(), h);
    }

    /// A read of a `String` column that ran out of input, then was left: a
    /// later block that stops in the column's header reads its own rows
    /// from the start, not on from the rows the left read found.
    #[test]
    fn resume_in_a_header_reads_the_column_afresh() {
        let h = headers(&[("s", "String")]);
        let block = |v: &str| {
            let mut s = Str::new();
            (0..4).for_each(|_| s.push_str(v));
            let mut b = Vec::new();
            encode_block(&mut b, NATIVE, &h, &(&mut s,));
            b
        };
        let (old, new) = (block("aaaa"), block("bb"));
        let mut s = Str::new();
        let mut schema = Some(h.clone());
        // Two and a half rows of the old block.
        let mut partial = None;
        let e = decode_block_resume(
            &mut Reader::new(&old[..old.len() - 7]),
            NATIVE,
            &mut (&mut s,),
            &mut schema,
            &mut partial,
        );
        assert!(matches!(e, Err(DecodeError::NeedMore(_))), "{e:?}");
        // The new block, into its column's type, then all of it.
        let mut partial = None;
        let mut decode = |end| {
            decode_block_resume(
                &mut Reader::new(&new[..end]),
                NATIVE,
                &mut (&mut s,),
                &mut schema,
                &mut partial,
            )
        };
        assert!(matches!(decode(8), Err(DecodeError::NeedMore(_))));
        assert_eq!(decode(new.len()), Ok(4));
        assert_eq!(s.iter().collect::<Vec<_>>(), [b"bb"; 4]);
    }

    /// A `Nullable(String)` column whose read stops in its null map, before
    /// the strings: the next attempt reads the strings of its own block, not
    /// those the column held from the last block or found in a block left
    /// half read.
    #[test]
    fn resume_in_a_null_map_reads_the_strings_afresh() {
        let h = headers(&[("s", "Nullable(String)")]);
        let block = |v: &str| {
            let mut n = Nullable::new(Str::new());
            (0..4).for_each(|_| n.push_with(|s| s.push_str(v)));
            let mut b = Vec::new();
            encode_block(&mut b, NATIVE, &h, &(&mut n,));
            b
        };
        let (old, new) = (block("aaaa"), block("bb"));
        let head = old.len() - 4 - 20;
        for cut in [0, 7] {
            let mut n = Nullable::new(Str::new());
            let mut schema = Some(h.clone());
            let mut partial = None;
            let mut decode = |b: &[u8], partial: &mut Option<Partial>| {
                decode_block_resume(
                    &mut Reader::new(b),
                    NATIVE,
                    &mut (&mut n,),
                    &mut schema,
                    partial,
                )
            };
            // The old block whole, or left with two and a half strings read.
            let r = decode(&old[..old.len() - cut], &mut partial);
            assert_eq!(r.is_ok(), cut == 0, "{r:?}");
            let mut partial = None;
            let e = decode(&new[..head + 2], &mut partial);
            assert!(matches!(e, Err(DecodeError::NeedMore(_))), "{e:?}");
            assert_eq!(decode(&new, &mut partial), Ok(4));
            assert_eq!(
                n.inner().iter().collect::<Vec<_>>(),
                [b"bb"; 4],
                "cut {cut}"
            );
        }
    }

    /// A `LowCardinality(String)` column whose read stops in its version
    /// prefix, before any row of the block: the next attempt reads the
    /// block's dictionary, not the one the column held from the last block.
    #[test]
    fn resume_in_a_prefix_reads_the_rows_afresh() {
        let h = headers(&[("c", "LowCardinality(String)")]);
        let block = |vals: &[&[u8]]| {
            let mut l = LowCardinality::new(Str::new());
            vals.iter().for_each(|v| l.push(v));
            let mut b = Vec::new();
            encode_block(&mut b, NATIVE, &h, &(&mut l,));
            b
        };
        let (old, new) = (block(&[b"abc"]), block(&[b"x", b"y"]));
        let mut l = LowCardinality::new(Str::new());
        let (mut schema, mut partial) = (None, None);
        let mut decode = |b: &[u8], partial: &mut Option<Partial>| {
            decode_block_resume(
                &mut Reader::new(b),
                NATIVE,
                &mut (&mut l,),
                &mut schema,
                partial,
            )
        };
        assert_eq!(decode(&old, &mut partial), Ok(1));
        // Three bytes into the 8-byte version after the type name.
        let ty = b"LowCardinality(String)";
        let at = new.windows(ty.len()).position(|w| w == ty).unwrap() + ty.len();
        assert_eq!(new[at..at + 8], [1, 0, 0, 0, 0, 0, 0, 0]);
        let e = decode(&new[..at + 3], &mut partial);
        assert!(matches!(e, Err(DecodeError::NeedMore(_))), "{e:?}");
        assert_eq!(decode(&new, &mut partial), Ok(2));
        assert_eq!((l.get(0), l.get(1)), (&b"x"[..], &b"y"[..]));
    }

    /// The fixtures' blocks, each also cut to one row and to half its rows
    /// so that a column's rows differ from one block to the next, then the
    /// fixture as it is.
    fn varied_blocks(native: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for b in walk(native).iter().filter(|b| b.rows > 0) {
            let cut = |rows: usize| Block {
                ncols: b.ncols,
                rows,
                columns: b
                    .columns
                    .iter()
                    .map(|(n, t, c)| {
                        let mut col = c.col.clone();
                        col.truncate(rows);
                        (
                            n.clone(),
                            t.clone(),
                            TestCol {
                                ty: c.ty.clone(),
                                col,
                            },
                        )
                    })
                    .collect(),
            };
            out.extend(encode(&[
                cut(b.rows),
                cut(1),
                cut(b.rows),
                cut(b.rows.div_ceil(2)),
            ]));
        }
        out.extend_from_slice(native);
        out
    }

    /// The columns as written back, prefix and data.
    fn written(cols: &[AnyColumn]) -> Vec<Vec<u8>> {
        cols.iter()
            .map(|c| {
                let mut w = Vec::new();
                c.write_prefix(&mut w);
                c.write(&mut w);
                w
            })
            .collect()
    }

    /// Each block of the fixtures fed in pieces cut at random, the bytes of
    /// finished columns dropped between attempts as a connection does, and
    /// sometimes skipped from some piece on: every block read to the end
    /// writes back what a decode of the whole block gives.
    #[test]
    fn random_cuts_decode_as_whole_blocks() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rand = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut failures = Vec::new();
        for name in [
            "composite",
            "low_cardinality",
            "multi_block",
            "string_fixedstring",
            "variant_dynamic_json",
            "shared_json_dynamic",
            "variant_lowcard",
            "lc_all_null.go",
        ] {
            let native = match name {
                "multi_block" => multi_block_clean(),
                "lc_all_null.go" => lc_all_null_full(&load_fixture(name).0),
                _ => std::fs::read(format!(
                    "{}/testdata/native/{name}.native",
                    env!("CARGO_MANIFEST_DIR")
                ))
                .unwrap(),
            };
            let bytes = varied_blocks(&native);
            let mut r = Reader::new(&bytes);
            let (mut cols, mut schema) = (Vec::new(), None);
            let mut whole = Vec::new();
            while r.remaining() > 0 {
                let start = r.position();
                decode_block_any(&mut r, NATIVE, &mut cols, &mut schema).unwrap();
                whole.push((start, r.position(), written(&cols)));
            }
            for trial in 0..1000 {
                let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
                for (i, (start, end, want)) in whole.iter().enumerate() {
                    let mut cuts: Vec<usize> =
                        (0..rand(6)).map(|_| start + rand(end - start)).collect();
                    cuts.sort_unstable();
                    cuts.push(*end);
                    let (mut at, mut skip) = (*start, false);
                    for (k, &cut) in cuts.iter().enumerate() {
                        skip |= partial.is_some() && rand(8) == 0;
                        let mut r = Reader::new(&bytes[at..cut]);
                        let got = if skip {
                            skip_block_resume(&mut r, NATIVE, &mut partial)
                        } else {
                            decode_block_any_resume(
                                &mut r,
                                NATIVE,
                                &mut cols,
                                &mut schema,
                                &mut partial,
                            )
                        };
                        let last = k + 1 == cuts.len();
                        let ok = match got {
                            Err(DecodeError::NeedMore(_)) if !last => {
                                at += partial.as_mut().map_or(0, Partial::commit);
                                true
                            }
                            Ok(_) if last => skip || written(&cols) == *want,
                            _ => false,
                        };
                        if !ok {
                            failures.push(format!("{name} trial {trial} block {i} cuts {cuts:?}"));
                            break;
                        }
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{} failed: {:?}",
            failures.len(),
            &failures[..failures.len().min(5)]
        );
    }

    /// Decodes a full block, then the same block cut short: the column must be
    /// left empty (and consistent), not half replaced.
    fn failed_read_empties<C: Column>(col: &mut C, h: &[ColumnHeader], cut: usize) {
        let mut bytes = Vec::new();
        encode_block(&mut bytes, NATIVE, h, &(&mut *col,));
        let mut schema = None;
        let mut r = Reader::new(&bytes);
        assert_eq!(
            decode_block(&mut r, NATIVE, &mut (&mut *col,), &mut schema),
            Ok(2)
        );
        let short = &bytes[..bytes.len() - cut];
        let e = decode_block(
            &mut Reader::new(short),
            NATIVE,
            &mut (&mut *col,),
            &mut schema,
        );
        assert!(matches!(e, Err(DecodeError::NeedMore(_))), "{e:?}");
        assert_eq!(col.len(), 0);
    }

    #[test]
    fn failed_read_of_nested_strings_empties_the_column() {
        let mut n = Nullable::new(Str::new());
        n.push_with(|s| s.push_str("hello"));
        n.push_null();
        failed_read_empties(&mut n, &headers(&[("n", "Nullable(String)")]), 1);
        assert_eq!((n.nulls().len(), n.inner().len()), (0, 0));

        let mut a = Array::new(Str::new());
        a.push_with(|s| s.push_str("ab"));
        a.push_with(|s| {
            s.push_str("c");
            s.push_str("hello");
        });
        failed_read_empties(&mut a, &headers(&[("a", "Array(String)")]), 2);
        assert_eq!(a.inner().len(), 0);

        let mut l = LowCardinality::new(Str::new());
        l.push(b"x");
        l.push(b"y");
        // Cut inside the keys: the dictionary was already replaced.
        failed_read_empties(&mut l, &headers(&[("l", "LowCardinality(String)")]), 1);
        assert_eq!((l.keys().len(), l.dict().len()), (0, 0));
    }

    #[test]
    fn short_input_is_need_more_and_retry_succeeds() {
        let mut s = Str::new();
        s.push_str("hello");
        s.push_str("world");
        let mut bytes = Vec::new();
        encode_block(&mut bytes, NATIVE, &headers(&[("s", "String")]), &(&mut s,));
        let (mut cols, mut schema) = (Vec::new(), None);
        for cut in 0..bytes.len() {
            let r = decode_block_any(
                &mut Reader::new(&bytes[..cut]),
                NATIVE,
                &mut cols,
                &mut schema,
            );
            assert!(
                matches!(r, Err(DecodeError::NeedMore(n)) if n >= 1),
                "cut {cut}: {r:?}"
            );
            assert!(schema.is_none(), "cut {cut}: schema set by a failed decode");
        }
        assert_eq!(
            decode_block_any(&mut Reader::new(&bytes), NATIVE, &mut cols, &mut schema),
            Ok(2)
        );
        assert_eq!(cols[0].len(), 2);
    }

    #[test]
    fn corrupt_column_data_names_the_column() {
        let mut w = Vec::new();
        put_uvarint(&mut w, 1);
        put_uvarint(&mut w, 1);
        put_string(&mut w, b"lc");
        put_string(&mut w, b"LowCardinality(String)");
        w.extend_from_slice(&7u64.to_le_bytes()); // unknown keys version
        w.extend_from_slice(&[0; 32]);
        let e =
            decode_block_any(&mut Reader::new(&w), NATIVE, &mut Vec::new(), &mut None).unwrap_err();
        assert!(
            matches!(&e, DecodeError::Corrupt(m) | DecodeError::Unsupported(m) if m.contains("`lc`")),
            "{e:?}"
        );
    }

    #[test]
    fn empty_end_block_clears_columns() {
        let mut bytes = u64_block(NATIVE, "x", "UInt64", &[1, 2]);
        bytes.extend([0, 0]);
        let mut r = Reader::new(&bytes);
        let (mut cols, mut schema) = (Vec::new(), None);
        assert_eq!(
            decode_block_any(&mut r, NATIVE, &mut cols, &mut schema),
            Ok(2)
        );
        assert_eq!(
            decode_block_any(&mut r, NATIVE, &mut cols, &mut schema),
            Ok(0)
        );
        assert_eq!(cols[0].len(), 0);

        let mut r = Reader::new(&bytes);
        let mut c = Num::<u64>::new();
        let mut schema = None;
        assert_eq!(
            decode_block(&mut r, NATIVE, &mut (&mut c,), &mut schema),
            Ok(2)
        );
        assert_eq!(
            decode_block(&mut r, NATIVE, &mut (&mut c,), &mut schema),
            Ok(0)
        );
        assert_eq!(c.len(), 0);
    }

    #[test]
    fn later_block_with_other_column_set_is_schema_error() {
        let mut bytes = u64_block(NATIVE, "x", "UInt64", &[1]);
        bytes.extend(u64_block(NATIVE, "x", "UInt64", &[2]));
        let mut r = Reader::new(&bytes);
        let mut c = Num::<u64>::new();
        let mut schema = None;
        assert_eq!(
            decode_block(&mut r, NATIVE, &mut (&mut c,), &mut schema),
            Ok(1)
        );
        let (mut a, mut b) = (Num::<u64>::new(), Num::<u64>::new());
        let e = decode_block(&mut r, NATIVE, &mut (&mut a, &mut b), &mut schema).unwrap_err();
        assert!(matches!(e, DecodeError::Schema { .. }), "{e:?}");

        let mut r = Reader::new(&bytes);
        let (mut cols, mut schema) = (Vec::new(), None);
        assert_eq!(
            decode_block_any(&mut r, NATIVE, &mut cols, &mut schema),
            Ok(1)
        );
        cols.clear();
        let e = decode_block_any(&mut r, NATIVE, &mut cols, &mut schema).unwrap_err();
        assert!(matches!(e, DecodeError::Schema { .. }), "{e:?}");
    }
}
