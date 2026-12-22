//! `competitors <client> <workload> <url> [rows]`: one timed run of one client, printed as one JSON
//! line `{client, workload, rows, checksum, ms, cpu_ms, peak_rss_bytes}`. Each run is its own process, so
//! its peak RSS is its own.

#[allow(dead_code)]
mod workload;

use std::error::Error;
use std::time::Instant;

use workload::{BASE, BLOCK_ROWS, Sum, full_rows, select_sql, table_of, text, text_into};

type Res<T> = Result<T, Box<dyn Error + Send + Sync>>;

pub const CLIENTS: [&str; 7] = [
    "official",
    "official-default",
    "official-native",
    "clickhouse-arrow",
    "klickhouse",
    "chconn-columns",
    "chconn-rows",
];

include!(concat!(env!("OUT_DIR"), "/wide.rs"));

#[tokio::main]
async fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 || !CLIENTS.contains(&args[1].as_str()) || !workload::WORKLOADS.contains(&args[2].as_str()) {
        return Err(format!(
            "usage: competitors <{}> <{}> <url> [rows]",
            CLIENTS.join("|"),
            workload::WORKLOADS.join("|")
        )
        .into());
    }
    let (client, wl, url) = (args[1].as_str(), args[2].as_str(), args[3].as_str());
    let rows = match args.get(4) {
        Some(r) => r.parse()?,
        None => full_rows(wl),
    };

    // Timed from before the client is created to the last row read / insert acknowledged.
    // Closing the client is not timed: each `run` returns its client for dropping afterwards.
    let mut sum = Sum::default();
    let cpu_start = cpu_ms();
    let start = Instant::now();
    let keep: Box<dyn std::any::Any> = match client {
        "official" => Box::new(official::run(url, wl, rows, false, &mut sum).await?),
        "official-default" => Box::new(official::run(url, wl, rows, true, &mut sum).await?),
        "official-native" => Box::new(official_native::run(url, wl, rows, &mut sum).await?),
        "chconn-columns" => Box::new(chconn_columns::run(url, wl, rows, &mut sum).await?),
        "chconn-rows" => Box::new(chconn_rows::run(url, wl, rows, &mut sum).await?),
        "clickhouse-arrow" => Box::new(arrow_client::run(url, wl, rows, &mut sum).await?),
        "klickhouse" => Box::new(klick::run(url, wl, rows, &mut sum).await?),
        _ => unreachable!(),
    };
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    let cpu = cpu_ms() - cpu_start;
    drop(keep);

    println!(
        "{{\"client\":\"{client}\",\"workload\":\"{wl}\",\"rows\":{},\"checksum\":\"{}\",\"ms\":{ms:.3},\"cpu_ms\":{cpu:.3},\"peak_rss_bytes\":{}}}",
        sum.rows,
        sum.checksum(),
        peak_rss_bytes()
    );
    Ok(())
}

fn rusage() -> libc::rusage {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    ru
}

fn peak_rss_bytes() -> u64 {
    rusage().ru_maxrss as u64 * 1024
}

