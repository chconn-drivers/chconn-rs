# Changelog

## 0.2.0

- A struct can be inserted into a `Tuple`; before, only a Rust tuple could. Its fields go to the
  elements by name, in any order, and other names than the `Tuple`'s are an error. To a `Tuple`
  without names they go by position.
- **Breaking:** a struct reads a `Tuple` with the names of its fields by name, in any order, where it
  went by position: `Tuple(b T, a T)` read into `struct { a, b }` no longer swaps the values. A
  `Tuple` without names, or with other names, is still read by position, but it is an error when a
  name of both is at another position (`Tuple(b T, x T)` into `struct { a, b }`). Rust tuples are
  always read by position.
