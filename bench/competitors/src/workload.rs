//! Workload definitions shared by every client and the runner: the data each workload reads or
//! writes, the checksum every client computes over it, and the SQL the server computes it with.
//! Mirrors chconn-ts `bench/workloads.mjs`.

use std::fmt::Write;

pub const WORKLOADS: [&str; 4] = ["select", "insert", "wide-select", "wide-insert"];

pub fn full_rows(workload: &str) -> u64 {
    if workload.starts_with("wide") { 100_000 } else { 5_000_000 }
}

/// Rows per inserted block, where the client lets us choose.
pub const BLOCK_ROWS: usize = 65_536;

/// DateTime values start here.
pub const BASE: u64 = 1_000_000_000;
pub const WIDE_COLUMNS: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    U64,
    F64,
    Str,
    NStr,
    LcStr,
    Dt,
}

pub const WIDE_KINDS: [Kind; 5] = [Kind::U64, Kind::F64, Kind::Str, Kind::NStr, Kind::LcStr];

pub fn wide_kind(k: usize) -> Kind {
    WIDE_KINDS[k % WIDE_KINDS.len()]
}

fn ch_type(kind: Kind) -> &'static str {
    match kind {
        Kind::U64 => "UInt64",
        Kind::F64 => "Float64",
        Kind::Str => "String",
        Kind::NStr => "Nullable(String)",
        Kind::LcStr => "LowCardinality(String)",
        Kind::Dt => "DateTime('UTC')",
    }
}

/// `(name, kind, sql)` of each column of a workload's schema.
pub fn schema(workload: &str) -> Vec<(String, Kind, String)> {
    let text_sql = |v: &str| format!("if({v} % 10 = 3, concat(toString({v}), 'é'), toString({v}))");
    if !workload.starts_with("wide") {
        return vec![
            ("id".into(), Kind::U64, "number".into()),
            ("s".into(), Kind::Str, text_sql("number")),
            ("f".into(), Kind::F64, "number / 4".into()),
            ("t".into(), Kind::Dt, format!("toDateTime({BASE} + number, 'UTC')")),
        ];
    }
    (0..WIDE_COLUMNS)
        .map(|k| {
            let kind = wide_kind(k);
            let v = format!("(number + {k})");
            let sql = match kind {
                Kind::U64 => v,
                Kind::F64 => format!("{v} / 4"),
                Kind::Str => text_sql(&v),
                Kind::NStr => format!("if({v} % 10 = 0, NULL, {})", text_sql(&v)),
                Kind::LcStr => format!("toLowCardinality({})", text_sql(&format!("({v} % 100)"))),
                Kind::Dt => unreachable!(),
            };
            (format!("c{k}"), kind, sql)
        })
        .collect()
}

pub fn table_of(workload: &str) -> Option<&'static str> {
    match workload {
        "select" => Some("chconn_bench_select"),
        "insert" => Some("chconn_bench_insert"),
        "wide-select" => Some("chconn_bench_wide"),
        "wide-insert" => Some("chconn_bench_wide_insert"),
        _ => None,
    }
}

/// The statement a select workload runs.
pub fn select_sql(workload: &str) -> String {
    let s = schema(workload);
    let cols: Vec<&str> = s.iter().map(|(n, _, _)| n.as_str()).collect();
    format!("SELECT {} FROM {}", cols.join(", "), table_of(workload).unwrap())
}

pub fn create_table_sql(table: &str, workload: &str) -> String {
    let cols: Vec<String> = schema(workload).iter().map(|(n, k, _)| format!("{n} {}", ch_type(*k))).collect();
    format!("CREATE TABLE {table} ({}) ENGINE = Memory", cols.join(", "))
}

/// The workload's data as a subquery over `numbers(rows)`.
pub fn source_sql(workload: &str, rows: u64) -> String {
    let cols: Vec<String> = schema(workload).iter().map(|(n, _, sql)| format!("{sql} AS {n}")).collect();
    format!("SELECT {} FROM numbers({rows})", cols.join(", "))
}

