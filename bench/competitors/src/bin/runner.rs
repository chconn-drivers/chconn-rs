//! `runner [--runs=5] [--workload=a,b] [--clients=a,b] [--rows=N]`: runs every client × workload,
//! each run in its own process (`competitors`), round-robin: one warm-up round, then `--runs`
//! timed rounds. Every run's rows and checksum must match the server's checksum of the workload's
//! data, and after an insert the table's checksum must match too, or the runner stops.
//! Prints a Markdown table of medians.
//!
//! Server: CHCONN_BENCH_URL (native, `host:port`) and CHCONN_BENCH_HTTP_URL (`http://host:port`).
//! Clients run under `taskset -c $CHCONN_BENCH_CLIENT_CPUS` (default `2-3`; empty = unpinned).

#[allow(dead_code)]
#[path = "../workload.rs"]
mod workload;

use std::collections::BTreeMap;
use std::process::{Command, exit};

use clickhouse::Client;
use workload::{BLOCK_ROWS, WORKLOADS, checksum_sql, create_table_sql, full_rows, source_sql, table_of};

const CLIENTS: [&str; 7] = [
    "official",
    "official-default",
    "official-native",
    "clickhouse-arrow",
    "klickhouse",
    "chconn-columns",
    "chconn-rows",
];

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, PartialEq, Debug)]
struct Expected {
    rows: u64,
    checksum: String,
}

async fn server_checksum(ch: &Client, sql: &str) -> Res<Expected> {
    let (rows, u, f4, sl, sc, nul, t) = ch.query(sql).fetch_one::<(u64, u64, u64, u64, u64, u64, u64)>().await?;
    Ok(Expected { rows, checksum: format!("{u}:{f4}:{sl}:{sc}:{nul}:{t}") })
}

fn arg(name: &str) -> Option<String> {
    std::env::args().skip(1).find_map(|a| a.strip_prefix(&format!("--{name}=")).map(str::to_string))
}

fn list(name: &str, all: &[&str]) -> Vec<String> {
    match arg(name) {
        Some(v) => v.split(',').map(str::to_string).collect(),
        None => all.iter().map(|s| s.to_string()).collect(),
    }
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

struct Run {
    rows: u64,
    checksum: String,
    ms: f64,
    cpu: f64,
    rss: f64,
}

fn run_client(bin: &str, cpus: &str, client: &str, wl: &str, url: &str, rows: u64) -> Result<Run, String> {
    let mut cmd = if cpus.is_empty() {
        Command::new(bin)
    } else {
        let mut c = Command::new("taskset");
        c.args(["-c", cpus, bin]);
        c
    };
    let out = cmd.args([client, wl, url, &rows.to_string()]).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = err.trim().lines().rev().take(5).collect();
        return Err(format!("exit {}: {}", out.status, tail.into_iter().rev().collect::<Vec<_>>().join(" | ")));
    }
    let line = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value =
        serde_json::from_str(line.trim().lines().last().unwrap_or("")).map_err(|e| e.to_string())?;
    Ok(Run {
        rows: v["rows"].as_u64().unwrap(),
        checksum: v["checksum"].as_str().unwrap().to_string(),
        ms: v["ms"].as_f64().unwrap(),
        cpu: v["cpu_ms"].as_f64().unwrap(),
        rss: v["peak_rss_bytes"].as_f64().unwrap(),
    })
}