/// The process's CPU time so far, user plus system, in ms: the client's own work, apart from
/// the time it waits on the server.
fn cpu_ms() -> f64 {
    let ru = rusage();
    let tv = |t: libc::timeval| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// `clickhouse` (official, HTTP): `fetch::<Row>()` with borrowed strings; `insert::<Row>()`.
/// `validation` false is RowBinary (`with_validation(false)`), true the default
/// RowBinaryWithNamesAndTypes with schema validation.
mod official {
    use super::*;
    use clickhouse::{Client, Row};
    use serde::{Deserialize, Serialize};

    #[derive(Row, Deserialize)]
    struct NarrowRef<'a> {
        id: u64,
        s: &'a str,
        f: f64,
        t: u32,
    }

    #[derive(Row, Serialize)]
    struct Narrow<'a> {
        id: u64,
        s: &'a str,
        f: f64,
        t: u32,
    }

    pub async fn run(url: &str, wl: &str, rows: u64, validation: bool, sum: &mut Sum) -> Res<Client> {
        let client = Client::default().with_url(url).with_validation(validation);
        match wl {
            "select" => {
                let mut cur = client.query(&select_sql(wl)).fetch::<NarrowRef<'_>>()?;
                while let Some(r) = cur.next().await? {
                    sum.u += r.id;
                    sum.str(r.s);
                    sum.f += r.f;
                    sum.t += r.t as u64;
                    sum.rows += 1;
                }
            }
            "wide-select" => {
                let mut cur = client.query(&select_sql(wl)).fetch::<OfficialWideRef<'_>>()?;
                while let Some(r) = cur.next().await? {
                    r.fold(sum);
                }
            }
            "insert" => {
                let mut ins = client.insert::<Narrow<'_>>(table_of(wl).unwrap()).await?;
                let mut s = String::new();
                for i in 0..rows {
                    text_into(&mut s, i);
                    let row = Narrow { id: i, s: &s, f: i as f64 / 4.0, t: (BASE + i) as u32 };
                    sum.u += row.id;
                    sum.str(row.s);
                    sum.f += row.f;
                    sum.t += row.t as u64;
                    sum.rows += 1;
                    ins.write(&row).await?;
                }
                ins.end().await?;
            }
            "wide-insert" => {
                let mut ins = client.insert::<OfficialWide>(table_of(wl).unwrap()).await?;
                let mut row = OfficialWide::default();
                for i in 0..rows {
                    row.fill(i, sum);
                    ins.write(&row).await?;
                }
                ins.end().await?;
            }
            _ => unreachable!(),
        }
        Ok(client)
    }
}

/// `klickhouse` (native TCP): `query::<Row>()` row stream; `insert_native()` with a stream of
/// 65,536-row `Vec<Row>` blocks built lazily as the client sends them.
mod klick {
    use super::*;
    use futures_util::StreamExt;
    use klickhouse::{Client, ClientOptions, DateTime, Row, Tz};
    use std::sync::{Arc, Mutex};

    #[derive(Row)]
    struct Narrow {
        id: u64,
        s: String,
        f: f64,
        t: DateTime,
    }

    impl Narrow {
        fn make(i: u64) -> Self {
            Narrow { id: i, s: text(i), f: i as f64 / 4.0, t: DateTime(Tz::UTC, (BASE + i) as u32) }
        }

        fn fold(&self, sum: &mut Sum) {
            sum.u += self.id;
            sum.str(&self.s);
            sum.f += self.f;
            sum.t += self.t.1 as u64;
            sum.rows += 1;
        }
    }

    /// Streams `rows` rows in blocks of BLOCK_ROWS, made by `make` and folded into `sum`.
    async fn insert<T: Row + Send + Sync + 'static>(
        client: &Client,
        sql: String,
        rows: u64,
        sum: &mut Sum,
        make: fn(u64) -> T,
        fold: fn(&T, &mut Sum),
    ) -> Res<()> {
        let shared = Arc::new(Mutex::new(Sum::default()));
        let acc = shared.clone();
        let blocks = futures_util::stream::iter((0..rows).step_by(BLOCK_ROWS)).map(move |from| {
            let to = (from + BLOCK_ROWS as u64).min(rows);
            let mut local = Sum::default();
            let block: Vec<T> = (from..to)
                .map(|i| {
                    let r = make(i);
                    fold(&r, &mut local);
                    r
                })
                .collect();
            let mut a = acc.lock().unwrap();
            a.rows += local.rows;
            a.u += local.u;
            a.f += local.f;
            a.sl += local.sl;
            a.sc += local.sc;
            a.nul += local.nul;
            a.t += local.t;
            block
        });
        client.insert_native(sql.as_str(), blocks).await?;
        *sum = std::mem::take(&mut *shared.lock().unwrap());
        Ok(())
    }

    pub async fn run(url: &str, wl: &str, rows: u64, sum: &mut Sum) -> Res<Client> {
        let client = Client::connect(url, ClientOptions::default()).await?;
        match wl {
            "select" => {
                let sql = select_sql(wl);
                let mut st = client.query::<Narrow, _>(sql.as_str()).await?;
                while let Some(r) = st.next().await {
                    r?.fold(sum);
                }
            }
            "wide-select" => {
                let sql = select_sql(wl);
                let mut st = client.query::<KlickWide, _>(sql.as_str()).await?;
                while let Some(r) = st.next().await {
                    r?.fold(sum);
                }
            }
            "insert" => {
                let sql = format!("INSERT INTO {} FORMAT native", table_of(wl).unwrap());
                insert(&client, sql, rows, sum, Narrow::make, Narrow::fold).await?;
            }
            "wide-insert" => {
                let sql = format!("INSERT INTO {} FORMAT native", table_of(wl).unwrap());
                insert(&client, sql, rows, sum, KlickWide::make, KlickWide::fold).await?;
            }
            _ => unreachable!(),
        }
        Ok(client)
    }
}

