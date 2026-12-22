//! Fixture loading, a minimal Native-file walker and text rendering.

use std::net::Ipv6Addr;
use std::path::PathBuf;

use super::{AnyColumn, Column};
use crate::codec::reader::Reader;
use crate::codec::types::{ChType, parse};
use crate::codec::write::{put_string, put_uvarint};

pub struct FixtureColumn {
    pub name: String,
    pub ty: String,
    pub values: Vec<String>,
}

pub struct Fixture {
    pub block_rows: Vec<usize>,
    pub columns: Vec<FixtureColumn>,
}

pub fn load_fixture(name: &str) -> (Vec<u8>, Fixture) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/native");
    let native = std::fs::read(dir.join(format!("{name}.native"))).unwrap();
    let json = std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap();
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let columns = v["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| FixtureColumn {
            name: c["name"].as_str().unwrap().to_owned(),
            ty: c["type"].as_str().unwrap().to_owned(),
            values: c["values"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap().to_owned())
                .collect(),
        })
        .collect();
    let block_rows = v["blockRows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_u64().unwrap() as usize)
        .collect();
    (
        native,
        Fixture {
            block_rows,
            columns,
        },
    )
}

/// Offset of the 8 LowCardinality prefix bytes Go's chconn writes in
/// `multi_block`'s 0-row block. ClickHouse writes no data at all for 0 rows,
/// so tests strip them.
pub fn go_zero_row_prefix_at(native: &[u8]) -> usize {
    let marker = b"\x04kind\x16LowCardinality(String)";
    let at = native
        .windows(marker.len())
        .position(|w| w == marker)
        .unwrap();
    // First occurrence is block 0; the 0-row block is the second.
    let second = at
        + marker.len()
        + native[at + marker.len()..]
            .windows(marker.len())
            .position(|w| w == marker)
            .unwrap();
    let prefix_at = second + marker.len();
    assert_eq!(native[prefix_at..prefix_at + 8], [1, 0, 0, 0, 0, 0, 0, 0]);
    prefix_at
}

/// `multi_block.native` without Go's extra 0-row-block bytes.
pub fn multi_block_clean() -> Vec<u8> {
    let (mut native, _) = load_fixture("multi_block");
    let at = go_zero_row_prefix_at(&native);
    native.drain(at..at + 8);
    native
}

/// `lc_all_null.go.native` completed with the LowCardinality data Go's chconn
/// leaves out for an all-null block.
pub fn lc_all_null_full(go: &[u8]) -> Vec<u8> {
    let mut full = go.to_vec();
    full.extend_from_slice(&[0x00, 0x06, 0, 0, 0, 0, 0, 0]); // HasAdditionalKeys | NeedUpdateDictionary, UInt8 keys
    full.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0]); // one dictionary key
    full.push(0); // key 0: the NULL placeholder
    full.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 0]); // three rows
    full.extend_from_slice(&[0, 0, 0]);
    full
}

pub struct TestCol {
    pub ty: ChType,
    pub col: AnyColumn,
}

impl TestCol {
    pub fn new(ty: ChType) -> Self {
        let col = AnyColumn::for_type(&ty).unwrap();
        assert!(col.accepts(&ty), "{} rejects its own type", col.type_name());
        Self { ty, col }
    }

    pub fn col(&self) -> &dyn Column {
        &self.col
    }

    pub fn col_mut(&mut self) -> &mut dyn Column {
        &mut self.col
    }
}

pub struct Block {
    /// Column count in the block header (may exceed `columns` for a partial walk).
    pub ncols: usize,
    pub rows: usize,
    pub columns: Vec<(String, String, TestCol)>,
}

fn walk_block(r: &mut Reader<'_>, limit: usize) -> Result<Block, String> {
    let e = |x: crate::error::DecodeError| format!("{x:?}");
    let ncols = r.uvarint().map_err(e)? as usize;
    let rows = r.uvarint().map_err(e)? as usize;
    let mut columns = Vec::new();
    for _ in 0..ncols.min(limit) {
        let name = String::from_utf8(r.string().map_err(e)?.to_vec()).map_err(|x| x.to_string())?;
        let ty = String::from_utf8(r.string().map_err(e)?.to_vec()).map_err(|x| x.to_string())?;
        let mut col = TestCol::new(parse(&ty).map_err(|x| x.to_string())?);
        // A block with no rows carries no column data, not even the prefix.
        if rows > 0 {
            col.col_mut().read_prefix(r).map_err(e)?;
            col.col_mut().read(r, rows).map_err(e)?;
        }
        assert_eq!(col.col().len(), rows);
        columns.push((name, ty, col));
    }
    Ok(Block {
        ncols,
        rows,
        columns,
    })
}

