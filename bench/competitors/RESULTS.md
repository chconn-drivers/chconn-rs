# Rust ClickHouse clients: benchmark results

How chconn compares with the other Rust ClickHouse clients. Run with `./run.sh` (see the end of this
file).

## Setup

- Rust 1.100, release build with `lto = "fat"`, `codegen-units = 1`; tokio 1.54.2 multi-thread runtime
- ClickHouse 26.8.47.5 (`clickhouse/clickhouse-server:26.8`) in Docker, `--cpus=4 --memory=4g`
  and a cpuset apart from the clients', on the same machine over loopback
- Each client run is its own process, pinned to its own cores, apart from the server's
- 1 warm-up round, then 5 timed rounds; clients run round-robin within each round
- No compression anywhere
- Every table is `ENGINE = Memory`, so the server does no compression, sorting or disk writes. The
  select tables are filled once before the timed runs, in 65,536-row blocks for the 4-column table
  and 8,192-row blocks for the 200-column one, near what a MergeTree read gives
- The machine was not idle during the run, so treat small gaps as noise

## Results

| Workload | Client | Median ms | Range ms | Median client CPU ms | Median peak RSS (MiB) | Rows | Checksum match | vs official |
| --- | --- | ---: | ---: | ---: | ---: | ---: | --- | ---: |
| select | official | 105 | 104–105 | 128 | 10.3 | 5000000 | yes | 1.00 |
| select | official-default | 160 | 159–164 | 185 | 10.3 | 5000000 | yes | 0.65 |
| select | official-native | 274 | 268–281 | 303 | 13.5 | 5000000 | yes | 0.38 |
| select | clickhouse-arrow | 243 | 241–245 | 372 | 14.6 | 5000000 | yes | 0.43 |
| select | klickhouse | 763 | 751–786 | 1482 | 88.1 | 5000000 | yes | 0.14 |
| select | chconn-columns | 78 | 75–86 | 78 | 14.8 | 5000000 | yes | 1.35 |
| select | chconn-rows | 90 | 87–97 | 90 | 14.1 | 5000000 | yes | 1.17 |
| insert | official | 262 | 247–264 | 174 | 10.1 | 5000000 | yes | 1.00 |
| insert | official-default | 270 | 262–293 | 222 | 10.6 | 5000000 | yes | 0.97 |
| insert | official-native | 319 | 315–331 | 332 | 12.2 | 5000000 | yes | 0.82 |
| insert | clickhouse-arrow | 396 | 391–468 | 396 | 179.9 | 5000000 | yes | 0.66 |
| insert | klickhouse | 1972 | 1955–2077 | 1972 | 32.0 | 5000000 | yes | 0.13 |
| insert | chconn-columns | 157 | 153–158 | 156 | 12.6 | 5000000 | yes | 1.67 |
| insert | chconn-rows | 258 | 257–261 | 257 | 12.5 | 5000000 | yes | 1.01 |
| wide-select | official | 292 | 286–295 | 283 | 9.3 | 100000 | yes | 1.00 |
| wide-select | official-default | 450 | 445–467 | 444 | 10.0 | 100000 | yes | 0.65 |
| wide-select | official-native | 560 | 546–576 | 599 | 37.4 | 100000 | yes | 0.52 |
| wide-select | clickhouse-arrow | 410 | 405–416 | 647 | 37.5 | 100000 | yes | 0.71 |
| wide-select | klickhouse | 2208 | 2182–2214 | 3552 | 683.8 | 100000 | yes | 0.13 |
| wide-select | chconn-columns | 120 | 116–137 | 114 | 32.2 | 100000 | yes | 2.43 |
| wide-select | chconn-rows | 252 | 247–259 | 247 | 30.8 | 100000 | yes | 1.16 |
| wide-insert | official | 740 | 722–782 | 401 | 10.1 | 100000 | yes | 1.00 |
| wide-insert | official-default | 706 | 695–754 | 509 | 10.5 | 100000 | yes | 1.05 |
| wide-insert | official-native | 646 | 642–653 | 657 | 142.6 | 100000 | yes | 1.15 |
| wide-insert | clickhouse-arrow | 671 | 663–674 | 663 | 174.9 | 100000 | yes | 1.10 |
| wide-insert | klickhouse | 3678 | 3642–3696 | 3673 | 1064.7 | 100000 | yes | 0.20 |
| wide-insert | chconn-columns | 388 | 377–398 | 333 | 132.9 | 100000 | yes | 1.91 |
| wide-insert | chconn-rows | 606 | 593–609 | 563 | 41.6 | 100000 | yes | 1.22 |

"vs official" is the `official` median divided by the client's median; above 1 is faster.
"Checksum match" means every run, warm-up included, matched the server's checksum of the data. For
inserts, the table's checksum after the insert matched too. A client that decodes on several threads
can use more CPU than wall time.

