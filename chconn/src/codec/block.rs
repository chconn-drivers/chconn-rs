//! Native blocks: header, BlockInfo and column data.

use super::column::kinds::{Budget, Kinds, KindsState, MAX_ROWS, read_kinds, read_rows};
use super::column::{AnyColumn, Column, ColumnSet, StrLayout};
use super::reader::Reader;
use super::types::{ChType, parse_sent, quote_skips};
use super::write::{put_i32, put_string, put_u8, put_uvarint};
use crate::error::{DecodeError, Error};

/// First revision whose column headers carry a custom-serialization byte.
const REVISION_WITH_CUSTOM_SERIALIZATION: u64 = 54454;
/// `String` values as their ends, then their bytes.
const REVISION_WITH_STRING_SIZE_STREAM: u64 = 54492;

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

    /// How the block lays out its `String` values.
    pub(crate) fn str_layout(self) -> StrLayout {
        if self.revision >= REVISION_WITH_STRING_SIZE_STREAM {
            StrLayout::Sizes
        } else {
            StrLayout::Inline
        }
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
    /// What columns `0..col` took of the block's budget for expanded columns.
    spent: usize,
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
    /// Where a sparse or replicated column's read stopped.
    kinds: KindsState,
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

/// The most out of order buckets a BlockInfo names: two-level aggregation
/// has 256 buckets.
const MAX_OUT_OF_ORDER_BUCKETS: u64 = 256;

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
            3 => {
                // Out of order buckets (revision 54480): Int32 ids.
                let n = r.uvarint()?;
                if n > MAX_OUT_OF_ORDER_BUCKETS {
                    return Err(DecodeError::Corrupt(format!(
                        "{n} out of order buckets in BlockInfo"
                    )));
                }
                r.bytes(4 * n as usize)?;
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
    // A sparse column takes a few bytes for any number of default rows:
    // then no more rows than any column may expand to.
    if o.custom_serialization() {
        if rows > MAX_ROWS {
            return Err(DecodeError::Limit {
                what: "rows of a block",
                value: rows as u64,
                max: MAX_ROWS as u64,
            });
        }
    } else if rows > r.remaining() {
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
            r.budget = Budget { spent: p.spent };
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
            r.budget = Budget::default();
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
        // A skip holds one column at a time.
        if matches!(target, Target::Skip) {
            r.budget = Budget::default();
        }
        let spent = r.budget.spent;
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
                    spent,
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
    let mut st = std::mem::take(&mut more.kinds);
    let name = read_utf8(r, "column name")?;
    let type_name = read_utf8(r, "column type")?;
    // The type is parsed once per block, when the kinds or a new column need it.
    let mut parsed: Option<ChType> = None;
    let mut ty = |type_name: &str| -> Result<ChType, DecodeError> {
        match &parsed {
            Some(t) => Ok(t.clone()),
            None => {
                let t = parse_sent(type_name).map_err(wire_error)?;
                parsed = Some(t.clone());
                Ok(t)
            }
        }
    };
    let kinds = if o.custom_serialization() && r.u8()? != 0 {
        read_kinds(r, &ty(&type_name)?, false).map_err(|e| in_named_column(e, &name))?
    } else {
        Kinds::default()
    };
    if let Target::Skip = target {
        let mut col = match skipped {
            Some(col) if resumed => col,
            _ => AnyColumn::for_type(&ty(&type_name)?).map_err(wire_error)?,
        };
        if rows == 0 {
            return Ok(());
        }
        col.set_kinds(&kinds);
        col.set_layout(o.str_layout());
        // Out of input in the prefix, the column has read no rows to keep.
        let mut in_rows = false;
        let read = col.read_prefix(r).and_then(|()| {
            in_rows = true;
            read_rows(&mut col, r, rows, &kinds, &mut st, resumed, false)
        });
        return read.map_err(|e| {
            if in_rows && matches!(e, DecodeError::NeedMore(_)) {
                // Kept, so the next attempt goes on where this one stopped.
                col.clear_for_more();
                *more = More {
                    rows: true,
                    skipped: Some(col),
                    kinds: st,
                };
            }
            in_named_column(e, &name)
        });
    }
    let col: &mut dyn Column = match first {
        Some(headers) => {
            let ty = ty(&type_name)?;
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
        // The empty column is in the form of this server's layout too.
        col.set_layout(o.str_layout());
        return Ok(());
    }
    col.set_kinds(&kinds);
    col.set_layout(o.str_layout());
    // Out of input in the prefix, the column still holds the last block's
    // rows, which `clear_for_more` would keep as this block's.
    let mut in_rows = false;
    col.read_prefix(r)
        .and_then(|()| {
            in_rows = true;
            read_rows(col, r, rows, &kinds, &mut st, resumed, true)
        })
        .map_err(|e| {
            more.rows = in_rows && matches!(e, DecodeError::NeedMore(_));
            more.kinds = st;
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
    put_string(w, quote_skips(&h.type_name).as_bytes());
    if o.custom_serialization() {
        put_u8(w, 0);
    }
    if rows > 0 {
        col.write_prefix(w);
        col.write_layout(w, o.str_layout());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::column::StrLayout;
    use crate::codec::column::kinds::BLOCK_BUDGET;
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

    /// A TCP block of `rows` rows: per column its name, type, and the bytes
    /// after them (custom serialization byte and kinds, prefix, data).
    fn raw_block(rows: usize, cols: &[(&str, &str, Vec<u8>)]) -> Vec<u8> {
        let mut w = vec![0];
        put_uvarint(&mut w, cols.len() as u64);
        put_uvarint(&mut w, rows as u64);
        for (name, ty, rest) in cols {
            put_string(&mut w, name.as_bytes());
            put_string(&mut w, ty.as_bytes());
            w.extend(rest);
        }
        w
    }

    /// Sparse groups for `rows` rows with values at `at`.
    fn groups(rows: usize, at: &[usize]) -> Vec<u8> {
        let mut w = Vec::new();
        let mut next = 0;
        for &i in at {
            put_uvarint(&mut w, (i - next) as u64);
            next = i + 1;
        }
        put_uvarint(&mut w, (rows - next) as u64 | 1 << 62);
        w
    }

    fn le(v: &[u64]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    /// Decodes `bytes` whole, and in every pair of pieces, resuming; checks
    /// that every decode re-encodes as `want` (the dense block).
    fn decodes_as(bytes: &[u8], want: &[u8]) {
        decodes_as_at(TCP, bytes, want);
    }

    /// [`decodes_as`] at `o`.
    fn decodes_as_at(o: BlockOpts, bytes: &[u8], want: &[u8]) {
        let encode_any = |schema: &Option<Vec<ColumnHeader>>, cols: &Vec<AnyColumn>| {
            let mut w = Vec::new();
            encode_block(&mut w, o, schema.as_ref().unwrap(), cols);
            w
        };
        let (mut cols, mut schema) = (Vec::new(), None);
        let mut r = Reader::new(bytes);
        let rows = decode_block_any(&mut r, o, &mut cols, &mut schema).unwrap();
        assert_eq!(r.remaining(), 0);
        assert!(cols.iter().all(|c| c.len() == rows));
        assert_eq!(encode_any(&schema, &cols), want);
        // Skipped, it takes the same bytes.
        let mut r = Reader::new(bytes);
        assert_eq!(skip_block_resume(&mut r, o, &mut None), Ok(rows));
        assert_eq!(r.remaining(), 0);
        for cut in 0..bytes.len() {
            let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
            let mut start = 0;
            for end in [cut, bytes.len()] {
                let mut r = Reader::new(&bytes[start..end]);
                match decode_block_any_resume(&mut r, o, &mut cols, &mut schema, &mut partial) {
                    Ok(n) => assert_eq!((n, end), (rows, bytes.len())),
                    Err(DecodeError::NeedMore(_)) => {
                        assert!(end < bytes.len());
                        start += partial.as_mut().map_or(0, Partial::commit);
                    }
                    Err(e) => panic!("cut {cut}: {e:?}"),
                }
            }
            assert_eq!(encode_any(&schema, &cols), want, "cut {cut}");
            let mut partial = None;
            let mut start = 0;
            for end in [cut, bytes.len()] {
                let mut r = Reader::new(&bytes[start..end]);
                match skip_block_resume(&mut r, o, &mut partial) {
                    Ok(n) => assert_eq!(n, rows),
                    Err(DecodeError::NeedMore(_)) => {
                        start += partial.as_mut().map_or(0, Partial::commit);
                    }
                    Err(e) => panic!("skip, cut {cut}: {e:?}"),
                }
            }
        }
    }

    fn dense(h: &[(&str, &str)], cols: &dyn ColumnSet) -> Vec<u8> {
        let mut w = Vec::new();
        encode_block(&mut w, TCP, &headers(h), cols);
        w
    }

    #[test]
    fn sparse_numbers() {
        let v = [0, 0, 7, 0, 0, 0, 0, 9, 0, 0];
        let at = [2, 7];
        let mut rest = vec![1, 1];
        rest.extend(groups(10, &at));
        rest.extend(le(&[7, 9]));
        let mut n = Num::<u64>::new();
        v.iter().for_each(|&x| n.push(x));
        let want = dense(&[("a", "UInt64")], &(&mut n,));
        decodes_as(&raw_block(10, &[("a", "UInt64", rest)]), &want);
        // All defaults, and no defaults.
        let mut rest = vec![1, 1];
        rest.extend(groups(5, &[]));
        let mut n = Num::<u64>::new();
        (0..5).for_each(|_| n.push(0));
        decodes_as(
            &raw_block(5, &[("a", "UInt64", rest)]),
            &dense(&[("a", "UInt64")], &(&mut n,)),
        );
        let mut rest = vec![1, 1];
        rest.extend(groups(3, &[0, 1, 2]));
        rest.extend(le(&[1, 2, 3]));
        let mut n = Num::<u64>::new();
        (1..4).for_each(|x| n.push(x));
        decodes_as(
            &raw_block(3, &[("a", "UInt64", rest)]),
            &dense(&[("a", "UInt64")], &(&mut n,)),
        );
    }

    #[test]
    fn sparse_strings_and_nullable() {
        // String: values at rows 1 and 3 of 5; then Nullable(String), whose
        // values come without a null map and whose defaults are NULL.
        let mut rest = vec![1, 1];
        rest.extend(groups(5, &[1, 3]));
        rest.extend(b"\x03h\xc3\xa9\x03abc");
        let mut nrest = vec![1, 1];
        nrest.extend(groups(5, &[0, 4]));
        nrest.extend(b"\x01x\x00");
        let bytes = raw_block(
            5,
            &[("s", "String", rest), ("n", "Nullable(String)", nrest)],
        );
        let mut s = Str::new();
        for v in ["", "h\u{e9}", "", "abc", ""] {
            s.push_str(v);
        }
        let mut n = Nullable::new(Str::new());
        n.push_with(|s| s.push_str("x"));
        (0..3).for_each(|_| n.push_null());
        n.push_with(|s| s.push_str(""));
        let want = dense(
            &[("s", "String"), ("n", "Nullable(String)")],
            &(&mut s, &mut n),
        );
        decodes_as(&bytes, &want);
    }

    #[test]
    fn sparse_tuple_elements() {
        // Tuple(UInt32, String, Tuple(UInt8, String)): the tuple's own
        // kinds (sparse, ignored), the first element sparse, the second
        // not, the nested tuple's own and its elements', its String sparse.
        let ty = "Tuple(a UInt32, b String, c Tuple(UInt8, String))";
        let mut rest = vec![1, 1, 1, 0, 0, 0, 1];
        rest.extend(groups(4, &[3]));
        rest.extend(5u32.to_le_bytes());
        rest.extend(b"\x01p\x00\x01q\x00");
        rest.extend([1, 2, 3, 4]);
        rest.extend(groups(4, &[0]));
        rest.extend(b"\x02zz");
        let bytes = raw_block(4, &[("t", ty, rest)]);
        let mut want = AnyColumn::for_type(&parse(ty).unwrap()).unwrap();
        let AnyColumn::Tuple(t) = &mut want else {
            panic!()
        };
        let [AnyColumn::U32(a), AnyColumn::Str(b), AnyColumn::Tuple(c)] = &mut t.columns_mut()[..]
        else {
            panic!()
        };
        [0, 0, 0, 5].iter().for_each(|&x| a.push(x));
        ["p", "", "q", ""].iter().for_each(|x| b.push_str(x));
        let [AnyColumn::U8(c0), AnyColumn::Str(c1)] = &mut c.columns_mut()[..] else {
            panic!()
        };
        (1..5).for_each(|x| c0.push(x));
        ["zz", "", "", ""].iter().for_each(|x| c1.push_str(x));
        let want = dense(&[("t", ty)], &vec![want]);
        decodes_as(&bytes, &want);
        // The next block, without custom serialization, reads the elements whole.
        let mut more = bytes.clone();
        more.extend(&want);
        let (mut cols, mut schema) = (Vec::new(), None);
        let mut r = Reader::new(&more);
        assert_eq!(decode_block_any(&mut r, TCP, &mut cols, &mut schema), Ok(4));
        assert_eq!(decode_block_any(&mut r, TCP, &mut cols, &mut schema), Ok(4));
        let mut again = Vec::new();
        encode_block(&mut again, TCP, schema.as_ref().unwrap(), &cols);
        assert_eq!(again, want);
    }

    /// Each type that can be sparse, spread by default rows; in both
    /// `String` layouts.
    #[test]
    fn sparse_leaf_types() {
        type Push = fn(&mut AnyColumn, usize);
        let cases: &[(&str, Push)] = &[
            ("Int16", |c, j| {
                let AnyColumn::I16(n) = c else { panic!() };
                n.push(j as i16 - 5);
            }),
            ("FixedString(3)", |c, j| {
                let AnyColumn::FixedStr(f) = c else { panic!() };
                f.push(&[j as u8; 3]);
            }),
            ("UUID", |c, j| {
                let AnyColumn::Uuid(u) = c else { panic!() };
                u.push([j as u8; 16]);
            }),
            ("String", |c, j| {
                let AnyColumn::Str(s) = c else { panic!() };
                s.push_str(&format!("v{j}"));
            }),
            ("Nullable(FixedString(2))", |c, j| {
                let AnyColumn::Nullable(n) = c else { panic!() };
                n.push_with(|c| {
                    let AnyColumn::FixedStr(f) = c else { panic!() };
                    f.push(&[j as u8, 1]);
                });
            }),
            ("Nullable(String)", |c, j| {
                let AnyColumn::Nullable(n) = c else { panic!() };
                n.push_with(|c| {
                    let AnyColumn::Str(s) = c else { panic!() };
                    s.push_str(&"x".repeat(j));
                });
            }),
        ];
        let (rows, at) = (9, [0usize, 3, 4, 8]);
        for &(ty, push) in cases {
            let t = parse(ty).unwrap();
            let mut values = AnyColumn::for_type(&t).unwrap();
            let mut want = AnyColumn::for_type(&t).unwrap();
            for row in 0..rows {
                match at.iter().position(|&a| a == row) {
                    Some(j) => push(&mut want, j + 1),
                    None => want.push_default(),
                }
            }
            (1..=at.len()).for_each(|j| push(&mut values, j));
            let want = vec![want];
            for (o, layout) in [(TCP, StrLayout::Inline), (SIZES, StrLayout::Sizes)] {
                let mut rest = vec![1, 1];
                rest.extend(groups(rows, &at));
                // A sparse Nullable's values come without a null map.
                let mut data = Vec::new();
                match &values {
                    AnyColumn::Nullable(n) => {
                        n.clone().into_parts().1.write_layout(&mut data, layout)
                    }
                    v => v.write_layout(&mut data, layout),
                }
                rest.extend(data);
                let bytes = raw_block(rows, &[("a", ty, rest)]);
                decodes_as_at(o, &bytes, &dense_at(o, &[("a", ty)], &want));
            }
        }
    }

    /// The rows without a value are 0, not the default of the type.
    #[test]
    fn sparse_enum_rows_are_zero() {
        for (ty, tuple) in [
            ("Enum8('n' = -1, 'z' = 0)", false),
            ("Tuple(Enum8('n' = -1, 'z' = 0))", true),
        ] {
            let mut rest = if tuple { vec![1, 0, 1] } else { vec![1, 1] };
            rest.extend(groups(5, &[1, 3]));
            rest.extend([0xFF, 0xFF]);
            let bytes = raw_block(5, &[("a", ty, rest)]);
            let mut n = Num::<i8>::new();
            n.extend_from_slice(&[0, -1, 0, -1, 0]);
            let n = AnyColumn::I8(n);
            let want = vec![match tuple {
                true => AnyColumn::Tuple(Box::new(crate::codec::column::Tuple::new(vec![n]))),
                false => n,
            }];
            decodes_as_at(TCP, &bytes, &dense_at(TCP, &[("a", ty)], &want));
        }
    }

    #[test]
    fn sparse_nullable_enum_nulls_hold_zero() {
        let ty = "Nullable(Enum8('n' = -1, 'z' = 0, 'p' = 2))";
        let mut rest = vec![1, 1];
        rest.extend(groups(3, &[1]));
        rest.push(2);
        let bytes = raw_block(3, &[("a", ty, rest)]);
        let mut bound = crate::codec::column::Nullable::new(Num::<i8>::new());
        assert_eq!(
            decode_block(&mut Reader::new(&bytes), TCP, &mut (&mut bound,), &mut None),
            Ok(3)
        );
        assert_eq!(bound.nulls(), &[1, 0, 1]);
        assert_eq!(bound.inner().values(), &[0, 2, 0]);

        let mut cols = Vec::new();
        assert_eq!(
            decode_block_any(&mut Reader::new(&bytes), TCP, &mut cols, &mut None),
            Ok(3)
        );
        let AnyColumn::Nullable(col) = &cols[0] else {
            panic!()
        };
        assert_eq!(col.nulls(), &[1, 0, 1]);
        let AnyColumn::I8(inner) = col.inner() else {
            panic!()
        };
        assert_eq!(inner.values(), &[0, 2, 0]);
    }

    /// Where the type cannot be sparse, the server reads a sparse kind as
    /// the default one, and so does the client.
    #[test]
    fn sparse_kind_of_a_type_without_it_is_ignored() {
        for ty in [
            "Array(UInt8)",
            "LowCardinality(String)",
            "Nullable(Tuple(UInt8))",
        ] {
            let mut col = AnyColumn::for_type(&parse(ty).unwrap()).unwrap();
            col.push_default();
            col.push_default();
            let want = dense(&[("a", ty)], &vec![col]);
            // The dense block with the custom byte set, and a sparse kind.
            let at = want.len()
                - {
                    let mut w = Vec::new();
                    let mut c = AnyColumn::for_type(&parse(ty).unwrap()).unwrap();
                    c.push_default();
                    c.push_default();
                    c.write_prefix(&mut w);
                    c.write(&mut w);
                    w.len()
                }
                - 1;
            assert_eq!(want[at], 0);
            let mut bytes = want[..at].to_vec();
            bytes.extend([1, 1]);
            bytes.extend(&want[at + 1..]);
            decodes_as(&bytes, &want);
        }
    }

    #[test]
    fn kind_stacks() {
        let mut ok = Vec::new();
        // Combination: the same as their one-byte names.
        for stack in [&[0][..], &[0, 1]] {
            let mut rest = vec![1, 5, stack.len() as u8];
            rest.extend(stack);
            if stack.len() == 2 {
                rest.extend(groups(2, &[1]));
                rest.extend(le(&[4]));
            } else {
                rest.extend(le(&[0, 4]));
            }
            ok.push(raw_block(2, &[("a", "UInt64", rest)]));
        }
        let mut n = Num::<u64>::new();
        n.push(0);
        n.push(4);
        let want = dense(&[("a", "UInt64")], &(&mut n,));
        for bytes in ok {
            decodes_as(&bytes, &want);
        }
        let fails = |rest: Vec<u8>| {
            let bytes = raw_block(2, &[("a", "UInt64", rest)]);
            decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None).unwrap_err()
        };
        for rest in [
            vec![1, 6],
            vec![1, 5, 5, 0, 1, 2, 3, 0],
            vec![1, 5, 2, 0, 4],
            vec![1, 5, 1, 1],
            vec![1, 5, 2, 1, 0],
            vec![1, 5, 3, 0, 3, 1],
            vec![1, 5, 2, 0, 0],
            vec![1, 5, 0],
        ] {
            let e = fails(rest.clone());
            assert!(
                matches!(&e, DecodeError::Corrupt(m) if m.contains("column `a`")),
                "{rest:?}: {e:?}"
            );
        }
        for rest in [vec![1, 2], vec![1, 3], vec![1, 5, 2, 0, 2]] {
            let e = fails(rest.clone());
            assert!(
                matches!(&e, DecodeError::Unsupported(m) if m.contains("detached")),
                "{rest:?}: {e:?}"
            );
        }
        // A Tuple element is never replicated or detached.
        for elem in [2u8, 4] {
            let bytes = raw_block(2, &[("t", "Tuple(UInt8)", vec![1, 0, elem])]);
            let e = decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None)
                .unwrap_err();
            assert!(matches!(&e, DecodeError::Corrupt(_)), "{elem}: {e:?}");
        }
    }

    #[test]
    fn sparse_groups_must_add_up() {
        {
            let mut rest = vec![1, 1];
            rest.extend(groups(4, &[1]));
            rest.extend(le(&[1]));
            // Four rows, claimed as three and as five.
            for rows in [3, 5] {
                let bytes = raw_block(rows, &[("a", "UInt64", rest.clone())]);
                let e = decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None)
                    .unwrap_err();
                assert!(
                    matches!(&e, DecodeError::Corrupt(m) if m.contains("sparse")),
                    "{e:?}"
                );
            }
        }
        let mut rest = vec![1, 1];
        rest.extend([4, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x40]);
        let bytes = raw_block(4, &[("a", "UInt64", rest)]);
        let e = decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None)
            .unwrap_err();
        assert!(
            matches!(&e, DecodeError::Corrupt(m) if m.contains("row 4 of 4")),
            "{e:?}"
        );
    }

    /// A few bytes can claim any number of default rows: the block's rows
    /// and the expanded column are bounded.
    #[test]
    fn sparse_expansion_is_bounded() {
        let sparse = |rows| {
            let mut r = vec![1, 1];
            r.extend(groups(rows, &[]));
            r
        };
        // Eight bytes a row: one row too many.
        let rows = BLOCK_BUDGET / 8 + 1;
        let bytes = raw_block(rows, &[("a", "UInt64", sparse(rows))]);
        let e = decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None)
            .unwrap_err();
        assert!(matches!(e, DecodeError::Limit { .. }), "{e:?}");
        let rows = MAX_ROWS + 1;
        let bytes = raw_block(rows, &[("a", "UInt8", sparse(rows))]);
        let e = decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None)
            .unwrap_err();
        assert!(
            matches!(
                e,
                DecodeError::Limit {
                    what: "rows of a block",
                    ..
                }
            ),
            "{e:?}"
        );
    }

    /// A sparse element read whole is spread over its rows once the elements
    /// after it are too: input that arrives a byte at a time gives the same
    /// rows, and charges the budget once.
    #[test]
    fn sparse_tuple_elements_a_byte_at_a_time() {
        let ty = "Tuple(a UInt64, b Tuple(c String, d UInt8), e String)";
        let rows = 1000;
        let mut rest = vec![1, 0, 1, 0, 1, 0, 0];
        rest.extend(groups(rows, &[3, 500]));
        rest.extend(5u64.to_le_bytes());
        rest.extend(6u64.to_le_bytes());
        rest.extend(groups(rows, &[999]));
        rest.extend(b"\x02zz");
        rest.extend(vec![7; rows]);
        rest.extend(b"\x01e".repeat(rows));
        let bytes = raw_block(rows, &[("t", ty, rest)]);
        let (mut whole, mut schema) = (Vec::new(), None);
        let mut r = Reader::new(&bytes);
        decode_block_any(&mut r, TCP, &mut whole, &mut schema).unwrap();
        let spent = r.budget.spent;
        assert!(spent > 0);
        let encode = |cols: &Vec<AnyColumn>| {
            let mut w = Vec::new();
            encode_block(&mut w, TCP, schema.as_ref().unwrap(), cols);
            w
        };
        let (mut cols, mut headers, mut partial) = (Vec::new(), None, None);
        let mut start = 0;
        for end in 0..=bytes.len() {
            let mut r = Reader::new(&bytes[start..end]);
            match decode_block_any_resume(&mut r, TCP, &mut cols, &mut headers, &mut partial) {
                Ok(n) => {
                    assert_eq!((n, end), (rows, bytes.len()));
                    assert_eq!(r.budget.spent, spent);
                }
                Err(DecodeError::NeedMore(_)) => {
                    start += partial.as_mut().map_or(0, Partial::commit);
                }
                Err(e) => panic!("{end} bytes: {e:?}"),
            }
        }
        assert_eq!(encode(&cols), encode(&whole));
    }

    /// A skipped column's values are not spread over its rows, so it is not
    /// held to what they would take.
    #[test]
    fn skip_does_not_expand() {
        let rows = BLOCK_BUDGET / 8 + 1;
        let mut sparse = vec![1, 1];
        sparse.extend(groups(rows, &[7]));
        sparse.extend(9u64.to_le_bytes());
        let mut value = Vec::new();
        put_uvarint(&mut value, 100_000);
        value.extend(vec![b'x'; 100_000]);
        let repeated = replicated(&[1, 4], &[], &vec![0; 1000], 1, 1, &value);
        let mut tuple = vec![1, 0, 1, 0];
        tuple.extend(groups(rows, &[7]));
        tuple.extend(9u64.to_le_bytes());
        tuple.extend(vec![1; rows]);
        for (rows, ty, rest) in [
            (rows, "UInt64", sparse),
            (1000, "String", repeated),
            (rows, "Tuple(UInt64, UInt8)", tuple),
        ] {
            let bytes = raw_block(rows, &[("c", ty, rest)]);
            let e = decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None);
            assert!(matches!(e, Err(DecodeError::Limit { .. })), "{ty}: {e:?}");
            let mut r = Reader::new(&bytes);
            assert_eq!(skip_block_resume(&mut r, TCP, &mut None), Ok(rows), "{ty}");
            assert_eq!(r.remaining(), 0, "{ty}");
        }
    }

    /// The budget is charged what the block holds in the end: not the sparse
    /// values a replicated column is taken from, nor lists of runs.
    #[test]
    fn budget_refunds_what_is_dropped() {
        let spent = |bytes: &[u8]| {
            let mut r = Reader::new(bytes);
            decode_block_any(&mut r, TCP, &mut Vec::new(), &mut None).unwrap();
            r.budget.spent
        };
        let mut data = groups(1000, &[7]);
        data.extend(9u64.to_le_bytes());
        let rest = replicated(&[1, 5, 3, 0, 1, 3], &[], &[7, 1], 2, 1000, &data);
        let bytes = raw_block(2, &[("a", "UInt64", rest)]);
        assert_eq!(spent(&bytes), 2 * 8);
        let mut data = Vec::new();
        [1u64, 2, 3]
            .iter()
            .for_each(|e| data.extend(e.to_le_bytes()));
        data.extend([1, 2, 3]);
        let rest = replicated(&[1, 4], &[], &[2, 0, 2], 1, 3, &data);
        assert_eq!(
            spent(&raw_block(3, &[("a", "Array(UInt8)", rest)])),
            3 * 8 + 3
        );
    }

    /// A replicated String holds no more than it is charged for, with the
    /// second copy of its longer length prefixes.
    #[test]
    fn long_inline_strings_are_charged_whole() {
        let mut value = Vec::new();
        put_uvarint(&mut value, 128);
        value.extend([b'x'; 128]);
        let rest = replicated(&[1, 4], &[], &[0; 100], 1, 1, &value);
        let bytes = raw_block(100, &[("s", "String", rest)]);
        let (mut r, mut s) = (Reader::new(&bytes), Str::new());
        decode_block(&mut r, TCP, &mut (&mut s,), &mut None).unwrap();
        assert_eq!(r.budget.spent, 100 * (8 + 2 + 128 + 2));
        // The index list of a Variant's member is refunded.
        let ty = "Variant(String, UInt8)";
        let data = [&0u64.to_le_bytes()[..], &[1, 0xff], &[7]].concat();
        let (prefix, data) = data.split_at(8);
        let rest = replicated(&[1, 4], prefix, &[0, 0, 1, 0], 1, 2, data);
        let bytes = raw_block(4, &[("v", ty, rest)]);
        let mut r = Reader::new(&bytes);
        decode_block_any(&mut r, TCP, &mut Vec::new(), &mut None).unwrap();
        assert_eq!(r.budget.spent, 4 * (1 + 4) + 3);
    }

    /// A column that goes from the offsets form to the wire form gives a large
    /// offsets allocation back.
    #[test]
    fn inline_read_releases_large_offsets() {
        let block = |o, rows: usize| {
            let mut s = Str::new();
            (0..rows).for_each(|_| s.push(b""));
            let mut w = Vec::new();
            encode_block(&mut w, o, &headers(&[("s", "String")]), &(&mut s,));
            w
        };
        let (mut s, mut schema) = (Str::new(), None);
        let rows = 1 << 20;
        for (o, rows) in [(SIZES, rows), (TCP, 1)] {
            let b = block(o, rows);
            let got = decode_block(&mut Reader::new(&b), o, &mut (&mut s,), &mut schema);
            assert_eq!(got, Ok(rows));
        }
        assert!(s.capacity() < rows, "{} bytes held", s.capacity());
    }

    /// An empty column is in the form of the layout the server sends.
    #[test]
    fn empty_block_sets_the_string_form() {
        for (o, offsets) in [(TCP, false), (SIZES, true), (TCP, false)] {
            let mut s = Str::new();
            let empty = Str::new();
            let mut w = Vec::new();
            encode_block(
                &mut w,
                o,
                &headers(&[("s", "String")]),
                &vec![AnyColumn::Str(empty)],
            );
            decode_block(&mut Reader::new(&w), o, &mut (&mut s,), &mut None).unwrap();
            assert_eq!(s.offsets_and_bytes().is_some(), offsets);
        }
    }

    /// Replicated, a few bytes name any number of `Nothing` elements, which
    /// a write gives a byte each.
    #[test]
    fn replicated_nothing_is_bounded() {
        let n = BLOCK_BUDGET / 64;
        let mut data = (n as u64).to_le_bytes().to_vec();
        data.extend(vec![b'0'; n]);
        let bytes = |rows: usize| {
            let rest = replicated(&[1, 4], &[], &vec![0; rows], 1, 1, &data);
            raw_block(rows, &[("a", "Array(Nothing)", rest)])
        };
        let decode =
            |b: &[u8]| decode_block_any(&mut Reader::new(b), TCP, &mut Vec::new(), &mut None);
        assert_eq!(decode(&bytes(60)), Ok(60));
        assert!(matches!(decode(&bytes(65)), Err(DecodeError::Limit { .. })));
    }

    #[test]
    fn truncate_past_the_end_keeps_all_rows() {
        let mut s = Str::new();
        s.push_str("a");
        s.truncate(usize::MAX);
        assert_eq!((s.len(), s.get(0)), (1, &b"a"[..]));
    }

    /// The bytes of a replicated column after its type: its kinds
    /// (`kinds`, replicated in them), the values' prefix, the indexes `idx`
    /// at `width` bytes each, the value count `n`, then `data`.
    fn replicated(
        kinds: &[u8],
        prefix: &[u8],
        idx: &[u64],
        width: u8,
        n: usize,
        data: &[u8],
    ) -> Vec<u8> {
        let mut w = kinds.to_vec();
        w.extend(prefix);
        put_uvarint(&mut w, idx.len() as u64);
        w.push(width);
        for &i in idx {
            w.extend(&i.to_le_bytes()[..usize::from(width)]);
        }
        put_uvarint(&mut w, n as u64);
        w.extend(data);
        w
    }

    /// Each type's values, replicated, read as the rows the indexes name;
    /// the expected rows are pushed one by one, not taken.
    #[test]
    fn replicated_columns() {
        fn s(c: &mut AnyColumn) -> &mut Str {
            let AnyColumn::Str(s) = c else {
                panic!("{c:?}")
            };
            s
        }
        type Push = fn(&mut AnyColumn, usize);
        let cases: &[(&str, Push)] = &[
            ("UInt64", |c, j| {
                let AnyColumn::U64(n) = c else { panic!() };
                n.push(j as u64 * 7 + 1);
            }),
            ("String", |c, j| s(c).push_str(&"\u{e9}".repeat(j + 1))),
            ("Nullable(String)", |c, j| {
                let AnyColumn::Nullable(n) = c else { panic!() };
                if j % 2 == 0 {
                    n.push_null();
                } else {
                    n.push_with(|c| s(c).push_str(&j.to_string()));
                }
            }),
            ("Array(String)", |c, j| {
                let AnyColumn::Array(a) = c else { panic!() };
                a.push_with(|c| (0..j).for_each(|k| s(c).push_str(&k.to_string())));
            }),
            ("Map(String, UInt8)", |c, j| {
                let AnyColumn::Map(m) = c else { panic!() };
                for k in 0..j {
                    s(m.keys_mut()).push_str(&k.to_string());
                    let AnyColumn::U8(v) = m.values_mut() else {
                        panic!()
                    };
                    v.push(k as u8);
                }
                m.push_row(j);
            }),
            ("LowCardinality(String)", |c, j| {
                let AnyColumn::LowCardinality(l) = c else {
                    panic!()
                };
                assert!(l.push_bytes(format!("v{}", j % 3).as_bytes()));
            }),
            ("LowCardinality(Nullable(String))", |c, j| {
                let AnyColumn::LowCardinality(l) = c else {
                    panic!()
                };
                if j == 1 {
                    assert!(l.push_null());
                } else {
                    assert!(l.push_bytes(format!("v{j}").as_bytes()));
                }
            }),
            ("Variant(String, UInt64)", |c, j| {
                let AnyColumn::Variant(v) = c else { panic!() };
                match j % 3 {
                    0 => v.push_null(),
                    1 => v
                        .push("String", |c| {
                            s(c).push_str("x");
                            Ok(())
                        })
                        .unwrap(),
                    _ => v
                        .push("UInt64", |c| {
                            let AnyColumn::U64(n) = c else { panic!() };
                            n.push(j as u64);
                            Ok(())
                        })
                        .unwrap(),
                }
            }),
            ("Dynamic", |c, j| {
                let AnyColumn::Dynamic(d) = c else { panic!() };
                match j % 3 {
                    0 => d.push_null(),
                    1 => d
                        .push("String", |c| {
                            s(c).push_str("y");
                            Ok(())
                        })
                        .unwrap(),
                    _ => d
                        .push("Int8", |c| {
                            let AnyColumn::I8(n) = c else { panic!() };
                            n.push(-(j as i8));
                            Ok(())
                        })
                        .unwrap(),
                }
            }),
            ("Tuple(UInt8, String)", |c, j| {
                let AnyColumn::Tuple(t) = c else { panic!() };
                let [AnyColumn::U8(a), b] = &mut t.columns_mut()[..] else {
                    panic!()
                };
                a.push(j as u8);
                s(b).push_str(&format!("t{j}"));
            }),
            // Elements taken by runs, nested.
            ("Array(Array(Nullable(String)))", |c, j| {
                let AnyColumn::Array(a) = c else { panic!() };
                a.push_with(|c| {
                    let AnyColumn::Array(a) = c else { panic!() };
                    for k in 0..j {
                        a.push_with(|c| {
                            let AnyColumn::Nullable(n) = c else { panic!() };
                            for m in 0..k {
                                if m % 2 == 1 {
                                    n.push_null();
                                } else {
                                    n.push_with(|c| s(c).push_str(&format!("{j}.{k}.{m}")));
                                }
                            }
                        });
                    }
                });
            }),
            ("Array(Variant(String, UInt64))", |c, j| {
                let AnyColumn::Array(a) = c else { panic!() };
                a.push_with(|c| {
                    let AnyColumn::Variant(v) = c else { panic!() };
                    for k in 0..j {
                        match k % 3 {
                            0 => v.push_null(),
                            1 => v
                                .push("String", |c| {
                                    s(c).push_str(&format!("{j}{k}"));
                                    Ok(())
                                })
                                .unwrap(),
                            _ => v
                                .push("UInt64", |c| {
                                    let AnyColumn::U64(n) = c else { panic!() };
                                    n.push((j * 10 + k) as u64);
                                    Ok(())
                                })
                                .unwrap(),
                        }
                    }
                });
            }),
            ("Array(Tuple(FixedString(2), UUID))", |c, j| {
                let AnyColumn::Array(a) = c else { panic!() };
                a.push_with(|c| {
                    let AnyColumn::Tuple(t) = c else { panic!() };
                    let [AnyColumn::FixedStr(f), AnyColumn::Uuid(u)] = &mut t.columns_mut()[..]
                    else {
                        panic!()
                    };
                    for k in 0..j {
                        f.push(&[j as u8, k as u8]);
                        u.push([(j * 16 + k) as u8; 16]);
                    }
                });
            }),
            ("Map(String, Array(UInt8))", |c, j| {
                let AnyColumn::Map(m) = c else { panic!() };
                for k in 0..j {
                    s(m.keys_mut()).push_str(&k.to_string());
                    let AnyColumn::Array(a) = m.values_mut() else {
                        panic!()
                    };
                    a.push_with(|c| {
                        let AnyColumn::U8(v) = c else { panic!() };
                        (0..k).for_each(|x| v.push(x as u8));
                    });
                }
                m.push_row(j);
            }),
        ];
        // Every value first, so the dictionaries and types come in the same
        // order; then repeats.
        let idx = [0u64, 1, 2, 3, 3, 1, 0, 2, 2];
        for &(ty, push) in cases {
            let t = parse(ty).unwrap();
            let (mut values, mut want) = (
                AnyColumn::for_type(&t).unwrap(),
                AnyColumn::for_type(&t).unwrap(),
            );
            (0..4).for_each(|j| push(&mut values, j));
            idx.iter().for_each(|&j| push(&mut want, j as usize));
            let (mut prefix, mut data) = (Vec::new(), Vec::new());
            values.write_prefix(&mut prefix);
            values.write(&mut data);
            // A Tuple's kinds are followed by its elements'.
            let kinds: &[u8] = if ty.starts_with("Tuple") {
                &[1, 4, 0, 0]
            } else {
                &[1, 4]
            };
            let want = vec![want];
            let dense_want = dense(&[("a", ty)], &want);
            for width in [1, 2, 4, 8] {
                let rest = replicated(kinds, &prefix, &idx, width, 4, &data);
                decodes_as(&raw_block(idx.len(), &[("a", ty, rest)]), &dense_want);
            }
            // The values' strings as their ends, then their bytes.
            let mut data = Vec::new();
            values.write_layout(&mut data, StrLayout::Sizes);
            let rest = replicated(kinds, &prefix, &idx, 1, 4, &data);
            decodes_as_at(
                SIZES,
                &raw_block(idx.len(), &[("a", ty, rest)]),
                &dense_at(SIZES, &[("a", ty)], &want),
            );
        }
    }

    /// Replicated over sparse (the combination kind), and a replicated
    /// Tuple with a sparse element.
    #[test]
    fn replicated_sparse_values() {
        // Five values, sparse: 0, 7, 0, 0, 9.
        let mut data = groups(5, &[1, 4]);
        data.extend(le(&[7, 9]));
        let idx = [4u64, 0, 1, 1, 4, 2, 3];
        let rest = replicated(&[1, 5, 3, 0, 1, 3], &[], &idx, 1, 5, &data);
        let mut n = Num::<u64>::new();
        [9, 0, 7, 7, 9, 0, 0].iter().for_each(|&x| n.push(x));
        decodes_as(
            &raw_block(idx.len(), &[("a", "UInt64", rest)]),
            &dense(&[("a", "UInt64")], &(&mut n,)),
        );
        // Tuple(UInt32, String) of three values, its first element sparse.
        let ty = "Tuple(UInt32, String)";
        let mut data = groups(3, &[2]);
        data.extend(5u32.to_le_bytes());
        data.extend(b"\x01a\x01b\x01c");
        let idx = [2u64, 2, 0, 1];
        let rest = replicated(&[1, 4, 1, 0], &[], &idx, 2, 3, &data);
        let t = parse(ty).unwrap();
        let mut want = AnyColumn::for_type(&t).unwrap();
        let AnyColumn::Tuple(tc) = &mut want else {
            panic!()
        };
        let [AnyColumn::U32(a), AnyColumn::Str(b)] = &mut tc.columns_mut()[..] else {
            panic!()
        };
        [5, 5, 0, 0].iter().for_each(|&x| a.push(x));
        ["c", "c", "a", "b"].iter().for_each(|x| b.push_str(x));
        decodes_as(
            &raw_block(idx.len(), &[("t", ty, rest)]),
            &dense(&[("t", ty)], &vec![want]),
        );
    }

    #[test]
    fn replicated_indexes_are_checked() {
        let data = le(&[1, 2]);
        let decode = |rest: Vec<u8>, rows: usize| {
            let bytes = raw_block(rows, &[("a", "UInt64", rest)]);
            decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None).unwrap_err()
        };
        // An index past the values.
        let e = decode(replicated(&[1, 4], &[], &[0, 2], 1, 2, &data), 2);
        assert!(
            matches!(&e, DecodeError::Corrupt(m) if m.contains("index 2 of 2")),
            "{e:?}"
        );
        // Fewer indexes than rows.
        let e = decode(replicated(&[1, 4], &[], &[0], 1, 2, &data), 2);
        assert!(
            matches!(&e, DecodeError::Corrupt(m) if m.contains("1 indexes for 2 rows")),
            "{e:?}"
        );
        // An index width the server never writes.
        let e = decode(replicated(&[1, 4], &[], &[0, 1], 3, 2, &data), 2);
        assert!(
            matches!(&e, DecodeError::Corrupt(m) if m.contains("width 3")),
            "{e:?}"
        );
        // Values past the bound.
        let mut rest = vec![1, 4, 1, 1, 0];
        put_uvarint(&mut rest, MAX_ROWS as u64 + 1);
        let e = decode(rest, 1);
        assert!(matches!(e, DecodeError::Limit { .. }), "{e:?}");
        // A wide value repeated past the bound.
        let big = "x".repeat(1 << 20);
        let mut data = Vec::new();
        put_string(&mut data, big.as_bytes());
        let rows = BLOCK_BUDGET / big.len() + 1;
        let rest = replicated(&[1, 4], &[], &vec![0; rows], 1, 1, &data);
        let bytes = raw_block(rows, &[("a", "String", rest)]);
        let e = decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None)
            .unwrap_err();
        assert!(matches!(e, DecodeError::Limit { .. }), "{e:?}");
    }

    /// Sparse `UInt64` columns of `rows` rows with no values.
    fn sparse_u64s(rows: usize, n: usize) -> Vec<u8> {
        let names: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
        let cols: Vec<_> = names
            .iter()
            .map(|name| {
                let mut r = vec![1, 1];
                r.extend(groups(rows, &[]));
                (name.as_str(), "UInt64", r)
            })
            .collect();
        raw_block(rows, &cols)
    }

    /// The bound on expanded columns holds for the block, not each column,
    /// also when the decode resumes between columns.
    #[test]
    fn expansion_is_bounded_per_block() {
        let rows = BLOCK_BUDGET / 8 / 4;
        let bytes = sparse_u64s(rows, 4);
        let (mut cols, mut schema) = (Vec::new(), None);
        assert_eq!(
            decode_block_any(&mut Reader::new(&bytes), TCP, &mut cols, &mut schema),
            Ok(rows)
        );
        assert!(cols.iter().all(|c| c.encoded_len() == rows * 8));
        // Cut after each column: what the columns before took is carried.
        let ends: Vec<usize> = (1..4).map(|n| sparse_u64s(rows, n).len()).collect();
        for &cut in &ends {
            let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
            let mut r = Reader::new(&bytes[..cut]);
            let e = decode_block_any_resume(&mut r, TCP, &mut cols, &mut schema, &mut partial);
            assert!(matches!(e, Err(DecodeError::NeedMore(_))), "{e:?}");
            let mut r = Reader::new(&bytes);
            let got = decode_block_any_resume(&mut r, TCP, &mut cols, &mut schema, &mut partial);
            assert_eq!(got, Ok(rows), "cut at {cut}");
        }

        let bytes = sparse_u64s(rows, 5);
        let is_limit = |e: &DecodeError| {
            matches!(
                e,
                DecodeError::Limit {
                    what: "bytes of a block's sparse and replicated columns",
                    ..
                }
            )
        };
        let e = decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None)
            .unwrap_err();
        assert!(is_limit(&e), "{e:?}");
        let mut ends: Vec<usize> = (1..5).map(|n| sparse_u64s(rows, n).len()).collect();
        ends.push(bytes.len() - 1);
        for cut in ends {
            let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
            let mut r = Reader::new(&bytes[..cut]);
            let e = decode_block_any_resume(&mut r, TCP, &mut cols, &mut schema, &mut partial);
            assert!(matches!(e, Err(DecodeError::NeedMore(_))), "{e:?}");
            let mut r = Reader::new(&bytes);
            let e = decode_block_any_resume(&mut r, TCP, &mut cols, &mut schema, &mut partial)
                .unwrap_err();
            assert!(is_limit(&e), "cut at {cut}: {e:?}");
        }
        // A skip holds one column at a time.
        assert_eq!(
            skip_block_resume(&mut Reader::new(&bytes), TCP, &mut None),
            Ok(rows)
        );
    }

    /// What a block's expansion allocated is not kept by the next blocks:
    /// a column expanded in one block and read dense in the next gives back
    /// a large allocation. One expanded to less keeps it for reuse.
    #[test]
    fn expansions_are_not_kept_across_blocks() {
        let (rows, ncols) = (1024, 8);
        let block = |expanded: usize, len: usize| {
            let names: Vec<String> = (0..ncols).map(|i| format!("c{i}")).collect();
            let mut value = Vec::new();
            put_string(&mut value, &vec![b'x'; len]);
            let cols: Vec<_> = names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let rest = if i == expanded {
                        replicated(&[1, 4], &[], &vec![0; rows], 1, 1, &value)
                    } else {
                        [vec![0], vec![0; rows]].concat()
                    };
                    (name.as_str(), "String", rest)
                })
                .collect();
            raw_block(rows, &cols)
        };
        let held = |cols: &Vec<AnyColumn>| -> Vec<usize> {
            cols.iter()
                .map(|c| {
                    let AnyColumn::Str(s) = c else { panic!() };
                    s.capacity()
                })
                .collect()
        };
        // Each expansion: 8 KiB × 1024 rows, 8 MiB.
        let (mut cols, mut schema) = (Vec::new(), None);
        for k in 0..ncols {
            let bytes = block(k, 8 << 10);
            assert_eq!(
                decode_block_any(&mut Reader::new(&bytes), TCP, &mut cols, &mut schema),
                Ok(rows)
            );
            let held = held(&cols);
            assert!(held[k] >= 8 << 20);
            let others: usize = held
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != k)
                .map(|(_, h)| h)
                .sum();
            assert!(others < 1 << 20, "block {k}: {held:?}");
        }
        // 1 KiB × 1024 rows, 1 MiB: kept.
        let (mut cols, mut schema) = (Vec::new(), None);
        let bytes = block(0, 1 << 10);
        decode_block_any(&mut Reader::new(&bytes), TCP, &mut cols, &mut schema).unwrap();
        let before = held(&cols)[0];
        assert!(before >= 1 << 20);
        let bytes = block(1, 1 << 10);
        decode_block_any(&mut Reader::new(&bytes), TCP, &mut cols, &mut schema).unwrap();
        assert_eq!(held(&cols)[0], before);
    }

    /// Replicated arrays are charged what their elements take: as wide as
    /// the budget in narrow elements.
    #[test]
    fn replicated_narrow_elements_are_charged_their_width() {
        for (ty, width, value) in [
            ("Array(UInt8)", 1, vec![7u8]),
            ("Array(Nullable(UInt8))", 2, vec![0, 7]),
            ("Map(UInt8, UInt8)", 2, vec![7, 7]),
        ] {
            let rows = 4;
            let elems = BLOCK_BUDGET / rows / width - 64;
            let mut data = le(&[elems as u64]);
            if width == 2 && ty.starts_with("Array") {
                data.extend(vec![value[0]; elems]);
                data.extend(vec![value[1]; elems]);
            } else {
                for v in &value {
                    data.extend(vec![*v; elems]);
                }
            }
            let rest = replicated(&[1, 4], &[], &[0; 4], 1, 1, &data);
            let bytes = raw_block(rows, &[("a", ty, rest)]);
            let (mut cols, mut schema) = (Vec::new(), None);
            assert_eq!(
                decode_block_any(&mut Reader::new(&bytes), TCP, &mut cols, &mut schema),
                Ok(rows),
                "{ty}"
            );
            assert_eq!(cols[0].encoded_len(), rows * (8 + elems * width), "{ty}");
        }
    }

    /// Revision 54492: `String` values as their ends, then their bytes.
    const SIZES: BlockOpts = BlockOpts {
        revision: 54492,
        with_info: true,
    };

    fn dense_at(o: BlockOpts, h: &[(&str, &str)], cols: &dyn ColumnSet) -> Vec<u8> {
        let mut w = Vec::new();
        encode_block(&mut w, o, &headers(h), cols);
        w
    }

    /// [`dense_at`] with an empty BlockInfo, as [`raw_block`] writes it.
    fn encode_at(o: BlockOpts, h: &[(&str, &str)], cols: &dyn ColumnSet) -> Vec<u8> {
        let mut w = dense_at(o, h, cols);
        let info = [1, 0, 2, 255, 255, 255, 255, 0];
        assert_eq!(w[..info.len()], info);
        w.splice(..info.len(), [0]);
        w
    }

    /// The data of a `String` column of `values` in the layout of 54492.
    fn sized(values: &[&[u8]]) -> Vec<u8> {
        let mut w = Vec::new();
        let mut end = 0u64;
        for v in values {
            end += v.len() as u64;
            w.extend(end.to_le_bytes());
        }
        values.iter().for_each(|v| w.extend(*v));
        w
    }

    #[test]
    fn strings_with_sizes() {
        let values: [&[u8]; 4] = [b"", b"ab", "\u{e9}".as_bytes(), &[b'x'; 200]];
        let mut s = Str::new();
        values.iter().for_each(|v| s.push(v));
        let mut rest = vec![0];
        rest.extend(sized(&values));
        let bytes = raw_block(4, &[("s", "String", rest)]);
        // Written from the wire form, in either layout.
        assert_eq!(encode_at(SIZES, &[("s", "String")], &(&mut s,)), bytes);
        let inline = dense(&[("s", "String")], &(&mut s,));
        decodes_as_at(
            SIZES,
            &bytes,
            &dense_at(SIZES, &[("s", "String")], &(&mut s,)),
        );
        let (mut cols, mut schema) = (Vec::new(), None);
        assert_eq!(
            decode_block_any(&mut Reader::new(&bytes), SIZES, &mut cols, &mut schema),
            Ok(4)
        );
        let AnyColumn::Str(got) = &mut cols[0] else {
            panic!()
        };
        // Read, it is in the offsets form, which writes either layout too.
        let (offsets, data) = got.offsets_and_bytes().unwrap();
        assert_eq!(offsets, [0, 0, 2, 4, 204]);
        assert_eq!(data, values.concat());
        assert_eq!(got.iter().collect::<Vec<_>>(), values);
        assert_eq!(got.get_str(2).unwrap(), "\u{e9}");
        assert!(got.is_utf8());
        let mut w = Vec::new();
        encode_block(&mut w, TCP, schema.as_ref().unwrap(), &cols);
        assert_eq!(w, inline);
        // Pushed to, truncated and cleared, it keeps the form.
        let AnyColumn::Str(got) = &mut cols[0] else {
            panic!()
        };
        got.push(b"zz");
        assert_eq!(got.offsets_and_bytes().unwrap().0, [0, 0, 2, 4, 204, 206]);
        got.truncate(2);
        assert_eq!(
            got.offsets_and_bytes().unwrap(),
            (&[0, 0, 2][..], &b"ab"[..])
        );
        got.clear();
        assert_eq!(got.offsets_and_bytes().unwrap(), (&[0][..], &b""[..]));
        assert_eq!(Str::new().offsets_and_bytes(), Some((&[0][..], &b""[..])));
        // Read the old way, the column is back in its wire form.
        let mut r = Reader::new(&inline);
        assert_eq!(decode_block_any(&mut r, TCP, &mut cols, &mut schema), Ok(4));
        let AnyColumn::Str(got) = &cols[0] else {
            panic!()
        };
        assert!(got.offsets_and_bytes().is_none());
        assert_eq!(got.iter().collect::<Vec<_>>(), values);
    }

    /// The values of a sparse or replicated `String` take the layout too.
    #[test]
    fn sparse_and_replicated_strings_with_sizes() {
        let mut rest = vec![1, 1];
        rest.extend(groups(4, &[1, 2]));
        rest.extend(sized(&[b"a", b"bc"]));
        let bytes = raw_block(4, &[("s", "String", rest)]);
        let mut want = Str::new();
        ["", "a", "bc", ""].iter().for_each(|v| want.push_str(v));
        decodes_as_at(
            SIZES,
            &bytes,
            &dense_at(SIZES, &[("s", "String")], &(&mut want,)),
        );

        let rest = replicated(&[1, 4], &[], &[1, 0, 1], 1, 2, &sized(&[b"x", b"yy"]));
        let bytes = raw_block(3, &[("s", "String", rest)]);
        let mut want = Str::new();
        ["yy", "x", "yy"].iter().for_each(|v| want.push_str(v));
        decodes_as_at(
            SIZES,
            &bytes,
            &dense_at(SIZES, &[("s", "String")], &(&mut want,)),
        );
    }

    /// UTF-8 as a whole, a row is UTF-8 only when its offsets are character
    /// boundaries.
    #[test]
    fn sized_rows_split_inside_a_character() {
        let e = "\u{e9}".as_bytes();
        let mut rest = vec![0];
        rest.extend(sized(&[&e[..1], &e[1..], b"a"]));
        let bytes = raw_block(3, &[("s", "String", rest)]);
        let (mut cols, mut schema) = (Vec::new(), None);
        assert_eq!(
            decode_block_any(&mut Reader::new(&bytes), SIZES, &mut cols, &mut schema),
            Ok(3)
        );
        let AnyColumn::Str(s) = &cols[0] else {
            panic!()
        };
        assert!(s.get_str(0).is_err());
        assert!(s.get_str(1).is_err());
        assert_eq!(s.get_str(2).unwrap(), "a");
        assert!(!s.is_utf8());
    }

    #[test]
    fn sized_offsets_are_checked() {
        let decode = |rest: Vec<u8>, rows: usize| {
            let bytes = raw_block(rows, &[("s", "String", rest)]);
            decode_block_any(&mut Reader::new(&bytes), SIZES, &mut Vec::new(), &mut None)
        };
        // Decreasing.
        let mut rest = vec![0];
        rest.extend(le(&[2, 1]));
        rest.extend(b"ab");
        let e = decode(rest, 2).unwrap_err();
        assert!(
            matches!(&e, DecodeError::Corrupt(m) if m.contains("non-decreasing")),
            "{e:?}"
        );
        // Past 4 GiB: a limit, not a wait for that much input.
        let mut rest = vec![0];
        rest.extend(le(&[1 << 32]));
        let e = decode(rest, 1).unwrap_err();
        assert!(matches!(e, DecodeError::Limit { .. }), "{e:?}");
        // Short: the exact bytes missing.
        let mut rest = vec![0];
        rest.extend(le(&[5]));
        rest.extend(b"ab");
        assert_eq!(decode(rest, 1), Err(DecodeError::NeedMore(3)));
    }

    /// Strings nested in each type, in both layouts: the layout of 54492
    /// reaches every `String` but those of a `LowCardinality` dictionary
    /// and of JSON shared data.
    #[test]
    fn nested_strings_with_sizes() {
        fn s(c: &mut AnyColumn) -> &mut Str {
            let AnyColumn::Str(s) = c else {
                panic!("{c:?}")
            };
            s
        }
        let mut cases: Vec<(&str, AnyColumn, Vec<u8>)> = Vec::new();
        let ty = "Array(String)";
        let mut c = AnyColumn::for_type(&parse(ty).unwrap()).unwrap();
        let AnyColumn::Array(a) = &mut c else {
            panic!()
        };
        a.push_with(|c| ["a", "bc"].iter().for_each(|v| s(c).push_str(v)));
        a.push_with(|_| {});
        a.push_with(|c| s(c).push_str("d"));
        let mut data = le(&[2, 2, 3]);
        data.extend(sized(&[b"a", b"bc", b"d"]));
        cases.push((ty, c, data));

        let ty = "Nullable(String)";
        let mut c = AnyColumn::for_type(&parse(ty).unwrap()).unwrap();
        let AnyColumn::Nullable(n) = &mut c else {
            panic!()
        };
        n.push_with(|c| s(c).push_str("x"));
        n.push_null();
        let mut data = vec![0, 1];
        data.extend(sized(&[b"x", b""]));
        cases.push((ty, c, data));

        let ty = "Map(String, String)";
        let mut c = AnyColumn::for_type(&parse(ty).unwrap()).unwrap();
        let AnyColumn::Map(m) = &mut c else { panic!() };
        s(m.keys_mut()).push_str("k");
        s(m.values_mut()).push_str("vv");
        m.push_row(1);
        let mut data = le(&[1]);
        data.extend(sized(&[b"k"]));
        data.extend(sized(&[b"vv"]));
        cases.push((ty, c, data));

        // A Tuple's elements, one of them LowCardinality: its dictionary
        // keeps the old layout.
        let ty = "Tuple(String, LowCardinality(String))";
        let mut c = AnyColumn::for_type(&parse(ty).unwrap()).unwrap();
        let AnyColumn::Tuple(t) = &mut c else {
            panic!()
        };
        let [a, AnyColumn::LowCardinality(l)] = &mut t.columns_mut()[..] else {
            panic!()
        };
        s(a).push_str("t");
        assert!(l.push_bytes(b"lc"));
        let mut data = le(&[1]); // LowCardinality keys version
        data.extend(sized(&[b"t"]));
        data.extend(le(&[0x600, 1])); // keys of a byte, a new dictionary of 1
        data.extend(b"\x02lc");
        data.extend(le(&[1]));
        data.push(0);
        cases.push((ty, c, data));

        let ty = "Variant(String, UInt8)";
        let mut c = AnyColumn::for_type(&parse(ty).unwrap()).unwrap();
        let AnyColumn::Variant(v) = &mut c else {
            panic!()
        };
        v.push("String", |c| {
            s(c).push_str("s");
            Ok(())
        })
        .unwrap();
        v.push_null();
        let mut data = le(&[0]); // discriminators mode
        data.extend([0, 255]);
        data.extend(sized(&[b"s"]));
        cases.push((ty, c, data));

        for (ty, mut c, data) in cases {
            let want = raw_block(c.len(), &[("a", ty, [vec![0], data].concat())]);
            let got = encode_at(SIZES, &[("a", ty)], &(&mut c,));
            assert_eq!(got, want, "{ty}");
            decodes_as_at(SIZES, &want, &dense_at(SIZES, &[("a", ty)], &(&mut c,)));
            // Read in this layout, written in the old one, as written from
            // the column itself.
            let (mut cols, mut schema) = (Vec::new(), None);
            decode_block_any(&mut Reader::new(&want), SIZES, &mut cols, &mut schema).unwrap();
            let mut w = Vec::new();
            encode_block(&mut w, TCP, schema.as_ref().unwrap(), &cols);
            assert_eq!(w, dense(&[("a", ty)], &(&mut c,)), "{ty}");
        }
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
        // Out of order buckets: a count, then Int32 ids; at most 256.
        let bytes = tcp_header(
            &[
                3, 2, 1, 0, 0, 0, 255, 0, 0, 0, 1, 0, 2, 0xff, 0xff, 0xff, 0xff, 0,
            ],
            "a",
            0,
        );
        assert_eq!(
            decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None),
            Ok(1)
        );
        let bytes = tcp_header(&[3, 0x81, 0x02, 0], "a", 0);
        assert!(matches!(
            decode_block_any(&mut Reader::new(&bytes), TCP, &mut Vec::new(), &mut None),
            Err(DecodeError::Corrupt(m)) if m.contains("257 out of order")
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