/// `clickhouse-arrow` (native TCP, `ArrowFormat`): `query()` streams `RecordBatch`es; inserts
/// build 65,536-row `RecordBatch`es and send them with one `insert_many()`.
mod arrow_client {
    use super::*;
    use arrow::array::{
        Array, ArrayRef, AsArray, Float64Builder, StringBuilder, StringDictionaryBuilder, TimestampSecondBuilder,
        UInt64Builder,
    };
    use arrow::datatypes::{
        DataType, Field, Float64Type, Int32Type, Schema, TimeUnit, TimestampSecondType, UInt32Type, UInt64Type,
    };
    use arrow::record_batch::RecordBatch;
    use clickhouse_arrow::{ArrowFormat, Client, ClientBuilder, CompressionMethod};
    use futures_util::StreamExt;
    use std::sync::Arc;
    use workload::{Kind, schema};

    fn str_at(arr: &dyn Array, i: usize) -> Option<&str> {
        if arr.is_null(i) {
            return None;
        }
        let b = match arr.data_type() {
            DataType::Binary => arr.as_binary::<i32>().value(i),
            DataType::LargeBinary => arr.as_binary::<i64>().value(i),
            DataType::Utf8 => return Some(arr.as_string::<i32>().value(i)),
            DataType::LargeUtf8 => return Some(arr.as_string::<i64>().value(i)),
            t => panic!("unexpected string array type {t}"),
        };
        Some(std::str::from_utf8(b).expect("valid UTF-8"))
    }

    fn fold_column(arr: &dyn Array, kind: Kind, sum: &mut Sum) {
        match kind {
            Kind::U64 => sum.u += arr.as_primitive::<UInt64Type>().values().iter().sum::<u64>(),
            Kind::F64 => {
                for v in arr.as_primitive::<Float64Type>().values().iter() {
                    sum.f += v;
                }
            }
            Kind::Dt => match arr.data_type() {
                DataType::Timestamp(TimeUnit::Second, _) => {
                    for v in arr.as_primitive::<TimestampSecondType>().values().iter() {
                        sum.t += *v as u64;
                    }
                }
                DataType::UInt32 => {
                    for v in arr.as_primitive::<UInt32Type>().values().iter() {
                        sum.t += *v as u64;
                    }
                }
                t => panic!("unexpected DateTime array type {t}"),
            },
            Kind::Str | Kind::NStr | Kind::LcStr => {
                if let DataType::Dictionary(_, _) = arr.data_type() {
                    let d = arr.as_any_dictionary();
                    let keys = d.normalized_keys();
                    let values = d.values();
                    for (i, &key) in keys.iter().enumerate() {
                        sum.nstr(if d.keys().is_null(i) { None } else { str_at(values.as_ref(), key) });
                    }
                } else {
                    for i in 0..arr.len() {
                        sum.nstr(str_at(arr, i));
                    }
                }
            }
        }
    }

    enum Builder {
        U(UInt64Builder),
        F(Float64Builder),
        S(StringBuilder),
        D(StringDictionaryBuilder<Int32Type>),
        T(TimestampSecondBuilder),
    }