Expected checksums (`u:f*4:sl:sc:nul:t`): select/insert `12499997500000:12499997500000:34388890:353500000:0:5012499997500000`;
wide-select/wide-insert `200388000000:200392000000:45984810:829200000:400000:0`.

The HTTP clients' insert times include the server parsing RowBinary; the native ones send blocks the
server stores as they are.

## Clients

| Client | Crate | API path | Settings and notes |
| --- | --- | --- | --- |
| `official` | `clickhouse` 0.15.3 (HTTP) | select: `query().fetch::<Row>()` with borrowed `&str` fields; insert: `insert::<Row>()`, `write`, `end` (one streamed request; the client does not take a block size) | `with_validation(false)` (plain RowBinary); `lz4` feature off, so no compression |
| `official-default` | `clickhouse` 0.15.3 (HTTP) | same code as `official` | validation on (the default, RowBinaryWithNamesAndTypes); `lz4` feature off |
| `clickhouse-arrow` | `clickhouse-arrow` 0.2.1 + `arrow` 57.3.3 (native TCP) | select: `Client<ArrowFormat>::query()`, which streams `RecordBatch`es; insert: builds 65,536-row `RecordBatch`es, then one `insert_many()` | `with_compression(CompressionMethod::None)` (the default is LZ4); strings left as Arrow `Binary` (the default) and checked as UTF-8 per value |
| `klickhouse` | `klickhouse` 0.17.0 (native TCP) | select: `query::<Row>()` row stream; insert: `insert_native()` with a stream of 65,536-row `Vec<Row>` blocks, built as they are sent | `compression` feature off (patched, see below) |
| `official-native` | `clickhouse` 0.15.3 (HTTP, Native format) | select: `fetch_native()`, each block's columns read with `Column::iter::<T>()`; insert: `insert_native()` with 65,536-row `BlockBuilder` blocks | the crate has no `DateTime` decoder or encoder: select reads `toUInt32(t)` (a subquery over the workload's SQL) and insert sends the column as `UInt32` |
| `chconn-columns` | `chconn` (native TCP) | select: `select()` into typed columns (tuple for narrow, `Vec<AnyColumn>` for wide); insert: typed columns reused across 65,536-row blocks, `clear()`, `write`, `finish` | wide insert passes the typed columns as `Vec<&mut dyn Column>` |
| `chconn-rows` | `chconn` (native TCP) | select: `fetch::<Row>()`, `RowCursor::next` per row; insert: `insert_rows::<Row>()`, `write`, `end` | all four workloads |

The row-based clients use `#[derive(Row)]` structs; the 200-field wide structs are generated by `build.rs`.

## Notes

- **klickhouse needs a patch to run uncompressed.** With its `compression` feature on (the default),
  0.17.0 always uses LZ4; there is no option to turn it off. With the feature off, the crate does not
  compile: a stub takes `&Block` where its caller passes `Block`. `vendor/klickhouse` is the published
  0.17.0 source with only that stub's parameter type changed, wired in with `[patch.crates-io]`.
  No runtime code changed.
- **clickhouse-arrow inserts build all batches first.** `insert_many` takes a `Vec<RecordBatch>`
  and has no streaming input, so the whole input is in memory before sending. That is why its insert
  peak RSS is about 175 MiB. Calling `insert()` once per batch would run one INSERT query per batch.
- **Client CPU** is the process's user plus system time over the same timed part, from `getrusage`.
- **Timing** starts before the client is created. It ends when the last row has been read or the
  server has acknowledged the insert. Dropping the client is not timed. Insert time includes building
  each client's input from the generator.
- **Values.** Every client folds every value into the checksum: integer sums, float sums, string
  lengths in characters, each string's last code point, null counts and DateTime seconds. For
  `clickhouse-arrow`, LowCardinality columns come back as dictionaries, and each row's value is looked
  up and decoded.
- `chconn-columns` reads and writes DateTime as `Num<u32>` (epoch seconds).
- `official-native` insert clones a `String` per value (`ColumnBuilder::add` takes ownership); that is the API's cost.
- No workload or type failed for any client, so no cells are missing.

## Rerun

```sh
cd bench/competitors
./run.sh                                  # everything: about 4 minutes
./run.sh --workload=select --runs=3       # one workload, fewer runs
./run.sh --rows=10000 --runs=1            # quick correctness pass
./run.sh --clients=official,klickhouse    # some clients
```

`run.sh` builds the binaries and starts `chconnrs-bench` on ports 29400 (native)
and 29423 (HTTP).
Use `CHCONN_BENCH_TCP_PORT` and `CHCONN_BENCH_HTTP_PORT` to choose other ports. It runs
`target/release/runner` and removes the container on exit. To use an existing server, set
`CHCONN_BENCH_URL=host:port` and `CHCONN_BENCH_HTTP_URL=http://host:port` and run
`target/release/runner` directly. `CHCONN_BENCH_CLIENT_CPUS` sets the client pinning; an empty value
turns pinning off.