/// The string of row value `n`: its number, with `é` appended when `n % 10 == 3`.
pub fn text(n: u64) -> String {
    let mut s = String::new();
    text_into(&mut s, n);
    s
}

pub fn text_into(s: &mut String, n: u64) {
    s.clear();
    write!(s, "{n}").unwrap();
    if n % 10 == 3 {
        s.push('é');
    }
}

/// The checksum every client computes over what it read or wrote. All sums are exact: `f` values
/// are multiples of 1/4 below 2^51, so the f64 sum is exact and is reported as `f * 4`.
#[derive(Default, Debug)]
pub struct Sum {
    pub rows: u64,
    pub u: u64,
    pub f: f64,
    /// String lengths in characters (every test character is in the BMP, so = UTF-16 units).
    pub sl: u64,
    /// Code point of each string's last character.
    pub sc: u64,
    pub nul: u64,
    /// DateTime epoch seconds.
    pub t: u64,
}

impl Sum {
    #[inline]
    pub fn str(&mut self, s: &str) {
        self.sl += s.chars().count() as u64;
        if let Some(c) = s.chars().next_back() {
            self.sc += c as u64;
        }
    }

    #[inline]
    pub fn nstr(&mut self, s: Option<&str>) {
        match s {
            None => self.nul += 1,
            Some(s) => self.str(s),
        }
    }

    pub fn checksum(&self) -> String {
        format!("{}:{}:{}:{}:{}:{}", self.u, (self.f * 4.0) as u64, self.sl, self.sc, self.nul, self.t)
    }
}

/// `rows, u, f*4, sl, sc, nul, t` of `source` (a table or a subquery), computed by the server.
pub fn checksum_sql(source: &str, workload: &str) -> String {
    let s = schema(workload);
    let sum = |kinds: &[Kind], expr: &dyn Fn(&str) -> String| {
        let parts: Vec<String> =
            s.iter().filter(|(_, k, _)| kinds.contains(k)).map(|(n, _, _)| format!("sum({})", expr(n))).collect();
        if parts.is_empty() { "0".to_string() } else { format!("coalesce({}, 0)", parts.join(" + ")) }
    };
    // The last character's code point, decoded from its UTF-8 bytes (BMP only: up to 3 bytes).
    let last = |n: &str| {
        let c = format!("substringUTF8({n}, -1)");
        let b = |i: u32| format!("toUInt32(reinterpretAsUInt8(substring({c}, {i}, 1)))");
        format!(
            "multiIf(empty({n}), 0, length({c}) = 1, {}, length({c}) = 2, bitAnd({}, 31) * 64 + bitAnd({}, 63), \
             bitAnd({}, 15) * 4096 + bitAnd({}, 63) * 64 + bitAnd({}, 63))",
            b(1),
            b(1),
            b(2),
            b(1),
            b(2),
            b(3)
        )
    };
    let strs = [Kind::Str, Kind::NStr, Kind::LcStr];
    let nulls: Vec<String> =
        s.iter().filter(|(_, k, _)| *k == Kind::NStr).map(|(n, _, _)| format!("countIf(isNull({n}))")).collect();
    format!(
        "SELECT toUInt64(count()), toUInt64({u}), toUInt64(({f}) * 4), toUInt64({sl}), toUInt64({sc}), \
         toUInt64({nul}), toUInt64({t}) FROM ({source})",
        u = sum(&[Kind::U64], &|n| n.to_string()),
        f = sum(&[Kind::F64], &|n| n.to_string()),
        sl = sum(&strs, &|n| format!("lengthUTF8({n})")),
        sc = sum(&strs, &last),
        nul = if nulls.is_empty() { "0".to_string() } else { nulls.join(" + ") },
        t = sum(&[Kind::Dt], &|n| format!("toUInt32({n})")),
    )
}