    impl Builder {
        fn new(kind: Kind) -> Self {
            match kind {
                Kind::U64 => Self::U(UInt64Builder::with_capacity(BLOCK_ROWS)),
                Kind::F64 => Self::F(Float64Builder::with_capacity(BLOCK_ROWS)),
                Kind::Str | Kind::NStr => Self::S(StringBuilder::with_capacity(BLOCK_ROWS, BLOCK_ROWS * 8)),
                Kind::LcStr => Self::D(StringDictionaryBuilder::new()),
                Kind::Dt => Self::T(TimestampSecondBuilder::with_capacity(BLOCK_ROWS).with_timezone("UTC")),
            }
        }

        fn finish(&mut self) -> ArrayRef {
            match self {
                Self::U(b) => Arc::new(b.finish()),
                Self::F(b) => Arc::new(b.finish()),
                Self::S(b) => Arc::new(b.finish()),
                Self::D(b) => Arc::new(b.finish()),
                Self::T(b) => Arc::new(b.finish()),
            }
        }
    }

    fn data_type(kind: Kind) -> (DataType, bool) {
        match kind {
            Kind::U64 => (DataType::UInt64, false),
            Kind::F64 => (DataType::Float64, false),
            Kind::Str => (DataType::Utf8, false),
            Kind::NStr => (DataType::Utf8, true),
            Kind::LcStr => (DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)), false),
            Kind::Dt => (DataType::Timestamp(TimeUnit::Second, Some("UTC".into())), false),
        }
    }

    /// The workload's rows as RecordBatches of BLOCK_ROWS, folded into `sum` as they are built.
    fn batches(wl: &str, rows: u64, sum: &mut Sum) -> Res<Vec<RecordBatch>> {
        let cols = schema(wl);
        let wide = wl.starts_with("wide");
        let arrow_schema = Arc::new(Schema::new(
            cols.iter()
                .map(|(n, k, _)| {
                    let (t, nullable) = data_type(*k);
                    Field::new(n, t, nullable)
                })
                .collect::<Vec<_>>(),
        ));
        let mut builders: Vec<Builder> = cols.iter().map(|(_, k, _)| Builder::new(*k)).collect();
        let mut out = Vec::new();
        let mut s = String::new();
        for i in 0..rows {
            for (k, b) in builders.iter_mut().enumerate() {
                let v = if wide { i + k as u64 } else { i };
                match b {
                    Builder::U(b) => {
                        sum.u += v;
                        b.append_value(v);
                    }
                    Builder::F(b) => {
                        let f = v as f64 / 4.0;
                        sum.f += f;
                        b.append_value(f);
                    }
                    Builder::S(b) => {
                        if cols[k].1 == Kind::NStr && v % 10 == 0 {
                            sum.nul += 1;
                            b.append_null();
                        } else {
                            text_into(&mut s, v);
                            sum.str(&s);
                            b.append_value(&s);
                        }
                    }
                    Builder::D(b) => {
                        text_into(&mut s, v % 100);
                        sum.str(&s);
                        b.append_value(&s);
                    }
                    Builder::T(b) => {
                        let t = BASE + v;
                        sum.t += t;
                        b.append_value(t as i64);
                    }
                }
            }
            sum.rows += 1;
            if sum.rows % BLOCK_ROWS as u64 == 0 || sum.rows == rows {
                let arrays = builders.iter_mut().map(Builder::finish).collect();
                out.push(RecordBatch::try_new(arrow_schema.clone(), arrays)?);
            }
        }
        Ok(out)
    }

    pub async fn run(url: &str, wl: &str, rows: u64, sum: &mut Sum) -> Res<Client<ArrowFormat>> {
        let client = ClientBuilder::new()
            .with_endpoint(url)
            .with_username("default")
            .with_compression(CompressionMethod::None)
            .build::<ArrowFormat>()
            .await?;
        match wl {
            "select" | "wide-select" => {
                let kinds: Vec<Kind> = schema(wl).iter().map(|c| c.1).collect();
                let mut st = client.query(select_sql(wl), None).await?;
                while let Some(batch) = st.next().await {
                    let batch = batch?;
                    for (k, col) in batch.columns().iter().enumerate() {
                        fold_column(col.as_ref(), kinds[k], sum);
                    }
                    sum.rows += batch.num_rows() as u64;
                }
            }
            _ => {
                let data = batches(wl, rows, sum)?;
                let sql = format!("INSERT INTO {} FORMAT Native", table_of(wl).unwrap());
                let mut st = client.insert_many(sql, data, None).await?;
                while let Some(r) = st.next().await {
                    r?;
                }
            }
        }
        Ok(client)
    }
}