/// Walks a Native file: per block `ncols`, `rows`, then name, type, data per column.
pub fn try_walk(native: &[u8]) -> Result<Vec<Block>, String> {
    let mut r = Reader::new(native);
    let mut blocks = Vec::new();
    while r.remaining() > 0 {
        blocks.push(walk_block(&mut r, usize::MAX)?);
    }
    Ok(blocks)
}

pub fn walk(native: &[u8]) -> Vec<Block> {
    try_walk(native).unwrap()
}

pub fn encode(blocks: &[Block]) -> Vec<u8> {
    let mut w = Vec::new();
    for b in blocks {
        put_uvarint(&mut w, b.ncols as u64);
        put_uvarint(&mut w, b.rows as u64);
        for (name, ty, col) in &b.columns {
            put_string(&mut w, name.as_bytes());
            put_string(&mut w, ty.as_bytes());
            if b.rows > 0 {
                col.col().write_prefix(&mut w);
                col.col().write(&mut w);
            }
        }
    }
    w
}

pub fn check_blocks(blocks: &[Block], fixture: &Fixture, ncols: usize) {
    let rows: Vec<usize> = blocks.iter().map(|b| b.rows).collect();
    assert_eq!(rows, fixture.block_rows);
    for (i, fc) in fixture.columns.iter().take(ncols).enumerate() {
        let mut row_base = 0;
        for b in blocks {
            let (n, t, col) = &b.columns[i];
            assert_eq!((n, t), (&fc.name, &fc.ty));
            for row in 0..b.rows {
                let want = &fc.values[row_base + row];
                if is_float(col) {
                    assert!(float_matches(col, row, want), "{n}[{row}] != {want}");
                } else {
                    assert_eq!(&render(col, row), want, "{n}[{row}]");
                }
            }
            row_base += b.rows;
        }
        assert_eq!(row_base, fc.values.len(), "{}", fc.name);
    }
}

fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

