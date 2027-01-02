# chconn

A fast ClickHouse client for Rust over the native TCP protocol, or over HTTP, with two APIs:

- **Columnar:** read and write whole blocks as typed columns (`Num<u64>`, `Str`, `Array<…>`, …).
  There is no per-row work, and the column buffers are reused from block to block.
- **Rows:** `#[derive(Row)]` structs with serde. Read rows with borrowed `&str` fields or owned
  ones, and write them one at a time.

In our benchmarks the columnar API had the lowest median time of the Rust ClickHouse clients on
every workload, and the row API was faster than or level with the rest
([benchmarks](#benchmarks)).

## Benchmarks

Against the other Rust clients, all uncompressed, on one machine with ClickHouse 26.8 in Docker and
`Memory` tables. Times are the median of 5 runs, in milliseconds; lower is better. The machine was
not idle during the run, so treat small gaps as noise.

| Workload | chconn columns | chconn rows | `clickhouse` (official, HTTP) | `clickhouse-arrow` | `klickhouse` |
| --- | ---: | ---: | ---: | ---: | ---: |
| select, 5M rows × 4 columns | **78** | 90 | 105 | 243 | 763 |
| insert, 5M rows × 4 columns | **157** | 258 | 262 | 396 | 1972 |
| select, 100k rows × 200 columns | **120** | 252 | 292 | 410 | 2208 |
| insert, 100k rows × 200 columns | **388** | 606 | 740 | 671 | 3678 |

The `clickhouse` column is the official client with validation turned off (`with_validation(false)`),
which is its fastest mode for selects. Its two other modes, in milliseconds:

| Workload | Validation on (default) | Native format |
| --- | ---: | ---: |
| select, 5M rows × 4 columns | 160 | 274 |
| insert, 5M rows × 4 columns | 270 | 319 |
| select, 100k rows × 200 columns | 450 | 560 |
| insert, 100k rows × 200 columns | 706 | 646 |

The full results, peak memory, CPU time, setup and how to rerun them are in
[bench/competitors/RESULTS.md](bench/competitors/RESULTS.md).

## Install

```toml
[dependencies]
chconn = "0.3"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
serde = { version = "1", features = ["derive"] } # for the row API
```

Minimum Rust version: 1.98.

## Connect

```rust,no_run
use chconn::{Config, Conn};

# async fn run() -> chconn::Result<()> {
let cfg = Config::from_url("clickhouse://default:password@localhost:9000/default")?;
let mut conn = Conn::connect(&cfg).await?;
conn.exec("CREATE TABLE IF NOT EXISTS t (id UInt64, name String) ENGINE = MergeTree ORDER BY id")
    .await?;
# Ok(())
# }
```

The URL is `clickhouse://user:password@host:port/database?key=value&…`. Every query key is a
ClickHouse setting, except `connect_timeout_ms`, `query_timeout_ms`, `compress` (`none`, `lz4` or
`zstd`) and `secure` (`true` for TLS). You can also start from `Config::default()` and set its
fields.

To share connections between tasks, use a pool:

```rust,no_run
use chconn::{Config, Pool, PoolOptions};

# async fn run() -> chconn::Result<()> {
let pool = Pool::new(Config::from_url("clickhouse://localhost:9000")?, PoolOptions::default())?;
let mut conn = pool.get().await?; // derefs to `Conn`
conn.exec("SELECT 1").await?;
# Ok(())
# }
```

### HTTP

HTTP is only another address. With the `http` feature, a server is reached over HTTP when the URL
says so, and everything else stays the same:

```rust,no_run
# fn run() -> chconn::Result<()> {
let cfg = chconn::Config::from_url("http://default:password@localhost:8123/default")?;
# Ok(())
# }
```

`http://` has 8123 as its default port and `https://`, which also needs the `tls` feature, 8443.
`clickhouse://` with port 8123 is HTTP too, and with port 8443 HTTPS. For any other port use the
scheme, or set `Config::http`; set it to `false` for a native protocol that listens on one of these
two ports.

The path of the URL is the database. For a server behind a path, add `http_path` (or set
`Config::http_path`): `https://host/mydb?http_path=/clickhouse`. It is used as written: no `/` is
added at its end. The proxy must pass on the `X-ClickHouse-*` headers of the server: an answer
without rows and without any of them is an error.

The data is in the same format as over TCP. What is different:

- There are no sessions: `SET`, `USE` and temporary tables are an error. Use `Config::settings`,
  `.setting(…)` and `Config::database`.
- Dropping a select or an insert before its end closes its HTTP connection, and the next query opens
  a new one. The server stops an abandoned select when it next writes to the closed connection.
- `on_progress` is called once, at the end, with what the server knew when its answer started.
- A result without rows has no columns.
- An insert without rows sends nothing to the server.
- Parameters, settings and the text of an `INSERT` are sent in the address of the request, which can
  have 64 KB. The text of other queries has no such limit.
- Servers before 25.11 do not mark an error that comes after the start of a result. For an `exec` of a
  query with another `FORMAT`, a last row that is the text of a ClickHouse error is taken for one. An
  error text that is exactly as long as the data that is missing is read as data.
- An answer that is not from ClickHouse, such as the page of a proxy or an empty one, is an
  `Error::Http`.

## Columnar API

Select into typed columns. Each `next()` decodes one block into the same columns:

```rust,no_run
use chconn::codec::column::{Num, Str};

# async fn run(conn: &mut chconn::Conn) -> chconn::Result<()> {
let (mut id, mut name) = (Num::<u64>::new(), Str::new());
let mut sel = conn
    .query("SELECT id, name FROM t WHERE id < {max:UInt64}")
    .param("max", 1000)
    .select((&mut id, &mut name))
    .await?;
while sel.next().await? {
    let (id, name) = sel.columns();
    for (i, id) in id.values().iter().enumerate() {
        println!("{id}: {}", name.get_str(i)?);
    }
}
# Ok(())
# }
```

Insert blocks of columns, clearing and refilling them:

```rust,no_run
use chconn::codec::column::{Column, Num, Str};

# async fn run(conn: &mut chconn::Conn) -> chconn::Result<()> {
let (mut id, mut name) = (Num::<u64>::new(), Str::new());
let mut ins = conn.query("INSERT INTO t").insert().await?;
for block in 0..10u64 {
    id.clear();
    name.clear();
    for i in block * 65_536..(block + 1) * 65_536 {
        id.push(i);
        name.push_str(&i.to_string());
    }
    ins.write(&(&mut id, &mut name)).await?;
}
ins.finish().await?;
# Ok(())
# }
```

When you don't know the result's types ahead of time, `select_any()` builds the columns from the
result's header.

`NativeReader` reads data in the `Native` format from memory the same way, without a server: a file
read with `std::fs::read`, or what `clickhouse-local` or [chDB](https://github.com/chdb-io/chdb-rust),
ClickHouse inside a Rust program, gives for a query:

```rust,ignore
use chconn::NativeReader;
use chconn::codec::column::AnyColumn;
use chdb_rust::{execute, arg::Arg, format::OutputFormat};

# fn run() -> Result<(), Box<dyn std::error::Error>> {
let result = execute(
    "SELECT number AS id, toString(number) AS name FROM numbers(1000)",
    Some(&[Arg::OutputFormat(OutputFormat::Native)]),
)?;
let mut blocks = NativeReader::new(result.data_ref());
while blocks.next()? {
    if let [AnyColumn::U64(id), AnyColumn::Str(name)] = blocks.columns() {
        for i in 0..id.values().len() {
            println!("{} {}", id.values()[i], std::str::from_utf8(name.get(i))?);
        }
    }
}
# Ok(())
# }
```

Reading chDB's `Native` output this way is about as fast as its columnar Arrow output and faster than
parsing its text formats: 5M rows of an integer and a string took about 190 ms here, against about
210 ms for `Arrow` (via the `arrow` crate) and 290 ms for `CSV`, and it needs no Arrow crate of your
own. chDB is not a dependency of chconn; add `chdb-rust` yourself — with
`chdb-rust = { version = "2.2", default-features = false }` to drop the `arrow` feature it enables by
default, which the example above does not use.

Prefer it to Arrow when you want chconn's own columns — the same types a live query returns — kept in
ClickHouse's type system rather than remapped onto Arrow's: each column's exact ClickHouse type
(`LowCardinality`, `Enum`, `Decimal`, `UUID`, `Map`, `Tuple`) travels with the data, where an Arrow
export maps it to an Arrow equivalent.

## Row API

```rust,no_run
use chconn::Row;
use serde::{Deserialize, Serialize};

#[derive(Row, Deserialize)]
struct Read<'a> {
    id: u64,
    name: &'a str, // borrowed from the block, no allocation
}

#[derive(Row, Serialize)]
struct Write {
    id: u64,
    name: String,
}

# async fn run(conn: &mut chconn::Conn) -> chconn::Result<()> {
let mut rows = conn.query("SELECT id, name FROM t").fetch::<Read<'_>>().await?;
while let Some(row) = rows.next().await? {
    println!("{}: {}", row.id, row.name);
}
drop(rows);

let mut ins = conn.query("INSERT INTO t").insert_rows::<Write>().await?;
ins.write(&Write { id: 1, name: "one".into() }).await?;
let written = ins.end().await?;
println!("{written} rows written");
# Ok(())
# }
```

Fields are matched to columns by name, and serde's `rename` works. For an insert, the struct must
cover every column the INSERT takes; when the table has more, list the struct's columns:
`INSERT INTO t (id, name)`. Row inserts are sent in blocks
of up to 65,536 rows or 16 MiB; `with_limits` changes that. For a row type that borrows nothing,
`RowCursor::into_stream` gives a `Stream` of rows.

A field that is itself a struct reads and writes a `Tuple`, at any depth (in an `Array`, `Nested`,
`Map`, `Nullable`, and so on). When the elements have the names of the struct's fields (after serde
renames), they match by name, in any order. A `Tuple` without names matches by position, as Rust
tuples always do. With other names, a `Tuple` is read by position, unless a name of both is then at
another position, which is an error; an insert of such a struct is always an error.

In an enum that is `untagged` or has a `tag`, and in a field with `#[serde(flatten)]`, serde itself
takes a `Tuple` with names as a map: a struct there reads it only by name, and a Rust tuple does not
read it. Elements that the struct has no field for are then ignored, and an `Option` field without an
element is `None`. So an `untagged` enum can take a variant with fewer fields than the `Tuple` has
elements: put the variant with more fields first, or give the structs
`#[serde(deny_unknown_fields)]`.

## Queries

Every way of running a query starts from `conn.query(sql)`, which also takes:

- `.param(name, value)` for `{name:Type}` placeholders
- `.setting(key, value)` for per-query settings
- `.timeout(duration)` for the whole query, from sending it to its last block
- `.query_id(id)` and `.on_progress(|p| …)`

Dropping a select before its end cancels the query. The connection's next call waits for the
cancelled query to end, up to `Config::drain_timeout` (5 s by default); past that the connection is
broken and a pool replaces it.

## Types

Int8 to Int256, UInt8 to UInt256, Float32, Float64, BFloat16, Bool, String, FixedString, Date,
Date32, DateTime, DateTime64, Time, Time64, Decimal (all sizes), UUID, IPv4, IPv6, Enum8, Enum16,
Interval, Nullable, LowCardinality, Array, Tuple (named or not), Map, Nested,
SimpleAggregateFunction, AggregateFunction (its states, as bytes), the geo types (Point, Ring,
Polygon and the rest), Variant, Dynamic and JSON.

An `AggregateState` column, or a field of bytes (`Vec<u8>`) in a row, holds the states of an
`AggregateFunction` column as `CAST(state AS String)` gives them, so states can be copied and
inserted again:

```rust,no_run
use chconn::codec::column::{AggregateState, Column, Str};

# async fn run(from: &mut chconn::Conn, to: &mut chconn::Conn) -> chconn::Result<()> {
let mut states = Str::new();
let mut rows = from
    .query("SELECT CAST(users AS String) FROM daily")
    .select((&mut states,))
    .await?;
let mut insert = to.query("INSERT INTO daily_copy (users) VALUES").insert().await?;
let mut users = AggregateState::new("AggregateFunction(uniq, UInt64)")?;
while rows.next().await? {
    users.clear();
    for state in rows.columns().0.iter() {
        users.push(state)?;
    }
    insert.write(&(&mut users,)).await?;
}
insert.finish().await?;
# Ok(())
# }
```

The server sends states without their lengths. A select of the column itself works for `count`,
`sum`, `avg`, `min`, `max`, `any` and `anyLast` of numbers, dates and strings. For any other function
it is an `Error::Unsupported`: select `CAST(state AS String)` for the state, or
`finalizeAggregation(state)` for its result. Only insert states that came from the same function and
types: the server can't check them.

## Features

| Feature | Default | What it adds |
| --- | --- | --- |
| `derive` | yes | `#[derive(Row)]` |
| `lz4` | no | LZ4 compression |
| `zstd` | no | ZSTD compression (through the C library) |
| `tls` | no | TLS through rustls (`Config::tls`, or `secure=true` in a URL) |
| `http` | no | [HTTP](#http) addresses, through hyper |
| `time` | no | serde helpers for the `time` crate's types (`chconn::serde::time`) |
| `chrono` | no | serde helpers for `chrono`'s types (`chconn::serde::chrono`) |
| `uuid` | no | serde helpers for `uuid::Uuid` (`chconn::serde::uuid`) |

## License

MIT