/// `clickhouse` (official, HTTP) Native format: `fetch_native()` yields a `Block` per server block,
/// whose columns are read with `Column::iter::<T>()`; `insert_native()` sends 65,536-row blocks
/// built with `BlockBuilder`. The crate has no `DateTime` decoder or encoder, so the DateTime
/// column is selected as `toUInt32(t)` and sent as `UInt32` (the server converts on insert).
mod official_native {
    use super::*;
    use clickhouse::Client;
    use clickhouse::native::builder::BlockBuilder;
    use workload::{Kind, schema};

    pub async fn run(url: &str, wl: &str, rows: u64, sum: &mut Sum) -> Res<Client> {
        let client = Client::default().with_url(url);
        let cols = schema(wl);
        match wl {
            "select" | "wide-select" => {
                let sql = if wl == "select" {
                    format!("SELECT id, s, f, toUInt32(t) AS t FROM ({})", select_sql(wl))
                } else {
                    select_sql(wl)
                };
                let mut cur = client.query(&sql).fetch_native()?;
                while let Some(block) = cur.next().await? {
                    for (k, col) in block.columns().iter().enumerate() {
                        match cols[k].1 {
                            Kind::U64 => {
                                for v in col.iter::<u64>()? {
                                    sum.u += v?;
                                }
                            }
                            Kind::F64 => {
                                for v in col.iter::<f64>()? {
                                    sum.f += v?;
                                }
                            }
                            Kind::Dt => {
                                for v in col.iter::<u32>()? {
                                    sum.t += v? as u64;
                                }
                            }
                            Kind::Str | Kind::LcStr => {
                                for v in col.iter::<&str>()? {
                                    sum.str(v?);
                                }
                            }
                            Kind::NStr => {
                                for v in col.iter::<Option<&str>>()? {
                                    sum.nstr(v?);
                                }
                            }
                        }
                    }
                    sum.rows += block.num_rows() as u64;
                }
            }
            _ => {
                let mut ins = client.insert_native(table_of(wl).unwrap());
                let wide = wl.starts_with("wide");
                let mut s = String::new();
                for from in (0..rows).step_by(BLOCK_ROWS) {
                    let to = (from + BLOCK_ROWS as u64).min(rows);
                    let mut b = BlockBuilder::new();
                    for (k, (name, kind, _)) in cols.iter().enumerate() {
                        let off = if wide { k as u64 } else { 0 };
                        match kind {
                            Kind::U64 => {
                                let mut c = b.upsert_column::<u64>(name.as_str())?;
                                c.add_all((from..to).map(|i| i + off))?;
                                sum.u += (from..to).map(|i| i + off).sum::<u64>();
                            }
                            Kind::F64 => {
                                let mut c = b.upsert_column::<f64>(name.as_str())?;
                                c.add_all((from..to).map(|i| (i + off) as f64 / 4.0))?;
                                for i in from..to {
                                    sum.f += (i + off) as f64 / 4.0;
                                }
                            }
                            Kind::Dt => {
                                let mut c = b.upsert_column::<u32>(name.as_str())?;
                                c.add_all((from..to).map(|i| (BASE + i) as u32))?;
                                sum.t += (from..to).map(|i| BASE + i).sum::<u64>();
                            }
                            Kind::Str | Kind::LcStr => {
                                let mut c = b.upsert_column::<String>(name.as_str())?;
                                for i in from..to {
                                    let v = if *kind == Kind::LcStr { (i + off) % 100 } else { i + off };
                                    text_into(&mut s, v);
                                    sum.str(&s);
                                    c.add(s.clone())?;
                                }
                            }
                            Kind::NStr => {
                                let mut c = b.upsert_column::<Option<String>>(name.as_str())?;
                                for i in from..to {
                                    let v = i + off;
                                    if v % 10 == 0 {
                                        sum.nul += 1;
                                        c.add(None)?;
                                    } else {
                                        text_into(&mut s, v);
                                        sum.str(&s);
                                        c.add(Some(s.clone()))?;
                                    }
                                }
                            }
                        }
                    }
                    sum.rows += to - from;
                    ins.write(&b.build()?).await?;
                }
                ins.end().await?;
            }
        }
        Ok(client)
    }
}