fn date(days: i64) -> String {
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn datetime(secs: i64) -> String {
    let s = secs.rem_euclid(86_400);
    format!(
        "{} {:02}:{:02}:{:02}",
        date(secs.div_euclid(86_400)),
        s / 3600,
        s % 3600 / 60,
        s % 60
    )
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The value as the server prints it: `\N` for a top-level NULL, compact JSON for
/// arrays. Floats go through [`float_matches`].
pub fn render(c: &TestCol, row: usize) -> String {
    match &c.ty {
        ChType::Array(_) | ChType::Map(..) | ChType::Tuple(_) => json(&c.col, &c.ty, row),
        _ => text(&c.col, &c.ty, row).unwrap_or_else(|| "\\N".to_owned()),
    }
}

/// `None` is NULL.
fn text(col: &AnyColumn, ty: &ChType, row: usize) -> Option<String> {
    match (ty, col) {
        (ChType::Nullable(t), AnyColumn::Nullable(n)) => {
            (!n.is_null(row)).then(|| text(n.inner(), t, row)).flatten()
        }
        (ChType::LowCardinality(t), AnyColumn::LowCardinality(lc)) => {
            text(lc.dict(), t, lc.key(row))
        }
        (ChType::Array(_) | ChType::Map(..) | ChType::Tuple(_), _) => Some(json(col, ty, row)),
        _ => Some(leaf(col, ty, row)),
    }
}

fn json(col: &AnyColumn, ty: &ChType, row: usize) -> String {
    match (ty, col) {
        (ChType::Array(t), AnyColumn::Array(a)) => {
            let items: Vec<String> = a.range(row).map(|j| json(a.inner(), t, j)).collect();
            format!("[{}]", items.join(","))
        }
        (ChType::Map(kt, vt), AnyColumn::Map(m)) => {
            let items: Vec<String> = m
                .range(row)
                .map(|j| format!("[{},{}]", json(m.keys(), kt, j), json(m.values(), vt, j)))
                .collect();
            format!("[{}]", items.join(","))
        }
        (ChType::Tuple(elems), AnyColumn::Tuple(t)) => {
            let items: Vec<String> = elems
                .iter()
                .zip(t.columns())
                .map(|((_, et), c)| json(c, et, row))
                .collect();
            format!("[{}]", items.join(","))
        }
        _ => match text(col, ty, row) {
            Some(s) => format!("\"{s}\""),
            None => "null".to_owned(),
        },
    }
}

fn leaf(col: &AnyColumn, ty: &ChType, row: usize) -> String {
    match (ty, col) {
        (ChType::Decimal(_, scale), col) => {
            let raw = match col {
                AnyColumn::I32(n) => n.values()[row].to_string(),
                AnyColumn::I64(n) => n.values()[row].to_string(),
                AnyColumn::I128(n) => n.values()[row].to_string(),
                AnyColumn::I256(n) => n.values()[row].to_string(),
                _ => panic!("no decimal column for {ty:?}"),
            };
            scaled(&raw, usize::from(*scale))
        }
        (ChType::Enum8(v), AnyColumn::I8(n)) => enum_name(v, n.values()[row]),
        (ChType::Enum16(v), AnyColumn::I16(n)) => enum_name(v, n.values()[row]),
        (ChType::Bool, AnyColumn::Bool(n)) => (n.values()[row] != 0).to_string(),
        (ChType::Date, AnyColumn::U16(n)) => date(i64::from(n.values()[row])),
        (ChType::Date32, AnyColumn::I32(n)) => date(i64::from(n.values()[row])),
        (ChType::DateTime(_), AnyColumn::U32(n)) => datetime(i64::from(n.values()[row])),
        (ChType::Ipv4, AnyColumn::U32(n)) => {
            let [a, b, c, d] = n.values()[row].to_be_bytes();
            format!("{a}.{b}.{c}.{d}")
        }
        (ChType::DateTime64(scale, _), AnyColumn::I64(n)) => {
            let unit = 10i64.pow(u32::from(*scale));
            let v = n.values()[row];
            let base = datetime(v.div_euclid(unit));
            if *scale == 0 {
                base
            } else {
                let frac = v.rem_euclid(unit);
                format!("{base}.{frac:0w$}", w = usize::from(*scale))
            }
        }
        (ChType::Ipv6, AnyColumn::FixedStr(f)) => {
            Ipv6Addr::from(<[u8; 16]>::try_from(f.get(row)).unwrap()).to_string()
        }
        (_, AnyColumn::FixedStr(f)) => hex(f.get(row)),
        (_, AnyColumn::Str(s)) => s.get_str(row).unwrap().to_owned(),
        (_, AnyColumn::Uuid(u)) => {
            let h = hex(&u.get(row));
            format!(
                "{}-{}-{}-{}-{}",
                &h[..8],
                &h[8..12],
                &h[12..16],
                &h[16..20],
                &h[20..]
            )
        }
        (_, AnyColumn::I8(n)) => n.values()[row].to_string(),
        (_, AnyColumn::U8(n)) => n.values()[row].to_string(),
        (_, AnyColumn::I16(n)) => n.values()[row].to_string(),
        (_, AnyColumn::U16(n)) => n.values()[row].to_string(),
        (_, AnyColumn::I32(n)) => n.values()[row].to_string(),
        (_, AnyColumn::U32(n)) => n.values()[row].to_string(),
        (_, AnyColumn::I64(n)) => n.values()[row].to_string(),
        (_, AnyColumn::U64(n)) => n.values()[row].to_string(),
        (_, AnyColumn::I128(n)) => n.values()[row].to_string(),
        (_, AnyColumn::U128(n)) => n.values()[row].to_string(),
        (_, AnyColumn::I256(n)) => n.values()[row].to_string(),
        (_, AnyColumn::U256(n)) => n.values()[row].to_string(),
        (_, AnyColumn::Bf16(n)) => n.values()[row].to_string(),
        (_, AnyColumn::F32(n)) => format!("{}", f64::from(n.values()[row])),
        (_, AnyColumn::F64(n)) => format!("{}", n.values()[row]),
        _ => panic!("no text form for {ty:?}"),
    }
}

/// Places the decimal point `scale` digits from the right of a raw integer.
fn scaled(raw: &str, scale: usize) -> String {
    if scale == 0 {
        return raw.to_owned();
    }
    let (sign, digits) = raw.strip_prefix('-').map_or(("", raw), |d| ("-", d));
    let digits = format!("{digits:0>w$}", w = scale + 1);
    let (int, frac) = digits.split_at(digits.len() - scale);
    format!("{sign}{int}.{frac}")
}

fn enum_name<T: Copy + PartialEq>(variants: &[(String, T)], v: T) -> String {
    variants.iter().find(|(_, x)| *x == v).unwrap().0.clone()
}

/// The fixture prints floats in JavaScript form (`1e+21`, `Infinity`); compare
/// the parsed value bit-for-bit instead of re-implementing that formatting.
pub fn float_matches(c: &TestCol, row: usize, expected: &str) -> bool {
    let want = match expected {
        "Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        "NaN" => f64::NAN,
        s => s.parse().unwrap(),
    };
    let got = match &c.col {
        AnyColumn::F32(n) => f64::from(n.values()[row]),
        AnyColumn::F64(n) => n.values()[row],
        _ => unreachable!(),
    };
    if want.is_nan() {
        got.is_nan()
    } else if want == 0.0 {
        // The fixture was printed by JavaScript, which shows -0 as "0"; the
        // byte-exact re-encode check still pins the sign.
        got == 0.0
    } else {
        got.to_bits() == want.to_bits()
    }
}

pub fn is_float(c: &TestCol) -> bool {
    matches!(c.col, AnyColumn::F32(_) | AnyColumn::F64(_))
}