#[tokio::main]
async fn main() -> Res<()> {
    let url = std::env::var("CHCONN_BENCH_URL").map_err(|_| "set CHCONN_BENCH_URL (host:port)")?;
    let http = std::env::var("CHCONN_BENCH_HTTP_URL").map_err(|_| "set CHCONN_BENCH_HTTP_URL (http://host:port)")?;
    let cpus = std::env::var("CHCONN_BENCH_CLIENT_CPUS").unwrap_or_else(|_| "2-3".into());
    let runs: usize = arg("runs").map(|r| r.parse().unwrap()).unwrap_or(5);
    let workloads = list("workload", &WORKLOADS);
    let clients = list("clients", &CLIENTS);
    let exe = std::env::current_exe()?;
    let bin = exe.with_file_name("competitors").to_string_lossy().into_owned();
    let ch = Client::default().with_url(&http);
    let version: String = ch.query("SELECT version()").fetch_one().await?;

    let mut failures: Vec<(String, String, String)> = Vec::new();
    println!(
        "| Workload | Client | Median ms | Range ms | Median client CPU ms | Median peak RSS (MiB) | Rows | Checksum match | vs official |"
    );
    println!("| --- | --- | ---: | ---: | ---: | ---: | ---: | --- | ---: |");
    for wl in &workloads {
        let wl = wl.as_str();
        let rows: u64 = arg("rows").map(|r| r.parse().unwrap()).unwrap_or_else(|| full_rows(wl));
        let table = table_of(wl);
        if let Some(t) = table {
            ch.query(&format!("DROP TABLE IF EXISTS {t}")).execute().await?;
            ch.query(&create_table_sql(t, wl)).execute().await?;
            if wl.ends_with("select") {
                // A Memory table returns the blocks it was given. Fill it in blocks near the size
                // a MergeTree read gives: 65,536 rows for the narrow table, 8,192 (one granule)
                // for the 200-column one, which a MergeTree read cuts by bytes.
                let block = if wl == "wide-select" { 8_192 } else { BLOCK_ROWS };
                let fill = format!(
                    "INSERT INTO {t} {} SETTINGS max_block_size = {block}, \
                     max_insert_block_size = {block}, min_insert_block_size_rows = 0, \
                     min_insert_block_size_bytes = 0",
                    source_sql(wl, rows)
                );
                ch.query(&fill).execute().await?;
            }
        }
        let expected = server_checksum(&ch, &checksum_sql(&source_sql(wl, rows), wl)).await?;
        eprintln!("{wl}: expected {} rows, checksum {}", expected.rows, expected.checksum);

        let mut results: BTreeMap<&str, Vec<Run>> = BTreeMap::new();
        let mut errors: BTreeMap<&str, String> = BTreeMap::new();
        for round in 0..=runs {
            for client in &clients {
                let client = client.as_str();
                if errors.contains_key(client) {
                    continue;
                }
                if let (Some(t), true) = (table, wl.ends_with("insert")) {
                    ch.query(&format!("TRUNCATE TABLE {t}")).execute().await?;
                }
                let target = if client.starts_with("official") { &http } else { &url };
                let r = match run_client(&bin, &cpus, client, wl, target, rows) {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("{wl} {client}: FAILED: {e}");
                        errors.insert(client, e);
                        continue;
                    }
                };
                let mut problems = Vec::new();
                if r.rows != expected.rows || r.checksum != expected.checksum {
                    problems.push(format!("reported {} rows, checksum {}", r.rows, r.checksum));
                }
                if let (Some(t), true) = (table, wl.ends_with("insert")) {
                    let got = server_checksum(&ch, &checksum_sql(&format!("SELECT * FROM {t}"), wl)).await?;
                    if got != expected {
                        problems.push(format!("table holds {} rows, checksum {}", got.rows, got.checksum));
                    }
                }
                if !problems.is_empty() {
                    eprintln!(
                        "CHECKSUM MISMATCH: {client} {wl}: {}; expected {} rows, checksum {}",
                        problems.join("; "),
                        expected.rows,
                        expected.checksum
                    );
                    exit(1);
                }
                eprintln!(
                    "{wl} {client} {}: {:.1} ms, {:.1} MiB",
                    if round == 0 { "warm-up".to_string() } else { format!("run {round}") },
                    r.ms,
                    r.rss / 1048576.0
                );
                if round > 0 {
                    results.entry(client).or_default().push(r);
                }
            }
        }

        let med = |c: &str| results.get(c).map(|v| median(&mut v.iter().map(|r| r.ms).collect::<Vec<_>>()));
        let official = med("official");
        for client in &clients {
            let client = client.as_str();
            if let Some(e) = errors.get(client) {
                println!("| {wl} | {client} | failed (see below) | | | | | | |");
                failures.push((wl.to_string(), client.to_string(), e.clone()));
                continue;
            }
            let v = &results[client];
            let ms = med(client).unwrap();
            let lo = v.iter().map(|r| r.ms).fold(f64::INFINITY, f64::min);
            let hi = v.iter().map(|r| r.ms).fold(0.0, f64::max);
            let cpu = median(&mut v.iter().map(|r| r.cpu).collect::<Vec<_>>());
            let rss = median(&mut v.iter().map(|r| r.rss).collect::<Vec<_>>());
            let vs = official.map(|o| format!("{:.2}", o / ms)).unwrap_or_default();
            println!(
                "| {wl} | {client} | {ms:.0} | {lo:.0}–{hi:.0} | {cpu:.0} | {:.1} | {} | yes | {vs} |",
                rss / 1048576.0,
                v[0].rows
            );
        }
        if let Some(t) = table {
            ch.query(&format!("DROP TABLE IF EXISTS {t}")).execute().await?;
        }
    }
    println!();
    println!(
        "ClickHouse {version}; {runs} timed runs per cell after 1 warm-up; clients pinned with `taskset -c {cpus}`."
    );
    for (wl, client, e) in &failures {
        println!("- {wl} / {client} failed: {e}");
    }
    Ok(())
}