/// `chconn` (native TCP, columnar): `select()` into typed columns (a tuple for the narrow table,
/// `Vec<AnyColumn>` for the wide one), reading each block's columns in bulk; `insert()` fills
/// reused columns with 65,536 rows (`clear()` between blocks) and `write`s each block.
mod chconn_columns {
    use super::*;
    use chconn::codec::column::{AnyColumn, Column, ColumnSet, LowCardinality, Nullable, Num, Str};
    use chconn::{Config, Conn};
    use workload::{Kind, schema};

    fn fold_str(c: &Str, sum: &mut Sum) -> Res<()> {
        for i in 0..c.len() {
            sum.str(c.get_str(i)?);
        }
        Ok(())
    }

    fn fold_nums(c: &Num<f64>, sum: &mut Sum) {
        for v in c.values() {
            sum.f += v;
        }
    }

    fn fold_any(c: &AnyColumn, sum: &mut Sum) -> Res<()> {
        match c {
            AnyColumn::U64(c) => sum.u += c.values().iter().sum::<u64>(),
            AnyColumn::F64(c) => fold_nums(c, sum),
            AnyColumn::U32(c) => sum.t += c.values().iter().map(|&v| v as u64).sum::<u64>(),
            AnyColumn::Str(c) => fold_str(c, sum)?,
            AnyColumn::Nullable(c) => {
                let AnyColumn::Str(inner) = c.inner() else {
                    return Err("unexpected Nullable inner".into());
                };
                for i in 0..inner.len() {
                    sum.nstr(if c.is_null(i) { None } else { Some(inner.get_str(i)?) });
                }
            }
            AnyColumn::LowCardinality(c) => {
                let AnyColumn::Str(dict) = c.dict() else {
                    return Err("unexpected LowCardinality dict".into());
                };
                for &k in c.keys() {
                    sum.str(dict.get_str(k as usize)?);
                }
            }
            _ => return Err("unexpected column type".into()),
        }
        Ok(())
    }

    fn any_column(kind: Kind) -> AnyColumn {
        match kind {
            Kind::U64 => AnyColumn::U64(Num::new()),
            Kind::F64 => AnyColumn::F64(Num::new()),
            Kind::Dt => AnyColumn::U32(Num::new()),
            Kind::Str => AnyColumn::Str(Str::new()),
            Kind::NStr => AnyColumn::Nullable(Box::new(Nullable::new(AnyColumn::Str(Str::new())))),
            Kind::LcStr => AnyColumn::LowCardinality(Box::new(LowCardinality::new(AnyColumn::Str(Str::new())))),
        }
    }

    /// The typed columns of one inserted block, in schema order.
    struct Wide {
        u: Vec<Num<u64>>,
        f: Vec<Num<f64>>,
        s: Vec<Str>,
        n: Vec<Nullable<Str>>,
        l: Vec<LowCardinality<Str>>,
    }

