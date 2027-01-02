# Changelog

## 0.3.4

- New column `AggregateState`, which holds the states of an `AggregateFunction` column as bytes, those
  `CAST(state AS String)` gives. States of any function can be inserted. A select of the column itself
  works for `count`, `sum`, `avg`, `min`, `max`, `any` and `anyLast` of numbers, dates and strings; for
  another function, select `CAST(state AS String)` or `finalizeAggregation(state)`.

## 0.3.3

- New `NativeReader`, which reads data in the `Native` format from memory: a file, or what
  `clickhouse-local` or chDB give for a query.
- `insert_rows` takes the values of a `LowCardinality` column of any type, such as
  `LowCardinality(FixedString(4))` or `LowCardinality(Date)`. It only took those of a `String`.
- `insert_rows` takes less CPU time for `String` columns.

## 0.3.2

- When a crate of the program turned on the feature `arbitrary_precision` of `serde_json`, the numbers
  of a `serde_json::Value`, and floats of a `chconn::Value` read from JSON text, were stored in a
  `JSON`, `Dynamic` or `Variant` column as objects with a `$serde_json::private::Number`. They are
  numbers now, also in other columns, which did not take them. An integer beyond 64 bits is not made
  a float: a `JSON` or `Dynamic` column refuses it. A `serde_json::value::RawValue`, which was stored
  as an object too, is refused.

## 0.3.1

- Over HTTP, an insert with a limit of results, such as `max_result_bytes`, `max_result_rows` or
  `limit`, no longer fails when the columns of its table are more than that.

## 0.3.0

### Added

- HTTP, with the new feature `http`: a `Config` with an `http://` or `https://` URL, or with the new
  field `http` set, uses the HTTP interface of the server. `Conn`, `Pool` and everything on them work
  as over TCP; the README lists the differences.
- `Config::http_path`, and `http_path` in a URL, for an HTTP server behind a path such as
  `/clickhouse`.
- `Error::Http`: an answer that is not from ClickHouse, such as the page of a proxy.

### Changed

- A `clickhouse://` URL with port 8123 is now HTTP, and one with port 8443 is HTTPS: they are an error
  without the features `http` and `tls`. For a server that has the native protocol on one of these
  ports, set `Config::http` to `false` (and `secure=false` in the URL for port 8443).
- An insert refuses a number that the `Enum8` or `Enum16` of the table does not have. ClickHouse
  stored it, and then could not read the row (#10).

### Fixed

- An insert whose block the server refuses while more is sent returns the server's exception; it could
  be an I/O error such as `Broken pipe`, as the server closes the connection.

## 0.2.0

### Changed

- **Breaking:** a struct reads a `Tuple` with the names of its fields by name, in any order, where it
  went by position: `Tuple(b T, a T)` read into `struct { a, b }` no longer swaps the values. A
  `Tuple` without names, or with other names, is still read by position, but it is an error when a
  name of both is at another position (`Tuple(b T, x T)` into `struct { a, b }`). Rust tuples are
  always read by position.
- **Breaking:** a `Tuple` with names is a map to what takes any value: an enum that is `untagged` or
  has a `tag`, a field with `#[serde(flatten)]`, a `serde_json::Value`. It was a sequence, which a
  struct in such an enum reads by position. A Rust tuple there no longer reads a `Tuple` with names.
  A struct there ignores elements it has no field for, and an `Option` field without an element is
  `None`, so an `untagged` enum can take a variant with fewer fields than the `Tuple` has elements:
  put the variant with more fields first, or give the structs `#[serde(deny_unknown_fields)]`.
  A `chconn::Value` still reads any `Tuple` as an `Array`, but inside such an enum or flattened field
  it reads one with names as an `Object`.
- **Breaking:** a struct for a `Variant` with both a `Map` and a `Tuple` that take it goes to the
  `Tuple` with its field names; it went to the `Map`. It is an error when more than one `Tuple` has
  its names, unless one of them has exactly its types, or when none does and several members have
  exactly its types: a `Map` and a `Tuple` without names, or two `Map`s of which one has a `Tuple`
  for a struct inside it, as in `Variant(Map(String, Map(String, T)), Map(String, Tuple(a T, b T)))`.
- **Breaking:** a newtype struct reads the value in it, so `struct W(i64)` on a `Tuple` or `Array` is
  an error; it read the first element.
- **Breaking:** the date and time helpers of `chconn::serde` are an error on a column of another unit,
  for inserts and selects: `datetime64::millis` on a `DateTime64(6)` stored 1.234 s as 0.001234 s, and
  `datetime` on a `DateTime64(3)` was wrong too. The error names both. A plain integer field is still
  the raw ticks, and a column of plain integers takes any helper. Reading an `untagged` or tagged enum,
  or a field with `#[serde(flatten)]`, does not check this, as serde copies the integer first.
- Values that a server would store and then fail to read are refused when they are pushed: types that
  no server has, in the shared data of a `JSON` or `Dynamic`, and values that cannot be read back
  (#4, #5).
- A `Dynamic` block read from one server version is refused by the insert when the server of another
  version would order its types differently (#5).
- A block whose sparse and replicated columns together expand to more than 1 GiB is an error (#2).

### Added

- Protocol revision 54492 (ClickHouse 26.8): the new `String` layout, sparse and replicated columns,
  and chunked packets (#2).
- `Str::offsets_and_bytes`, `Str::take_offsets_and_bytes`, `Str::is_utf8`, `Num::into_values` and
  `Nullable::into_parts`, which give the buffers of a column without a copy (#2).
- A struct can be inserted into a `Tuple`; before, only a Rust tuple could. Its fields go to the
  elements by name, in any order, and other names than the `Tuple`'s are an error. To a `Tuple`
  without names they go by position, and a field left out by `skip_serializing_if` is an error.
  A `Value::Object` can go into a `Tuple` too, but not in a `Variant` with another member that can
  hold objects, such as a `Map` or a `JSON`.
- `LowCardinality::push_value` appends a value of any type; `push_bytes` takes only strings (#4).

### Fixed

- An insert of several `JSON` blocks with more dynamic paths than `max_dynamic_paths` could stop a
  server before 26.8. The further paths now go to the shared data (#4, #5).
- A refused row with a `JSON` column could leave values behind that went into the next row (#4).
- The members of a `Variant`, and the types of a `Dynamic`, that a server orders differently than this
  crate did were taken for one another, as in `Variant(Tuple(a UInt8), Tuple(table UInt8))` (#5).
- A push callback that replaces a column with one of another type is an error of the insert; its
  values were sent as the declared type's (#5).
- A newtype struct field can be read; before, only one with `#[serde(transparent)]` could.
- A row whose object at a typed `JSON` path has a value of another typed path is refused; the value
  was stored in the wrong path. Read errors name the `JSON` path (#6).
- A `Variant` member with a type name that only a server writes, as `JSON(skip Array(UInt8))` from
  24.8, can be pushed to by that name; it was an error (#6).
- The default of an `Enum` is its lowest value, as on the server, for example in a `JSON` row without
  a typed `Enum` path; it was 0, which the `Enum` may not have (#7).
- `Int256`, `UInt256` and `Decimal` of more than 38 digits on big-endian machines (#5).