    pub async fn run(url: &str, wl: &str, rows: u64, sum: &mut Sum) -> Res<Conn> {
        let cfg = Config::from_url(&format!("clickhouse://default@{url}/default"))?;
        let mut conn = Conn::connect(&cfg).await?;
        let kinds: Vec<Kind> = schema(wl).iter().map(|c| c.1).collect();
        match wl {
            "select" => {
                let (mut id, mut s, mut f, mut t) =
                    (Num::<u64>::new(), Str::new(), Num::<f64>::new(), Num::<u32>::new());
                let mut sel = conn.query(&select_sql(wl)).select((&mut id, &mut s, &mut f, &mut t)).await?;
                while sel.next().await? {
                    let (id, s, f, t) = sel.columns();
                    sum.u += id.values().iter().sum::<u64>();
                    fold_str(s, sum)?;
                    fold_nums(f, sum);
                    sum.t += t.values().iter().map(|&v| v as u64).sum::<u64>();
                    sum.rows += id.len() as u64;
                }
            }
            "wide-select" => {
                let cols: Vec<AnyColumn> = kinds.iter().map(|&k| any_column(k)).collect();
                let mut sel = conn.query(&select_sql(wl)).select(cols).await?;
                while sel.next().await? {
                    let cols = sel.columns();
                    for c in cols {
                        fold_any(c, sum)?;
                    }
                    sum.rows += cols[0].len() as u64;
                }
            }
            "insert" => {
                let mut ins = conn.query(&format!("INSERT INTO {} VALUES", table_of(wl).unwrap())).insert().await?;
                let (mut id, mut s, mut f, mut t) =
                    (Num::<u64>::new(), Str::new(), Num::<f64>::new(), Num::<u32>::new());
                let mut buf = String::new();
                for from in (0..rows).step_by(BLOCK_ROWS) {
                    let to = (from + BLOCK_ROWS as u64).min(rows);
                    id.clear();
                    s.clear();
                    f.clear();
                    t.clear();
                    for i in from..to {
                        text_into(&mut buf, i);
                        sum.u += i;
                        sum.str(&buf);
                        sum.f += i as f64 / 4.0;
                        sum.t += BASE + i;
                        sum.rows += 1;
                        id.push(i);
                        s.push_str(&buf);
                        f.push(i as f64 / 4.0);
                        t.push((BASE + i) as u32);
                    }
                    ins.write(&(&mut id, &mut s, &mut f, &mut t) as &dyn ColumnSet).await?;
                }
                ins.finish().await?;
            }
            "wide-insert" => {
                let mut ins = conn.query(&format!("INSERT INTO {} VALUES", table_of(wl).unwrap())).insert().await?;
                let count = |k: Kind| kinds.iter().filter(|&&x| x == k).count();
                let mut w = Wide {
                    u: (0..count(Kind::U64)).map(|_| Num::new()).collect(),
                    f: (0..count(Kind::F64)).map(|_| Num::new()).collect(),
                    s: (0..count(Kind::Str)).map(|_| Str::new()).collect(),
                    n: (0..count(Kind::NStr)).map(|_| Nullable::new(Str::new())).collect(),
                    l: (0..count(Kind::LcStr)).map(|_| LowCardinality::new(Str::new())).collect(),
                };
                let mut buf = String::new();
                for from in (0..rows).step_by(BLOCK_ROWS) {
                    let to = (from + BLOCK_ROWS as u64).min(rows);
                    let (mut iu, mut i_f, mut is, mut inn, mut il) = (0, 0, 0, 0, 0);
                    for (k, kind) in kinds.iter().enumerate() {
                        let k = k as u64;
                        match kind {
                            Kind::U64 => {
                                let c = &mut w.u[iu];
                                iu += 1;
                                c.clear();
                                for i in from..to {
                                    sum.u += i + k;
                                    c.push(i + k);
                                }
                            }
                            Kind::F64 => {
                                let c = &mut w.f[i_f];
                                i_f += 1;
                                c.clear();
                                for i in from..to {
                                    let v = (i + k) as f64 / 4.0;
                                    sum.f += v;
                                    c.push(v);
                                }
                            }
                            Kind::Str => {
                                let c = &mut w.s[is];
                                is += 1;
                                c.clear();
                                for i in from..to {
                                    text_into(&mut buf, i + k);
                                    sum.str(&buf);
                                    c.push_str(&buf);
                                }
                            }
                            Kind::NStr => {
                                let c = &mut w.n[inn];
                                inn += 1;
                                c.clear();
                                for i in from..to {
                                    if (i + k) % 10 == 0 {
                                        sum.nul += 1;
                                        c.push_null();
                                    } else {
                                        text_into(&mut buf, i + k);
                                        sum.str(&buf);
                                        c.push_with(|inner| inner.push_str(&buf));
                                    }
                                }
                            }
                            Kind::LcStr => {
                                let c = &mut w.l[il];
                                il += 1;
                                c.clear();
                                for i in from..to {
                                    text_into(&mut buf, (i + k) % 100);
                                    sum.str(&buf);
                                    c.push(buf.as_bytes());
                                }
                            }
                            Kind::Dt => unreachable!(),
                        }
                    }
                    sum.rows += to - from;
                    let (mut u, mut f, mut s, mut n, mut l) =
                        (w.u.iter_mut(), w.f.iter_mut(), w.s.iter_mut(), w.n.iter_mut(), w.l.iter_mut());
                    let block: Vec<&mut dyn Column> = kinds
                        .iter()
                        .map(|k| match k {
                            Kind::U64 => u.next().unwrap() as &mut dyn Column,
                            Kind::F64 => f.next().unwrap(),
                            Kind::Str => s.next().unwrap(),
                            Kind::NStr => n.next().unwrap(),
                            Kind::LcStr => l.next().unwrap(),
                            Kind::Dt => unreachable!(),
                        })
                        .collect();
                    ins.write(&block).await?;
                }
                ins.finish().await?;
            }
            _ => unreachable!(),
        }
        Ok(conn)
    }
}

/// `chconn` (native TCP, rows): select: `fetch::<Row>()` into a struct with borrowed `&str`
/// fields; insert: `insert_rows::<Row>()`, `write` per row, `end`. Shipped defaults (65,536 rows
/// or 16 MiB per block), folded per row exactly as `official` does.
mod chconn_rows {
    use super::*;
    use chconn::{Config, Conn};

    #[derive(chconn::Row, serde::Deserialize)]
    struct NarrowRef<'a> {
        id: u64,
        s: &'a str,
        f: f64,
        t: u32,
    }

    #[derive(chconn::Row, serde::Serialize)]
    struct Narrow {
        id: u64,
        s: String,
        f: f64,
        t: u32,
    }

    pub async fn run(url: &str, wl: &str, rows: u64, sum: &mut Sum) -> Res<Conn> {
        let cfg = Config::from_url(&format!("clickhouse://default@{url}/default"))?;
        let mut conn = Conn::connect(&cfg).await?;
        match wl {
            "select" => {
                let mut cur = conn.query(&select_sql(wl)).fetch::<NarrowRef<'_>>().await?;
                while let Some(r) = cur.next().await? {
                    sum.u += r.id;
                    sum.str(r.s);
                    sum.f += r.f;
                    sum.t += r.t as u64;
                    sum.rows += 1;
                }
            }
            "wide-select" => {
                let mut cur = conn.query(&select_sql(wl)).fetch::<ChconnWideRef<'_>>().await?;
                while let Some(r) = cur.next().await? {
                    r.fold(sum);
                }
            }
            "insert" => {
                let mut ins =
                    conn.query(&format!("INSERT INTO {}", table_of(wl).unwrap())).insert_rows::<Narrow>().await?;
                let mut row = Narrow { id: 0, s: String::new(), f: 0.0, t: 0 };
                for i in 0..rows {
                    text_into(&mut row.s, i);
                    row.id = i;
                    row.f = i as f64 / 4.0;
                    row.t = (BASE + i) as u32;
                    sum.u += row.id;
                    sum.str(&row.s);
                    sum.f += row.f;
                    sum.t += row.t as u64;
                    sum.rows += 1;
                    ins.write(&row).await?;
                }
                ins.end().await?;
            }
            "wide-insert" => {
                let mut ins =
                    conn.query(&format!("INSERT INTO {}", table_of(wl).unwrap())).insert_rows::<ChconnWide>().await?;
                let mut row = ChconnWide::default();
                for i in 0..rows {
                    row.fill(i, sum);
                    ins.write(&row).await?;
                }
                ins.end().await?;
            }
            _ => unreachable!(),
        }
        Ok(conn)
    }
}
