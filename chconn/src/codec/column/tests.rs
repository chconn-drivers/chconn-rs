use super::test_util::*;
use super::*;
use crate::codec::reader::Reader;
use crate::codec::types::ChType;
use crate::error::{DecodeError, Error};

fn check_fixture(name: &str) {
    let (native, fixture) = load_fixture(name);
    let blocks = walk(&native);
    check_blocks(&blocks, &fixture, usize::MAX);
    assert_eq!(encode(&blocks), native, "{name} re-encodes byte-exact");
}

#[test]
fn numeric_fixture() {
    check_fixture("numeric");
}

#[test]
fn string_fixedstring_fixture() {
    check_fixture("string_fixedstring");
}

#[test]
fn datetime_fixture() {
    check_fixture("datetime");
}

#[test]
fn uuid_ip_enum_fixture() {
    check_fixture("uuid_ip_enum");
}

#[test]
fn num_read_replaces_and_clear_keeps_capacity() {
    let mut c = Num::<u32>::new();
    c.push(9);
    let bytes = [1, 0, 0, 0, 2, 0, 0, 0];
    c.read(&mut Reader::new(&bytes), 2).unwrap();
    assert_eq!(c.values(), &[1, 2]);
    let cap = c.v.capacity();
    assert!(cap >= 2);
    c.clear();
    assert_eq!((c.len(), c.v.capacity()), (0, cap));
}

#[test]
fn clear_keeps_capacity_for_all_columns() {
    let mut s = Str::new();
    for i in 0..10 {
        s.push_str(&"x".repeat(i + 1));
    }
    let (d, e) = (s.data.capacity(), s.offsets.capacity());
    assert!(d >= 55 && e >= 11);
    s.clear();
    assert_eq!(
        (s.len(), s.data.capacity(), s.offsets.capacity()),
        (0, d, e)
    );
    // In the wire form too.
    let mut w = Vec::new();
    s.push_str("abc");
    s.write(&mut w);
    let mut s = Str::new();
    s.read(&mut Reader::new(&w), 1).unwrap();
    let (d, e) = (s.data.capacity(), s.spans.capacity());
    assert!(d >= 4 && e >= 1);
    s.clear();
    assert_eq!((s.len(), s.data.capacity(), s.spans.capacity()), (0, d, e));

    let mut f = FixedStr::new(4);
    f.push(b"abcd");
    f.push(b"efgh");
    let cap = f.data.capacity();
    assert!(cap >= 8);
    f.clear();
    assert_eq!((f.len(), f.data.capacity()), (0, cap));

    let mut u = Uuid::new();
    u.push([1; 16]);
    u.push([2; 16]);
    let cap = u.v.capacity();
    assert!(cap >= 2);
    u.clear();
    assert_eq!((u.len(), u.v.capacity()), (0, cap));
}

#[test]
fn row_count_width_overflow_is_corrupt() {
    let mut r = Reader::new(&[]);
    assert!(matches!(
        Num::<u64>::new().read(&mut r, usize::MAX),
        Err(DecodeError::Corrupt(m)) if m.contains("overflows")
    ));
    assert!(matches!(
        FixedStr::new(16).read(&mut r, usize::MAX / 2),
        Err(DecodeError::Corrupt(m)) if m.contains("overflows")
    ));
    assert!(matches!(
        Uuid::new().read(&mut r, usize::MAX),
        Err(DecodeError::Corrupt(m)) if m.contains("overflows")
    ));
}

#[test]
fn num_short_input_needs_more() {
    let mut c = Num::<u64>::new();
    let e = c.read(&mut Reader::new(&[0; 15]), 2).unwrap_err();
    assert_eq!(e, DecodeError::NeedMore(1));
}

#[test]
fn huge_row_claim_does_not_allocate() {
    let mut c = Num::<u64>::new();
    assert!(matches!(
        c.read(&mut Reader::new(&[0; 4]), 1 << 40),
        Err(DecodeError::NeedMore(_))
    ));
    let mut s = Str::new();
    assert!(matches!(
        s.read(&mut Reader::new(&[0; 4]), 1 << 40),
        Err(DecodeError::NeedMore(_))
    ));
    let mut f = FixedStr::new(16);
    assert!(matches!(
        f.read(&mut Reader::new(&[0; 4]), 1 << 40),
        Err(DecodeError::NeedMore(_))
    ));
}

#[test]
fn str_invalid_utf8_names_the_row() {
    let mut s = Str::new();
    s.push(b"ok");
    s.push(&[0xff, 0xfe]);
    assert_eq!(s.get_str(0).unwrap(), "ok");
    let e = s.get_str(1).unwrap_err();
    assert!(e.to_string().contains("row 1"), "{e}");
}

#[test]
fn str_push_roundtrip() {
    let mut s = Str::new();
    s.push_str("a");
    s.push_str("");
    s.push(b"xyz");
    assert_eq!(s.iter().collect::<Vec<_>>(), [&b"a"[..], b"", b"xyz"]);
    let mut w = Vec::new();
    s.write(&mut w);
    assert_eq!(w, [1, b'a', 0, 3, b'x', b'y', b'z']);
}

#[test]
fn str_read_multibyte_lengths_and_truncation() {
    let rows: Vec<Vec<u8>> = [0, 1, 127, 128, 300, 20_000]
        .iter()
        .map(|&n| (0..n).map(|i| (i % 26) as u8 + b'a').collect())
        .collect();
    let mut src = Str::new();
    rows.iter().for_each(|r| src.push(r));
    let mut w = Vec::new();
    src.write(&mut w);
    w.push(0xaa); // a byte after the column stays unread
    let mut s = Str::new();
    let mut r = Reader::new(&w);
    s.read(&mut r, rows.len()).unwrap();
    assert_eq!(r.remaining(), 1);
    assert_eq!(s.iter().collect::<Vec<_>>(), rows);
    for cut in [w.len() - 2, w.len() - 20_001, 3, 1] {
        assert!(
            matches!(
                Str::new().read(&mut Reader::new(&w[..cut]), rows.len()),
                Err(DecodeError::NeedMore(_))
            ),
            "cut at {cut}"
        );
    }
}

#[test]
#[should_panic]
fn fixed_str_wrong_length_push_panics() {
    FixedStr::new(4).push(b"abc");
}

#[test]
fn uuid_wire_order() {
    let mut u = Uuid::new();
    let id = [
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
        0x10,
    ];
    u.push(id);
    let mut w = Vec::new();
    u.write(&mut w);
    assert_eq!(w[..8], [8, 7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(u.get(0), id);
}

#[test]
fn accepts_matrix() {
    assert!(Num::<i32>::new().accepts(&ChType::Decimal(9, 2)));
    assert!(!Num::<i32>::new().accepts(&ChType::Decimal(10, 2)));
    assert!(Num::<i64>::new().accepts(&ChType::Decimal(18, 2)));
    assert!(Num::<i128>::new().accepts(&ChType::Decimal(38, 2)));
    assert!(Num::<u8>::new().accepts(&ChType::Bool));
    assert!(!Num::<u8>::new().accepts(&ChType::Int8));
    assert!(Num::<u32>::new().accepts(&ChType::Ipv4));
    assert!(FixedStr::new(16).accepts(&ChType::Ipv6));
    assert!(!FixedStr::new(4).accepts(&ChType::FixedString(5)));
    assert_eq!(Num::<u64>::new().type_name(), "Num<u64>");
}

#[test]
fn low_cardinality_fixture() {
    check_fixture("low_cardinality");
}

#[test]
fn composite_fixture() {
    check_fixture("composite");
}

#[test]
fn typed_tuple_roundtrip() {
    let mut t = Tuple::new((Str::new(), Nullable::new(Num::<i32>::new())));
    {
        let (s, n) = t.columns_mut();
        s.push(b"a");
        n.push_with(|c| c.push(1));
        s.push(b"");
        n.push_null();
    }
    t.push_default();
    assert_eq!(t.len(), 3);
    let mut prefix = Vec::new();
    t.write_prefix(&mut prefix);
    let mut w = Vec::new();
    t.write(&mut w);
    // Pushed, the strings are in the form of the layout of 54492.
    let mut sized = Vec::new();
    t.write_layout(&mut sized, StrLayout::Sizes);
    assert_eq!(t.encoded_len(), prefix.len() + sized.len());

    let mut back = Tuple::new((Str::new(), Nullable::new(Num::<i32>::new())));
    back.read_prefix(&mut Reader::new(&prefix)).unwrap();
    back.read(&mut Reader::new(&w), 3).unwrap();
    assert_eq!(back.columns().0.get(0), b"a");
    assert_eq!(back.columns().0.get(2), b"");
    assert!(back.columns().1.is_null(1));
    assert_eq!(back.columns().1.inner().values()[0], 1);
    let mut w2 = Vec::new();
    back.write(&mut w2);
    assert_eq!(w2, w);

    let named = |n: &str| {
        ChType::Tuple(vec![
            (Some(n.to_owned()), ChType::String),
            (None, ChType::Nullable(Box::new(ChType::Int32))),
        ])
    };
    assert!(t.accepts(&named("x")) && t.accepts(&named("y")));
    assert!(!t.accepts(&ChType::Tuple(vec![(None, ChType::String)])));
    assert!(!t.accepts(&ChType::Tuple(vec![
        (None, ChType::Int32),
        (None, ChType::Nullable(Box::new(ChType::Int32))),
    ])));
    assert!(!t.accepts(&ChType::String));
    assert_eq!(t.type_name(), "Tuple<Str, Nullable<Num<i32>>>");

    t.truncate(1);
    assert_eq!((t.columns().0.len(), t.columns().1.len()), (1, 1));
    t.clear();
    assert_eq!(t.len(), 0);

    assert!(matches!(
        AnyColumn::for_type(&named("x")),
        Ok(AnyColumn::Tuple(_))
    ));
    assert!(matches!(
        AnyColumn::for_type(&ChType::Tuple(vec![])),
        Err(Error::Unsupported(_))
    ));
    assert_eq!(Tuple::new(Vec::<AnyColumn>::new()).len(), 0);
}

#[test]
fn tuple_unequal_elements_are_inconsistent_and_write_does_not_panic() {
    let mut t = Tuple::new((Num::<u8>::new(), Nullable::new(Num::<u8>::new())));
    assert!(t.consistent());
    t.columns_mut().0.push(1);
    t.columns_mut().0.push(2);
    t.columns_mut().1.push_null();
    assert!(!t.consistent());
    t.write(&mut Vec::new());
    t.columns_mut().1.push_null();
    assert!(t.consistent());
    // A null map out of step with its values.
    t.columns_mut().1.inner_mut().push(9);
    assert!(!t.consistent());
    let mut a = Array::new(Tuple::new((Num::<u8>::new(), Num::<u8>::new())));
    a.inner_mut().columns_mut().0.push(1);
    assert!(!a.consistent());
}

#[test]
fn map_entries_past_its_last_row_are_inconsistent() {
    let mut m = Map::new(Num::<u8>::new(), Num::<u8>::new());
    m.keys_mut().push(1);
    m.values_mut().push(2);
    m.push_row(1);
    assert!(m.consistent());
    // Entries appended without closing a row.
    m.keys_mut().push(9);
    m.values_mut().push(9);
    assert!(!m.consistent());
    m.push_row(1);
    assert!(m.consistent());
    // A key without its value.
    m.keys_mut().push(3);
    assert!(!m.consistent());
    m.values_mut().push(4);
    m.push_row(1);
    // An inner column out of step with itself.
    let mut m = Map::new(Num::<u8>::new(), Nullable::new(Num::<u8>::new()));
    m.keys_mut().push(1);
    m.values_mut().push_null();
    m.push_row(1);
    m.values_mut().inner_mut().push(9);
    assert!(!m.consistent());
}

#[test]
fn tuple_read_short_input_is_need_more() {
    let mut t = Tuple::new((Num::<u32>::new(), Num::<u32>::new()));
    let bytes = [0u8; 12];
    assert!(matches!(
        t.read(&mut Reader::new(&bytes), 2),
        Err(DecodeError::NeedMore(_))
    ));
}

#[test]
fn map_offset_past_keys_is_corrupt() {
    let offsets = |v: &[u64]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };
    let mut m = Map::new(Num::<u8>::new(), Num::<u8>::new());
    // A decreasing offset.
    let mut bytes = offsets(&[2, 1]);
    bytes.extend_from_slice(&[1, 2, 3, 4]);
    assert!(matches!(
        m.read(&mut Reader::new(&bytes), 2),
        Err(DecodeError::Corrupt(_))
    ));
    // Offsets claiming more entries than the input holds.
    let mut bytes = offsets(&[1, 3]);
    bytes.extend_from_slice(&[1, 2]);
    assert!(matches!(
        m.read(&mut Reader::new(&bytes), 2),
        Err(DecodeError::NeedMore(_))
    ));
    // Keys present but the values cut short.
    let mut bytes = offsets(&[2]);
    bytes.extend_from_slice(&[1, 2, 3]);
    assert!(matches!(
        m.read(&mut Reader::new(&bytes), 1),
        Err(DecodeError::NeedMore(_))
    ));
    let huge = (1u64 << 40).to_le_bytes();
    assert!(matches!(
        m.read(&mut Reader::new(&huge), 1),
        Err(DecodeError::NeedMore(_))
    ));
    assert!(matches!(
        m.read(&mut Reader::new(&[]), usize::MAX),
        Err(DecodeError::Corrupt(m)) if m.contains("overflows")
    ));
}

#[test]
fn map_push_row_range_truncate_and_accepts() {
    let mut m = Map::new(Str::new(), Num::<u64>::new());
    m.keys_mut().push(b"a");
    m.values_mut().push(1);
    m.push_row(1);
    m.push_row(0);
    m.keys_mut().push(b"b");
    m.keys_mut().push(b"c");
    m.values_mut().push(2);
    m.values_mut().push(3);
    m.push_row(2);
    assert_eq!((m.range(0), m.range(1), m.range(2)), (0..1, 1..1, 1..3));
    let mut w = Vec::new();
    m.write(&mut w);
    let mut back = Map::new(Str::new(), Num::<u64>::new());
    back.read(&mut Reader::new(&w), 3).unwrap();
    assert_eq!(back.values().values(), &[1, 2, 3]);
    assert_eq!(back.encoded_len(), w.len());
    m.truncate(1);
    assert_eq!((m.len(), m.keys().len(), m.values().len()), (1, 1, 1));
    m.push_default();
    assert_eq!(m.range(1), 1..1);

    let ty = ChType::Map(Box::new(ChType::String), Box::new(ChType::UInt64));
    assert!(m.accepts(&ty));
    assert!(!m.accepts(&ChType::Map(
        Box::new(ChType::String),
        Box::new(ChType::Int64)
    )));
    assert!(!m.accepts(&ChType::Array(Box::new(ChType::String))));
    assert_eq!(m.type_name(), "Map<Str, Num<u64>>");
    assert!(matches!(AnyColumn::for_type(&ty), Ok(AnyColumn::Map(_))));
}

#[test]
#[should_panic(expected = "Map::push_row")]
fn map_push_row_with_too_few_entries_panics() {
    let mut m = Map::new(Num::<u8>::new(), Num::<u8>::new());
    m.keys_mut().push(1);
    m.push_row(1);
}

#[test]
fn multi_block_fixture() {
    let (native, fixture) = load_fixture("multi_block");
    let prefix_at = go_zero_row_prefix_at(&native);
    assert!(try_walk(&native).is_err(), "Go's 0-row prefix is rejected");
    let mut clean = native.clone();
    clean.drain(prefix_at..prefix_at + 8);

    let blocks = walk(&clean);
    check_blocks(&blocks, &fixture, usize::MAX);
    assert_eq!(encode(&blocks), clean);
}

#[test]
fn lc_all_null_go_block_is_truncated_and_full_encoding_roundtrips() {
    let (go, fixture) = load_fixture("lc_all_null.go");
    // chconn (Go) stops after the keys-version prefix for an all-null block.
    assert!(try_walk(&go).err().unwrap().contains("NeedMore"));
    let full = lc_all_null_full(&go);
    let blocks = walk(&full);
    check_blocks(&blocks, &fixture, usize::MAX);
    assert_eq!(encode(&blocks), full);
}

fn lc_bytes(flags: u64, dict: &[&[u8]], keys: &[u8], count: u64) -> Vec<u8> {
    let mut b = flags.to_le_bytes().to_vec();
    b.extend_from_slice(&(dict.len() as u64).to_le_bytes());
    for s in dict {
        b.push(s.len() as u8);
        b.extend_from_slice(s);
    }
    b.extend_from_slice(&count.to_le_bytes());
    b.extend_from_slice(keys);
    b
}

const LC_FLAGS: u64 = 0x200;

/// A dictionary size claim larger than the input is `NeedMore`, even for a
/// dictionary whose entries read no bytes: nothing is sized by the claim.
#[test]
fn lowcard_huge_key_count_does_not_allocate() {
    let mut b = LC_FLAGS.to_le_bytes().to_vec();
    b.extend_from_slice(&u64::from(u32::MAX).to_le_bytes());
    b.extend_from_slice(&1u64.to_le_bytes());
    b.push(0);
    let mut c = LowCardinality::new(Nullable::new(FixedStr::new(1)));
    assert!(matches!(
        c.read(&mut Reader::new(&b), 1),
        Err(DecodeError::NeedMore(_))
    ));
    let mut c = LowCardinality::new(Str::new());
    assert!(matches!(
        c.read(&mut Reader::new(&b), 1),
        Err(DecodeError::NeedMore(_))
    ));
}

/// `push_value` fills a dictionary of any type, Nullable or not, and
/// leaves the column as it was when the value is refused.
#[test]
fn lowcard_push_value_takes_any_dictionary() {
    let ty = crate::codec::types::parse("LowCardinality(Nullable(FixedString(2)))").unwrap();
    let mut col = AnyColumn::for_type(&ty).unwrap();
    let AnyColumn::LowCardinality(c) = &mut col else {
        panic!("a LowCardinality column")
    };
    assert!(!c.push_bytes(b"ab"));
    let fixed = |v: &'static [u8]| {
        move |c: &mut AnyColumn| match c {
            AnyColumn::FixedStr(f) => {
                f.push(v);
                Ok(())
            }
            _ => Err(Error::Usage("not FixedString".into())),
        }
    };
    c.push_value(fixed(b"ab")).unwrap();
    assert!(c.push_null());
    c.push_value(fixed(b"cd")).unwrap();
    let e = c.push_value(|_| Err(Error::Usage("refused".into())));
    assert!(matches!(e, Err(Error::Usage(m)) if m == "refused"));
    assert!(c.push_value(|_| Ok(())).is_err());
    assert_eq!(c.keys(), &[1, 0, 2]);
    assert_eq!(c.dict().len(), 3);
    assert!(col.consistent());

    let ty = crate::codec::types::parse("LowCardinality(UInt32)").unwrap();
    let mut col = AnyColumn::for_type(&ty).unwrap();
    let AnyColumn::LowCardinality(c) = &mut col else {
        panic!("a LowCardinality column")
    };
    for v in [7u32, 7] {
        c.push_value(|c| match c {
            AnyColumn::U32(n) => {
                n.push(v);
                Ok(())
            }
            _ => Err(Error::Usage("not UInt32".into())),
        })
        .unwrap();
    }
    assert_eq!(c.keys(), &[0, 1]);
    let mut w = Vec::new();
    col.write(&mut w);
    let mut back = AnyColumn::for_type(&ty).unwrap();
    back.read(&mut Reader::new(&w), 2).unwrap();
    let AnyColumn::LowCardinality(b) = &back else {
        panic!("a LowCardinality column")
    };
    assert_eq!(b.keys(), &[0, 1]);
}

#[test]
fn lowcard_dictionary_index_out_of_range_is_corrupt() {
    let bytes = lc_bytes(LC_FLAGS, &[b"a"], &[0, 1], 2);
    let mut c = LowCardinality::new(Str::new());
    assert!(matches!(
        c.read(&mut Reader::new(&bytes), 2),
        Err(DecodeError::Corrupt(m)) if m.contains("out of range")
    ));
}

#[test]
fn lowcard_valid_block_reads_and_writes_back() {
    let bytes = lc_bytes(LC_FLAGS | 0x400, &[b"a", b"bc"], &[1, 0, 1], 3);
    let mut c = LowCardinality::new(Str::new());
    c.read(&mut Reader::new(&bytes), 3).unwrap();
    assert_eq!(c.keys(), &[1, 0, 1]);
    assert_eq!(c.get(0), b"bc");
    assert_eq!(c.key(1), 0);
    let mut w = Vec::new();
    c.write(&mut w);
    assert_eq!(w, lc_bytes(LC_FLAGS | 0x400, &[b"a", b"bc"], &[1, 0, 1], 3));
}

#[test]
fn lowcard_u64_key_beyond_u32_is_corrupt() {
    let keys = (u64::from(u32::MAX) + 1).to_le_bytes();
    let bytes = lc_bytes(LC_FLAGS | 3, &[b"a"], &keys, 1);
    let mut c = LowCardinality::new(Str::new());
    assert!(matches!(
        c.read(&mut Reader::new(&bytes), 1),
        Err(DecodeError::Corrupt(_))
    ));
}

#[test]
fn lowcard_u64_and_u32_and_u16_keys_widen() {
    for (kind, width) in [(1u64, 2usize), (2, 4), (3, 8)] {
        let mut keys = Vec::new();
        for k in [1u64, 0] {
            keys.extend_from_slice(&k.to_le_bytes()[..width]);
        }
        let bytes = lc_bytes(LC_FLAGS | kind, &[b"a", b"b"], &keys, 2);
        let mut c = LowCardinality::new(Str::new());
        c.read(&mut Reader::new(&bytes), 2).unwrap();
        assert_eq!(c.keys(), &[1, 0], "kind {kind}");
    }
}

#[test]
fn lowcard_unsupported_and_bad_headers() {
    let mut c = LowCardinality::new(Str::new());
    // NeedGlobalDictionary
    let b = lc_bytes(LC_FLAGS | 0x100, &[b"a"], &[0], 1);
    assert!(matches!(
        c.read(&mut Reader::new(&b), 1),
        Err(DecodeError::Unsupported(_))
    ));
    // no HasAdditionalKeys
    let b = lc_bytes(0, &[b"a"], &[0], 1);
    assert!(matches!(
        c.read(&mut Reader::new(&b), 1),
        Err(DecodeError::Unsupported(_))
    ));
    // key width code 4
    let b = lc_bytes(LC_FLAGS | 4, &[b"a"], &[0], 1);
    assert!(matches!(
        c.read(&mut Reader::new(&b), 1),
        Err(DecodeError::Corrupt(_))
    ));
    // index count disagrees with the row count
    let b = lc_bytes(LC_FLAGS, &[b"a"], &[0, 0], 2);
    assert!(matches!(
        c.read(&mut Reader::new(&b), 1),
        Err(DecodeError::Corrupt(_))
    ));
    // wrong keys version in the prefix
    let v = 2u64.to_le_bytes();
    assert!(matches!(
        c.read_prefix(&mut Reader::new(&v)),
        Err(DecodeError::Unsupported(_))
    ));
}

#[test]
fn lowcard_huge_claims_do_not_allocate() {
    let mut c = LowCardinality::new(Str::new());
    let mut b = LC_FLAGS.to_le_bytes().to_vec();
    b.extend_from_slice(&(u64::from(u32::MAX)).to_le_bytes());
    assert!(matches!(
        c.read(&mut Reader::new(&b), 1),
        Err(DecodeError::NeedMore(_))
    ));
    let mut b = LC_FLAGS.to_le_bytes().to_vec();
    b.extend_from_slice(&(u64::from(u32::MAX) + 1).to_le_bytes());
    assert!(matches!(
        c.read(&mut Reader::new(&b), 1),
        Err(DecodeError::Corrupt(_))
    ));
    let bytes = lc_bytes(LC_FLAGS, &[b"a"], &[], 1 << 40);
    assert!(c.read(&mut Reader::new(&bytes), 1 << 40).is_err());
}

#[test]
fn lowcard_push_dedups_and_roundtrips() {
    let mut c = LowCardinality::new(Str::new());
    for s in ["b", "a", "b", "b", "c", "a"] {
        c.push(s.as_bytes());
    }
    assert_eq!(c.keys(), &[0, 1, 0, 0, 2, 1]);
    assert_eq!(c.dict().len(), 3);
    assert_eq!(c.get(4), b"c");
    let mut w = Vec::new();
    c.write_prefix(&mut w);
    c.write(&mut w);
    let mut back = LowCardinality::new(Str::new());
    let mut r = Reader::new(&w);
    back.read_prefix(&mut r).unwrap();
    back.read(&mut r, 6).unwrap();
    assert_eq!(r.remaining(), 0);
    assert_eq!(back.keys(), c.keys());
    // Pushing after a decode keeps deduplicating against the decoded dictionary.
    back.push(b"c");
    back.push(b"z");
    assert_eq!(back.keys()[6..], [2, 3]);
}

#[test]
fn lowcard_any_push_bytes_and_null() {
    let ty = crate::codec::types::parse("LowCardinality(Nullable(String))").unwrap();
    let AnyColumn::LowCardinality(mut c) = AnyColumn::for_type(&ty).unwrap() else {
        panic!("not LowCardinality")
    };
    assert!(c.push_bytes(b"a"));
    assert!(c.push_null());
    assert!(c.push_bytes(b"b"));
    assert!(c.push_bytes(b"a"));
    assert!(c.push_null());
    // Key 0 is NULL; "a" and "b" follow it.
    assert_eq!(c.keys(), &[1, 0, 2, 1, 0]);
    assert_eq!(c.dict().len(), 3);
    let mut w = Vec::new();
    c.write_prefix(&mut w);
    c.write(&mut w);
    let AnyColumn::LowCardinality(mut back) = AnyColumn::for_type(&ty).unwrap() else {
        panic!()
    };
    let mut r = Reader::new(&w);
    back.read_prefix(&mut r).unwrap();
    back.read(&mut r, 5).unwrap();
    assert_eq!(r.remaining(), 0);
    assert_eq!(back.keys(), c.keys());

    // A non-Nullable dictionary takes bytes but no NULL.
    let ty = crate::codec::types::parse("LowCardinality(String)").unwrap();
    let AnyColumn::LowCardinality(mut c) = AnyColumn::for_type(&ty).unwrap() else {
        panic!()
    };
    assert!(!c.push_null());
    assert!(c.push_bytes(b"x"));
    assert_eq!(c.keys(), &[0]);
    // Nor does a dictionary of another type take bytes.
    let ty = crate::codec::types::parse("LowCardinality(UInt8)").unwrap();
    let AnyColumn::LowCardinality(mut c) = AnyColumn::for_type(&ty).unwrap() else {
        panic!()
    };
    assert!(!c.push_bytes(b"x"));
    assert!(!c.push_null());
    assert_eq!(c.len(), 0);
}

#[test]
fn lowcard_key_width_follows_dictionary_size() {
    for (n, kind) in [(1usize, 0u8), (255, 0), (256, 1), (65_535, 1), (65_536, 2)] {
        let mut c = LowCardinality::new(Str::new());
        for i in 0..n {
            c.push(format!("{i}").as_bytes());
        }
        let mut w = Vec::new();
        c.write(&mut w);
        assert_eq!(w[0], kind, "{n} keys");
    }
}

#[test]
fn nullable_push_and_roundtrip() {
    let mut c = Nullable::new(Num::<u64>::new());
    c.push_with(|i| i.push(7));
    c.push_null();
    c.push_with(|i| i.push(9));
    assert_eq!(
        (c.len(), c.is_null(0), c.is_null(1), c.is_null(2)),
        (3, false, true, false)
    );
    assert_eq!(c.inner().values(), &[7, 0, 9]);
    let mut w = Vec::new();
    c.write(&mut w);
    assert_eq!(w[..3], [0, 1, 0]);
    let mut back = Nullable::new(Num::<u64>::new());
    back.read(&mut Reader::new(&w), 3).unwrap();
    assert_eq!(back.inner().values(), c.inner().values());
    assert!(back.is_null(1));
    back.clear();
    assert!(back.is_empty() && back.inner().is_empty());
}

#[test]
fn nullable_short_input_needs_more() {
    let mut c = Nullable::new(Num::<u64>::new());
    assert!(matches!(
        c.read(&mut Reader::new(&[0, 0, 0]), 4),
        Err(DecodeError::NeedMore(_))
    ));
    assert!(matches!(
        c.read(&mut Reader::new(&[0; 3]), 1 << 40),
        Err(DecodeError::NeedMore(_))
    ));
}

#[test]
fn array_push_with_and_roundtrip() {
    let mut a = Array::new(Str::new());
    assert_eq!(a.push_with(|s| s.push(b"x")), 1);
    assert_eq!(a.push_with(|_| {}), 0);
    assert_eq!(
        a.push_with(|s| {
            s.push(b"y");
            s.push(b"z");
        }),
        2
    );
    assert_eq!((a.range(0), a.range(1), a.range(2)), (0..1, 1..1, 1..3));
    assert_eq!(a.inner().get(2), b"z");
    let mut w = Vec::new();
    a.write(&mut w);
    let mut back = Array::new(Str::new());
    back.read(&mut Reader::new(&w), 3).unwrap();
    assert_eq!(back.range(2), 1..3);
    assert_eq!(back.inner().len(), 3);
}

#[test]
fn array_bad_offsets() {
    let mut off = Vec::new();
    for v in [2u64, 1] {
        off.extend_from_slice(&v.to_le_bytes());
    }
    off.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0]);
    let mut a = Array::new(Num::<u8>::new());
    assert!(matches!(
        a.read(&mut Reader::new(&off), 2),
        Err(DecodeError::Corrupt(_))
    ));
    // The offsets claim more inner rows than the input can hold.
    let huge = (1u64 << 40).to_le_bytes();
    assert!(matches!(
        a.read(&mut Reader::new(&huge), 1),
        Err(DecodeError::NeedMore(_))
    ));
    assert!(matches!(
        a.read(&mut Reader::new(&[]), usize::MAX),
        Err(DecodeError::Corrupt(m)) if m.contains("overflows")
    ));
}

#[test]
fn nested_prefix_order_array_of_lowcard() {
    // Array(LowCardinality(String)): the LC keys-version prefix comes before the offsets.
    let ty = crate::codec::types::parse("Array(LowCardinality(String))").unwrap();
    let mut c = AnyColumn::for_type(&ty).unwrap();
    let mut bytes = 1u64.to_le_bytes().to_vec();
    bytes.extend_from_slice(&2u64.to_le_bytes()); // offsets: [2]
    bytes.extend_from_slice(&lc_bytes(LC_FLAGS | 0x400, &[b"p", b"q"], &[1, 0], 2));
    let mut r = Reader::new(&bytes);
    c.read_prefix(&mut r).unwrap();
    c.read(&mut r, 1).unwrap();
    assert_eq!(r.remaining(), 0);
    let mut w = Vec::new();
    c.write_prefix(&mut w);
    c.write(&mut w);
    assert_eq!(w, bytes);
}

#[test]
fn for_type_maps_and_rejects() {
    use crate::codec::types::parse;
    for (t, want) in [
        ("Int8", "Num<i8>"),
        ("Bool", "Num<u8>"),
        ("Date", "Num<u16>"),
        ("Decimal(9, 2)", "Num<i32>"),
        ("Decimal(18, 2)", "Num<i64>"),
        ("Decimal(38, 2)", "Num<i128>"),
        ("DateTime64(3)", "Num<i64>"),
        ("IPv4", "Num<u32>"),
        ("UInt128", "Num<u128>"),
        ("Int256", "Num<chconn::types::I256>"),
        ("Decimal(39, 2)", "Num<chconn::types::I256>"),
        ("IPv6", "FixedStr(16)"),
        ("FixedString(5)", "FixedStr(5)"),
        ("String", "Str"),
        ("UUID", "Uuid"),
    ] {
        let ty = parse(t).unwrap();
        let c = AnyColumn::for_type(&ty).unwrap();
        assert_eq!(c.type_name(), want, "{t}");
        assert!(c.accepts(&ty));
    }
    let ty = parse("Array(Nullable(String))").unwrap();
    let c = AnyColumn::for_type(&ty).unwrap();
    assert!(c.accepts(&ty));
    assert!(!c.accepts(&parse("Array(String)").unwrap()));
    let ty = parse("LowCardinality(Nullable(String))").unwrap();
    assert!(AnyColumn::for_type(&ty).unwrap().accepts(&ty));
    let ty = parse("Map(String, Nullable(UInt8))").unwrap();
    let c = AnyColumn::for_type(&ty).unwrap();
    assert_eq!(c.type_name(), "Map<Str, Nullable<Num<u8>>>");
    assert!(c.accepts(&ty));
    let ty = parse("Map(String, Tuple(a UInt8, b String))").unwrap();
    let c = AnyColumn::for_type(&ty).unwrap();
    assert_eq!(c.type_name(), "Map<Str, Tuple<Num<u8>, Str>>");
    assert!(c.accepts(&ty));
}

#[test]
fn column_set_impls() {
    let mut a = Num::<u8>::new();
    let mut b = Str::new();
    a.push(1);
    b.push(b"x");
    {
        let mut set = (&mut a, &mut b);
        assert_eq!(set.count(), 2);
        assert_eq!(set.get(1).len(), 1);
        set.get_mut(0).clear();
    }
    assert!(a.is_empty());

    let mut v = vec![AnyColumn::U8(Num::new()), AnyColumn::Str(Str::new())];
    assert_eq!(ColumnSet::count(&v), 2);
    assert_eq!(v.get(1).type_name(), "Str");
    v.get_mut(0).clear();
    assert_eq!(ColumnSet::count(&v[..]), 2);

    let mut c = Uuid::new();
    let mut dynv: Vec<&mut dyn Column> = vec![&mut a, &mut c];
    assert_eq!(dynv.count(), 2);
    assert_eq!(dynv.get(1).type_name(), "Uuid");
    dynv.get_mut(0).clear();

    let (mut c1, mut c2, mut c3, mut c4) = (
        Num::<u8>::new(),
        Num::<u8>::new(),
        Num::<u8>::new(),
        Num::<u8>::new(),
    );
    let t4 = (&mut c1, &mut c2, &mut c3, &mut c4);
    assert_eq!(t4.count(), 4);
    assert_eq!(t4.get(3).type_name(), "Num<u8>");
}

#[test]
#[should_panic]
fn column_set_out_of_range_panics() {
    let mut a = Num::<u8>::new();
    let _ = (&mut a,).get(1);
}

#[test]
fn lowcard_nullable_push_default_roundtrips_as_null() {
    let mut c = LowCardinality::new(Nullable::new(Str::new()));
    c.push_default();
    c.push_default();
    assert_eq!((c.keys(), c.dict().len()), (&[0, 0][..], 1));
    let mut w = Vec::new();
    c.write_prefix(&mut w);
    c.write(&mut w);
    let mut back = LowCardinality::new(Nullable::new(Str::new()));
    let mut r = Reader::new(&w);
    back.read_prefix(&mut r).unwrap();
    back.read(&mut r, 2).unwrap();
    assert_eq!(r.remaining(), 0);
    assert!((0..2).all(|i| back.dict().is_null(back.key(i))));
}

#[test]
fn lowcard_repeated_push_default_does_not_grow_dictionary() {
    let mut c = LowCardinality::new(Str::new());
    for _ in 0..5 {
        c.push_default();
    }
    assert_eq!((c.keys(), c.dict().len()), (&[0; 5][..], 1));
    assert_eq!(c.get(3), b"");
}

#[test]
fn str_get_str_after_read() {
    let rows: [&[u8]; 5] = [b"ab", "é€😀".as_bytes(), b"", &[0x80; 200], b"z"];
    // All valid UTF-8 (short rows): whole-buffer path.
    let mut src = Str::new();
    rows.iter().take(3).for_each(|r| src.push(r));
    src.push(b"z");
    let mut w = Vec::new();
    src.write(&mut w);
    let mut s = Str::new();
    s.read(&mut Reader::new(&w), 4).unwrap();
    let got: Vec<&str> = (0..4).map(|i| s.get_str(i).unwrap()).collect();
    assert_eq!(got, ["ab", "é€😀", "", "z"]);
    // Pushing after a read keeps the rows and still validates per row.
    s.push(&[0xff]);
    assert_eq!(s.get_str(1).unwrap(), "é€😀");
    assert!(s.get_str(4).unwrap_err().to_string().contains("row 4"));
    // An invalid row (and a two-byte length prefix) makes the buffer invalid:
    // each row is checked on its own.
    let mut src = Str::new();
    rows.iter().for_each(|r| src.push(r));
    let mut w = Vec::new();
    src.write(&mut w);
    let mut s = Str::new();
    s.read(&mut Reader::new(&w), 5).unwrap();
    assert_eq!(s.get_str(1).unwrap(), "é€😀");
    assert_eq!(s.get_str(4).unwrap(), "z");
    assert!(s.get_str(3).unwrap_err().to_string().contains("row 3"));
}

#[test]
fn str_failed_read_leaves_an_empty_column() {
    let mut s = Str::new();
    s.read(&mut Reader::new(&[1, b'a']), 1).unwrap();
    let mut w = vec![5];
    w.extend_from_slice(b"hello");
    w.extend_from_slice(&[3, b'x']); // row 1 is short
    assert!(matches!(
        s.read(&mut Reader::new(&w), 2),
        Err(DecodeError::NeedMore(2))
    ));
    assert_eq!(s.len(), 0);
    assert_eq!(s.iter().count(), 0);
    // A corrupt length fails the same way.
    s.read(&mut Reader::new(&[1, b'a']), 1).unwrap();
    let mut bad = vec![0xff; 10];
    bad.push(0x02);
    assert!(matches!(
        s.read(&mut Reader::new(&bad), 1),
        Err(DecodeError::Corrupt(_))
    ));
    assert_eq!(s.len(), 0);
}

#[test]
fn str_valid_buffer_with_a_split_character() {
    // `02 'a' C2 | 80 01 'x'x128`: the whole buffer is valid UTF-8 because
    // the length `80 01` completes row 0's `C2`, but row 0 alone is not.
    let mut w = vec![2, b'a', 0xc2, 0x80, 0x01];
    w.extend_from_slice(&[b'x'; 128]);
    assert!(std::str::from_utf8(&w).is_ok());
    let mut s = Str::new();
    s.read(&mut Reader::new(&w), 2).unwrap();
    assert!(matches!(s.data, string::Wire::Utf8(_)));
    assert!(s.get_str(0).unwrap_err().to_string().contains("row 0"));
    assert_eq!(s.get_str(1).unwrap(), "x".repeat(128));
}

/// A row of 128 bytes or more has a length prefix of two bytes, which is
/// not UTF-8. Valid rows are still checked once, when the column is read,
/// not on every `get_str`; invalid ones fail as before, and the column
/// writes back the bytes it read.
#[test]
fn str_long_valid_rows_are_not_validated_per_lookup() {
    let long = "é".repeat(1 << 19); // 1 MiB
    let mut src = Str::new();
    src.push(b"y");
    src.push(long.as_bytes());
    let mut w = Vec::new();
    src.write(&mut w);
    let mut s = Str::new();
    s.read(&mut Reader::new(&w), 2).unwrap();
    string::VALIDATED.with(|n| n.set(0));
    for _ in 0..1000 {
        assert_eq!(s.get_str(1).unwrap().len(), long.len());
    }
    assert_eq!(s.get_str(0).unwrap(), "y");
    let validated = string::VALIDATED.with(|n| n.get());
    assert!(validated < long.len(), "{validated} bytes validated");
    let mut back = Vec::new();
    s.write(&mut back);
    assert_eq!(back, w);
    // Rows pushed after the read keep the bytes before them.
    s.push(b"z");
    src.push(b"z");
    let (mut back, mut want) = (Vec::new(), Vec::new());
    s.write(&mut back);
    src.write(&mut want);
    assert_eq!(back, want);
    assert_eq!(s.get_str(1).unwrap(), long);

    // An invalid row is reported as before.
    let mut src = Str::new();
    src.push(b"\xff");
    src.push(long.as_bytes());
    let mut w = Vec::new();
    src.write(&mut w);
    s.read(&mut Reader::new(&w), 2).unwrap();
    assert_eq!(
        s.get_str(0).unwrap_err().to_string(),
        "corrupt data: row 0: String is not valid UTF-8: \
         invalid utf-8 sequence of 1 bytes from index 0"
    );
    assert_eq!(s.get_str(1).unwrap(), long);

    // A length written in more bytes than it needs (5 as `85 00`) comes
    // back as it was.
    let mut w = vec![0x85, 0x00];
    w.extend_from_slice(b"hello");
    w.extend_from_slice(&[0x80, 0x01]);
    w.extend_from_slice(&[b'x'; 128]);
    s.read(&mut Reader::new(&w), 2).unwrap();
    assert_eq!(s.get_str(0).unwrap(), "hello");
    let mut back = Vec::new();
    s.write(&mut back);
    assert_eq!(back, w);
}

/// The bytes put aside for masked length prefixes are kept from block to
/// block, as the rest of the column's allocations are.
#[test]
fn str_masked_prefixes_reuse_their_allocation() {
    let long = [b'x'; 200];
    let block = |longs: usize| {
        let mut src = Str::new();
        (0..longs).for_each(|_| src.push(&long));
        let mut w = Vec::new();
        src.write(&mut w);
        w
    };
    let mut s = Str::new();
    s.read(&mut Reader::new(&block(16)), 16).unwrap();
    s.read(&mut Reader::new(&block(1)), 1).unwrap();
    let string::Wire::Masked(_, prefixes) = &s.data else {
        panic!("not masked")
    };
    assert_eq!(prefixes.len(), 2);
    assert!(prefixes.capacity() >= 32, "{}", prefixes.capacity());

    // Also when the column is cleared between reads, as one in a Nullable is.
    let block = |longs: usize| {
        let mut src = Nullable::new(Str::new());
        (0..longs).for_each(|_| src.push_with(|s| s.push(&long)));
        let mut w = Vec::new();
        src.write(&mut w);
        w
    };
    let mut n = Nullable::new(Str::new());
    n.read(&mut Reader::new(&block(16)), 16).unwrap();
    n.read(&mut Reader::new(&block(1)), 1).unwrap();
    let string::Wire::Masked(_, prefixes) = &n.inner().data else {
        panic!("not masked")
    };
    assert!(prefixes.capacity() >= 32, "{}", prefixes.capacity());
    assert_eq!(n.inner().get(0), long);
}

/// Spans are `u32`: string data past 4 GiB is a limit error, raised from
/// the length claim alone, before the body arrives or anything is reserved.
#[test]
fn str_span_overflow_is_limit() {
    let mut w = Vec::new();
    crate::codec::write::put_uvarint(&mut w, 3);
    w.extend_from_slice(b"abc");
    // Starts past the first row, so it ends past u32::MAX.
    crate::codec::write::put_uvarint(&mut w, u64::from(u32::MAX));
    w.extend_from_slice(b"short body");
    let mut s = Str::new();
    let e = s.read(&mut Reader::new(&w), 2).unwrap_err();
    assert!(
        matches!(e, DecodeError::Limit { max, .. } if max == u64::from(u32::MAX)),
        "{e:?}"
    );
    assert_eq!((s.len(), s.data.capacity()), (0, 0));
}

/// Every prefix width: the spans `push` computes before writing match the
/// bytes it writes.
#[test]
fn str_push_spans_match_prefix_widths() {
    let mut s = Str::new();
    let lens = [0, 1, 127, 128, 16_383, 16_384, 2_097_152];
    for &n in &lens {
        s.push(&vec![b'x'; n]);
    }
    for (i, &n) in lens.iter().enumerate() {
        assert_eq!(s.get(i).len(), n);
    }
    let mut w = Vec::new();
    s.write(&mut w);
    let mut back = Str::new();
    back.read(&mut Reader::new(&w), lens.len()).unwrap();
    assert!(
        lens.iter()
            .enumerate()
            .all(|(i, &n)| back.get(i).len() == n)
    );
}

#[test]
fn fixed_str_zero_is_usage() {
    assert!(matches!(
        AnyColumn::for_type(&ChType::FixedString(0)),
        Err(Error::Usage(_))
    ));
    // Nested too: the check is on the element type.
    let nested = ChType::Nullable(Box::new(ChType::FixedString(0)));
    assert!(matches!(AnyColumn::for_type(&nested), Err(Error::Usage(_))));
    assert!(AnyColumn::for_type(&ChType::FixedString(1)).is_ok());
    assert!(std::panic::catch_unwind(|| FixedStr::new(0)).is_err());
}

#[test]
fn wide_decimal_fixture() {
    check_fixture("wide_decimal");
}

#[test]
fn i256_display_parse_extremes() {
    use crate::types::{I256, U256};
    let min = "-57896044618658097711785492504343953926634992332820282019728792003956564819968";
    let max = "57896044618658097711785492504343953926634992332820282019728792003956564819967";
    let umax = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
    for (v, s) in [(I256::MIN, min), (I256::MAX, max)] {
        assert_eq!(v.to_string(), s);
        assert_eq!(s.parse::<I256>().unwrap(), v);
    }
    assert_eq!(U256::MAX.to_string(), umax);
    assert_eq!(umax.parse::<U256>().unwrap(), U256::MAX);
    assert_eq!(I256::from(0).to_string(), "0");
    assert_eq!(I256::from(-1).to_string(), "-1");
    assert_eq!(I256::from(-1).0, [0xff; 32]);
    assert_eq!("-0".parse::<I256>().unwrap(), I256::from(0));
    assert_eq!(U256::from(u128::MAX).to_string(), u128::MAX.to_string());
    assert_eq!(i128::try_from(I256::from(i128::MIN)), Ok(i128::MIN));
    assert!(i128::try_from(I256::MAX).is_err());
    assert!(
        i128::try_from(
            "170141183460469231731687303715884105728"
                .parse::<I256>()
                .unwrap()
        )
        .is_err()
    );

    // One past each end, junk and empty input.
    assert!(
        "57896044618658097711785492504343953926634992332820282019728792003956564819968"
            .parse::<I256>()
            .is_err()
    );
    assert!(
        "-57896044618658097711785492504343953926634992332820282019728792003956564819969"
            .parse::<I256>()
            .is_err()
    );
    assert!(
        "115792089237316195423570985008687907853269984665640564039457584007913129639936"
            .parse::<U256>()
            .is_err()
    );
    assert!("-1".parse::<U256>().is_err());
    assert!("".parse::<I256>().is_err() && "-".parse::<I256>().is_err());
    assert!("12a".parse::<U256>().is_err());

    // Signed numeric order, not byte order.
    let (neg, zero, one) = (I256::from(-1), I256::from(0), I256::from(1));
    assert!(neg < zero && zero < one && I256::MIN < I256::MAX && I256::MIN < neg);
    assert!(U256::from(1) < U256::MAX);
}

#[test]
fn wide_serde_lengths() {
    use crate::types::U256;
    use serde::de::IntoDeserializer;
    use serde::de::value::{Error, SeqDeserializer};
    let ok: Result<U256, Error> =
        serde::Deserialize::deserialize(SeqDeserializer::new([7u8; 32].into_iter()));
    assert_eq!(ok.unwrap(), U256([7; 32]));
    for n in [31usize, 33] {
        let r: Result<U256, Error> =
            serde::Deserialize::deserialize(SeqDeserializer::new(vec![7u8; n].into_iter()));
        assert!(r.is_err(), "{n}");
        let r: Result<U256, Error> =
            serde::Deserialize::deserialize(vec![7u8; n].as_slice().into_deserializer());
        assert!(r.is_err(), "{n} bytes");
    }
}

#[test]
fn bf16_rounding() {
    use crate::types::Bf16;
    assert_eq!(Bf16::from_f32(1.0), Bf16(0x3f80));
    assert_eq!(Bf16::from_f32(1.0).to_f32(), 1.0);
    // The low 16 bits are dropped, never rounded.
    assert_eq!(Bf16::from_f32(f32::from_bits(0x3f80_8000)), Bf16(0x3f80));
    assert_eq!(Bf16::from_f32(f32::from_bits(0x3f80_8001)), Bf16(0x3f80));
    assert_eq!(Bf16::from_f32(f32::from_bits(0x3f80_ffff)), Bf16(0x3f80));
    assert_eq!(Bf16::from_f32(f32::from_bits(0x3f81_8000)), Bf16(0x3f81));
    assert_eq!(Bf16::from_f32(1.1), Bf16(0x3f8c));
    assert_eq!(Bf16(0x3f8c).to_f32(), 1.09375);
    assert!(Bf16::from_f32(f32::NAN).to_f32().is_nan());
    assert!(
        Bf16::from_f32(f32::from_bits(0x7f80_0001))
            .to_f32()
            .is_nan()
    );
    assert_eq!(Bf16::from_f32(f32::INFINITY), Bf16(0x7f80));
    assert_eq!(Bf16::from_f32(f32::NEG_INFINITY), Bf16(0xff80));
    assert_eq!(Bf16::from_f32(f32::MAX), Bf16(0x7f7f));
}

#[test]
fn time_interval_simple_aggregate_columns() {
    use crate::codec::types::{IntervalKind, parse};
    use crate::types::{Bf16, I256, U256};

    let cases = [
        ("Time", 4usize),
        ("Time64(3)", 8),
        ("IntervalDay", 8),
        ("SimpleAggregateFunction(sum, UInt64)", 8),
        ("SimpleAggregateFunction(max, Int256)", 32),
        ("Int256", 32),
        ("UInt256", 32),
        ("BFloat16", 2),
        ("Decimal(76, 20)", 32),
        ("Decimal(39, 0)", 32),
    ];
    for (name, width) in cases {
        let ty = parse(name).unwrap();
        let mut col = AnyColumn::for_type(&ty).unwrap();
        assert!(col.accepts(&ty), "{name}");
        let bytes: Vec<u8> = (0..3 * width).map(|i| (i * 7 + 1) as u8).collect();
        col.read(&mut Reader::new(&bytes), 3).unwrap();
        assert_eq!(col.len(), 3, "{name}");
        let mut out = Vec::new();
        col.write(&mut out);
        assert_eq!(out, bytes, "{name}");
        assert_eq!(col.encoded_len(), bytes.len());
    }
    assert!(matches!(
        AnyColumn::for_type(&ChType::Interval(IntervalKind::Year)),
        Ok(AnyColumn::I64(_))
    ));
    assert!(matches!(
        AnyColumn::for_type(&ChType::Time),
        Ok(AnyColumn::I32(_))
    ));

    // A typed column encodes and decodes to the same values.
    let mut c = Num::<I256>::new();
    c.push(I256::from(-5));
    c.push(I256::MIN);
    let mut w = Vec::new();
    c.write(&mut w);
    let mut d = Num::<I256>::new();
    d.read(&mut Reader::new(&w), 2).unwrap();
    assert_eq!(d.values(), c.values());
    let mut c = Num::<U256>::new();
    c.push(U256::MAX);
    let mut w = Vec::new();
    c.write(&mut w);
    let mut d = Num::<U256>::new();
    d.read(&mut Reader::new(&w), 1).unwrap();
    assert_eq!(d.values(), &[U256::MAX]);
    let mut c = Num::<Bf16>::new();
    c.push(Bf16::from_f32(1.5));
    let mut w = Vec::new();
    c.write(&mut w);
    assert_eq!(w, [0xc0, 0x3f]);

    // Schema checks see through SimpleAggregateFunction.
    let saf = parse("SimpleAggregateFunction(sum, Int64)").unwrap();
    assert!(Num::<i64>::new().accepts(&saf));
    assert!(!Num::<i32>::new().accepts(&saf));
    assert!(
        AnyColumn::for_type(&parse("Array(SimpleAggregateFunction(sum, Int64))").unwrap())
            .unwrap()
            .accepts(&parse("Array(SimpleAggregateFunction(sum, Int64))").unwrap())
    );
    // Every typed column that accepts a type accepts it inside one.
    let saf = |t: &str| parse(&format!("SimpleAggregateFunction(any, {t})")).unwrap();
    let cols: [(&dyn Column, &str); 9] = [
        (&Str::new(), "String"),
        (&FixedStr::new(3), "FixedString(3)"),
        (&FixedStr::new(16), "IPv6"),
        (&Uuid::new(), "UUID"),
        (&Nothing::new(), "Nothing"),
        (&Nullable::new(Str::new()), "Nullable(String)"),
        (&LowCardinality::new(Str::new()), "LowCardinality(String)"),
        (
            &Map::new(Str::new(), Num::<u8>::new()),
            "Map(String, UInt8)",
        ),
        (&Array::new(Uuid::new()), "Array(UUID)"),
    ];
    for (c, t) in cols {
        assert!(c.accepts(&parse(t).unwrap()), "{t}");
        assert!(c.accepts(&saf(t)), "{t}");
    }
}

#[test]
fn time64_precision_is_bounded() {
    assert!(matches!(
        AnyColumn::for_type(&ChType::Time64(9)),
        Ok(AnyColumn::I64(_))
    ));
    match AnyColumn::for_type(&ChType::Time64(10)) {
        Err(Error::Unsupported(m)) => assert!(m.contains("Time64"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn nothing_roundtrip() {
    let mut c = Nothing::new();
    c.push();
    c.push_default();
    c.push();
    assert_eq!(c.len(), 3);
    let mut w = Vec::new();
    c.write(&mut w);
    assert_eq!(w, [0x30; 3]);
    assert_eq!(c.encoded_len(), 3);

    // Any placeholder byte is accepted on read.
    let mut d = Nothing::new();
    let mut r = Reader::new(&[0x30, 0, 0xff]);
    d.read(&mut r, 3).unwrap();
    assert_eq!(d.len(), 3);
    d.truncate(1);
    assert_eq!(d.len(), 1);
    d.clear();
    assert!(d.is_empty());

    // Too few bytes, and a huge claim, fail without allocating.
    assert!(matches!(
        d.read(&mut Reader::new(&[0; 2]), 3),
        Err(DecodeError::NeedMore(_))
    ));
    assert!(matches!(
        d.read(&mut Reader::new(&[0; 4]), 1 << 40),
        Err(DecodeError::NeedMore(_))
    ));

    assert!(c.accepts(&ChType::Nothing));
    assert!(!c.accepts(&ChType::UInt8));
    assert_eq!(c.type_name(), "Nothing");
    for t in ["Nothing", "Nullable(Nothing)", "Array(Nothing)"] {
        let t = crate::codec::types::parse(t).unwrap();
        assert!(AnyColumn::for_type(&t).unwrap().accepts(&t), "{t}");
    }
}

#[test]
fn for_type_builds_json() {
    use crate::codec::types::parse;
    for t in [
        "JSON",
        "JSON(a UInt8)",
        "Array(JSON)",
        "Nullable(JSON)",
        "JSON(max_dynamic_paths=3, max_dynamic_types=2, `a.b` Array(String), SKIP c, SKIP REGEXP 'x')",
    ] {
        let t = parse(t).unwrap();
        let c = AnyColumn::for_type(&t).unwrap();
        assert!(c.accepts(&t), "{t}");
    }
    let AnyColumn::Json(j) =
        AnyColumn::for_type(&parse("JSON(b UInt8, a String)").unwrap()).unwrap()
    else {
        panic!()
    };
    assert_eq!(j.type_name(), "JSON(a String, b UInt8)");
    assert!(!j.accepts(&parse("JSON(a String)").unwrap()));
    assert!(!j.accepts(&parse("JSON(max_dynamic_paths=1, a String, b UInt8)").unwrap()));
    // A typed path with no column is that type's error.
    assert!(matches!(
        AnyColumn::for_type(&parse("JSON(a Tuple())").unwrap()),
        Err(Error::Unsupported(_))
    ));
}

fn variant_of(ty: &str) -> Variant {
    match AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap()).unwrap() {
        AnyColumn::Variant(v) => *v,
        c => panic!("{ty}: {c:?}"),
    }
}

/// Row `i` as `Type value`, or `NULL`.
fn variant_cell(v: &Variant, i: usize) -> String {
    let Some(d) = v.discriminator(i) else {
        return "NULL".into();
    };
    let o = v.offset(i);
    match v.variant(d) {
        AnyColumn::I8(n) => format!("Int8 {}", n.values()[o]),
        AnyColumn::U8(n) => format!("UInt8 {}", n.values()[o]),
        AnyColumn::I64(n) => format!("Int64 {}", n.values()[o]),
        AnyColumn::U64(n) => format!("UInt64 {}", n.values()[o]),
        AnyColumn::Str(s) => format!("String {}", s.get_str(o).unwrap()),
        AnyColumn::Array(a) => match a.inner() {
            AnyColumn::U8(n) => format!("Array(UInt8) {:?}", &n.values()[a.range(o)]),
            AnyColumn::LowCardinality(l) => {
                let AnyColumn::Str(dict) = l.dict() else {
                    panic!("dictionary {:?}", l.dict())
                };
                let items: Vec<_> = a
                    .range(o)
                    .map(|j| dict.get_str(l.key(j)).unwrap())
                    .collect();
                format!("Array(LowCardinality(String)) {items:?}")
            }
            c => panic!("array of {c:?}"),
        },
        AnyColumn::LowCardinality(l) => {
            let AnyColumn::Str(dict) = l.dict() else {
                panic!("dictionary {:?}", l.dict())
            };
            format!("LowCardinality(String) {}", dict.get_str(l.key(o)).unwrap())
        }
        c => panic!("no cell form for {c:?}"),
    }
}

fn variant_cells(v: &Variant) -> Vec<String> {
    (0..v.len()).map(|i| variant_cell(v, i)).collect()
}

#[test]
fn variant_push_by_type_name() {
    let mut v = variant_of("Variant(String, Int64, Array(UInt8))");
    v.push("Int64", |c| {
        let AnyColumn::I64(n) = c else { panic!() };
        n.push(-2);
        Ok(())
    })
    .unwrap();
    v.push_null();
    v.push("Array(UInt8)", |c| {
        let AnyColumn::Array(a) = c else { panic!() };
        a.push_with(|c| {
            let AnyColumn::U8(n) = c else { panic!() };
            n.push(1);
            n.push(2);
        });
        Ok(())
    })
    .unwrap();
    v.push("String", |c| {
        let AnyColumn::Str(s) = c else { panic!() };
        s.push_str("s");
        Ok(())
    })
    .unwrap();
    assert_eq!(
        variant_cells(&v),
        ["Int64 -2", "NULL", "Array(UInt8) [1, 2]", "String s"]
    );
    let ds: Vec<_> = (0..4).map(|i| v.discriminator(i)).collect();
    assert_eq!(ds, [Some(1), None, Some(0), Some(2)]);

    // An unknown member names the type; a failed or wrong push is rolled back.
    let e = v.push("UInt8", |_| Ok(())).unwrap_err();
    assert!(
        matches!(&e, Error::Usage(m) if m.contains("UInt8")),
        "{e:?}"
    );
    let e = v
        .push("Int64", |c| {
            let AnyColumn::I64(n) = c else { panic!() };
            n.push(7);
            Err(Error::Usage("no".into()))
        })
        .unwrap_err();
    assert!(matches!(&e, Error::Usage(m) if m == "no"), "{e:?}");
    let e = v.push("String", |_| Ok(())).unwrap_err();
    assert!(
        matches!(&e, Error::Usage(m) if m.contains("from 1 to 1")),
        "{e:?}"
    );
    let e = v
        .push("Int64", |c| {
            let AnyColumn::I64(n) = c else { panic!() };
            n.push(7);
            n.push(8);
            Ok(())
        })
        .unwrap_err();
    assert!(
        matches!(&e, Error::Usage(m) if m.contains("from 1 to 3")),
        "{e:?}"
    );
    assert_eq!(v.len(), 4);
    let lens: Vec<_> = (0..3).map(|d| v.variant(d).len()).collect();
    assert_eq!(lens, [1, 1, 1]);
    assert!(v.consistent());
}

#[test]
fn variant_roundtrips_through_prefix_and_data() {
    let ty = crate::codec::types::parse("Variant(String, Array(LowCardinality(String)))").unwrap();
    let mut v = variant_of("Variant(String, Array(LowCardinality(String)))");
    v.push("Array(LowCardinality(String))", |c| {
        let AnyColumn::Array(a) = c else { panic!() };
        a.push_with(|c| {
            let AnyColumn::LowCardinality(l) = c else {
                panic!()
            };
            for x in [b"a", b"a", b"b"] {
                assert!(l.push_bytes(x));
            }
        });
        Ok(())
    })
    .unwrap();
    v.push("String", |c| {
        let AnyColumn::Str(s) = c else { panic!() };
        s.push_str("x");
        Ok(())
    })
    .unwrap();
    v.push_default();
    let mut w = Vec::new();
    v.write_prefix(&mut w);
    v.write(&mut w);
    // Basic discriminators mode, then the LowCardinality keys version.
    assert_eq!(w[..16], [0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
    assert!(
        v.encoded_len() >= w.len() - 16,
        "{} vs {}",
        v.encoded_len(),
        w.len()
    );
    let AnyColumn::Variant(mut back) = AnyColumn::for_type(&ty).unwrap() else {
        panic!()
    };
    let mut r = Reader::new(&w);
    back.read_prefix(&mut r).unwrap();
    back.read(&mut r, 3).unwrap();
    assert_eq!(r.remaining(), 0);
    assert_eq!(variant_cells(&back), variant_cells(&v));
    assert_eq!(
        variant_cells(&back),
        [
            r#"Array(LowCardinality(String)) ["a", "a", "b"]"#,
            "String x",
            "NULL"
        ]
    );
    let AnyColumn::Array(a) = back.variant(0) else {
        panic!()
    };
    let AnyColumn::LowCardinality(l) = a.inner() else {
        panic!()
    };
    let AnyColumn::Str(dict) = l.dict() else {
        panic!()
    };
    assert_eq!(l.keys(), &[0, 0, 1]);
    assert_eq!(dict.iter().collect::<Vec<_>>(), [&b"a"[..], b"b"]);
    assert!(back.accepts(&ty));
    assert!(AnyColumn::Variant(back.clone()).accepts(&ty));
    assert!(!back.accepts(&crate::codec::types::parse("Variant(String, Array(String))").unwrap()));
    assert!(!back.accepts(&crate::codec::types::parse("Variant(String)").unwrap()));
    assert!(!back.accepts(&ChType::String));
    assert_eq!(back.type_name(), "Variant<Array<LowCardinality<Str>>, Str>");
}

#[test]
fn variant_truncate_and_clear() {
    let mut v = variant_of("Variant(UInt8, String)");
    let u8_ = |x| {
        move |c: &mut AnyColumn| {
            let AnyColumn::U8(n) = c else { panic!() };
            n.push(x);
            Ok(())
        }
    };
    let str_ = |x: &'static str| {
        move |c: &mut AnyColumn| {
            let AnyColumn::Str(s) = c else { panic!() };
            s.push_str(x);
            Ok(())
        }
    };
    v.push("UInt8", u8_(1)).unwrap();
    v.push("String", str_("a")).unwrap();
    v.push_null();
    v.push("String", str_("b")).unwrap();
    assert_eq!(
        (0..4).map(|i| v.offset(i)).collect::<Vec<_>>(),
        [0, 0, 0, 1]
    );
    v.truncate(2);
    assert_eq!(variant_cells(&v), ["UInt8 1", "String a"]);
    assert_eq!((v.variant(0).len(), v.variant(1).len()), (1, 1));
    // Truncating to the current length keeps every row and value.
    v.truncate(2);
    assert_eq!(variant_cells(&v), ["UInt8 1", "String a"]);
    v.clear();
    assert_eq!((v.len(), v.variant(0).len(), v.variant(1).len()), (0, 0, 0));
}

#[test]
fn variant_read_offsets_and_inconsistent_member() {
    let mut v = variant_of("Variant(UInt8)");
    v.read(&mut Reader::new(&[0, 255, 0, 5, 6]), 3).unwrap();
    assert!(v.consistent());
    assert_eq!(variant_cells(&v), ["UInt8 5", "NULL", "UInt8 6"]);
    assert_eq!((v.offset(0), v.offset(1), v.offset(2)), (0, 0, 1));

    // A member that is inconsistent itself: a Tuple row with one element.
    let mut v = variant_of("Variant(Tuple(UInt8, String))");
    v.push("Tuple(UInt8, String)", |c| {
        let AnyColumn::Tuple(t) = c else { panic!() };
        let AnyColumn::U8(n) = &mut t.columns_mut()[0] else {
            panic!()
        };
        n.push(1);
        Ok(())
    })
    .unwrap();
    assert!(!v.consistent());
    v.truncate(0);
    assert!(v.consistent());
}

#[test]
fn variant_bad_discriminator_is_corrupt() {
    let mut v = variant_of("Variant(UInt8)");
    v.read(&mut Reader::new(&[0, 255, 9]), 2).unwrap();
    assert!(matches!(
        v.read(&mut Reader::new(&[1, 7]), 2),
        Err(DecodeError::Corrupt(m)) if m.contains("discriminator 1")
    ));
    // The failed read leaves an empty column, not stale rows.
    assert_eq!((v.len(), v.variant(0).len()), (0, 0));
    assert!(v.consistent());
    // Short input: the discriminators, then a member's rows.
    assert!(matches!(
        v.read(&mut Reader::new(&[0]), 2),
        Err(DecodeError::NeedMore(1))
    ));
    assert!(matches!(
        v.read(&mut Reader::new(&[0, 0, 7]), 2),
        Err(DecodeError::NeedMore(1))
    ));
    let e = v
        .read_prefix(&mut Reader::new(&1u64.to_le_bytes()))
        .unwrap_err();
    assert!(
        matches!(&e, DecodeError::Unsupported(m)
            if m == "compact Variant discriminators are not supported \
                     (servers send the basic mode in Native)"),
        "{e:?}"
    );
    assert!(matches!(Error::from(e), Error::Unsupported(_)));
    assert!(matches!(
        v.read_prefix(&mut Reader::new(&2u64.to_le_bytes())),
        Err(DecodeError::Corrupt(_))
    ));
    assert!(matches!(
        v.read_prefix(&mut Reader::new(&[0; 7])),
        Err(DecodeError::NeedMore(1))
    ));
}

/// Where `name`'s data starts in a Native block: just after its name and type.
fn column_data_at(native: &[u8], name: &str, ty: &str) -> usize {
    let mut head = Vec::new();
    crate::codec::write::put_string(&mut head, name.as_bytes());
    crate::codec::write::put_string(&mut head, ty.as_bytes());
    let at = native.windows(head.len()).position(|w| w == head).unwrap();
    at + head.len()
}

/// Reads column `name` of `rows` rows from the fixture; checks it ends where
/// the column `next` begins (or the data ends) and writes back byte-exact.
fn fixture_variant_column(
    native: &[u8],
    name: &str,
    ty: &str,
    next: Option<&str>,
    rows: usize,
) -> AnyColumn {
    let start = column_data_at(native, name, ty);
    let mut col = AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap()).unwrap();
    let mut r = Reader::new(&native[start..]);
    col.read_prefix(&mut r).unwrap();
    col.read(&mut r, rows).unwrap();
    let end = start + r.position();
    match next {
        Some(next) => {
            let mut next_head = Vec::new();
            crate::codec::write::put_string(&mut next_head, next.as_bytes());
            assert!(
                native[end..].starts_with(&next_head),
                "{name} ends before {next}"
            );
        }
        None => assert_eq!(end, native.len(), "{name} ends the data"),
    }
    assert_eq!(col.len(), rows);
    assert!(col.consistent());
    let mut w = Vec::new();
    col.write_prefix(&mut w);
    col.write(&mut w);
    assert_eq!(w, native[start..end], "{name} re-encodes byte-exact");
    col
}

#[test]
fn variant_dynamic_json_fixture_variant() {
    let native = std::fs::read(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/native/variant_dynamic_json.native"),
    )
    .unwrap();
    let v = fixture_variant_column(
        &native,
        "v",
        "Variant(Array(UInt8), String, UInt64)",
        Some("d"),
        6,
    );
    let AnyColumn::Variant(v) = &v else { panic!() };
    assert_eq!(
        variant_cells(v),
        [
            "NULL",
            "String hello",
            "UInt64 18446744073709551615",
            "Array(UInt8) [1, 2, 3]",
            "UInt64 0",
            "UInt64 0",
        ]
    );
    let av = fixture_variant_column(&native, "av", "Array(Variant(Int8, String))", Some("td"), 6);
    let AnyColumn::Array(av) = &av else { panic!() };
    let AnyColumn::Variant(inner) = av.inner() else {
        panic!()
    };
    let rows: Vec<Vec<String>> = (0..6)
        .map(|i| av.range(i).map(|j| variant_cell(inner, j)).collect())
        .collect();
    let want: [&[&str]; 6] = [&[], &["String a", "NULL"], &["Int8 5"], &[], &[], &[]];
    assert_eq!(rows, want);
}

fn read_fixture(name: &str) -> Vec<u8> {
    std::fs::read(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("testdata/native/{name}.native")),
    )
    .unwrap()
}

/// The server's `SELECT toUInt8(number) AS id, <'a' | 'b' | number * 1000 |
/// NULL>::Variant(LowCardinality(String), UInt64) AS v FROM numbers(7)`.
#[test]
fn variant_lowcard_fixture() {
    let native = read_fixture("variant_lowcard");
    let v = fixture_variant_column(
        &native,
        "v",
        "Variant(LowCardinality(String), UInt64)",
        None,
        7,
    );
    let AnyColumn::Variant(v) = &v else { panic!() };
    assert_eq!(
        variant_cells(v),
        [
            "LowCardinality(String) a",
            "UInt64 1000",
            "NULL",
            "LowCardinality(String) b",
            "UInt64 4000",
            "NULL",
            "LowCardinality(String) a",
        ]
    );
}

/// Decodes `block` (an `id` column, then the Variant `v`) whole, then fed to
/// the stream decoder one byte at a time, with and without committing
/// finished columns; both give the same rows.
fn variant_block_byte_by_byte(block: &[u8], rows: usize) {
    block_byte_by_byte(block, rows, |c| {
        let AnyColumn::Variant(v) = c else { panic!() };
        variant_cells(v)
    });
}

/// Decodes `block` whole, then fed to the stream decoder one byte at a time,
/// with and without committing finished columns; `cells` of column 1 must
/// agree.
fn block_byte_by_byte(block: &[u8], rows: usize, cells: fn(&AnyColumn) -> Vec<String>) {
    use crate::codec::block::{BlockOpts, decode_block_any, decode_block_any_resume};
    use crate::codec::stream::StreamDecoder;
    const NATIVE: BlockOpts = BlockOpts {
        revision: 0,
        with_info: false,
    };
    let (mut whole, mut schema) = (Vec::new(), None);
    assert_eq!(
        decode_block_any(&mut Reader::new(block), NATIVE, &mut whole, &mut schema),
        Ok(rows)
    );
    let want = cells(&whole[1]);

    for commit in [false, true] {
        let mut d = StreamDecoder::new();
        let (mut cols, mut schema, mut partial) = (Vec::new(), None, None);
        let mut got = None;
        for b in block {
            d.buffer_mut().extend_from_slice(&[*b]);
            d.mark_idle();
            if let Some(rows) = d
                .try_decode(|r| {
                    decode_block_any_resume(r, NATIVE, &mut cols, &mut schema, &mut partial)
                })
                .unwrap()
            {
                got = Some(rows);
            }
            if let (true, Some(p)) = (commit, partial.as_mut()) {
                d.commit(p.commit());
            }
        }
        assert_eq!(got, Some(rows), "commit {commit}");
        assert!(d.buffer_mut().is_empty());
        assert_eq!(cells(&cols[1]), want, "commit {commit}");
    }
}

/// The `variant_dynamic_json` fixture's `id` and `v` columns as a block of
/// their own, and the whole `variant_lowcard` fixture.
#[test]
fn variant_fixture_byte_by_byte() {
    let native = read_fixture("variant_dynamic_json");
    let mut end_head = Vec::new();
    crate::codec::write::put_string(&mut end_head, b"d");
    crate::codec::write::put_string(&mut end_head, b"Dynamic(max_types=2)");
    let end = native
        .windows(end_head.len())
        .position(|w| w == end_head)
        .unwrap();
    assert_eq!(native[..2], [7, 6]);
    let mut block = vec![2, 6];
    block.extend_from_slice(&native[2..end]);
    variant_block_byte_by_byte(&block, 6);

    variant_block_byte_by_byte(&read_fixture("variant_lowcard"), 7);
}

// ---- Dynamic and shared values ----

/// Row `i` of any column, for comparing; Variant and Dynamic rows carry
/// their type, shared values are decoded.
fn any_cell(c: &AnyColumn, i: usize) -> String {
    let join = |v: Vec<String>| v.join(", ");
    match c {
        AnyColumn::I8(n) => n.values()[i].to_string(),
        AnyColumn::U8(n) | AnyColumn::Bool(n) => n.values()[i].to_string(),
        AnyColumn::I16(n) => n.values()[i].to_string(),
        AnyColumn::U16(n) => n.values()[i].to_string(),
        AnyColumn::I32(n) => n.values()[i].to_string(),
        AnyColumn::U32(n) => n.values()[i].to_string(),
        AnyColumn::I64(n) => n.values()[i].to_string(),
        AnyColumn::U64(n) => n.values()[i].to_string(),
        AnyColumn::F64(n) => n.values()[i].to_string(),
        AnyColumn::Bf16(n) => n.values()[i].to_string(),
        AnyColumn::Str(s) => String::from_utf8_lossy(s.get(i)).into_owned(),
        AnyColumn::FixedStr(s) => String::from_utf8_lossy(s.get(i)).into_owned(),
        AnyColumn::Nothing(_) => "NULL".into(),
        AnyColumn::Nullable(n) if n.is_null(i) => "NULL".into(),
        AnyColumn::Nullable(n) => any_cell(n.inner(), i),
        AnyColumn::LowCardinality(l) => any_cell(l.dict(), l.key(i)),
        AnyColumn::Array(a) => format!(
            "[{}]",
            join(a.range(i).map(|j| any_cell(a.inner(), j)).collect())
        ),
        AnyColumn::Map(m) => format!(
            "{{{}}}",
            join(
                m.range(i)
                    .map(|j| format!("{}: {}", any_cell(m.keys(), j), any_cell(m.values(), j)))
                    .collect()
            )
        ),
        AnyColumn::Tuple(t) => format!(
            "({})",
            join(t.columns().iter().map(|c| any_cell(c, i)).collect())
        ),
        AnyColumn::Variant(v) => match v.discriminator(i) {
            None => "NULL".into(),
            Some(d) => format!(
                "{} {}",
                v.names()[usize::from(d)],
                any_cell(v.variant(d), v.offset(i))
            ),
        },
        AnyColumn::Dynamic(d) => dyn_cell(d, i),
        AnyColumn::Json(j) => json_cell(j, i),
        c => panic!("no cell form for {c:?}"),
    }
}

fn dyn_cell(d: &Dynamic, i: usize) -> String {
    match d.get(i) {
        DynValue::Null => "NULL".into(),
        DynValue::Typed { ty, col, row } => format!("{ty} {}", any_cell(col, row)),
        DynValue::Shared(b) => {
            let (ty, col) = decode_shared(b).unwrap();
            assert_eq!(col.len(), 1);
            format!("{ty} {}", any_cell(&col, 0))
        }
    }
}

fn dyn_cells(c: &AnyColumn) -> Vec<String> {
    let AnyColumn::Dynamic(d) = c else {
        panic!("not a Dynamic: {c:?}")
    };
    (0..d.len()).map(|i| dyn_cell(d, i)).collect()
}

fn dynamic_of(ty: &str) -> Dynamic {
    match AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap()).unwrap() {
        AnyColumn::Dynamic(d) => *d,
        c => panic!("{ty}: {c:?}"),
    }
}

/// Writes prefix and data, reads them back into a new column of `ty`.
fn dyn_roundtrip(d: &Dynamic, ty: &str) -> (Vec<u8>, Dynamic) {
    let mut w = Vec::new();
    d.write_prefix(&mut w);
    d.write(&mut w);
    let mut out = dynamic_of(ty);
    let mut r = Reader::new(&w);
    out.read_prefix(&mut r).unwrap();
    out.read(&mut r, d.len()).unwrap();
    assert_eq!(r.remaining(), 0);
    (w, out)
}

fn le64(n: u64) -> Vec<u8> {
    n.to_le_bytes().to_vec()
}

fn wire_str(s: &[u8]) -> Vec<u8> {
    let mut w = Vec::new();
    crate::codec::write::put_string(&mut w, s);
    w
}

/// Reads prefix and `rows` rows of `bytes` into a Dynamic of `ty`.
fn read_dynamic(ty: &str, bytes: &[u8], rows: usize) -> Result<Dynamic, DecodeError> {
    let mut d = dynamic_of(ty);
    let mut r = Reader::new(bytes);
    d.read_prefix(&mut r)?;
    d.read(&mut r, rows)?;
    assert_eq!(r.remaining(), 0, "all of the input read");
    Ok(d)
}

#[test]
fn dynamic_push_adds_a_member_per_type_in_server_order() {
    let mut d = dynamic_of("Dynamic");
    let s = |v: &'static str| {
        move |c: &mut AnyColumn| {
            let AnyColumn::Str(s) = c else { panic!() };
            s.push_str(v);
            Ok(())
        }
    };
    d.push("String", s("a")).unwrap();
    d.push("Int64", |c| {
        let AnyColumn::I64(n) = c else { panic!() };
        n.push(1);
        Ok(())
    })
    .unwrap();
    d.push_null();
    d.push("Array(Nullable(Int8))", |c| {
        let AnyColumn::Array(a) = c else { panic!() };
        a.push_with(|inner| {
            let AnyColumn::Nullable(n) = inner else {
                panic!()
            };
            n.push_null();
            n.push_with(|v| {
                let AnyColumn::I8(v) = v else { panic!() };
                v.push(1);
            });
        });
        Ok(())
    })
    .unwrap();
    // Any spelling the parser reads finds the member.
    d.push("String", s("b")).unwrap();
    d.push(" String ", s("c")).unwrap();
    let want = [
        "String a",
        "Int64 1",
        "NULL",
        "Array(Nullable(Int8)) [NULL, 1]",
        "String b",
        "String c",
    ];
    let cells = |d: &Dynamic| -> Vec<String> { (0..d.len()).map(|i| dyn_cell(d, i)).collect() };
    assert_eq!(cells(&d), want);
    assert!(d.consistent());

    // Types it cannot hold, and a failing or miscounting `f`, change nothing.
    for t in ["NoSuchType", "SharedVariant"] {
        assert!(
            matches!(d.push(t, |_| Ok(())), Err(Error::Unsupported(_))),
            "{t}"
        );
    }
    for t in [
        "Nullable(Int32)",
        "LowCardinality(Nullable(String))",
        "Variant(String)",
        "Dynamic",
        "Nothing",
        "Array(",
    ] {
        assert!(
            matches!(d.push(t, |_| Ok(())), Err(Error::Usage(m)) if m.contains("Dynamic cannot hold")),
            "{t}"
        );
    }
    assert!(matches!(
        d.push("UInt8", |_| Err(Error::Usage("no".into()))),
        Err(Error::Usage(m)) if m == "no"
    ));
    assert!(matches!(d.push("UInt8", |_| Ok(())), Err(Error::Usage(_))));
    assert!(matches!(d.push("String", |_| Ok(())), Err(Error::Usage(_))));
    assert_eq!(cells(&d), want);
    assert!(d.consistent());

    let (bytes, out) = dyn_roundtrip(&d, "Dynamic");
    assert_eq!(cells(&out), want);
    // V1, max_types and count both 3 (as the server writes them), the types
    // in the server's order, Variant's mode.
    let mut prefix = le64(1);
    prefix.extend([3, 3]);
    for t in ["Array(Nullable(Int8))", "Int64", "String"] {
        prefix.extend(wire_str(t.as_bytes()));
    }
    prefix.extend(le64(0));
    assert_eq!(bytes[..prefix.len()], prefix);
    // Discriminators: SharedVariant sorts between Int64 and String.
    assert_eq!(bytes[prefix.len()..prefix.len() + 6], [3, 1, 255, 0, 3, 3]);
    assert_eq!(out.type_name(), "Dynamic");
    assert!(out.accepts(&ChType::Dynamic { max_types: None }));
    assert!(out.accepts(&ChType::Dynamic {
        max_types: Some(32)
    }));
    assert!(!out.accepts(&ChType::Dynamic { max_types: Some(3) }));

    // After clear the type list starts over; a truncate drops emptied types.
    d.clear();
    d.push("Int64", |c| {
        let AnyColumn::I64(n) = c else { panic!() };
        n.push(7);
        Ok(())
    })
    .unwrap();
    d.push("String", s("x")).unwrap();
    d.truncate(1);
    let (bytes, out) = dyn_roundtrip(&d, "Dynamic");
    assert_eq!(cells(&out), ["Int64 7"]);
    let mut prefix = le64(1);
    prefix.extend([1, 1]);
    prefix.extend(wire_str(b"Int64"));
    assert!(bytes.starts_with(&prefix), "{bytes:?}");
}

/// A block may hold more types than `max_types` (the server moves the rest
/// to the shared variant), up to the 254 its discriminators can name.
#[test]
fn dynamic_push_past_max_types() {
    let mut d = dynamic_of("Dynamic(max_types=1)");
    let int = |v: i64| {
        move |c: &mut AnyColumn| {
            let AnyColumn::I64(n) = c else { panic!() };
            n.push(v);
            Ok(())
        }
    };
    d.push("Int64", int(1)).unwrap();
    d.push("String", |c| {
        let AnyColumn::Str(s) = c else { panic!() };
        s.push_str("x");
        Ok(())
    })
    .unwrap();
    d.push("Int64", int(2)).unwrap();
    assert_eq!(d.type_name(), "Dynamic(max_types=1)");
    let (bytes, out) = dyn_roundtrip(&d, "Dynamic(max_types=1)");
    assert_eq!(
        (0..out.len())
            .map(|i| dyn_cell(&out, i))
            .collect::<Vec<_>>(),
        ["Int64 1", "String x", "Int64 2"]
    );
    assert_eq!(bytes[8..10], [2, 2]);

    let mut d = dynamic_of("Dynamic(max_types=0)");
    d.push("Int64", int(1)).unwrap();
    d.push_null();
    assert_eq!(dyn_roundtrip(&d, "Dynamic(max_types=0)").0[8..10], [1, 1]);

    let mut d = dynamic_of("Dynamic");
    let fixed = |n: usize| {
        move |c: &mut AnyColumn| {
            let AnyColumn::FixedStr(s) = c else { panic!() };
            s.push(&vec![b'a'; n]);
            Ok(())
        }
    };
    for n in 1..=254 {
        d.push(&format!("FixedString({n})"), fixed(n)).unwrap();
    }
    let e = d.push("FixedString(255)", fixed(255)).unwrap_err();
    assert!(
        matches!(&e, Error::Usage(m) if m.contains("at most 254 types")),
        "{e}"
    );
    assert_eq!(d.len(), 254);
    assert!(d.consistent());
}

#[test]
fn dynamic_reads_v2_and_rejects_flattened() {
    // Variant(Int8, SharedVariant): rows Int8 -2, then NULL.
    let mut v2 = le64(2);
    v2.push(1);
    v2.extend(wire_str(b"Int8"));
    v2.extend(le64(0));
    v2.extend([0, 255, 0xfe]);
    let d = read_dynamic("Dynamic", &v2, 2).unwrap();
    assert_eq!(
        (0..2).map(|i| dyn_cell(&d, i)).collect::<Vec<_>>(),
        ["Int8 -2", "NULL"]
    );
    // Written back as V1.
    let (bytes, _) = dyn_roundtrip(&d, "Dynamic");
    assert_eq!(bytes[..10], [1, 0, 0, 0, 0, 0, 0, 0, 1, 1]);

    let mut d = dynamic_of("Dynamic");
    let e = d.read_prefix(&mut Reader::new(&le64(3))).unwrap_err();
    assert!(
        matches!(&e, DecodeError::Unsupported(m)
            if m.contains("output_format_native_use_flattened_dynamic_and_json_serialization")),
        "{e:?}"
    );
    assert!(matches!(Error::from(e), Error::Unsupported(_)));
    assert!(matches!(
        d.read_prefix(&mut Reader::new(&le64(4))),
        Err(DecodeError::Corrupt(_))
    ));
}

/// A V1 Dynamic of no types of its own: every row is in the shared variant.
fn all_shared(values: &[Vec<u8>]) -> Vec<u8> {
    let mut w = le64(1);
    w.extend([0, 0]);
    w.extend(le64(0));
    w.extend(std::iter::repeat_n(0, values.len()));
    for v in values {
        w.extend(wire_str(v));
    }
    w
}

#[test]
fn dynamic_reads_values_from_the_shared_variant() {
    let s = |v: &[u8]| wire_str(v);
    let cat = |parts: &[&[u8]]| parts.concat();
    let values: Vec<Vec<u8>> = vec![
        cat(&[&[0x0a], &[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]]),
        cat(&[&[0x15], &s(b"hi")]),
        vec![0x1e, 0x23, 0x09, 2, 0, 5, 0, 0, 0, 1],
        cat(&[
            &[0x2c],
            &s(b"Point"),
            &1.5f64.to_le_bytes(),
            &0f64.to_le_bytes(),
        ]),
        cat(&[&[0x17, 1], &s(b"a"), &[0xff, 0xff]]),
        cat(&[&[0x12], &s(b"UTC"), &[1, 0, 0, 0]]),
        vec![0x22, 0x06, 3, 0, 0, 0, 0, 0, 0, 0],
        vec![0x2a, 2, 0x09, 0x15, 0, 7, 0, 0, 0],
        // Variant members given out of order still find their values.
        cat(&[&[0x2a, 2, 0x15, 0x09, 0], &s(b"q")]),
        cat(&[&[0x20, 2], &s(b"x"), &[0x01], &s(b"y"), &[0x2d, 9, 1]]),
        cat(&[&[0x27, 0x15, 0x02, 1], &s(b"k"), &[4, 0]]),
        vec![0x16, 2, 0x61, 0x62],
        vec![0x19, 9, 2, 0x83, 0xff, 0xff, 0xff],
        cat(&[&[0x26, 0x23, 0x15, 0], &s(b"lc")]),
        vec![0x26, 0x23, 0x15, 1],
        cat(&[&[0x1e, 0x26, 0x15, 2], &s(b"a"), &s(b"b")]),
        cat(&[&[0x2f, 1], &s(b"n"), &[0x01, 2, 3, 4]]),
        vec![0x1e, 0x00, 3],
        cat(&[&[0x2b, 0x20, 0x15], &s(b"in")]),
        vec![0x32, 0xff, 0xff, 0xff, 0xff],
        vec![0x34, 3, 5, 0, 0, 0, 0, 0, 0, 0],
        vec![0x31, 0x80, 0x3f],
        vec![0x00],
    ];
    let d = read_dynamic("Dynamic(max_types=0)", &all_shared(&values), values.len()).unwrap();
    let got: Vec<String> = (0..d.len()).map(|i| dyn_cell(&d, i)).collect();
    assert_eq!(
        got,
        [
            "Int64 -2",
            "String hi",
            "Array(Nullable(Int32)) [5, NULL]",
            "Point (1.5, 0)",
            "Enum8('a' = -1) -1",
            "DateTime('UTC') 1",
            "IntervalDay 3",
            "Variant(Int32, String) Int32 7",
            "Variant(String, Int32) String q",
            "Tuple(x UInt8, y Bool) (9, 1)",
            "Map(String, UInt16) {k: 4}",
            "FixedString(2) ab",
            "Decimal(9, 2) -125",
            "LowCardinality(Nullable(String)) lc",
            "LowCardinality(Nullable(String)) NULL",
            "Array(LowCardinality(String)) [a, b]",
            "Array(Tuple(n UInt8)) [(3), (4)]",
            "Array(Nothing) [NULL, NULL, NULL]",
            "Dynamic String in",
            "Time -1",
            "Time64(3) 5",
            "BFloat16 1",
            "Nothing NULL",
        ]
    );
    // Shared values are read back unchanged.
    let (bytes, _) = dyn_roundtrip(&d, "Dynamic(max_types=0)");
    assert_eq!(bytes, all_shared(&values));
}

#[test]
fn shared_value_unknown_type_is_unsupported() {
    let unsupported = |b: &[u8], name: &str| {
        let e = decode_shared(b).unwrap_err();
        assert!(
            matches!(&e, Error::Unsupported(m) if m.contains(name)),
            "{b:?}: {e}"
        );
    };
    unsupported(&[0x25, 0], "AggregateFunction");
    unsupported(&[0x2e, 0], "SimpleAggregateFunction");
    unsupported(&[0x21], "Set");
    unsupported(&[0x24], "Function");
    unsupported(&[0x36, 0x0d, 4], "binary type 0x36");
    unsupported(&[0x33], "binary type 0x33");
    unsupported(&[0xff], "binary type 0xff");
    unsupported(&[0x1e, 0x1f, 0, 0], "Tuple()");
    let mut custom = vec![0x2c];
    custom.extend(wire_str(b"Foo(1)"));
    unsupported(&custom, "Foo(1)");
    // A JSON path of a type with no column.
    unsupported(
        &[0x30, 0, 0x80, 0x08, 0x20, 0, 0, 0, 1, 1, b'a', 0x25, 0],
        "AggregateFunction",
    );
    // A Dynamic type is named with its max_types unless it is the default.
    for (bytes, name) in [
        (&[0x1e, 0x2b, 0x20, 0][..], "Array(Dynamic)"),
        (&[0x1e, 0x2b, 0x05, 0][..], "Array(Dynamic(max_types=5))"),
    ] {
        let (t, col) = decode_shared(bytes).unwrap();
        assert_eq!(t.to_string(), name);
        assert_eq!(any_cell(&col, 0), "[]");
    }
}

/// A precision or scale the server never sends is an error, as in a type name.
#[test]
fn shared_value_precision_and_scale_out_of_range_are_corrupt() {
    for b in [
        &[0x13, 10][..],                  // DateTime64(10)
        &[0x14, 10, 3, b'U', b'T', b'C'], // DateTime64(10, 'UTC')
        &[0x34, 10],                      // Time64(10)
        &[0x19, 0, 0],                    // Decimal32 of no digits
        &[0x19, 10, 0],                   // Decimal32 of 10 digits
        &[0x1a, 12, 13],                  // scale past precision
        &[0x1c, 77, 0],                   // Decimal256 of 77 digits
        &[0x1a, 9, 2],                    // Decimal64 of 9 digits, a Decimal32's
        &[0x1b, 18, 2],                   // Decimal128 of 18 digits
        &[0x1c, 38, 2],                   // Decimal256 of 38 digits
    ] {
        let e = decode_shared(b).unwrap_err();
        assert!(
            matches!(&e, Error::Corrupt(m) if m.contains("invalid binary type")),
            "{b:?}: {e}"
        );
    }
}

/// A FixedString wider than the server allows (0xFFFFFF) is an error, not a
/// panic or an allocation of its width.
#[test]
fn shared_value_fixed_string_too_wide_is_an_error() {
    use crate::codec::write::{put_string, put_uvarint};
    for n in [1u64 << 63, 1 << 40, 0x0100_0000] {
        for tags in [&[0x23, 0x16][..], &[0x26, 0x23, 0x16]] {
            // Nullable(FixedString(n)) and LowCardinality(Nullable(..)): NULL.
            let mut b = tags.to_vec();
            put_uvarint(&mut b, n);
            b.push(1);
            let e = decode_shared(&b).unwrap_err();
            assert!(matches!(e, Error::Limit { .. }), "{n}: {e}");
        }
        // The same type by name.
        let mut b = vec![0x2c];
        put_string(&mut b, format!("Nullable(FixedString({n}))").as_bytes());
        b.push(1);
        let e = decode_shared(&b).unwrap_err();
        assert!(matches!(e, Error::Limit { .. }), "{n}: {e}");
    }
    let mut b = vec![0x16];
    put_uvarint(&mut b, 0xFF_FFFF);
    assert!(matches!(
        decode_shared(&b),
        Err(Error::Corrupt(m)) if m.contains("truncated")
    ));
}

#[test]
fn shared_value_hostile_input_is_an_error() {
    let corrupt = |b: &[u8]| {
        let e = decode_shared(b).unwrap_err();
        assert!(matches!(e, Error::Corrupt(_)), "{b:?}: {e}");
    };
    let huge = [0x80, 0x80, 0x80, 0x80, 0x80, 0x20]; // 2^40
    corrupt(&[]);
    corrupt(&[0x0a, 1]); // Int64 of one byte
    corrupt(&[0x07, 1, 2]); // bytes after the value
    corrupt(&[0x1e, 0x07, 5, 1]); // 5 elements, 1 byte
    corrupt(&[&[0x1e, 0x00][..], &huge].concat()); // Array(Nothing)
    corrupt(&[&[0x27, 0x00, 0x00][..], &huge].concat()); // Map(Nothing, Nothing)
    corrupt(&[&[0x15][..], &huge].concat()); // a String longer than the value
    corrupt(&[&[0x17][..], &huge].concat()); // Enum8 values
    corrupt(&[&[0x1f][..], &huge].concat()); // Tuple elements
    corrupt(&[0x2a, 1, 0x07, 1]); // Variant discriminator past its members
    corrupt(&[0x22, 11, 0, 0, 0, 0, 0, 0, 0, 0]); // Interval kind
    corrupt(&[0x2b, 255]); // Dynamic(max_types=255)
    corrupt(&[0x2b, 0x20, 0x15, 5, b'a']); // a short value inside a Dynamic
    assert!(matches!(
        decode_shared(&[0x1e, 0x00, 3]),
        Ok((ChType::Array(_), _))
    ));

    // Nesting past 32, in the type and through Dynamic values, is a Limit.
    let limit = |b: &[u8]| {
        let e = decode_shared(b).unwrap_err();
        assert!(
            matches!(
                e,
                Error::Limit {
                    what: "type nesting depth",
                    ..
                }
            ),
            "{e}"
        );
    };
    let mut deep = vec![0x1e; 40];
    deep.extend([0x07, 0]);
    limit(&deep);
    let mut deep: Vec<u8> = std::iter::repeat_n([0x2b, 0x20], 40).flatten().collect();
    deep.extend([0x07, 1]);
    limit(&deep);
    let mut deep: Vec<u8> = vec![0x2c];
    let name = format!("{}UInt8{}", "Array(".repeat(40), ")".repeat(40));
    deep.extend(wire_str(name.as_bytes()));
    limit(&deep);
}

#[test]
fn dynamic_hostile_prefix_is_an_error() {
    let v1 = |max: u8, names: &[&[u8]]| {
        let mut w = le64(1);
        w.push(max);
        w.push(names.len() as u8);
        for n in names {
            w.extend(wire_str(n));
        }
        w.extend(le64(0));
        w
    };
    let read = |b: &[u8]| {
        let mut d = dynamic_of("Dynamic");
        d.read_prefix(&mut Reader::new(b))
    };
    // max_types past the server's 254, or fewer than the types listed.
    let mut w = le64(1);
    w.extend([0xff, 0x01, 0]);
    assert!(matches!(read(&w), Err(DecodeError::Limit { .. })));
    assert!(matches!(
        read(&v1(1, &[b"Int8", b"String"])),
        Err(DecodeError::Corrupt(m)) if m.contains("more than its max_types")
    ));
    let mut w = le64(2);
    w.extend([0xff, 0x01]);
    assert!(matches!(read(&w), Err(DecodeError::Corrupt(_))));
    // V2 gives no max_types: a block may list more types than the type's.
    let mut w = le64(2);
    w.push(2);
    w.extend(wire_str(b"Int8"));
    w.extend(wire_str(b"String"));
    w.extend(le64(0));
    let mut d = dynamic_of("Dynamic(max_types=1)");
    d.read_prefix(&mut Reader::new(&w)).unwrap();
    // A name longer than the type parser takes, or nested past 32.
    let mut w = le64(1);
    w.extend([2, 1]);
    w.extend([0x80, 0x80, 0x80, 0x80, 0x80, 0x20]);
    assert!(matches!(
        read(&w),
        Err(DecodeError::Limit {
            what: "type string length",
            ..
        })
    ));
    let deep = format!("{}UInt8{}", "Array(".repeat(40), ")".repeat(40));
    assert!(matches!(
        read(&v1(1, &[deep.as_bytes()])),
        Err(DecodeError::Limit {
            what: "type nesting depth",
            ..
        })
    ));
    assert!(matches!(
        read(&v1(2, &[b"Int8", b"Int8"])),
        Err(DecodeError::Corrupt(m)) if m.contains("twice")
    ));
    assert!(matches!(
        read(&v1(1, &[b"Tuple()"])),
        Err(DecodeError::Unsupported(_))
    ));
    assert!(matches!(
        read(&v1(1, &[b"Int8("])),
        Err(DecodeError::Corrupt(_))
    ));
    // Short input while streaming is NeedMore, at every cut.
    let full = v1(2, &[b"Int8", b"String"]);
    for cut in 0..full.len() {
        assert!(
            matches!(read(&full[..cut]), Err(DecodeError::NeedMore(_))),
            "cut {cut}"
        );
    }
    assert_eq!(read(&full), Ok(()));
    // A shared variant cell cut short is NeedMore; a discriminator past the
    // members is Corrupt.
    let values = vec![vec![0x15, 2, b'h', b'i']];
    let block = all_shared(&values);
    for cut in 0..block.len() {
        assert!(
            matches!(
                read_dynamic("Dynamic(max_types=0)", &block[..cut], 1),
                Err(DecodeError::NeedMore(_))
            ),
            "cut {cut}"
        );
    }
    let mut bad = block.clone();
    bad[18] = 1;
    assert!(matches!(
        read_dynamic("Dynamic(max_types=0)", &bad, 1),
        Err(DecodeError::Corrupt(_))
    ));
}

#[test]
fn dynamic_types_change_between_blocks() {
    // Block A: Int64 1, String x, NULL.
    let mut a = le64(1);
    a.extend([2, 2]);
    a.extend(wire_str(b"Int64"));
    a.extend(wire_str(b"String"));
    a.extend(le64(0));
    a.extend([0, 2, 255]); // Int64, SharedVariant, String
    a.extend(le64(1));
    a.extend(wire_str(b"x"));
    // Block B: Float64 2.5, shared String z, Array(UInt8) [1, 2], NULL.
    let mut b = le64(1);
    b.extend([2, 2]);
    b.extend(wire_str(b"Array(UInt8)"));
    b.extend(wire_str(b"Float64"));
    b.extend(le64(0));
    b.extend([1, 2, 0, 255]); // Array(UInt8), Float64, SharedVariant
    b.extend(le64(2));
    b.extend([1, 2]);
    b.extend(2.5f64.to_le_bytes());
    b.extend(wire_str(&[0x15, 1, b'z']));

    let mut d = dynamic_of("Dynamic");
    let encode = |d: &Dynamic| {
        let mut w = Vec::new();
        d.write_prefix(&mut w);
        d.write(&mut w);
        w
    };
    let cells = |d: &Dynamic| (0..d.len()).map(|i| dyn_cell(d, i)).collect::<Vec<_>>();
    for (bytes, rows, want) in [
        (&a, 3, &["Int64 1", "String x", "NULL"][..]),
        (
            &b,
            4,
            &["Float64 2.5", "String z", "Array(UInt8) [1, 2]", "NULL"][..],
        ),
        (&a, 3, &["Int64 1", "String x", "NULL"][..]),
    ] {
        let mut r = Reader::new(bytes);
        d.read_prefix(&mut r).unwrap();
        d.read(&mut r, rows).unwrap();
        assert_eq!(r.remaining(), 0);
        assert_eq!(cells(&d), want);
        assert!(d.consistent());
        // Nothing of the block before: the same bytes back.
        assert_eq!(encode(&d), *bytes);
    }
}

/// The server's `shared_json_dynamic` fixture: Dynamic(max_types=0) columns
/// whose values are all in the shared variant.
#[test]
fn shared_json_dynamic_fixture() {
    let native = read_fixture("shared_json_dynamic");
    let d = fixture_variant_column(&native, "d", "Dynamic(max_types=0)", Some("dj"), 1);
    assert_eq!(
        dyn_cells(&d),
        ["Map(String, Dynamic) {k: String v, n: NULL}"]
    );
    let dj = fixture_variant_column(&native, "dj", "Dynamic(max_types=0)", None, 1);
    let AnyColumn::Dynamic(dj) = &dj else {
        panic!()
    };
    let DynValue::Shared(_) = dj.get(0) else {
        panic!("{:?}", dj.get(0))
    };
    assert_eq!(
        dyn_cell(dj, 0),
        "JSON(max_dynamic_paths=0, t UInt8) {t: UInt8 5, u: String w}"
    );
    let j = fixture_variant_column(&native, "j", "JSON(max_dynamic_paths=0)", Some("d"), 1);
    // Both paths in shared data: an Array(JSON) of values whose paths are
    // in their own shared data, and an Int64.
    assert_eq!(
        any_cell(&j, 0),
        "{a: Array(JSON(max_dynamic_types=16, max_dynamic_paths=0)) \
         [{b: Int64 1}, {c: Array(Nullable(String)) [x]}], d.e: Int64 1}"
    );
}

#[test]
fn variant_dynamic_json_fixture_dynamic() {
    let native = read_fixture("variant_dynamic_json");
    let d = fixture_variant_column(&native, "d", "Dynamic(max_types=2)", Some("j"), 6);
    assert_eq!(
        dyn_cells(&d),
        [
            "NULL",
            "Int64 42",
            "String text",
            "Array(Int64) [1, 2]",
            "Bool 1",
            "Date 18262",
        ]
    );
    let td = fixture_variant_column(&native, "td", "Tuple(x Int8, y Dynamic)", Some("mj"), 6);
    let cells: Vec<String> = (0..6).map(|i| any_cell(&td, i)).collect();
    assert_eq!(
        cells,
        [
            "(1, NULL)",
            "(-1, String s)",
            "(2, Float64 3.25)",
            "(0, Array(String) [u])",
            "(0, NULL)",
            "(0, NULL)",
        ]
    );
}

/// The `variant_dynamic_json` fixture's `id` and `d` columns as a block of
/// their own, and the `shared_json_dynamic` fixture's `d` alone.
#[test]
fn dynamic_fixture_byte_by_byte() {
    let native = read_fixture("variant_dynamic_json");
    let head = |name: &str, ty: &str| {
        let mut h = wire_str(name.as_bytes());
        h.extend(wire_str(ty.as_bytes()));
        native.windows(h.len()).position(|w| w == h).unwrap()
    };
    let v = head("v", "Variant(Array(UInt8), String, UInt64)");
    let d = head("d", "Dynamic(max_types=2)");
    let j = head("j", "JSON(max_dynamic_paths=2, `a.b` UInt32)");
    let mut block = vec![2, 6];
    block.extend_from_slice(&native[2..v]);
    block.extend_from_slice(&native[d..j]);
    block_byte_by_byte(&block, 6, dyn_cells);

    // `id` from the first fixture (one row of 0) before the other's `d`.
    let shared = read_fixture("shared_json_dynamic");
    let at = |name: &[u8]| {
        let h = wire_str(name);
        shared.windows(h.len()).position(|w| w == h).unwrap()
    };
    let (d, dj) = (at(b"d"), at(b"dj"));
    let mut block = vec![2, 1];
    block.extend(wire_str(b"id"));
    block.extend(wire_str(b"UInt8"));
    block.push(0);
    block.extend_from_slice(&shared[d..dj]);
    block_byte_by_byte(&block, 1, dyn_cells);
}

#[test]
fn dynamic_push_into_a_read_block_reads_back() {
    // A read block of one type with max_types 1, as the server writes it.
    let mut b = le64(1);
    b.extend([1, 1]);
    b.extend(wire_str(b"Int64"));
    b.extend(le64(0));
    b.push(0); // Int64, SharedVariant
    b.extend(le64(5));
    let mut d = read_dynamic("Dynamic", &b, 1).unwrap();
    d.push("String", |c| {
        let AnyColumn::Str(s) = c else { panic!() };
        s.push_str("x");
        Ok(())
    })
    .unwrap();
    d.push_null();
    let (bytes, out) = dyn_roundtrip(&d, "Dynamic");
    assert_eq!(bytes[8..10], [2, 2]);
    assert_eq!(
        (0..out.len())
            .map(|i| dyn_cell(&out, i))
            .collect::<Vec<_>>(),
        ["Int64 5", "String x", "NULL"]
    );
}

#[test]
fn shared_value_elements_of_no_bytes_are_bounded_as_a_whole() {
    use crate::codec::write::put_uvarint;
    let started = std::time::Instant::now();
    // Array(Array(Nothing)): 300 elements of 2^20 each, a whole value of a
    // few hundred bytes; each count alone is within the 2^20 cap.
    let mut b = vec![0x1e, 0x1e, 0x00];
    put_uvarint(&mut b, 300);
    for _ in 0..300 {
        put_uvarint(&mut b, 1 << 20);
    }
    assert!(b.len() < 1500);
    assert!(matches!(
        decode_shared(&b),
        Err(Error::Corrupt(m)) if m == "binary value has more elements than its bytes allow"
    ));
    // Map(Nothing, Map(Nothing, Nothing)), nested the same way.
    let mut b = vec![0x27, 0x00, 0x27, 0x00, 0x00];
    put_uvarint(&mut b, 300);
    for _ in 0..300 {
        put_uvarint(&mut b, 1 << 19);
    }
    assert!(matches!(decode_shared(&b), Err(Error::Corrupt(_))));
    // Array(Tuple(Nothing)) nested in an Array.
    let mut b = vec![0x1e, 0x1e, 0x1f, 1, 0x00];
    put_uvarint(&mut b, 1000);
    for _ in 0..1000 {
        put_uvarint(&mut b, 1 << 12);
    }
    assert!(matches!(decode_shared(&b), Err(Error::Corrupt(_))));
    // Array(Tuple(Nothing x 20)) and Map(Tuple(Nothing x 10), Tuple(Nothing
    // x 10)): 2^20 elements, each filling 20 slots.
    for types in [
        [&[0x1e, 0x1f, 20][..], &[0; 20]].concat(),
        [&[0x27, 0x1f, 10][..], &[0; 10], &[0x1f, 10], &[0; 10]].concat(),
    ] {
        let mut b = types;
        put_uvarint(&mut b, 1 << 20);
        let e = decode_shared(&b).map(|_| ()).unwrap_err();
        assert!(matches!(e, Error::Corrupt(_)), "{e}");
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    // Within the budget it still decodes.
    let mut b = vec![0x1e, 0x1e, 0x00, 2, 3, 4];
    let (_, col) = decode_shared(&b).unwrap();
    assert_eq!(
        any_cell(&col, 0),
        "[[NULL, NULL, NULL], [NULL, NULL, NULL, NULL]]"
    );
    b.push(0);
    assert!(decode_shared(&b).is_err());
}

// ---- JSON ----

/// Row `i` of a JSON column: each path with a value, sorted, with its type.
fn json_cell(j: &Json, i: usize) -> String {
    let mut paths: Vec<String> = j.paths().map(String::from).collect();
    paths.extend(
        j.shared(i)
            .map(|(p, _)| String::from_utf8_lossy(p).into_owned()),
    );
    paths.sort();
    let cells: Vec<String> = paths
        .iter()
        .filter_map(|p| match j.get(p, i) {
            JsonValue::Null => None,
            JsonValue::Typed { ty, col, row } => Some(format!("{p}: {ty} {}", any_cell(col, row))),
            JsonValue::Shared(b) => {
                let (ty, col) = decode_shared(b).unwrap();
                Some(format!("{p}: {ty} {}", any_cell(&col, 0)))
            }
        })
        .collect();
    format!("{{{}}}", cells.join(", "))
}

fn json_cells(c: &AnyColumn) -> Vec<String> {
    let AnyColumn::Json(j) = c else {
        panic!("not a JSON: {c:?}")
    };
    (0..j.len()).map(|i| json_cell(j, i)).collect()
}

fn json_of(ty: &str) -> Json {
    match AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap()).unwrap() {
        AnyColumn::Json(j) => *j,
        c => panic!("{ty}: {c:?}"),
    }
}

fn json_bytes(j: &Json) -> Vec<u8> {
    let mut w = Vec::new();
    j.write_prefix(&mut w);
    j.write(&mut w);
    w
}

/// Reads prefix and `rows` rows of `bytes` into a JSON column of `ty`.
fn read_json(ty: &str, bytes: &[u8], rows: usize) -> Result<Json, DecodeError> {
    let mut j = json_of(ty);
    let mut r = Reader::new(bytes);
    j.read_prefix(&mut r)?;
    j.read(&mut r, rows)?;
    assert_eq!(r.remaining(), 0, "all of the input read");
    Ok(j)
}

/// Writes prefix and data, reads them back into a new column of the same type.
fn json_roundtrip(j: &Json) -> (Vec<u8>, Json) {
    let bytes = json_bytes(j);
    let out = read_json(&j.type_name(), &bytes, j.len()).unwrap();
    assert!(out.consistent());
    (bytes, out)
}

fn json_rows(j: &Json) -> Vec<String> {
    (0..j.len()).map(|i| json_cell(j, i)).collect()
}

fn int64(v: i64) -> impl FnOnce(&mut AnyColumn) -> Result<(), Error> {
    move |c| {
        let AnyColumn::I64(n) = c else {
            panic!("{c:?}")
        };
        n.push(v);
        Ok(())
    }
}

fn string(v: &str) -> impl FnOnce(&mut AnyColumn) -> Result<(), Error> + '_ {
    move |c| {
        let AnyColumn::Str(s) = c else {
            panic!("{c:?}")
        };
        s.push_str(v);
        Ok(())
    }
}

#[test]
fn json_push_rows_typed_and_dynamic_paths() {
    let mut j = json_of("JSON(a.b UInt32, n Nullable(String))");
    j.push_row(|r| {
        r.typed("a.b", |c| {
            let AnyColumn::U32(n) = c else { panic!() };
            n.push(7);
            Ok(())
        })?;
        r.dynamic("a.c", "String", string("x"))?;
        r.typed("n", |c| {
            let AnyColumn::Nullable(n) = c else { panic!() };
            n.push_with(|c| {
                let AnyColumn::Str(s) = c else { panic!() };
                s.push_str("y");
            });
            Ok(())
        })?;
        r.dynamic("d", "Array(Int64)", |c| {
            let AnyColumn::Array(a) = c else { panic!() };
            a.push_with(|c| {
                let AnyColumn::I64(n) = c else { panic!() };
                n.extend_from_slice(&[1, 2]);
            });
            Ok(())
        })
    })
    .unwrap();
    j.push_row(|_| Ok(())).unwrap();
    j.push_default();
    j.push_row(|r| {
        r.typed("a.b", |c| {
            let AnyColumn::U32(n) = c else { panic!() };
            n.push(3);
            Ok(())
        })?;
        r.dynamic("e.f.g", "Bool", |c| {
            let AnyColumn::Bool(n) = c else { panic!() };
            n.push(0);
            Ok(())
        })
    })
    .unwrap();
    let want = [
        "{a.b: UInt32 7, a.c: String x, d: Array(Int64) [1, 2], n: Nullable(String) y}",
        "{a.b: UInt32 0, n: Nullable(String) NULL}",
        "{a.b: UInt32 0, n: Nullable(String) NULL}",
        "{a.b: UInt32 3, e.f.g: Bool 0, n: Nullable(String) NULL}",
    ];
    assert_eq!(json_rows(&j), want);
    assert_eq!(
        j.paths().collect::<Vec<_>>(),
        ["a.b", "n", "a.c", "d", "e.f.g"]
    );
    assert!(j.consistent());
    let (bytes, out) = json_roundtrip(&j);
    assert_eq!(json_rows(&out), want);
    // What chconn-ts writes for the same rows.
    let ts = "\
         0000000000000000030303612e63016405652e662e6701000000000000000101\
         06537472696e670000000000000000010000000000000001010c417272617928\
         496e7436342900000000000000000100000000000000010104426f6f6c000000\
         00000000000700000000000000000000000300000000010101017900000001ff\
         ffff017800ffffff020000000000000001000000000000000200000000000000\
         ffffff0000000000000000000000000000000000000000000000000000000000\
         0000000000\
         ";
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, ts);
    // V1, max_dynamic_paths and the count both 3, the paths sorted.
    let mut head = le64(0);
    head.extend([3, 3]);
    for p in [&b"a.c"[..], b"d", b"e.f.g"] {
        head.extend(wire_str(p));
    }
    assert!(bytes.starts_with(&head), "{bytes:?}");
    assert!(matches!(j.get("missing", 0), JsonValue::Null));
}

#[test]
fn json_push_errors_leave_the_column_unchanged() {
    let mut j = json_of("JSON(t Int64)");
    j.push_row(|r| r.dynamic("x", "String", string("a")))
        .unwrap();
    let before = json_bytes(&j);
    let fail = |c: &mut AnyColumn| -> Result<(), Error> {
        let AnyColumn::I64(n) = c else { panic!() };
        n.push(9);
        Err(Error::Usage("no".into()))
    };
    // A failing value after others: a new path, a new type of an existing
    // path, and a typed value.
    let e = j.push_row(|r| {
        r.dynamic("y", "Int64", int64(1))?;
        r.dynamic("x", "Int64", int64(2))?;
        r.typed("t", int64(3))?;
        r.dynamic("z", "Int64", fail)
    });
    assert!(matches!(e, Err(Error::Usage(m)) if m == "no"));
    let e = j.push_row(|r| {
        r.dynamic("y", "Int64", int64(1))?;
        r.typed("t", fail)
    });
    assert!(matches!(e, Err(Error::Usage(m)) if m == "no"));
    // Two values pushed for one typed path.
    let e = j.push_row(|r| {
        r.typed("t", |c| {
            let AnyColumn::I64(n) = c else { panic!() };
            n.extend_from_slice(&[1, 2]);
            Ok(())
        })
    });
    assert!(matches!(e, Err(Error::Usage(_))));
    // Given twice, a typed path as dynamic, an unknown typed path.
    let e = j.push_row(|r| {
        r.dynamic("y", "Int64", int64(1))?;
        r.dynamic("y", "Int64", int64(1))
    });
    assert!(matches!(e, Err(Error::Usage(m)) if m.contains("twice")));
    let e = j.push_row(|r| {
        r.typed("t", int64(1))?;
        r.typed("t", int64(1))
    });
    assert!(matches!(e, Err(Error::Usage(m)) if m.contains("twice")));
    let e = j.push_row(|r| r.dynamic("t", "Int64", int64(1)));
    assert!(matches!(e, Err(Error::Usage(m)) if m.contains("typed path")));
    let e = j.push_row(|r| r.typed("u", int64(1)));
    assert!(
        matches!(&e, Err(Error::Schema { column, expected, got })
            if column == "u" && expected == "typed path u" && got == "JSON(t Int64)"),
        "{e:?}"
    );
    assert_eq!(j.len(), 1);
    assert!(j.consistent());
    assert_eq!(json_bytes(&j), before, "nothing left behind");
    j.push_row(|r| r.dynamic("x", "String", string("b")))
        .unwrap();
    let (bytes, out) = json_roundtrip(&j);
    assert_eq!(
        json_rows(&out),
        ["{t: Int64 0, x: String a}", "{t: Int64 0, x: String b}"]
    );
    // Path x's Dynamic lists only String, and no path y or z was kept.
    assert!(!bytes.windows(5).any(|w| w == b"Int64"));
    assert_eq!(out.paths().collect::<Vec<_>>(), ["t", "x"]);
}

/// A block has at most `max_dynamic_paths` dynamic paths, the ones first
/// pushed; the other paths go to each row's shared data, sorted by path.
#[test]
fn json_push_past_max_dynamic_paths() {
    let mut j = json_of("JSON(max_dynamic_paths=2, t Int64)");
    j.push_row(|r| {
        r.dynamic("b", "Int64", int64(2))?;
        r.dynamic("a", "Int64", int64(1))
    })
    .unwrap();
    j.push_row(|r| {
        r.typed("t", int64(5))?;
        r.dynamic("d", "String", string("x"))?;
        r.dynamic("a", "Int64", int64(3))?;
        r.dynamic("c", "Int64", int64(4))
    })
    .unwrap();
    assert!(j.consistent());
    assert_eq!(j.paths().collect::<Vec<_>>(), ["t", "a", "b"]);
    let shared: Vec<(&[u8], &[u8])> = j.shared(1).collect();
    assert_eq!(
        shared,
        [
            (&b"c"[..], &[0x0a, 4, 0, 0, 0, 0, 0, 0, 0][..]),
            (&b"d"[..], &[0x15, 1, b'x'][..]),
        ]
    );
    let (_, out) = json_roundtrip(&j);
    assert_eq!(out.paths().count(), 3);
    assert_eq!(
        json_rows(&out),
        [
            "{a: Int64 1, b: Int64 2, t: Int64 0}",
            "{a: Int64 3, c: Int64 4, d: String x, t: Int64 5}"
        ]
    );

    // A path in the shared data given twice is refused, and the row with it.
    let e = j.push_row(|r| {
        r.dynamic("c", "Int64", int64(1))?;
        r.dynamic("c", "Int64", int64(2))
    });
    assert!(
        matches!(&e, Err(Error::Usage(m)) if m.contains("JSON path c is given twice")),
        "{e:?}"
    );
    assert_eq!(j.len(), 2);
    assert!(j.consistent());

    // Past the 10000 paths a block can list: in the shared data.
    let mut z = json_of("JSON");
    z.push_row(|r| {
        for i in 0..=10000 {
            r.dynamic(&format!("p{i:05}"), "Int64", int64(i))?;
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(z.paths().count(), 1024);
    assert_eq!(z.shared(0).count(), 10001 - 1024);
    let (_, out) = json_roundtrip(&z);
    let JsonValue::Shared(v) = out.get("p10000", 0) else {
        panic!("p10000: {:?}", out.get("p10000", 0))
    };
    assert_eq!(v, [&[0x0a][..], &10000i64.to_le_bytes()].concat());

    // Every path of JSON(max_dynamic_paths=0) is in the shared data.
    let mut s = json_of("JSON(max_dynamic_paths=0)");
    s.push_row(|r| r.dynamic("a", "Int64", int64(1))).unwrap();
    assert_eq!(s.paths().count(), 0);
    assert_eq!(json_rows(&json_roundtrip(&s).1), ["{a: Int64 1}"]);
}

#[test]
fn json_push_orders_paths_by_utf8_bytes() {
    let mut j = json_of("JSON");
    j.push_row(|r| {
        r.dynamic("\u{10000}", "Int64", int64(1))?;
        r.dynamic("\u{feff}a", "Int64", int64(2))?;
        r.dynamic("a", "Int64", int64(3))?;
        r.dynamic("", "Int64", int64(4))
    })
    .unwrap();
    assert_eq!(
        j.paths().collect::<Vec<_>>(),
        ["", "a", "\u{feff}a", "\u{10000}"]
    );
    let (_, out) = json_roundtrip(&j);
    assert_eq!(
        json_rows(&out),
        ["{: Int64 4, a: Int64 3, \u{feff}a: Int64 2, \u{10000}: Int64 1}"]
    );
}

#[test]
fn json_cleared_column_starts_its_paths_over() {
    let mut j = json_of("JSON");
    j.push_row(|r| r.dynamic("a", "Int64", int64(1))).unwrap();
    j.clear();
    j.push_row(|r| r.dynamic("b", "Int64", int64(2))).unwrap();
    let (bytes, out) = json_roundtrip(&j);
    assert!(!bytes.windows(2).any(|w| w == [1, b'a']));
    assert_eq!(json_rows(&out), ["{b: Int64 2}"]);
}

#[test]
fn json_rejects_the_string_flattened_and_unknown_serializations() {
    for (v, want) in [
        (1, "output_format_native_write_json_as_string"),
        (
            3,
            "output_format_native_use_flattened_dynamic_and_json_serialization",
        ),
        (4, "object_serialization_version"),
    ] {
        let e = read_json("JSON", &le64(v), 0).unwrap_err();
        assert!(
            matches!(&e, DecodeError::Unsupported(m) if m.contains(want)),
            "{v}: {e:?}"
        );
    }
    assert!(matches!(
        read_json("JSON", &le64(5), 0),
        Err(DecodeError::Corrupt(m)) if m.contains("version 5")
    ));
}

/// The server's `SELECT '{"a":1}'::JSON AS j` with
/// `output_format_native_write_json_as_string=1`: the type stays `JSON`, the
/// prefix's version is 1 and each row is a String.
#[test]
fn json_as_string_is_rejected_with_setting() {
    let mut block = vec![1, 1];
    block.extend(wire_str(b"j"));
    block.extend(wire_str(b"JSON"));
    block.extend(le64(1));
    block.extend(wire_str(br#"{"a":1}"#));
    let (mut cols, mut schema) = (Vec::new(), None);
    let e = crate::codec::block::decode_block_any(
        &mut Reader::new(&block),
        crate::codec::block::BlockOpts {
            revision: 0,
            with_info: false,
        },
        &mut cols,
        &mut schema,
    )
    .unwrap_err();
    let e = Error::from(e);
    assert!(
        matches!(&e, Error::Unsupported(m) if m.contains("output_format_native_write_json_as_string")),
        "{e}"
    );
}

#[test]
fn json_reads_v2_and_a_skip_regexp() {
    // V2, no paths, one row of empty shared data.
    let mut b = le64(2);
    b.push(0);
    b.extend(le64(0));
    let ty = "JSON(SKIP REGEXP '(?i)foo')";
    let j = read_json(ty, &b, 1).unwrap();
    assert_eq!(json_rows(&j), ["{}"]);
    assert_eq!(j.type_name(), ty);
    // Written back as V1.
    let mut v1 = le64(0);
    v1.extend([0, 0]);
    v1.extend(le64(0));
    assert_eq!(json_bytes(&j), v1);
}

/// A V1 JSON column of `paths` (each a Dynamic of one Int64 row) and one
/// row of shared data `shared`.
fn json_block(paths: &[(&str, i64)], shared: &[(&str, &[u8])]) -> Vec<u8> {
    let paths: Vec<(&[u8], i64)> = paths.iter().map(|(p, v)| (p.as_bytes(), *v)).collect();
    let shared: Vec<(&[u8], &[u8])> = shared.iter().map(|(p, v)| (p.as_bytes(), *v)).collect();
    json_block_bytes(&paths, &shared)
}

/// [`json_block`] with path names as bytes.
fn json_block_bytes(paths: &[(&[u8], i64)], shared: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut b = le64(0);
    b.extend([paths.len() as u8, paths.len() as u8]);
    for (p, _) in paths {
        b.extend(wire_str(p));
    }
    for _ in paths {
        b.extend(le64(1));
        b.extend([1, 1]);
        b.extend(wire_str(b"Int64"));
        b.extend(le64(0));
    }
    for (_, v) in paths {
        b.push(0); // Int64, before SharedVariant
        b.extend(v.to_le_bytes());
    }
    b.extend(le64(shared.len() as u64));
    for (p, _) in shared {
        b.extend(wire_str(p));
    }
    for (_, v) in shared {
        b.extend(wire_str(v));
    }
    b
}

/// The server stores path names that are not UTF-8 (sent back as they came
/// in); they read with U+FFFD and write back as their bytes.
#[test]
fn json_reads_paths_that_are_not_utf8() {
    let block = json_block_bytes(&[(b"a", 1), (b"\xff", 7)], &[(b"b\xfe", &[0x15, 1, b'u'])]);
    let mut j = read_json("JSON", &block, 1).unwrap();
    assert!(j.consistent());
    assert_eq!(j.paths().collect::<Vec<_>>(), ["a", "\u{fffd}"]);
    let row = "{a: Int64 1, b\u{fffd}: String u, \u{fffd}: Int64 7}";
    assert_eq!(json_rows(&j), [row]);
    assert_eq!(json_bytes(&j), block, "written back byte-exact");
    // A push by the name goes to that path, which keeps its bytes.
    j.push_row(|r| r.dynamic("\u{fffd}", "Int64", int64(8)))
        .unwrap();
    let bytes = json_bytes(&j);
    assert_eq!(bytes[..14], block[..14], "the paths' bytes");
    let out = read_json("JSON", &bytes, 2).unwrap();
    assert_eq!(json_rows(&out), [row, "{\u{fffd}: Int64 8}"]);
}

#[test]
fn json_paths_change_between_blocks() {
    let a = json_block(&[("x", 1), ("y", 2)], &[("s", &[0x15, 1, b'u'])]);
    let b = json_block(&[("z", 3)], &[]);
    let mut j = json_of("JSON");
    for (bytes, want, paths) in [
        (&a, "{s: String u, x: Int64 1, y: Int64 2}", &["x", "y"][..]),
        (&b, "{z: Int64 3}", &["z"][..]),
        (&a, "{s: String u, x: Int64 1, y: Int64 2}", &["x", "y"][..]),
    ] {
        let mut r = Reader::new(bytes);
        j.read_prefix(&mut r).unwrap();
        j.read(&mut r, 1).unwrap();
        assert_eq!(r.remaining(), 0);
        assert_eq!(json_rows(&j), [want]);
        assert_eq!(j.paths().collect::<Vec<_>>(), paths);
        assert!(j.consistent());
        assert_eq!(json_bytes(&j), *bytes, "nothing of the block before");
    }
    assert!(matches!(j.get("x", 0), JsonValue::Typed { .. }));
    assert!(matches!(j.get("s", 0), JsonValue::Shared(_)));
    assert!(matches!(j.get("z", 0), JsonValue::Null));
}

#[test]
fn json_hostile_prefix_is_an_error() {
    let v1 = |n: u64, names: &[&[u8]]| {
        let mut w = le64(0);
        crate::codec::write::put_uvarint(&mut w, n);
        crate::codec::write::put_uvarint(&mut w, n);
        for p in names {
            w.extend(wire_str(p));
        }
        w
    };
    let read = |ty: &str, b: &[u8]| json_of(ty).read_prefix(&mut Reader::new(b));
    let corrupt = |ty: &str, b: &[u8], what: &str| {
        let e = read(ty, b).unwrap_err();
        assert!(
            matches!(&e, DecodeError::Corrupt(m) if m.contains(what)),
            "{e:?}"
        );
    };
    // More paths than max_dynamic_paths, before any is read: V1's own, or
    // in V2, which gives none, the server's bound: a block may hold more
    // than the type's.
    let mut short = v1(2, &[]);
    short[8] = 1;
    corrupt("JSON", &short, "more than its max_dynamic_paths 1");
    let mut v2 = le64(2);
    crate::codec::write::put_uvarint(&mut v2, 10001);
    corrupt(
        "JSON(max_dynamic_paths=2)",
        &v2,
        "more than its max_dynamic_paths 10000",
    );
    let mut v2 = le64(2);
    crate::codec::write::put_uvarint(&mut v2, 3);
    for p in ["a", "b", "c"] {
        v2.extend(wire_str(p.as_bytes()));
    }
    for _ in 0..3 {
        // Each path's Dynamic prefix: V1 with no types, then its Variant's.
        v2.extend(le64(1));
        v2.extend([0, 0]);
        v2.extend(le64(0));
    }
    read("JSON(max_dynamic_paths=2)", &v2).unwrap();
    let mut none = le64(0);
    crate::codec::write::put_uvarint(&mut none, 0);
    crate::codec::write::put_uvarint(&mut none, 1 << 40);
    corrupt("JSON", &none, "max_dynamic_paths 0");
    // V1's max_dynamic_paths is bounded by the server's.
    assert!(matches!(
        read("JSON", &v1(10001, &[])),
        Err(DecodeError::Limit { max: 10000, .. })
    ));
    // Out of order, repeated, typed, not UTF-8.
    corrupt("JSON", &v1(2, &[b"b", b"a"]), "out of order");
    corrupt("JSON", &v1(2, &[b"a", b"a"]), "repeated");
    corrupt("JSON(a UInt8)", &v1(1, &[b"a"]), "typed path");
    // Paths that read as one path once bytes not UTF-8 are U+FFFD.
    corrupt("JSON", &v1(2, &[b"\xfe", b"\xff"]), "same path \u{fffd}");
    corrupt(
        "JSON",
        &v1(2, &["\u{fffd}".as_bytes(), b"\xff"]),
        "same path",
    );
    // A path longer than a type string may be.
    let mut w = v1(1, &[]);
    w.extend([0x80, 0x80, 0x80, 0x80, 0x80, 0x20]);
    assert!(matches!(
        read("JSON", &w),
        Err(DecodeError::Limit {
            what: "JSON path length",
            ..
        })
    ));
    // Cut anywhere, it is NeedMore.
    let full = json_block(&[("x", 1), ("y", 2)], &[("s", &[0x15, 1, b'u'])]);
    for cut in 0..full.len() {
        let mut j = json_of("JSON");
        let mut r = Reader::new(&full[..cut]);
        let res = j.read_prefix(&mut r).and_then(|()| j.read(&mut r, 1));
        assert!(
            matches!(res, Err(DecodeError::NeedMore(_))),
            "cut {cut}: {res:?}"
        );
    }
    // Shared data claiming more entries than there are bytes.
    let mut b = json_block(&[], &[]);
    b.truncate(b.len() - 8);
    b.extend(le64(1 << 40));
    assert!(matches!(
        read_json("JSON", &b, 1),
        Err(DecodeError::NeedMore(_))
    ));
}

/// The `variant_dynamic_json` fixture's JSON columns.
#[test]
fn variant_dynamic_json_fixture_json() {
    let native = read_fixture("variant_dynamic_json");
    let j = fixture_variant_column(
        &native,
        "j",
        "JSON(max_dynamic_paths=2, `a.b` UInt32)",
        Some("av"),
        6,
    );
    assert_eq!(
        json_cells(&j),
        [
            "{a.b: UInt32 0}",
            "{a.b: UInt32 7, c: String x, e: Array(Nullable(Int64)) [1, 2]}",
            "{a.b: UInt32 0, c: String y, f: Float64 1.5, g: Bool 1, h.i: String deep}",
            "{a.b: UInt32 0}",
            "{a.b: UInt32 0, z: Int64 -5}",
            "{a.b: UInt32 0}",
        ]
    );
    let mj = fixture_variant_column(&native, "mj", "Map(String, JSON)", None, 6);
    let cells: Vec<String> = (0..6).map(|i| any_cell(&mj, i)).collect();
    assert_eq!(
        cells,
        [
            "{}",
            "{k: {p: Int64 1}}",
            "{a: {}, b: {q: String z}}",
            "{}",
            "{}",
            "{}",
        ]
    );
}

/// The `variant_dynamic_json` fixture's `id` and `j` columns as a block of
/// their own, and the `shared_json_dynamic` fixture's `j` after an `id`.
#[test]
fn json_fixture_byte_by_byte() {
    let native = read_fixture("variant_dynamic_json");
    let head = |native: &[u8], name: &str, ty: &str| {
        let mut h = wire_str(name.as_bytes());
        h.extend(wire_str(ty.as_bytes()));
        native.windows(h.len()).position(|w| w == h).unwrap()
    };
    let v = head(&native, "v", "Variant(Array(UInt8), String, UInt64)");
    let j = head(&native, "j", "JSON(max_dynamic_paths=2, `a.b` UInt32)");
    let av = head(&native, "av", "Array(Variant(Int8, String))");
    let mut block = vec![2, 6];
    block.extend_from_slice(&native[2..v]);
    block.extend_from_slice(&native[j..av]);
    block_byte_by_byte(&block, 6, json_cells);

    let shared = read_fixture("shared_json_dynamic");
    let j = head(&shared, "j", "JSON(max_dynamic_paths=0)");
    let d = head(&shared, "d", "Dynamic(max_types=0)");
    let mut block = vec![2, 1];
    block.extend(wire_str(b"id"));
    block.extend(wire_str(b"UInt8"));
    block.push(0);
    block.extend_from_slice(&shared[j..d]);
    block_byte_by_byte(&block, 1, json_cells);
}

#[test]
fn shared_json_values() {
    let decode = |b: &[u8]| {
        let (t, col) = decode_shared(b).unwrap();
        format!("{t} {}", any_cell(&col, 0))
    };
    // JSON(t UInt8) holding {"t": 5}.
    assert_eq!(
        decode(&[
            0x30, 0, 0x80, 0x08, 0x20, 1, 1, b't', 0x01, 0, 0, 1, 1, b't', 5
        ]),
        "JSON(t UInt8) {t: UInt8 5}"
    );
    // An empty Array(JSON(...)) named as the server names it.
    let mut json = vec![0x1e, 0x30, 0, 0x80, 0x02, 0x10, 0, 1];
    json.extend(wire_str(b"a.b"));
    json.push(1);
    json.extend(wire_str(b"x"));
    json.push(0);
    assert_eq!(
        decode(&json),
        "Array(JSON(max_dynamic_types=16, max_dynamic_paths=256, SKIP `a.b`, SKIP REGEXP 'x')) []"
    );
    // A typed Tuple path, a NULL path (left out), other paths in any order.
    let mut b = vec![0x30, 0, 0x80, 0x08, 0x20, 1];
    b.extend(wire_str(b"t"));
    b.extend([0x20, 2]);
    b.extend(wire_str(b"type"));
    b.push(0x15);
    b.extend(wire_str(b"value"));
    b.extend([0x01, 0, 0]);
    b.push(4); // paths
    b.extend(wire_str(b"z"));
    b.extend([0x07, 0xfe]);
    b.extend(wire_str(b"n"));
    b.push(0x00);
    b.extend(wire_str(b"t"));
    b.extend(wire_str(b"x"));
    b.push(2);
    b.extend(wire_str(b"a"));
    b.extend([0x1e, 0x15, 1, 1, b'q']);
    assert_eq!(
        decode(&b),
        "JSON(t Tuple(type String, value UInt8)) \
         {a: Array(String) [q], t: Tuple(type String, value UInt8) (x, 2), z: Int8 -2}"
    );
    // Array(Nullable(JSON(t UInt8))): a NULL gives the typed path's default.
    let mut b = vec![
        0x1e, 0x23, 0x30, 0, 0x80, 0x08, 0x20, 1, 1, b't', 0x01, 0, 0,
    ];
    b.extend([2, 1, 0, 1, 1, b't', 9]);
    assert_eq!(
        decode(&b),
        "Array(Nullable(JSON(t UInt8))) [NULL, {t: UInt8 9}]"
    );
}

#[test]
fn shared_json_hostile_values_are_errors() {
    let corrupt = |b: &[u8], what: &str| {
        let e = decode_shared(b).unwrap_err();
        assert!(
            matches!(&e, Error::Corrupt(m) if m.contains(what)),
            "{b:?}: {e}"
        );
    };
    let json = [0x30, 0, 0x80, 0x08, 0x20, 1, 1, b't', 0x01, 0, 0];
    corrupt(
        &[&json[..], &[0x80, 0x80, 0x80, 0x80, 0x80, 0x20]].concat(),
        "JSON paths",
    );
    corrupt(
        &[&json[..], &[2, 1, b't', 1, 1, b't', 2]].concat(),
        "path t twice",
    );
    corrupt(
        &[&json[..], &[2, 1, b'a', 0x07, 1, 1, b'a', 0x07, 2]].concat(),
        "path a twice",
    );
    corrupt(&[&json[..], &[1, 1, b'a', 0x0a, 1]].concat(), "truncated");
    // A path nested past 32 through JSON values is a Limit.
    let mut deep = Vec::new();
    for _ in 0..40 {
        deep.extend([0x30, 0, 0, 0, 0, 0, 0, 1, 1, b'a']);
    }
    deep.extend([0x07, 1]);
    assert!(matches!(
        decode_shared(&deep),
        Err(Error::Limit {
            what: "type nesting depth",
            ..
        })
    ));
    // Many typed paths times many rows: their defaults spend from the
    // value's budget, so it fails fast instead of laying out 2^32 cells.
    let started = std::time::Instant::now();
    let mut b = vec![0x1e, 0x30, 0, 0x80, 0x08, 0x20];
    crate::codec::write::put_uvarint(&mut b, 4096);
    for k in 0..4096u32 {
        b.extend(wire_str(format!("{k:04}").as_bytes()));
        b.push(0x00); // Nothing: no bytes per value
    }
    b.extend([0, 0]);
    crate::codec::write::put_uvarint(&mut b, 1 << 20);
    b.resize(b.len() + (1 << 20), 0); // 2^20 rows of no paths
    let e = decode_shared(&b).unwrap_err();
    assert!(
        matches!(&e, Error::Corrupt(m) if m.contains("more elements than")),
        "{e}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[test]
fn shared_json_paths_that_are_not_utf8() {
    let decode = |b: &[u8]| {
        let (t, col) = decode_shared(b).unwrap();
        format!("{t} {}", any_cell(&col, 0))
    };
    let json = [0x30, 0, 0x80, 0x08, 0x20, 1, 1, b't', 0x01, 0, 0];
    assert_eq!(
        decode(&[&json[..], &[1, 1, 0xff, 0x07, 3]].concat()),
        "JSON(t UInt8) {t: UInt8 0, \u{fffd}: Int8 3}"
    );
    for (paths, what) in [
        (
            &[1, 0xfe, 0x07, 1, 1, 0xff, 0x07, 2][..],
            "same path \u{fffd}",
        ),
        (
            &[1, 0xff, 0x07, 1, 3, 0xef, 0xbf, 0xbd, 0x07, 2][..],
            "same path",
        ),
    ] {
        let mut b = json.to_vec();
        b.push(2);
        b.extend(paths);
        let e = decode_shared(&b).unwrap_err();
        assert!(matches!(&e, Error::Corrupt(m) if m.contains(what)), "{e}");
    }
}

/// A scalar default is charged by its Native bytes in 8-byte cells: NULLs
/// of a wide FixedString, JSON rows without one, and the dictionary default
/// of a nullable LowCardinality.
#[test]
fn shared_scalar_defaults_are_charged_by_width() {
    use crate::codec::write::put_uvarint;
    let over = |b: &[u8]| {
        let Err(e) = decode_shared(b) else {
            panic!("decoded a value of {} bytes", b.len());
        };
        assert!(
            matches!(&e, Error::Corrupt(m) if m.contains("more elements")),
            "{e}"
        );
    };
    let wide = |b: &mut Vec<u8>, n: u64| {
        b.push(0x16);
        put_uvarint(b, n);
    };
    // Array(Nullable(FixedString(2^20))): 50 NULLs of a byte each.
    let mut b = vec![0x1e, 0x23];
    wide(&mut b, 1 << 20);
    b.push(50);
    b.extend([1; 50]);
    over(&b);
    // Array(JSON(a FixedString(2^20))): 50 rows without `a`.
    let mut b = vec![0x1e, 0x30, 0, 0x80, 0x08, 0x20, 1, 1, b'a'];
    wide(&mut b, 1 << 20);
    b.extend([0, 0, 50]);
    b.extend([0; 50]);
    over(&b);
    // LowCardinality(Nullable(FixedString(0xFFFFFF))): its dictionary
    // starts with a default.
    let mut b = vec![0x26, 0x23];
    wide(&mut b, 0xFF_FFFF);
    b.push(1);
    over(&b);

    // Many NULLs of a narrow type: Array(Nullable(Int64)), 500000 NULLs.
    let mut b = vec![0x1e, 0x23, 0x0a];
    put_uvarint(&mut b, 500_000);
    b.resize(b.len() + 500_000, 1);
    let (_, col) = decode_shared(&b).unwrap();
    let AnyColumn::Array(a) = &col else { panic!() };
    assert_eq!(a.range(0), 0..500_000);
    // A few NULLs of a FixedString, and a wide one with its bytes.
    let (_, col) = decode_shared(&[0x1e, 0x23, 0x16, 4, 3, 1, 1, 1]).unwrap();
    assert_eq!(any_cell(&col, 0), "[NULL, NULL, NULL]");
    let mut b = vec![0x23];
    wide(&mut b, 1 << 20);
    b.push(0);
    b.resize(b.len() + (1 << 20), b'x');
    decode_shared(&b).unwrap();
}

/// A default is charged by its cells, not as one: NULLs of a wide Tuple and
/// JSON rows without a wide typed path.
#[test]
fn shared_defaults_are_charged_by_width() {
    use crate::codec::write::put_uvarint;
    let tuple = |k: usize| {
        let mut t = vec![0x1f];
        put_uvarint(&mut t, k as u64);
        t.resize(t.len() + k, 0x01); // UInt8
        t
    };
    let rows = |b: &mut Vec<u8>, n: usize, each: u8| {
        put_uvarint(b, n as u64);
        b.resize(b.len() + n, each);
    };
    let started = std::time::Instant::now();
    // Array(Nullable(Tuple(UInt8 x 1000))): 50000 NULLs of a byte each.
    let mut b = vec![0x1e, 0x23];
    b.extend(tuple(1000));
    rows(&mut b, 50000, 1);
    let e = decode_shared(&b).unwrap_err();
    assert!(
        matches!(&e, Error::Corrupt(m) if m.contains("more elements")),
        "{e}"
    );
    // Array(JSON(t Tuple(UInt8 x 1000))): 50000 empty objects.
    let mut b = vec![0x1e, 0x30, 0, 0x80, 0x08, 0x20, 1, 1, b't'];
    b.extend(tuple(1000));
    b.extend([0, 0]);
    rows(&mut b, 50000, 0);
    let e = decode_shared(&b).unwrap_err();
    assert!(
        matches!(&e, Error::Corrupt(m) if m.contains("more elements")),
        "{e}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10));

    // Wide values with their bytes, and a few NULLs, still decode.
    let mut b = vec![0x1e];
    b.extend(tuple(1000));
    put_uvarint(&mut b, 3);
    b.extend((0..3000).map(|i| i as u8));
    let (_, col) = decode_shared(&b).unwrap();
    let AnyColumn::Array(a) = &col else { panic!() };
    assert_eq!(a.range(0), 0..3);
    let mut b = vec![0x1e, 0x23];
    b.extend(tuple(1000));
    put_uvarint(&mut b, 12);
    b.extend([1; 10]);
    b.push(0);
    b.extend([7; 1000]);
    b.push(1);
    let (_, col) = decode_shared(&b).unwrap();
    let AnyColumn::Array(a) = &col else { panic!() };
    assert_eq!(a.range(0), 0..12);
    let AnyColumn::Nullable(n) = a.inner() else {
        panic!()
    };
    assert!(n.is_null(0) && !n.is_null(10) && n.is_null(11));
}

// ---- Taking a column's buffers ----

/// A `Str` read in the layout of 54492 from `rows`.
fn sized_str(rows: &[&[u8]]) -> Str {
    let mut w = Vec::new();
    let mut end = 0u64;
    for v in rows {
        end += v.len() as u64;
        w.extend(end.to_le_bytes());
    }
    rows.iter().for_each(|v| w.extend(*v));
    let mut s = Str::new();
    s.set_layout(StrLayout::Sizes);
    s.read(&mut Reader::new(&w), rows.len()).unwrap();
    s
}

#[test]
fn str_buffers_are_moved_out() {
    let mut s = sized_str(&[b"a", "\u{e9}".as_bytes(), b""]);
    let (o, b) = s.offsets_and_bytes().unwrap();
    assert_eq!((o, b), (&[0, 1, 3, 3][..], "a\u{e9}".as_bytes()));
    let (optr, bptr) = (o.as_ptr(), b.as_ptr());
    let (offsets, bytes) = s.take_offsets_and_bytes().unwrap();
    // The allocations themselves, not copies.
    assert_eq!((offsets.as_ptr(), bytes.as_ptr()), (optr, bptr));
    assert_eq!(
        (&offsets[..], &bytes[..]),
        (&[0, 1, 3, 3][..], "a\u{e9}".as_bytes())
    );
    // Empty, in the same form, and usable.
    assert_eq!(s.len(), 0);
    assert_eq!(s.offsets_and_bytes(), Some((&[0][..], &b""[..])));
    s.push_str("x");
    assert_eq!(s.get_str(0).unwrap(), "x");

    // Empty, read: one offset.
    let mut e = sized_str(&[]);
    assert_eq!(e.take_offsets_and_bytes(), Some((vec![0], Vec::new())));

    // Pushed: the offsets form too.
    let mut p = Str::new();
    p.push_str("ab");
    assert_eq!(
        p.take_offsets_and_bytes(),
        Some((vec![0, 2], b"ab".to_vec()))
    );

    // In the wire form: nothing taken, nothing changed.
    let mut w = Vec::new();
    let mut src = Str::new();
    src.push_str("ab");
    src.write(&mut w);
    let mut inline = Str::new();
    inline.read(&mut Reader::new(&w), 1).unwrap();
    assert_eq!(inline.offsets_and_bytes(), None);
    assert_eq!(inline.take_offsets_and_bytes(), None);
    assert_eq!(inline.get(0), b"ab");
}

#[test]
fn is_utf8_checks_each_row() {
    let e = "\u{e9}".as_bytes();
    // UTF-8 as a whole, but an offset splits a character.
    let split = sized_str(&[&e[..1], &e[1..], b"a"]);
    assert!(matches!(split.data, string::Wire::Utf8(_)));
    assert!(!split.is_utf8());
    assert!(sized_str(&[e, b"", "\u{1f600}".as_bytes(), b"z"]).is_utf8());
    assert!(sized_str(&[b"abc", b"d"]).is_utf8());
    assert!(sized_str(&[]).is_utf8());
    assert!(sized_str(&[b""]).is_utf8());
    // Not UTF-8 as a whole: each row checked.
    assert!(!sized_str(&[b"ok", &[0xff]]).is_utf8());
    assert!(!sized_str(&[&[0xc3], b"x"]).is_utf8());
    // The wire form and pushed columns.
    let mut p = Str::new();
    p.push(e);
    assert!(p.is_utf8());
    p.push(&e[..1]);
    assert!(!p.is_utf8());
    assert!(Str::new().is_utf8());
}

#[test]
fn num_and_nullable_parts_are_moved_out() {
    let mut n = Num::<u32>::new();
    n.extend_from_slice(&[1, 2, 3]);
    let ptr = n.values().as_ptr();
    let v = n.into_values();
    assert_eq!((v.as_ptr(), &v[..]), (ptr, &[1, 2, 3][..]));

    let mut c = Nullable::new(Num::<u32>::new());
    c.push_with(|n| n.push(7));
    c.push_null();
    c.push_with(|n| n.push(9));
    let (nulls, inner) = c.into_parts();
    assert_eq!(nulls, [0, 1, 0]);
    // The value under a NULL is the default.
    assert_eq!(inner.into_values(), [7, 0, 9]);

    let (nulls, inner) = Nullable::new(Num::<u8>::new()).into_parts();
    assert!(nulls.is_empty() && inner.is_empty());
}

/// Values as a 26.8 server encodes them (a Dynamic in RowBinary: the binary
/// type, then the value): a JSON's shared data has the same bytes
/// for what `decode_shared` reads of them.
#[test]
fn json_shared_values_have_the_server_bytes() {
    let server = [
        // toInt64(-5)
        "0afbffffffffffffff",
        // CAST('b', 'Enum8(\'a\' = 1, \'b\' = -2)')
        "17020162fe016101fe",
        // toDateTime64('2020-01-01 00:00:00.123', 3, 'Asia/Tehran')
        "14030b417369612f54656872616ebba5a65d6f010000",
        // toDecimal256('-1.5', 40)
        "1c4c280000000080ee0f697ee008f55a1541ebd3ffffffffffffffffffffffffffffff",
        // toUUID('00112233-4455-6677-8899-aabbccddeeff')
        "1d7766554433221100ffeeddccbbaa9988",
        // CAST((1, 'x'), 'Tuple(a UInt8, b String)')
        "2002016101016215010178",
        // CAST(map(1, [NULL, 2.5]), 'Map(UInt8, Array(Nullable(Float64)))')
        "27011e230e01010201000000000000000440",
        // CAST(['a', NULL], 'Array(LowCardinality(Nullable(String)))')
        "1e2623150200016101",
        // [1::UInt64, 'x', NULL] as Array(Variant(String, UInt64))
        "1e2a02150403010100000000000000000178ff",
        // toIntervalDay(5)
        "22060500000000000000",
        // CAST((1.5, 2.5), 'Point')
        "2c05506f696e74000000000000f83f0000000000000440",
        // [NULL, '1', 'x'] as Array(Dynamic)
        "1e2b200300150131150178",
        // '{"a": 1, "b": {"c": "x"}, "d": [1, 2]}'::JSON(max_dynamic_paths=1)
        "300001200000000301610a010000000000000003622e6315017801641e230a02000100000000000000000200000000000000",
        // '{"a": 1, "z": 2.5}'::JSON(a UInt8, SKIP q, SKIP REGEXP '^r')
        "30008008200101610101017101025e7202016101017a0e0000000000000440",
        // '-12:34:56.789'::Time64(3)
        "34036bd34cfdffffffff",
        // toBFloat16(1.5)
        "31c03f",
    ];
    for hex in server {
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let (ty, col) = decode_shared(&bytes).unwrap();
        let mut j = json_of("JSON(max_dynamic_paths=0)");
        j.push_row(|r| {
            r.dynamic("p", &ty.to_string(), |c| {
                *c = col;
                Ok(())
            })
        })
        .unwrap();
        assert_eq!(j.shared(0).next(), Some((&b"p"[..], &bytes[..])), "{ty}");
    }
}

/// A shared value of a type with no binary encoding is refused, and one put
/// in a column of another type; the row with it too.
#[test]
fn json_shared_value_errors() {
    let mut j = json_of("JSON(max_dynamic_paths=0)");
    let e = j.push_row(|r| {
        r.dynamic("a", "Int64", int64(1))?;
        r.dynamic("s", "SimpleAggregateFunction(sum, UInt64)", |c| {
            c.push_default();
            Ok(())
        })
    });
    assert!(matches!(&e, Err(Error::Unsupported(_))), "{e:?}");
    let e = j.push_row(|r| {
        r.dynamic("a", "Int64", |c| {
            *c = AnyColumn::for_type(&ChType::String).unwrap();
            string("x")(c)
        })
    });
    assert!(matches!(&e, Err(Error::Usage(_))), "{e:?}");
    assert_eq!(j.len(), 0);
    assert!(j.consistent());
    j.push_row(|r| r.dynamic("a", "Int64", int64(1))).unwrap();
    assert_eq!(json_rows(&j), ["{a: Int64 1}"]);
}

// ---- Refused rows ----

fn refused() -> Error {
    Error::Usage("refused".into())
}

fn ints(v: &[i64]) -> impl FnOnce(&mut AnyColumn) -> Result<(), Error> + '_ {
    move |c| {
        let AnyColumn::Array(a) = c else {
            panic!("{c:?}")
        };
        a.push_with(|c| v.iter().for_each(|&x| int64(x)(c).unwrap()));
        Ok(())
    }
}

/// Pushes part of a row to the columns inside `c`, then fails.
fn half_filled(c: &mut AnyColumn) -> Result<(), Error> {
    match c {
        AnyColumn::Array(a) => int64(66)(a.inner_mut())?,
        AnyColumn::Map(m) => string("k")(m.keys_mut())?,
        AnyColumn::Tuple(t) => int64(66)(&mut t.columns_mut()[1])?,
        c => panic!("{c:?}"),
    }
    Err(refused())
}

/// A typed path whose value fails half-way keeps none of it, when the row
/// is refused and when the caller goes on without the path.
#[test]
fn json_half_filled_typed_paths_are_rolled_back() {
    for ty in ["Array(Int64)", "Map(String, Int64)", "Tuple(Int64, Int64)"] {
        let mut j = json_of(&format!("JSON(t {ty})"));
        j.push_row(|_| Ok(())).unwrap();
        let before = json_bytes(&j);
        assert!(j.push_row(|r| r.typed("t", half_filled)).is_err());
        assert!(j.consistent(), "{ty}");
        assert_eq!(json_bytes(&j), before, "{ty}");
        j.push_row(|r| {
            assert!(r.typed("t", half_filled).is_err());
            Ok(())
        })
        .unwrap();
        let mut want = json_of(&format!("JSON(t {ty})"));
        (0..2).for_each(|_| want.push_row(|_| Ok(())).unwrap());
        assert_eq!(json_bytes(&j), json_bytes(&want), "{ty}");
    }
}

/// A dynamic path whose value fails leaves neither the value nor the path
/// when the caller goes on, and can be given again.
#[test]
fn json_failed_dynamic_paths_leave_nothing() {
    let mut j = json_of("JSON(max_dynamic_paths=1)");
    j.push_row(|r| {
        assert!(r.dynamic("a", "Array(Int64)", half_filled).is_err());
        r.dynamic("b", "Array(Int64)", ints(&[1]))?;
        assert!(r.dynamic("c", "Array(Int64)", half_filled).is_err());
        r.dynamic("c", "Array(Int64)", ints(&[2]))
    })
    .unwrap();
    assert_eq!(j.paths().collect::<Vec<_>>(), ["b"]);
    assert_eq!(
        json_rows(&j),
        ["{b: Array(Int64) [1], c: Array(Int64) [2]}"]
    );
}

/// Every way a row with shared values fails leaves the bytes as they were.
#[test]
fn json_failed_shared_values_leave_nothing() {
    let mut j = json_of("JSON(max_dynamic_paths=1, t Int64)");
    j.push_row(|r| {
        r.dynamic("a", "Int64", int64(1))?;
        r.dynamic("s", "Array(Int64)", ints(&[5]))
    })
    .unwrap();
    let before = json_bytes(&j);
    type Fails = fn(&mut JsonRow<'_>) -> Result<(), Error>;
    let fails: [Fails; 7] = [
        |r| r.dynamic("y", "Array(Int64)", half_filled),
        |r| r.dynamic("y", "Array(Int64)", |_| Ok(())),
        |r| r.dynamic("y", "Nullable(Int64)", int64(1)),
        |r| r.dynamic("y", "SimpleAggregateFunction(sum, Int64)", int64(1)),
        |r| r.dynamic("y", "Bogus", |_| Ok(())),
        |r| r.dynamic("x", "Int64", int64(1)),
        |r| r.dynamic("t", "Int64", int64(1)),
    ];
    for (i, fail) in fails.into_iter().enumerate() {
        let r = j.push_row(|r| {
            r.typed("t", int64(4))?;
            r.dynamic("a", "String", string("zz"))?;
            r.dynamic("x", "Int64", int64(1))?;
            fail(r)
        });
        assert!(r.is_err(), "{i}");
        assert!(j.consistent(), "{i}");
        assert_eq!(json_bytes(&j), before, "{i}");
    }
}

/// Rows dropped from outside, as an Array, Tuple, Map or row around the
/// JSON does, take the paths they added with them; a path the block read
/// lists stays.
#[test]
fn json_truncate_drops_the_paths_of_dropped_rows() {
    let mut j = json_of("JSON(max_dynamic_paths=1)");
    j.push_row(|_| Ok(())).unwrap();
    let before = json_bytes(&j);
    j.push_row(|r| r.dynamic("gone", "Int64", int64(1)))
        .unwrap();
    j.truncate(1);
    assert_eq!(json_bytes(&j), before);
    j.push_row(|r| r.dynamic("b", "Int64", int64(1))).unwrap();
    assert_eq!(j.paths().collect::<Vec<_>>(), ["b"]);

    let mut j = read_json("JSON", &json_block(&[("x", 1)], &[]), 1).unwrap();
    j.push_row(|_| Ok(())).unwrap();
    j.take_rows(&Pick::Rows(&[1]), &mut Budget::default())
        .unwrap();
    j.push_row(|r| r.dynamic("x", "Int64", int64(2))).unwrap();
    j.truncate(1);
    assert_eq!(j.paths().collect::<Vec<_>>(), ["x"]);
    let e = j.push_row(|r| {
        r.dynamic("x", "Int64", int64(2))?;
        Err(refused())
    });
    assert!(e.is_err());
    assert_eq!(j.paths().collect::<Vec<_>>(), ["x"]);
    assert_eq!(json_rows(&json_roundtrip(&j).1), ["{}"]);
}

/// A refused row right after `clear` leaves the paths, and a Dynamic's
/// types, as they were.
#[test]
fn failed_first_push_after_clear_changes_nothing() {
    let mut j = json_of("JSON");
    j.push_row(|r| r.dynamic("old", "Int64", int64(1))).unwrap();
    j.clear();
    let before = json_bytes(&j);
    let e = j.push_row(|r| {
        r.dynamic("new", "Int64", int64(1))?;
        Err(refused())
    });
    assert!(e.is_err());
    assert_eq!(j.paths().collect::<Vec<_>>(), ["old"]);
    assert_eq!(json_bytes(&j), before);
    j.push_row(|r| r.dynamic("new", "Int64", int64(1))).unwrap();
    assert_eq!(j.paths().collect::<Vec<_>>(), ["new"]);

    let bytes = |d: &Dynamic| {
        let mut w = Vec::new();
        d.write_prefix(&mut w);
        d.write(&mut w);
        w
    };
    let mut d = dynamic_of("Dynamic");
    d.push("Int64", int64(1)).unwrap();
    d.clear();
    let before = bytes(&d);
    assert!(d.push("String", |_| Err(refused())).is_err());
    assert!(d.push("Bogus", |_| Ok(())).is_err());
    assert_eq!(bytes(&d), before);
    d.push("String", string("x")).unwrap();
    assert_eq!(dyn_cell(&d, 0), "String x");
}

/// A path in the shared data of a row the column has stays there for the
/// rows pushed after it.
#[test]
fn json_push_onto_shared_data_keeps_paths_shared() {
    let block = json_block(&[("x", 1)], &[("a", &[0x0a, 7, 0, 0, 0, 0, 0, 0, 0])]);
    let mut j = read_json("JSON", &block, 1).unwrap();
    j.push_row(|r| {
        r.dynamic("a", "Int64", int64(8))?;
        r.dynamic("x", "Int64", int64(2))
    })
    .unwrap();
    assert_eq!(j.paths().collect::<Vec<_>>(), ["x"]);
    let want = ["{a: Int64 7, x: Int64 1}", "{a: Int64 8, x: Int64 2}"];
    assert_eq!(json_rows(&j), want);
    assert_eq!(json_rows(&json_roundtrip(&j).1), want);
}

/// Dropped rows take their dictionary entries with them, also in a
/// dictionary whose values hold a dictionary.
#[test]
fn lowcard_truncate_drops_the_entries_of_dropped_rows() {
    let of = |ty: &str| match AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap()) {
        Ok(AnyColumn::LowCardinality(c)) => *c,
        c => panic!("{ty}: {c:?}"),
    };
    for ty in ["LowCardinality(String)", "LowCardinality(Nullable(String))"] {
        let mut c = of(ty);
        assert!(c.push_bytes(b"bad"));
        c.truncate(0);
        assert_eq!(c.dict().len(), 0, "{ty}");
        assert!(c.push_bytes(b"a") && c.push_bytes(b"b") && c.push_bytes(b"a"));
        let entries = c.dict().len();
        assert!(c.push_bytes(b"bad") && c.push_bytes(b"b") && c.push_bytes(b"worse"));
        c.push_default();
        c.truncate(3);
        assert_eq!(c.dict().len(), entries, "{ty}");
        c.push_default();
        assert!(c.push_bytes(b"worse") && c.push_bytes(b"b"));
        let c = AnyColumn::LowCardinality(Box::new(c));
        let rows: Vec<String> = (0..6).map(|i| any_cell(&c, i)).collect();
        let null = if ty.contains("Nullable") { "NULL" } else { "" };
        assert_eq!(rows, ["a", "b", "a", null, "worse", "b"], "{ty}");
    }

    let mut c = of("LowCardinality(Array(LowCardinality(String)))");
    let e = c.push_value(|c| {
        let AnyColumn::Array(a) = c else { panic!() };
        a.push_with(|c| {
            let AnyColumn::LowCardinality(c) = c else {
                panic!()
            };
            assert!(c.push_bytes(b"orphan"));
        });
        Err(refused())
    });
    assert!(e.is_err());
    let AnyColumn::Array(a) = c.dict() else {
        panic!()
    };
    let AnyColumn::LowCardinality(inner) = a.inner() else {
        panic!()
    };
    assert_eq!((inner.len(), inner.dict().len()), (0, 0));
}

/// Random pushes, refused rows, truncations, reads and takes leave the bytes
/// of a column that only ever had the rows kept.
#[test]
fn lowcard_truncate_matches_a_column_without_the_dropped_rows() {
    #[derive(Clone, Copy)]
    enum Op {
        Bytes(u8),
        Value(u8),
        Default,
    }
    type Rows = Vec<Option<Vec<u8>>>;
    fn push(c: &mut LowCardinality<AnyColumn>, op: Op) {
        match op {
            Op::Bytes(v) => assert!(c.push_bytes(&[b'a' + v])),
            Op::Value(v) => c.push_value(|c| push_str(c, v)).unwrap(),
            Op::Default => c.push_default(),
        }
    }
    fn push_str(c: &mut AnyColumn, v: u8) -> Result<(), Error> {
        let AnyColumn::Str(c) = c else { panic!() };
        c.push(&[b'a' + v]);
        Ok(())
    }
    fn bytes(c: &LowCardinality<AnyColumn>) -> Vec<u8> {
        let mut w = Vec::new();
        c.write_prefix(&mut w);
        c.write(&mut w);
        w
    }
    fn rows(c: &LowCardinality<AnyColumn>) -> Rows {
        let value = |k| match c.dict() {
            AnyColumn::Str(s) => Some(s.get(k).to_vec()),
            AnyColumn::Nullable(n) => match n.inner() {
                AnyColumn::Str(s) => (n.nulls()[k] == 0).then(|| s.get(k).to_vec()),
                c => panic!("{c:?}"),
            },
            c => panic!("{c:?}"),
        };
        (0..c.len()).map(|i| value(c.key(i))).collect()
    }

    let mut x = 88_172_645_463_325_252u64;
    let mut random = |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 9) as usize % n
    };
    for ty in ["LowCardinality(String)", "LowCardinality(Nullable(String))"] {
        let default = (!ty.contains("Nullable")).then(Vec::new);
        for _ in 0..500 {
            let Ok(AnyColumn::LowCardinality(c)) =
                AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap())
            else {
                panic!()
            };
            let mut c = *c;
            // The rows kept: those of `base`, then one per op.
            let mut base = c.clone();
            let mut ops: Vec<Op> = vec![];
            let mut want: Rows = vec![];
            for _ in 0..60 {
                let mut op = || match random(5) {
                    0 => Op::Default,
                    1 => Op::Value(random(8) as u8),
                    _ => Op::Bytes(random(8) as u8),
                };
                let next = [op(), op(), op()];
                match random(10) {
                    0..=3 => {
                        push(&mut c, next[0]);
                        ops.push(next[0]);
                        want.push(match next[0] {
                            Op::Bytes(v) | Op::Value(v) => Some(vec![b'a' + v]),
                            Op::Default => default.clone(),
                        });
                    }
                    4..=6 => {
                        for op in &next[..=random(3)] {
                            push(&mut c, *op);
                        }
                        let r = c.push_value(|c| push_str(c, 9).and(Err(refused())));
                        assert!(r.is_err());
                        c.truncate(want.len());
                    }
                    7 => {
                        let n = random(want.len() + 1);
                        c.truncate(n);
                        want.truncate(n);
                        if let Some(n) = n.checked_sub(base.len()) {
                            ops.truncate(n);
                        } else {
                            (base, ops) = (c.clone(), vec![]);
                        }
                    }
                    8 => {
                        let w = bytes(&c);
                        let mut r = Reader::new(&w);
                        c.read_prefix(&mut r).unwrap();
                        c.read(&mut r, want.len()).unwrap();
                        (base, ops) = (c.clone(), vec![]);
                    }
                    _ if !want.is_empty() => {
                        let at = [random(want.len()) as u32, random(want.len()) as u32];
                        c.take_rows(&Pick::Rows(&at), &mut Budget::default())
                            .unwrap();
                        want = at.iter().map(|&i| want[i as usize].clone()).collect();
                        (base, ops) = (c.clone(), vec![]);
                    }
                    _ => {}
                }
                assert_eq!(rows(&c), want, "{ty}");
                let mut kept = base.clone();
                ops.iter().for_each(|op| push(&mut kept, *op));
                assert_eq!(bytes(&c), bytes(&kept), "{ty}");
            }
        }
    }
}

/// Fails when `f`, given an empty column of type `ty`, takes a second or more
/// from the instant it returns, each of five times: a busy machine may slow
/// some.
fn assert_fast(ty: &str, f: impl Fn(&mut AnyColumn) -> std::time::Instant) {
    let parsed = crate::codec::types::parse(ty).unwrap();
    let mut took = Vec::new();
    for _ in 0..5 {
        let started = f(&mut AnyColumn::for_type(&parsed).unwrap());
        took.push(started.elapsed());
        if took[took.len() - 1] < std::time::Duration::from_secs(1) {
            return;
        }
    }
    panic!("{ty}: {took:?}");
}

/// A refused row costs what it pushed, however many rows and entries the
/// column has.
#[test]
fn lowcard_refused_rows_cost_only_themselves() {
    assert_fast("LowCardinality(String)", |c| {
        let AnyColumn::LowCardinality(c) = c else {
            panic!()
        };
        let started = std::time::Instant::now();
        for i in 0..8_000usize {
            assert!(c.push_bytes(&i.to_le_bytes()));
            assert!(c.push_bytes(b"new") && c.push_bytes(&i.to_le_bytes()));
            c.push_default();
            c.truncate(i + 1);
        }
        assert_eq!((c.len(), c.dict().len()), (8_000, 8_000));
        started
    });
}

/// Pushes a value of `c`'s type made from `seed`, or fails after `fuel`
/// leaves and leaves the value half filled.
fn put(c: &mut AnyColumn, seed: usize, fuel: &mut usize) -> Result<(), Error> {
    let next = seed / 7 + 1;
    let types = ["Int64", "String", "Array(Int64)", "Tuple(Int64, String)"];
    match c {
        AnyColumn::Array(a) => {
            for i in 0..seed % 3 {
                put(a.inner_mut(), next + i, fuel)?;
            }
            a.end_row();
        }
        AnyColumn::Map(m) => {
            for i in 0..seed % 3 {
                put(m.keys_mut(), next + i, fuel)?;
                put(m.values_mut(), next + i, fuel)?;
            }
            m.push_row(seed % 3);
        }
        AnyColumn::Tuple(t) => {
            for c in t.columns_mut() {
                put(c, next, fuel)?;
            }
        }
        AnyColumn::Nullable(n) if seed.is_multiple_of(3) => n.push_null(),
        AnyColumn::Nullable(n) => n.try_push_with(|c| put(c, next, fuel))?,
        AnyColumn::Variant(v) => match v.names().get(seed % 4).cloned() {
            Some(name) => v.push(&name, |c| put(c, next, fuel))?,
            None => v.push_null(),
        },
        AnyColumn::Dynamic(d) => match types.get(seed % 5) {
            Some(ty) => d.push(ty, |c| put(c, next, fuel))?,
            None => d.push_null(),
        },
        AnyColumn::Json(j) => {
            let typed: Vec<String> = j.params().typed_paths.iter().map(|p| p.0.clone()).collect();
            j.push_row(|r| {
                for path in &typed {
                    r.typed(path, |c| put(c, next, fuel))?;
                }
                r.dynamic(["p", "q", "r"][seed % 3], types[next % 4], |c| {
                    put(c, next, fuel)
                })
            })?;
        }
        c => {
            *fuel = fuel.checked_sub(1).ok_or_else(refused)?;
            match c {
                AnyColumn::I64(c) => c.push(seed as i64),
                AnyColumn::Str(c) => c.push_str(&format!("s{}", seed % 9)),
                AnyColumn::LowCardinality(c) => {
                    assert!(c.push_bytes(&[b'a' + (seed % 9) as u8]));
                }
                c => panic!("{c:?}"),
            }
        }
    }
    Ok(())
}

/// The types whose rows are kept in more than one column.
const NESTED: [&str; 9] = [
    "Variant(Array(Int64), Int64, String)",
    "Dynamic",
    "JSON(d Dynamic, v Variant(Array(Int64), Int64, String))",
    "Array(Variant(Array(Dynamic), Int64, String))",
    "Array(Dynamic)",
    "Map(String, Dynamic)",
    "Tuple(Int64, Dynamic, JSON(a Array(Dynamic)))",
    "Array(Nullable(Int64))",
    "Array(Tuple(LowCardinality(String), Variant(Int64, String)))",
];

/// As `lowcard_truncate_matches_a_column_without_the_dropped_rows`, with
/// rows refused half way, as the row insert rolls them back.
#[test]
fn truncate_matches_a_column_without_the_dropped_rows() {
    fn bytes(c: &AnyColumn) -> Vec<u8> {
        let mut w = Vec::new();
        c.write_prefix(&mut w);
        c.write(&mut w);
        w
    }
    let mut x = 88_172_645_463_325_252u64;
    let mut random = |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 9) as usize % n
    };
    for ty in NESTED {
        // An empty Dynamic in a container may list the types of a block read.
        let inner = ["Array", "Map", "Tuple"].iter().any(|t| ty.starts_with(t));
        for _ in 0..100 {
            let mut exact = true;
            let mut c = AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap()).unwrap();
            // The rows kept: those of `base`, then one per seed.
            let mut base = c.clone();
            let mut seeds = vec![];
            for _ in 0..40 {
                let rows = c.len();
                match random(10) {
                    0..=3 => {
                        seeds.push(random(5000));
                        put(&mut c, seeds[seeds.len() - 1], &mut { usize::MAX }).unwrap();
                    }
                    4..=6 => {
                        for _ in 0..random(3) {
                            put(&mut c, random(5000), &mut { usize::MAX }).unwrap();
                        }
                        let _ = put(&mut c, random(5000), &mut random(4));
                        c.truncate(rows);
                    }
                    7 => {
                        c.truncate(random(rows + 1));
                        match c.len().checked_sub(base.len()) {
                            Some(n) => seeds.truncate(n),
                            None => (base, seeds) = (c.clone(), vec![]),
                        }
                    }
                    8 => {
                        let w = bytes(&c);
                        let mut r = Reader::new(&w);
                        c.read_prefix(&mut r).unwrap();
                        c.read(&mut r, rows).unwrap();
                        (base, seeds, exact) = (c.clone(), vec![], !inner);
                    }
                    _ if rows > 0 => {
                        let at = [random(rows) as u32, random(rows) as u32];
                        c.take_rows(&Pick::Rows(&at), &mut Budget::default())
                            .unwrap();
                        (base, seeds, exact) = (c.clone(), vec![], !inner);
                    }
                    _ => {}
                }
                let mut kept = base.clone();
                for &seed in &seeds {
                    put(&mut kept, seed, &mut { usize::MAX }).unwrap();
                }
                assert!(c.consistent(), "{ty}");
                let cells =
                    |c: &AnyColumn| (0..c.len()).map(|i| any_cell(c, i)).collect::<Vec<_>>();
                assert_eq!(cells(&c), cells(&kept), "{ty}");
                if exact && !c.is_empty() {
                    assert_eq!(bytes(&c), bytes(&kept), "{ty}");
                }
            }
        }
    }
}

/// A refused row costs what it pushed, however many rows the column has.
#[test]
fn refused_rows_cost_only_themselves() {
    for ty in NESTED {
        // A JSON row takes longer to push.
        let rows = if ty.contains("JSON") { 10_000 } else { 20_000 };
        assert_fast(ty, |c| {
            // Every member and path has a row.
            (0..500).for_each(|i| put(c, i, &mut { usize::MAX }).unwrap());
            let started = std::time::Instant::now();
            for i in 500..500 + rows {
                put(c, i % 500, &mut { usize::MAX }).unwrap();
                put(c, (i + 1) % 500, &mut { usize::MAX }).unwrap();
                c.truncate(i + 1);
                // Nothing was pushed.
                c.truncate(i + 1);
            }
            started
        });
    }
}

/// Also the first row of a block after one with many entries.
#[test]
fn lowcard_refused_first_rows_cost_only_themselves() {
    assert_fast("LowCardinality(String)", |c| {
        let AnyColumn::LowCardinality(c) = c else {
            panic!()
        };
        (0..500_000usize).for_each(|i| assert!(c.push_bytes(&i.to_le_bytes())));
        c.clear();
        let started = std::time::Instant::now();
        for _ in 0..100_000 {
            assert!(c.push_bytes(b"new"));
            c.truncate(0);
        }
        assert_eq!(c.dict().len(), 0);
        started
    });
}

/// `push_value` keeps the index `push_bytes` made.
#[test]
fn lowcard_push_value_and_push_bytes_in_turn() {
    for ty in ["LowCardinality(String)", "LowCardinality(Nullable(String))"] {
        assert_fast(ty, |c| {
            let AnyColumn::LowCardinality(c) = c else {
                panic!()
            };
            let started = std::time::Instant::now();
            for i in 0..6_000usize {
                let v = i.to_le_bytes();
                c.push_value(|c| {
                    let AnyColumn::Str(c) = c else { panic!() };
                    c.push(&v);
                    Ok(())
                })
                .unwrap();
                assert!(c.push_bytes(&v));
                assert_eq!(c.key(2 * i), c.key(2 * i + 1));
            }
            started
        });
    }
}

/// A push whose closure panics leaves nothing behind, as one that fails:
/// neither a half-filled value nor a new type or path.
#[test]
fn a_push_that_panics_is_rolled_back() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    fn array(c: &mut AnyColumn, v: i64) -> Result<(), Error> {
        let AnyColumn::Array(a) = c else { panic!() };
        int64(v)(a.inner_mut())?;
        assert!(v != 66, "refused");
        a.end_row();
        Ok(())
    }
    fn push(c: &mut AnyColumn, v: i64) {
        match c {
            AnyColumn::Variant(c) => c.push("Array(Int64)", |c| array(c, v)),
            AnyColumn::Dynamic(c) => c.push("Array(Int64)", |c| array(c, v)),
            AnyColumn::LowCardinality(c) => c.push_value(|c| array(c, v)),
            AnyColumn::Json(c) if c.params().typed_paths.is_empty() => {
                c.push_row(|r| r.dynamic("p", "Array(Int64)", |c| array(c, v)))
            }
            // A caller may catch the panic and go on with the row.
            AnyColumn::Json(c) => c.push_row(|r| {
                let p = catch_unwind(AssertUnwindSafe(|| r.typed("a", |c| array(c, v))));
                r.typed("b", |c| array(c, v + i64::from(p.is_err())))
            }),
            c => panic!("{c:?}"),
        }
        .unwrap();
    }
    let types = [
        "Variant(Array(Int64), Int64)",
        "Dynamic",
        "LowCardinality(Array(Int64))",
        "JSON",
        "JSON(max_dynamic_paths=0)",
    ];
    for ty in types {
        for first in [vec![], vec![1]] {
            let of = |rows: &[i64]| {
                let mut c = AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap()).unwrap();
                rows.iter().for_each(|&v| push(&mut c, v));
                c
            };
            let bytes = |c: &AnyColumn| {
                let mut w = Vec::new();
                c.write_prefix(&mut w);
                c.write(&mut w);
                w
            };
            let mut c = of(&first);
            let before = bytes(&c);
            assert!(catch_unwind(AssertUnwindSafe(|| push(&mut c, 66))).is_err());
            assert!(c.consistent(), "{ty}");
            assert_eq!(bytes(&c), before, "{ty}");
            push(&mut c, 2);
            let want = of(&[&first[..], &[2]].concat());
            assert_eq!(bytes(&c), bytes(&want), "{ty}");
        }
    }

    // The containers whose closures cannot fail, too.
    let mut c = Array::new(Nullable::new(Num::<i64>::new()));
    c.push_with(|c| c.push_with(|c| c.push(1)));
    let bad = |c: &mut Num<i64>| {
        c.push(66);
        panic!("refused")
    };
    let r = catch_unwind(AssertUnwindSafe(|| {
        c.push_with(|c| {
            c.push_null();
            assert!(catch_unwind(AssertUnwindSafe(|| c.push_with(bad))).is_err());
            assert_eq!((c.len(), c.inner().len()), (2, 2));
            panic!("refused")
        })
    }));
    assert!(r.is_err());
    c.push_with(|c| c.push_with(|c| c.push(2)));
    assert_eq!(
        (c.range(1), c.inner().inner().values()),
        (1..2, &[1, 2][..])
    );

    let ty = "JSON(a Array(Int64), b Array(Int64))";
    let mut c = AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap()).unwrap();
    [1, 66, 2].iter().for_each(|&v| push(&mut c, v));
    let mut want = json_of(ty);
    for (a, b) in [(Some(1), 1), (None, 67), (Some(2), 2)] {
        want.push_row(|r| {
            if let Some(a) = a {
                r.typed("a", |c| array(c, a))?;
            }
            r.typed("b", |c| array(c, b))
        })
        .unwrap();
    }
    let AnyColumn::Json(c) = c else { panic!() };
    assert_eq!(json_bytes(&c), json_bytes(&want));
}

/// A shared value whose parts do not agree would lose some of them.
#[test]
fn json_refuses_inconsistent_shared_values() {
    let mut j = json_of("JSON(max_dynamic_paths=0)");
    let e = j.push_row(|r| {
        r.dynamic("p", "Tuple(Int64, Int64)", |c| {
            let AnyColumn::Tuple(t) = c else { panic!() };
            int64(1)(&mut t.columns_mut()[0])?;
            int64(2)(&mut t.columns_mut()[1])?;
            int64(3)(&mut t.columns_mut()[1])
        })
    });
    assert!(matches!(e, Err(Error::Usage(_))), "{e:?}");
    assert_eq!(
        json_bytes(&j),
        json_bytes(&json_of("JSON(max_dynamic_paths=0)"))
    );
}

/// Types every server version refuses, each with its binary encoding.
const REFUSED_TYPES: [(&str, &str); 38] = [
    ("DateTime('a b')", "1203612062"),
    ("DateTime64(3, '../UTC')", "1403062e2e2f555443"),
    ("Tuple(a Int64, String)", "200201610a0015"),
    ("Tuple(a Int8, b String, a Int8)", "2003016107016215016107"),
    ("Tuple(`` Int8)", "20010007"),
    ("Nested(a Int8, a Int8)", "2f02016107016107"),
    ("Enum8('a' = 1, 'a' = 2)", "1702016101016102"),
    ("Enum16('a' = 1, 'b' = 1)", "18020161010001620100"),
    ("Enum8()", "1700"),
    ("Array(Nullable(Array(Int8)))", "1e231e07"),
    ("Array(Nullable(Map(String, Int8)))", "1e23271507"),
    ("Array(Nullable(Nullable(Int8)))", "1e232307"),
    ("Array(Nullable(LowCardinality(String)))", "1e232615"),
    ("Array(Nullable(Ring))", "1e232c0452696e67"),
    ("LowCardinality(Array(Int8))", "261e07"),
    ("LowCardinality(LowCardinality(String))", "262615"),
    ("LowCardinality(Decimal(9, 2))", "26190902"),
    ("LowCardinality(DateTime64(3))", "261303"),
    ("LowCardinality(Enum8('a' = 1))", "261701016101"),
    ("Array(LowCardinality(Nullable(Time64(3))))", "1e26233403"),
    ("Map(Nullable(String), Int8)", "27231507"),
    ("Map(LowCardinality(Nullable(String)), Int8)", "2726231507"),
    ("Array(Variant(Int8, Enum8()))", "1e2a02170007"),
    (
        "JSON(a Array(Nullable(Array(Int8))))",
        "30008008200101611e231e070000",
    ),
    ("JSON(a.b Int8, SKIP a)", "30008008200103612e620701016100"),
    ("JSON(`` Int8)", "30008008200100070000"),
    ("JSON(SKIP ``)", "300080082000010000"),
    ("JSON(a BFloat16)", "3000800820010161310000"),
    ("JSON(a IntervalDay)", "300080082001016122060000"),
    ("JSON(a Nothing)", "3000800820010161000000"),
    (
        "JSON(a Array(Nullable(BFloat16)))",
        "30008008200101611e23310000",
    ),
    (
        "JSON(a Tuple(b Int8, c IntervalDay))",
        "30008008200101612002016207016322060000",
    ),
    (
        "JSON(a LowCardinality(BFloat16))",
        "300080082001016126310000",
    ),
    (
        "JSON(a Variant(Array(Nothing), String))",
        "30008008200101612a021e00150000",
    ),
    ("JSON(a Map(String, Nothing))", "30008008200101612715000000"),
    ("JSON(a Map(Int8, Int8))", "30008008200101612707070000"),
    (
        "JSON(a Array(Map(LowCardinality(FixedString(2)), Int8)))",
        "30008008200101611e27261602070000",
    ),
    (
        "Array(JSON(a JSON(b BFloat16)))",
        "1e300080082001016130008008200101623100000000",
    ),
];

/// Types every server version refuses are refused before their value goes
/// to the shared data, wherever they are in the type.
#[test]
fn json_refuses_shared_types_the_server_has_not() {
    for (ty, _) in REFUSED_TYPES {
        let mut j = json_of("JSON(max_dynamic_paths=0)");
        let r = j.push_row(|r| {
            r.dynamic("p", ty, |c| {
                c.push_default();
                Ok(())
            })
        });
        assert!(matches!(&r, Err(Error::Usage(_))), "{ty}: {r:?}");
        assert_eq!(j.len(), 0);
        // The same type of a value inside a shared value.
        let r = j.push_row(|r| {
            r.dynamic("p", "Array(Dynamic)", |c| {
                let AnyColumn::Array(a) = c else { panic!() };
                a.push_with(|c| {
                    let AnyColumn::Dynamic(d) = c else { panic!() };
                    d.push(ty, |c| {
                        c.push_default();
                        Ok(())
                    })
                    .unwrap();
                });
                Ok(())
            })
        });
        assert!(matches!(&r, Err(Error::Usage(_))), "{ty}: {r:?}");
    }
}

/// A shared value `decode_shared` would refuse is refused when pushed.
#[test]
fn json_refuses_shared_values_it_cannot_read() {
    let arrays = |n: usize, inner: &str| format!("{}{inner}{}", "Array(".repeat(n), ")".repeat(n));
    fn nest(c: &mut AnyColumn, leaf: &mut dyn FnMut(&mut AnyColumn)) {
        match c {
            AnyColumn::Array(a) => {
                a.push_with(|c| nest(c, leaf));
            }
            c => leaf(c),
        }
    }
    let mut j = json_of("JSON(max_dynamic_paths=0)");
    let mut push = |ty: &str, leaf: &mut dyn FnMut(&mut AnyColumn)| {
        j.push_row(|r| {
            r.dynamic("p", ty, |c| {
                nest(c, leaf);
                Ok(())
            })
        })
        .map(|()| {
            let (_, v) = j.shared(j.len() - 1).next().unwrap();
            decode_shared(v).unwrap();
        })
    };
    // Nesting that a Dynamic inside carries on.
    let mut dynamic = |n: usize| {
        push(&arrays(20, "Dynamic"), &mut |c| {
            let AnyColumn::Dynamic(d) = c else { panic!() };
            d.push(&arrays(n, "Int64"), |c| {
                nest(c, &mut |c| int64(1)(c).unwrap());
                Ok(())
            })
            .unwrap();
        })
    };
    dynamic(10).unwrap();
    let e = dynamic(20);
    assert!(matches!(e, Err(Error::Usage(_))), "{e:?}");
    // A path longer than the reader takes, inside a JSON value.
    let mut path = |n: usize| {
        push("Array(JSON)", &mut |c| {
            let AnyColumn::Json(j) = c else { panic!() };
            j.push_row(|r| r.dynamic(&"p".repeat(n), "Int64", int64(1)))
                .unwrap();
        })
    };
    path(65536).unwrap();
    let e = path(65537);
    assert!(matches!(e, Err(Error::Usage(_))), "{e:?}");
    // NULLs that take more cells than their bytes allow.
    let mut nulls = |ty: &str, n: usize| {
        push(&format!("Array(Tuple({ty}))"), &mut |c| {
            let AnyColumn::Tuple(t) = c else { panic!() };
            (0..n).for_each(|_| t.push_default());
        })
    };
    nulls("Nullable(FixedString(4096))", 2000).unwrap();
    let e = nulls("Nullable(FixedString(4096))", 2100);
    assert!(matches!(e, Err(Error::Usage(_))), "{e:?}");
    nulls("Nothing", 1 << 20).unwrap();
    let e = nulls("Nothing", (1 << 20) + 100);
    assert!(matches!(e, Err(Error::Usage(_))), "{e:?}");
    // Values the budget always covers are not counted.
    nulls("Int64, Int64", 1 << 21).unwrap();
}

/// Shared values of types that take turns, given under other spellings.
#[test]
fn json_shared_values_of_types_in_turn() {
    let mut j = json_of("JSON(max_dynamic_paths=0)");
    for i in 0..50 {
        j.push_row(|r| {
            r.dynamic("a", "Array( Int64 )", ints(&[i, i]))?;
            r.dynamic("i", "Int64", int64(i))?;
            r.dynamic("n", &format!("Tuple(Int64, FixedString({}))", i + 1), |c| {
                let AnyColumn::Tuple(t) = c else { panic!() };
                int64(i)(&mut t.columns_mut()[0])?;
                t.columns_mut()[1].push_default();
                Ok(())
            })?;
            r.dynamic("s", "String", string(&i.to_string()))
        })
        .unwrap();
    }
    for (i, row) in json_rows(&j).iter().enumerate() {
        let start = format!(
            "{{a: Array(Int64) [{i}, {i}], i: Int64 {i}, n: Tuple(Int64, FixedString({})) ({i}, ",
            i + 1
        );
        assert!(row.starts_with(&start), "{row}");
        assert!(row.ends_with(&format!("s: String {i}}}")), "{row}");
    }
}

/// The size of a type's defaults is found without making those past the budget.
#[test]
fn a_shared_type_of_wide_defaults_costs_no_memory() {
    let lc = "LowCardinality(Nullable(FixedString(16777215)))";
    let fields = vec![lc; 64].join(", ");
    let ty = format!("Array(Nullable(Tuple({fields})))");
    let start = std::time::Instant::now();
    // Refused as the reader refuses it, or written: either way at once.
    let _ = super::shared::SharedWriter::new(&ty).and_then(|mut w| {
        w.write(|c| {
            c.push_default();
            Ok(())
        })
    });
    let took = start.elapsed();
    assert!(took.as_millis() < 500, "{took:?}");
}

/// The members a refused row added are dropped, and the rows before it keep
/// theirs, whatever place the names have.
#[test]
fn dropped_members_leave_the_others_in_place() {
    let push = |d: &mut Dynamic, ty: &str| {
        d.push(ty, |c| {
            c.push_default();
            Ok(())
        })
    };
    let mut d = Dynamic::new(None);
    push(&mut d, "Int64").unwrap();
    d.push_null();
    push(&mut d, "UInt8").unwrap();
    let encoded = |d: &Dynamic| {
        let mut w = Vec::new();
        d.write_prefix(&mut w);
        d.write(&mut w);
        w
    };
    let want = encoded(&d);
    for ty in ["Bool", "Int8", "String", "UInt16", "UInt64"] {
        push(&mut d, ty).unwrap();
    }
    d.truncate(3);
    assert_eq!(encoded(&d), want);
}

/// `push_value` leaves its entries out of the index until `push_bytes` needs
/// them there.
#[test]
fn lowcard_push_value_indexes_nothing() {
    let ty = crate::codec::types::parse("LowCardinality(String)").unwrap();
    let Ok(AnyColumn::LowCardinality(mut c)) = AnyColumn::for_type(&ty) else {
        panic!()
    };
    assert!(c.push_bytes(b"x"));
    for v in ["a", "b", "a"] {
        c.push_value(string(v)).unwrap();
    }
    c.push_default();
    assert_eq!((c.dict().len(), c.indexed()), (5, 1));
    c.truncate(4);
    assert!(c.push_bytes(b"a") && c.push_bytes(b"b"));
    assert_eq!((c.keys(), c.indexed()), (&[0, 1, 2, 3, 1, 2][..], 4));
}

/// The types of a block read whose rows are gone make room for a new one,
/// once its value was taken.
#[test]
fn dynamic_types_without_rows_make_room() {
    let one = |c: &mut AnyColumn| {
        c.push_default();
        Ok(())
    };
    let bytes = |d: &Dynamic| {
        let mut w = Vec::new();
        d.write_prefix(&mut w);
        d.write(&mut w);
        w
    };
    let mut d = dynamic_of("Dynamic");
    for i in 0..254 {
        d.push(&format!("FixedString({})", i + 1), one).unwrap();
    }
    let full = bytes(&d);
    let mut r = Reader::new(&full);
    d.read_prefix(&mut r).unwrap();
    d.read(&mut r, 254).unwrap();
    assert!(d.push("UUID", one).is_err());
    d.truncate(100);
    let before = bytes(&d);
    assert!(d.push("UUID", |_| Err(refused())).is_err());
    assert_eq!(bytes(&d), before);
    d.push("UUID", one).unwrap();
    d.push("FixedString(200)", one).unwrap();
    assert!(d.consistent());
    let names: Vec<String> = (0..102)
        .map(|i| match d.get(i) {
            DynValue::Typed { ty, .. } => ty.to_string(),
            v => panic!("{v:?}"),
        })
        .collect();
    let want: Vec<String> = (1..=100)
        .map(|n| format!("FixedString({n})"))
        .chain(["UUID".into(), "FixedString(200)".into()])
        .collect();
    assert_eq!(names, want);
    let w = bytes(&d);
    let mut back = dynamic_of("Dynamic");
    let mut r = Reader::new(&w);
    back.read_prefix(&mut r).unwrap();
    back.read(&mut r, 102).unwrap();
    assert_eq!(bytes(&back), w);
}

/// Also a refused row with a path the column has not.
#[test]
fn json_refused_new_paths_cost_only_themselves() {
    assert_fast("JSON", |c| {
        let AnyColumn::Json(j) = c else { panic!() };
        let started = std::time::Instant::now();
        for _ in 0..10_000 {
            j.push_row(|r| r.dynamic("p", "Int64", int64(1))).unwrap();
            let e = j.push_row(|r| {
                r.dynamic("new", "Int64", int64(2))?;
                Err(refused())
            });
            assert!(e.is_err());
        }
        assert_eq!(j.paths().collect::<Vec<_>>(), ["p"]);
        started
    });
}

/// A path pushed first in a later row, and again there, in rows with others.
#[test]
fn json_new_paths_in_later_rows() {
    let mut j = json_of("JSON");
    j.push_row(|r| r.dynamic("b", "Int64", int64(1))).unwrap();
    j.push_row(|_| Ok(())).unwrap();
    let new = |j: &mut Json, v| {
        j.push_row(|r| {
            r.dynamic("a", "Int64", int64(v))?;
            let e = r.dynamic("a", "Int64", int64(v));
            assert!(matches!(e, Err(Error::Usage(_))), "{e:?}");
            r.dynamic("c", "String", string("x"))
        })
        .unwrap();
        assert!(j.consistent());
    };
    new(&mut j, 2);
    j.push_row(|r| r.dynamic("a", "String", string("y")))
        .unwrap();
    let want = ["{b: Int64 1}", "{}", "{a: Int64 2, c: String x}"];
    assert_eq!(json_rows(&j)[..3], want);
    assert_eq!(json_rows(&json_roundtrip(&j).1), json_rows(&j));
    j.truncate(3);
    assert_eq!(json_rows(&json_roundtrip(&j).1), want);
    j.truncate(2);
    assert_eq!(j.paths().collect::<Vec<_>>(), ["b"]);
    new(&mut j, 2);
    assert_eq!(json_rows(&j), want);
}

/// Nor does a value copied from a column read bring such a type along, in
/// the binary values it holds.
#[test]
fn json_refuses_copied_values_of_types_the_server_has_not() {
    let unhex = |hex: &str| -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    };
    let types = REFUSED_TYPES.map(|(ty, hex)| (ty, hex, false));
    for (ty, hex, taken) in types.into_iter().chain([("Int8", "07", true)]) {
        // An empty Array of the type.
        let value = format!("1e{hex}00");
        // A name left out is read back as an empty one.
        let name = |t: ChType| t.resolved().to_string().replace("`` ", "");
        let read = super::shared::read_type(&mut Reader::new(&unhex(hex)), 1).unwrap();
        assert_eq!(name(read), name(crate::codec::types::parse(ty).unwrap()));
        let array = format!("1e2b0001{value}");
        let holders = [
            array.clone(),
            format!("1e2b0001{array}"),
            // Array(JSON(max_dynamic_paths=0)) [{x: value}]
            format!("1e3000002000000001010178{value}"),
        ];
        for hex in holders {
            let bytes = unhex(&hex);
            let (holder, col) = decode_shared(&bytes).unwrap();
            let mut j = json_of("JSON(max_dynamic_paths=0)");
            let r = j.push_row(|r| {
                r.dynamic("p", &holder.to_string(), |c| {
                    *c = col;
                    Ok(())
                })
            });
            if taken {
                r.unwrap();
                assert_eq!(j.shared(0).next(), Some((&b"p"[..], &bytes[..])));
            } else {
                let Err(Error::Usage(m)) = &r else {
                    panic!("{ty}: {r:?}")
                };
                assert!(m.contains("the server has no type"), "{ty}: {m}");
            }
        }
    }
}

/// The error of a value a shared path cannot take names what is wrong.
#[test]
fn json_shared_value_errors_say_why() {
    let mut j = json_of("JSON(max_dynamic_paths=0)");
    type Push = fn(&mut AnyColumn) -> Result<(), Error>;
    let cases: [(&str, Push, &str); 4] = [
        ("Int64", |_| Ok(()), "must push 1 value, not 0"),
        (
            "Int64",
            |c| int64(1)(c).and_then(|()| int64(2)(c)),
            "must push 1 value, not 2",
        ),
        (
            "Int64",
            |c| {
                *c = AnyColumn::for_type(&ChType::String).unwrap();
                string("x")(c)
            },
            "its column was replaced by a Str",
        ),
        (
            "Tuple(Int64, Int64)",
            |c| {
                let AnyColumn::Tuple(t) = c else { panic!() };
                int64(1)(&mut t.columns_mut()[0])
            },
            "has parts of different row counts",
        ),
    ];
    for (ty, push, why) in cases {
        let e = j.push_row(|r| r.dynamic("p", ty, push));
        let Err(Error::Usage(m)) = e else {
            panic!("{e:?}")
        };
        assert!(m.contains(ty) && m.contains(why), "{m}");
    }
}

/// The bytes of every fixed-width type are the server's on any machine: read,
/// written in a block and written as a shared value.
#[test]
fn fixed_width_bytes_are_the_servers() {
    use crate::types::{Bf16, I256, U256};
    fn check<T: FixedWidth + PartialEq + std::fmt::Debug>(ty: &str, value: T, bytes: &[u8]) {
        let t = crate::codec::types::parse(ty).unwrap();
        let zeros = vec![0; bytes.len()];
        let block = [bytes, &zeros, bytes].concat();
        let mut n = Num::<T>::new();
        n.read(&mut Reader::new(&block), 3).unwrap();
        assert_eq!((n.values()[0], n.values()[2]), (value, value), "{ty}");
        assert!(n.accepts(&t), "{ty}");
        check_column(ty, &block, bytes);
    }
    /// A block of three rows, of which the first is `bytes`.
    fn check_column(ty: &str, block: &[u8], bytes: &[u8]) {
        let t = crate::codec::types::parse(ty).unwrap();
        let mut c = AnyColumn::for_type(&t).unwrap();
        c.read(&mut Reader::new(block), 3).unwrap();
        let mut w = Vec::new();
        c.write(&mut w);
        assert_eq!(w, block, "{ty}");
        w.clear();
        super::shared::write_value(&t, &c, 0, &mut w).unwrap();
        assert_eq!(w, bytes, "{ty}");
    }
    let le: Vec<u8> = (1..=32).collect();
    let wide: [u8; 32] = le[..].try_into().unwrap();
    check("Int8", 1i8, &le[..1]);
    check("UInt8", 1u8, &le[..1]);
    check("Int16", 0x0201i16, &le[..2]);
    check("UInt16", 0x0201u16, &le[..2]);
    check("BFloat16", Bf16(0x0201), &le[..2]);
    check("Int32", 0x0403_0201i32, &le[..4]);
    check("UInt32", 0x0403_0201u32, &le[..4]);
    check("IPv4", 0x0403_0201u32, &le[..4]);
    check("Float32", 1.5f32, &[0, 0, 0xc0, 0x3f]);
    check("Int64", 0x0807_0605_0403_0201i64, &le[..8]);
    check("UInt64", 0x0807_0605_0403_0201u64, &le[..8]);
    check("Float64", 1.5f64, &[0, 0, 0, 0, 0, 0, 0xf8, 0x3f]);
    let v = 0x100f_0e0d_0c0b_0a09_0807_0605_0403_0201i128;
    check("Int128", v, &le[..16]);
    check("Decimal(38, 3)", v, &le[..16]);
    check("UInt128", v as u128, &le[..16]);
    check("Int256", I256(wide), &le);
    check("Decimal(76, 3)", I256(wide), &le);
    check("UInt256", U256(wide), &le);
    let five = [&[5][..], &[0; 31]].concat();
    check("Int256", I256::from(5), &five);
    check("UInt256", U256::from(5), &five);
    for (ty, width) in [("UUID", 16), ("IPv6", 16), ("FixedString(3)", 3)] {
        let block = [&le[..width], &vec![0; width], &le[..width]].concat();
        check_column(ty, &block, &le[..width]);
    }
}

/// A type read keeps its members' order and a Dynamic its types' spelling,
/// which depend on the server's version: 24.8 does not quote `from`.
#[test]
fn members_read_keep_the_server_order() {
    use crate::codec::types::{parse, parse_sent};
    let sent = "Variant(Tuple(`table` UInt8), Tuple(a UInt8), Tuple(from UInt8))";
    let newest = "Variant(Tuple(`from` UInt8), Tuple(`table` UInt8), Tuple(a UInt8))";
    assert_eq!(parse(sent).unwrap().to_string(), newest);
    assert_eq!(parse(newest).unwrap().to_string(), newest);
    let ty = parse_sent(sent).unwrap();
    let AnyColumn::Variant(mut v) = AnyColumn::for_type(&ty).unwrap() else {
        panic!()
    };
    let one = |c: &mut AnyColumn| {
        c.push_default();
        Ok(())
    };
    // A member by either spelling.
    for (name, d) in [
        ("Tuple(a UInt8)", 1),
        ("Tuple(from UInt8)", 2),
        ("Tuple(`from` UInt8)", 2),
        ("Tuple(table UInt8)", 0),
    ] {
        v.push(name, one).unwrap();
        assert_eq!(v.discriminator(v.len() - 1), Some(d), "{name}");
    }
    assert!(v.accepts(&ty));

    // Nested has a name of its own there, and sorts after Int8.
    let header = parse_sent("Variant(Int8, Nested(a UInt8))").unwrap();
    assert_eq!(
        header.to_string(),
        "Variant(Int8, Array(Tuple(a UInt8)))",
        "in the order sent"
    );

    let mut w = vec![1, 0, 0, 0, 0, 0, 0, 0, 2, 2];
    w.extend(wire_str(b"Array(Variant(Int8, Nested(a UInt8)))"));
    w.extend(wire_str(b"Tuple(from UInt8)"));
    // Prefixes of the members; one row of each, [Int8 7] and (8).
    w.extend([0; 16]);
    let prefix = w.len();
    w.extend([0, 2]);
    w.extend([1, 0, 0, 0, 0, 0, 0, 0, 0, 7]);
    w.push(8);
    let mut d = dynamic_of("Dynamic");
    let mut r = Reader::new(&w);
    d.read_prefix(&mut r).unwrap();
    assert_eq!(r.remaining(), w.len() - prefix);
    d.read(&mut r, 2).unwrap();
    assert_eq!(r.remaining(), 0);
    let bytes = |d: &Dynamic| {
        let mut w = Vec::new();
        d.write_prefix(&mut w);
        d.write(&mut w);
        w
    };
    assert_eq!(bytes(&d), w);
    assert!(dyn_cell(&d, 0).ends_with("[Int8 7]"), "{}", dyn_cell(&d, 0));
    // The type read, not one more.
    d.push("Tuple(`from` UInt8)", one).unwrap();
    d.push("Tuple(from UInt8)", one).unwrap();
    assert!(bytes(&d).starts_with(&w[..prefix]));
}

/// A type that server versions name differently has no place among a
/// Dynamic's members that is right for all of them.
#[test]
fn dynamic_pushes_a_type_named_by_version_as_shared() {
    let one = |c: &mut AnyColumn| {
        c.push_default();
        Ok(())
    };
    let shared = |ty: &str| {
        let mut d = dynamic_of("Dynamic");
        d.push(ty, one).unwrap_or_else(|e| panic!("{ty}: {e}"));
        // Again, and by its other spelling.
        d.push(ty, one).unwrap();
        d.push(&ty.replace("`Select`", "Select"), one).unwrap();
        let n = (0..3)
            .filter(|&i| matches!(d.get(i), DynValue::Shared(_)))
            .count();
        assert!(n == 0 || n == 3, "{ty}: {n} of 3");
        n == 3
    };
    for ty in [
        "Tuple(from UInt8)",
        "Tuple(`Select` UInt8)",
        "Array(Tuple(a Map(String, Tuple(VALUES UInt8))))",
        "Nested(a UInt8, from UInt8)",
        "JSON(from UInt8)",
        "JSON(`skip` UInt8)",
        "JSON(SKIP values)",
        "Array(Variant(Tuple(from UInt8), String))",
    ] {
        assert!(shared(ty), "{ty}");
    }
    for ty in [
        "Tuple(a UInt8)",
        "Tuple(`table` UInt8)",
        "Tuple(skip UInt8)",
        "Tuple(from_ UInt8)",
        "Array(Variant(Tuple(`table` UInt8), Tuple(a UInt8)))",
    ] {
        assert!(!shared(ty), "{ty}");
    }
    let text = "Enum8('`from`' = 1, 'it\\'s `select`' = 2)";
    let mut d = dynamic_of("Dynamic");
    d.push(text, one).unwrap();
    assert!(matches!(d.get(0), DynValue::Typed { .. }));

    // No order of these members is right for every version.
    for ty in [
        "Array(Variant(Tuple(from UInt8), Tuple(a UInt8)))",
        "Map(String, Variant(Tuple(from UInt8), Tuple(select UInt8)))",
        "Tuple(x Variant(Tuple(z Tuple(values UInt8)), Tuple(z Tuple(a UInt8))))",
    ] {
        let e = d.push(ty, one).unwrap_err();
        assert!(matches!(e, Error::Usage(_)), "{ty}: {e}");
        assert_eq!(d.len(), 1, "{ty}");
        let mut j = json_of("JSON(max_dynamic_paths=0)");
        assert!(j.push_row(|r| r.dynamic("p", ty, one)).is_err(), "{ty}");
        assert_eq!(j.len(), 0, "{ty}");
    }
}

/// A nested Dynamic decoded keeps a value in its binary form when its type,
/// named as `ChType` does, may be ordered otherwise by the server.
#[test]
fn decoded_dynamic_keeps_types_ordered_by_version_as_bytes() {
    let tuple = |name: &str| [&[0x20, 1], &wire_str(name.as_bytes())[..], &[1]].concat();
    let variant = |a: &[u8], b: &[u8]| [&[0x1e, 0x2a, 2], a, b, &[1, 0, 7]].concat();
    let nested = [&[0x2f, 1], &wire_str(b"a")[..], &[1]].concat();
    for (value, shared) in [
        (variant(&[0x07], &nested), true),
        (variant(&tuple("a"), &tuple("from")), true),
        ([&tuple("from")[..], &[7]].concat(), true),
        (variant(&[0x07], &[0x15]), false),
        ([&tuple("a")[..], &[7]].concat(), false),
    ] {
        // Array(Dynamic) of the value.
        let bytes = [&[0x1e, 0x2b, 32, 1], &value[..]].concat();
        let (_, AnyColumn::Array(a)) = decode_shared(&bytes).unwrap() else {
            panic!("{bytes:02x?}")
        };
        let AnyColumn::Dynamic(d) = a.inner() else {
            panic!("{a:?}")
        };
        match d.get(0) {
            DynValue::Shared(b) => assert!(shared && b == value, "{value:02x?}"),
            DynValue::Typed { ty, .. } => assert!(!shared, "{ty}"),
            v => panic!("{v:?}"),
        }
    }
}

/// A JSON block read with more dynamic paths than its type's limit is written
/// with those past it in the shared data.
#[test]
fn json_block_over_its_limit_is_written_within_it() {
    let set = |r: &mut JsonRow<'_>, path: &str, v: i64| {
        r.dynamic(path, "Int64", |c| {
            let AnyColumn::I64(c) = c else { panic!() };
            c.push(v);
            Ok(())
        })
    };
    let bytes = |j: &Json| {
        j.check_write(Some((26, 8))).unwrap();
        let mut w = Vec::new();
        j.write_prefix(&mut w);
        j.write(&mut w);
        w
    };
    let read = |ty: &str, w: &[u8], rows: usize| {
        let mut j = json_of(ty);
        let mut r = Reader::new(w);
        j.read_prefix(&mut r).unwrap();
        j.read(&mut r, rows).unwrap();
        assert_eq!(r.remaining(), 0);
        j
    };
    let value = |j: &Json, path: &str, i: usize| match j.get(path, i) {
        JsonValue::Null => None,
        JsonValue::Typed { col, row, .. } => {
            let AnyColumn::I64(c) = col else { panic!() };
            Some(c.values()[row])
        }
        JsonValue::Shared(b) => {
            let (_, AnyColumn::I64(c)) = decode_shared(b).unwrap() else {
                panic!()
            };
            Some(c.values()[0])
        }
    };
    // Dynamic b, d and f; a, c, e and g in the shared data.
    let rows: [&[&str]; 5] = [
        &["b", "d", "f"],
        &["g", "a", "b", "c", "d", "e", "f"],
        &[],
        &["f", "a"],
        &["d", "c"],
    ];
    let mut source = json_of("JSON(max_dynamic_paths=3)");
    for (i, paths) in (0i64..).zip(rows) {
        source
            .push_row(|r| {
                (0i64..)
                    .zip(paths)
                    .try_for_each(|(k, p)| set(r, p, 10 * i + k))
            })
            .unwrap();
    }
    let wire = bytes(&source);
    for max in 0..=3u8 {
        let ty = format!("JSON(max_dynamic_paths={max})");
        let j = read(&ty, &wire, rows.len());
        assert_eq!(j.paths().count(), 3);
        let out = bytes(&j);
        assert_eq!(out[8..10], [max, max]);
        if max == 3 {
            assert_eq!(out, wire);
        }
        let back = read(&ty, &out, rows.len());
        assert_eq!(back.paths().count(), usize::from(max));
        for i in 0..rows.len() {
            for p in ["a", "b", "c", "d", "e", "f", "g"] {
                assert_eq!(value(&back, p, i), value(&source, p, i), "{max}: {p}, {i}");
            }
            let keys: Vec<&[u8]> = back.shared(i).map(|(p, _)| p).collect();
            assert!(keys.is_sorted_by(|a, b| a < b), "{max}: {keys:?}");
        }
        // As a part of other columns too.
        let mut w = vec![];
        rows.iter()
            .enumerate()
            .for_each(|(i, _)| w.extend((i as u64 + 1).to_le_bytes()));
        let mut a =
            AnyColumn::for_type(&crate::codec::types::parse(&format!("Array({ty})")).unwrap())
                .unwrap();
        let block = [
            &wire[..prefix_len(&source)],
            &w,
            &wire[prefix_len(&source)..],
        ]
        .concat();
        let mut r = Reader::new(&block);
        a.read_prefix(&mut r).unwrap();
        a.read(&mut r, rows.len()).unwrap();
        a.check_write(Some((26, 8))).unwrap();
        let mut w = vec![];
        a.write_prefix(&mut w);
        assert_eq!(w[8..10], [max, max]);
    }

    // The path a is in the shared data of row 1: it is the one to move.
    let mut source = json_of("JSON(max_dynamic_paths=2)");
    source
        .push_row(|r| {
            [("a", 1), ("z", 2)]
                .into_iter()
                .try_for_each(|(p, v)| set(r, p, v))
        })
        .unwrap();
    source.push_row(|r| set(r, "q", 3)).unwrap();
    let mut wire = bytes(&source);
    let at = wire.windows(2).rposition(|w| w == [1, b'q']).unwrap();
    wire[at + 1] = b'a';
    let j = read("JSON(max_dynamic_paths=1)", &wire, 2);
    let back = read("JSON(max_dynamic_paths=1)", &bytes(&j), 2);
    assert_eq!(back.paths().collect::<Vec<_>>(), ["z"]);
    assert_eq!(
        (value(&back, "a", 0), value(&back, "a", 1)),
        (Some(1), Some(3))
    );
    assert_eq!(value(&back, "z", 0), Some(2));

    // One row with the path in both has no right value.
    let mut source = json_of("JSON(max_dynamic_paths=1)");
    source
        .push_row(|r| {
            [("a", 1), ("q", 2)]
                .into_iter()
                .try_for_each(|(p, v)| set(r, p, v))
        })
        .unwrap();
    let mut wire = bytes(&source);
    let at = wire.windows(2).rposition(|w| w == [1, b'q']).unwrap();
    wire[at + 1] = b'a';
    let e = read("JSON(max_dynamic_paths=0)", &wire, 1)
        .check_write(Some((26, 8)))
        .unwrap_err();
    assert!(e.to_string().contains("path a"), "{e}");
}

/// The length of a JSON column's prefix.
fn prefix_len(j: &Json) -> usize {
    let mut w = Vec::new();
    j.write_prefix(&mut w);
    w.len()
}

/// A Dynamic block read goes back to a server that orders its types, by the
/// names as sent, as the one it came from, and is refused for another.
#[test]
fn dynamic_block_read_goes_to_servers_of_its_order() {
    const ALL: [(u64, u64); 8] = [
        (23, 1),
        (24, 8),
        (25, 3),
        (25, 8),
        (26, 1),
        (26, 3),
        (26, 5),
        (26, 8),
    ];
    // The types as sent, and the first and last of ALL that take them.
    let cases: [(&[&str], usize, usize); 20] = [
        (&["Tuple(a UInt8)", "Tuple(from UInt8)"], 0, 5),
        (&["Tuple(`from` UInt8)", "Tuple(a UInt8)"], 7, 7),
        (&["Tuple(a UInt8)", "Tuple(select UInt8)"], 0, 3),
        (&["Tuple(`select` UInt8)", "Tuple(a UInt8)"], 5, 7),
        (&["Tuple(a UInt8)", "Tuple(z Tuple(VALUES UInt8))"], 0, 7),
        (&["Tuple(from UInt8)"], 0, 7),
        (&["Int8", "Tuple(from UInt8)"], 0, 7),
        (&["Tuple(`table` UInt8)", "Tuple(a UInt8)"], 0, 7),
        (&["Enum8('a' = 1)", "Enum8('from' = 1)"], 0, 7),
        (&["Array(Variant(Tuple(a UInt8), Tuple(from UInt8)))"], 0, 5),
        (
            &["Map(String, Variant(Tuple(`from` UInt8), Tuple(a UInt8)))"],
            7,
            7,
        ),
        (&["Array(Variant(Int8, Nested(a UInt8)))"], 0, 7),
        // The JSON path skip, bare to 24.8, and the keyword.
        (&["JSON(a UInt8)", "JSON(skip UInt8)"], 0, 1),
        (&["JSON(`skip` UInt8)", "JSON(a UInt8)"], 3, 7),
        (&["JSON(a UInt8)", "JSON(skip Array(UInt8))"], 0, 1),
        (&["JSON(SKIP a)", "JSON(a UInt8)"], 0, 7),
        (&["Tuple(a UInt8)", "Tuple(skip UInt8)"], 0, 7),
        // A quote in a quoted name.
        (&["Tuple(`a``from` UInt8)", "Tuple(`a``z` UInt8)"], 0, 7),
        (&["Array(Variant(Int8, Nested(from UInt8)))"], 0, 7),
        (
            &["Array(Variant(Nested(a UInt8), Nested(values UInt8)))"],
            0,
            5,
        ),
    ];
    for (types, first, last) in cases {
        let mut w = vec![1, 0, 0, 0, 0, 0, 0, 0];
        w.extend([types.len() as u8; 2]);
        types.iter().for_each(|t| w.extend(wire_str(t.as_bytes())));
        // No rows are needed; the members' prefixes are zeros.
        w.extend([0; 64]);
        let mut d = dynamic_of("Dynamic");
        d.read_prefix(&mut Reader::new(&w)).unwrap();
        for (i, server) in ALL.into_iter().enumerate() {
            let got = d.check_write(Some(server));
            assert_eq!(
                got.is_ok(),
                (first..=last).contains(&i),
                "{types:?}, {server:?}: {got:?}"
            );
        }
    }
}

/// A callback may replace the column it is given: the block is refused when
/// that is not one of the member's type.
#[test]
fn replaced_member_columns_are_checked() {
    use crate::codec::types::{parse, parse_sent};
    let sent = "Array(Variant(Tuple(a UInt8), Tuple(from UInt8)))";
    let hand = "Array(Variant(Tuple(from UInt8), Tuple(a UInt8)))";
    let mut other = AnyColumn::for_type(&parse_sent(sent).unwrap()).unwrap();
    other.push_default();
    let mut text = AnyColumn::Str(Default::default());
    text.push_default();
    let mut same = AnyColumn::for_type(&parse(hand).unwrap()).unwrap();
    same.push_default();
    for (col, ok) in [(other, false), (text, false), (same, true)] {
        let put = |c: &mut AnyColumn| {
            *c = col.clone();
            Ok(())
        };
        let ty = parse(&format!("Variant({hand}, UInt8)")).unwrap();
        let mut v = AnyColumn::for_type(&ty).unwrap();
        let AnyColumn::Variant(c) = &mut v else {
            panic!()
        };
        c.push(hand, put).unwrap();
        assert_eq!(v.check_write(Some((26, 8))).is_ok(), ok);
        let mut j = json_of(&format!("JSON(t {hand})"));
        j.push_row(|r| r.typed("t", put)).unwrap();
        assert_eq!(j.check_write(Some((26, 8))).is_ok(), ok);
    }
    let mut d = dynamic_of("Dynamic");
    d.push("Array(UInt8)", |c| {
        *c = AnyColumn::Str(Default::default());
        c.push_default();
        Ok(())
    })
    .unwrap();
    let e = d.check_write(Some((26, 8))).unwrap_err();
    assert!(e.to_string().contains("Array(UInt8)"), "{e}");
}

/// Blocks with more dynamic paths than the type's limit, against the server
/// named by `CHCONN_TEST_URL`: it holds every value, and its memory tracking
/// stays sane (before 26.8 it fails or stops on such blocks).
#[tokio::test]
async fn json_blocks_over_their_limit_insert() {
    let Ok(url) = std::env::var("CHCONN_TEST_URL") else {
        eprintln!("skipping: CHCONN_TEST_URL not set");
        return;
    };
    let mut cfg = crate::Config::from_url(&url).unwrap();
    let mut conn = crate::Conn::connect(&cfg).await.unwrap();
    // Not every version has it.
    let set = "allow_experimental_json_type";
    let probe = conn.query("SELECT 1").setting(set, 1).exec().await;
    if probe.is_ok() {
        cfg.settings.push((set.into(), "1".into()));
        conn = crate::Conn::connect(&cfg).await.unwrap();
    }
    const ROWS: usize = 40;
    let names = |i: usize| ["id".into(), format!("k{}", i % 7), format!("o.p{}", i % 3)];
    let push = |c: &mut AnyColumn, i: usize| {
        let AnyColumn::Json(j) = c else { panic!() };
        j.push_row(|r| {
            names(i).iter().try_for_each(|p| {
                r.dynamic(p, "Int64", |c| {
                    let AnyColumn::I64(c) = c else { panic!() };
                    c.push(i as i64);
                    Ok(())
                })
            })
        })
        .unwrap();
    };
    // The column of type `to` read from what one of type `from` writes.
    let read_as = |to: &str, from: &AnyColumn| {
        let mut w = Vec::new();
        from.write_prefix(&mut w);
        from.write(&mut w);
        let mut c = AnyColumn::for_type(&crate::codec::types::parse(to).unwrap()).unwrap();
        let mut r = Reader::new(&w);
        c.read_prefix(&mut r).unwrap();
        c.read(&mut r, from.len()).unwrap();
        c
    };
    let of = |ty: &str| AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap()).unwrap();
    let ty = "JSON(max_dynamic_paths=2)";
    let t = "chconn_test_json_over_limit";
    for engine in ["Memory", "MergeTree ORDER BY id"] {
        conn.exec(&format!("DROP TABLE IF EXISTS {t}"))
            .await
            .unwrap();
        conn.exec(&format!(
            "CREATE TABLE {t} (id UInt32, j {ty}, a Array({ty})) ENGINE = {engine}"
        ))
        .await
        .unwrap();
        let sql = format!("INSERT INTO {t}");
        let mut ins = conn.query(&sql).insert().await.unwrap();
        for block in 0..3 {
            let mut id = Num::<u32>::new();
            let (mut j, mut a) = (of("JSON"), of("Array(JSON)"));
            for i in block * ROWS..(block + 1) * ROWS {
                id.push(i as u32);
                push(&mut j, i);
                let AnyColumn::Array(a) = &mut a else {
                    panic!()
                };
                a.push_with(|c| {
                    push(c, i);
                    push(c, i + 1);
                });
            }
            let (j, a) = (read_as(ty, &j), read_as(&format!("Array({ty})"), &a));
            ins.write(&vec![AnyColumn::U32(id), j, a]).await.unwrap();
        }
        ins.finish().await.unwrap();
        if engine != "Memory" {
            conn.exec(&format!("OPTIMIZE TABLE {t} FINAL"))
                .await
                .unwrap();
        }
        let paths = |i: &str, of: &str| {
            format!(
                "arraySort(JSONAllPaths({of})) = arraySort(['id', concat('k', toString(({i}) % 7)), \
                 concat('o.p', toString(({i}) % 3))]) AND {of}.id::Int64 = {i} \
                 AND length(JSONDynamicPaths({of})) <= 2"
            )
        };
        let sql = format!(
            "SELECT countIf({} AND {} AND {}), \
             (SELECT max(value) FROM system.metrics WHERE metric = 'MemoryTracking')::Int64 \
             FROM (SELECT id, j, a[1] AS x, a[2] AS y FROM {t})",
            paths("id", "j"),
            paths("id", "x"),
            paths("id + 1", "y"),
        );
        let mut sel = conn.query(&sql).select_any().await.unwrap();
        assert!(sel.next().await.unwrap());
        let AnyColumn::U64(good) = &sel.columns()[0] else {
            panic!("{:?}", sel.columns()[0])
        };
        assert_eq!(good.values(), [3 * ROWS as u64], "{engine}");
        let memory = match &sel.columns()[1] {
            AnyColumn::I64(m) => m.values()[0],
            AnyColumn::Nullable(n) => match n.inner() {
                AnyColumn::I64(m) => m.values()[0],
                c => panic!("{c:?}"),
            },
            c => panic!("{c:?}"),
        };
        assert!(memory < 16 << 30, "the server tracks {memory} bytes");
        while sel.next().await.unwrap() {}
    }
    conn.exec(&format!("DROP TABLE {t}")).await.unwrap();
}

/// A push finds the member of a block read by any spelling, its Variant's
/// members in the server's order.
#[test]
fn dynamic_push_finds_a_variant_type_read() {
    let sent = "Array(Variant(Tuple(a UInt8), Tuple(from UInt8)))";
    let mut w = vec![1, 0, 0, 0, 0, 0, 0, 0, 1, 1];
    w.extend(wire_str(sent.as_bytes()));
    w.extend([0; 16]); // Prefixes of the Dynamic's Variant and the member's.
    w.push(0);
    w.extend([0; 8]); // An empty array.
    let mut d = dynamic_of("Dynamic");
    let mut r = Reader::new(&w);
    d.read_prefix(&mut r).unwrap();
    d.read(&mut r, 1).unwrap();
    assert_eq!(r.remaining(), 0);
    for ty in [
        sent,
        "Array(Variant(Tuple(a UInt8), Tuple(`from` UInt8)))",
        "Array(Variant(Tuple(`from` UInt8), Tuple(a UInt8)))",
    ] {
        d.push(ty, |c| {
            c.push_default();
            Ok(())
        })
        .unwrap();
        let i = d.len() - 1;
        assert!(matches!(d.get(i), DynValue::Typed { row, .. } if row == i));
    }
}

/// A Dynamic block with the types `names`, in the order of the server that
/// wrote them, and one row: the default value of the first.
fn dynamic_sent(names: &[&str]) -> Dynamic {
    use crate::codec::types::parse_sent;
    let mut w = vec![2, 0, 0, 0, 0, 0, 0, 0, names.len() as u8];
    names.iter().for_each(|n| w.extend(wire_str(n.as_bytes())));
    w.extend([0; 8]); // The Variant's mode.
    let mut row = vec![0];
    for (i, n) in names.iter().enumerate() {
        let mut c = AnyColumn::for_type(&parse_sent(n).unwrap()).unwrap();
        c.write_prefix(&mut w);
        if i == 0 {
            c.push_default();
            c.write(&mut row);
        }
    }
    w.extend(row);
    read_dynamic("Dynamic", &w, 1).unwrap()
}

/// 24.8 orders the JSON path skip by its name without quotes, which the block
/// is written with.
#[test]
fn dynamic_block_with_bare_skip_keeps_its_order() {
    let put = |c: &mut AnyColumn| {
        c.push_default();
        Ok(())
    };
    let types = |d: &Dynamic| -> Vec<String> {
        let name = |i| match d.get(i) {
            DynValue::Typed { ty, .. } => ty.to_string(),
            v => panic!("{v:?}"),
        };
        (0..d.len()).map(name).collect()
    };
    let (a, n) = ("Array(JSON(a UInt8))", "Array(JSON(n UInt8))");
    let (z, skip) = ("Array(JSON(z UInt8))", "Array(JSON(`skip` UInt8))");
    let mut d = dynamic_sent(&[a, "Array(JSON(skip UInt8))"]);
    let mut want = vec![a];
    // Read from the server, then twice what was written here.
    for ty in [n, skip, z] {
        d.check_write(Some((24, 8))).unwrap();
        d.push(ty, put).unwrap();
        want.push(ty);
        assert_eq!(types(&d), want);
        d.check_write(Some((24, 8))).unwrap();
        assert!(d.check_write(Some((25, 8))).is_err());
        d = dyn_roundtrip(&d, "Dynamic").1;
        assert_eq!(types(&d), want);
    }
}

#[test]
fn dynamic_push_tells_the_path_skip_from_the_keyword() {
    let (path, keyword) = ("Array(JSON(skip UInt8))", "Array(JSON(SKIP UInt8))");
    let mut d = dynamic_sent(&[keyword, path]);
    for (ty, want) in [
        (path, "Array(JSON(`skip` UInt8))"),
        ("Array(JSON(`skip` UInt8))", "Array(JSON(`skip` UInt8))"),
        (keyword, keyword),
    ] {
        d.push(ty, |c| {
            c.push_default();
            Ok(())
        })
        .unwrap();
        let DynValue::Typed { ty, .. } = d.get(d.len() - 1) else {
            panic!()
        };
        assert_eq!(ty.to_string(), want);
    }
}

#[test]
fn variant_push_finds_a_member_as_sent() {
    use crate::codec::types::parse_sent;
    let inner = "Array(Variant(Tuple(a UInt8), Tuple(from UInt8)))";
    let path = "Array(JSON(skip UInt8))";
    let ty = parse_sent(&format!(
        "Variant(Array(JSON(SKIP UInt8)), {path}, {inner}, JSON(skip Array(UInt8)))"
    ))
    .unwrap();
    let AnyColumn::Variant(mut v) = AnyColumn::for_type(&ty).unwrap() else {
        panic!()
    };
    for (ty, d) in [
        ("Array(JSON(SKIP UInt8))", 0),
        (path, 1),
        ("Array(JSON(`skip` UInt8))", 1),
        (inner, 2),
        ("Array(Variant(Tuple(a UInt8), Tuple(`from` UInt8)))", 2),
        ("Array(Variant(Tuple(`from` UInt8), Tuple(a UInt8)))", 2),
        // By hand this is no type: the keyword takes a path.
        ("JSON(skip Array(UInt8))", 3),
    ] {
        v.push(ty, |c| {
            c.push_default();
            Ok(())
        })
        .unwrap();
        assert_eq!(v.discriminator(v.len() - 1), Some(d), "{ty}");
    }
    assert!(
        v.push("Array(Variant(Tuple(a UInt8)))", |_| Ok(()))
            .is_err()
    );
}

/// A shared value is written at once, so its nested columns are checked then.
#[test]
fn replaced_columns_in_a_shared_value_are_refused() {
    // Replaces the typed path of the JSON column in `c` with an empty string.
    fn replace(c: &mut AnyColumn) {
        match c {
            AnyColumn::Json(j) => {
                let mut text = AnyColumn::Str(Default::default());
                text.push_default();
                j.push_row(|r| {
                    r.typed("from", |c| {
                        *c = text;
                        Ok(())
                    })
                })
                .unwrap();
            }
            AnyColumn::Array(a) => {
                a.push_with(replace);
            }
            AnyColumn::Tuple(t) => replace(&mut t.columns_mut()[0]),
            AnyColumn::Map(m) => {
                m.keys_mut().push_default();
                replace(m.values_mut());
                m.push_row(1);
            }
            AnyColumn::Variant(v) => v
                .push("JSON(from UInt8)", |c| {
                    replace(c);
                    Ok(())
                })
                .unwrap(),
            c => panic!("{c:?}"),
        }
    }
    for ty in [
        "JSON(from UInt8)",
        "Array(JSON(from UInt8))",
        "Tuple(JSON(from UInt8))",
        "Map(String, JSON(from UInt8))",
        "Array(Variant(JSON(from UInt8), UInt8))",
    ] {
        let mut d = dynamic_of("Dynamic");
        let e = d
            .push(ty, |c| {
                replace(c);
                Ok(())
            })
            .unwrap_err();
        assert!(e.to_string().contains("JSON path from"), "{e}");
        assert_eq!(d.len(), 0);
        // The next value is as before.
        d.push(ty, |c| {
            c.push_default();
            Ok(())
        })
        .unwrap();
        assert!(matches!(d.get(0), DynValue::Shared(_)));
    }
}

#[test]
fn dynamic_push_finds_a_type_with_a_field_named_nested() {
    let put = |c: &mut AnyColumn| {
        c.push_default();
        Ok(())
    };
    let hand = "Variant(Tuple(`from` UInt8), Tuple(a UInt8))";
    let sent = "Variant(Tuple(a UInt8), Tuple(from UInt8))";
    let mut d = dynamic_sent(&[&format!("Array(Tuple(`Nested(` {sent}))")]);
    d.push(&format!("Array(Tuple(`Nested(` {hand}))"), put)
        .unwrap();
    assert!(matches!(d.get(1), DynValue::Typed { row: 1, .. }));
    // A Nested is another type than the Array it is read as.
    let mut d = dynamic_sent(&[&format!("Nested(`Array(` {sent})")]);
    assert!(
        d.push(&format!("Array(Tuple(`Array(` {hand}))"), put)
            .is_err()
    );
}

/// A push into a Variant takes a name that only reads as one given by hand.
#[test]
fn variant_push_takes_a_name_no_server_writes() {
    let ty = crate::codec::types::parse("Variant(JSON(`skip` UInt8, SKIP UInt8))").unwrap();
    let AnyColumn::Variant(mut v) = AnyColumn::for_type(&ty).unwrap() else {
        panic!()
    };
    v.push("JSON(skip UInt8, `skip` UInt8)", |c| {
        c.push_default();
        Ok(())
    })
    .unwrap();
    assert_eq!(v.discriminator(0), Some(0));
}

/// A Nested that was read is an Array of Tuples here: moved to shared data it
/// would be of that type, so it is refused.
#[test]
fn nested_values_do_not_change_type_in_shared_data() {
    use super::shared::encode_shared;
    use crate::codec::types::parse;

    let (nested, array) = ("Nested(a UInt8)", "Array(Tuple(a UInt8))");
    let dynamic = |name| AnyColumn::Dynamic(Box::new(dynamic_sent(&[name])));
    let ty = parse("Dynamic").unwrap();
    encode_shared(&ty, &dynamic(array), 0).unwrap();
    let e = encode_shared(&ty, &dynamic(nested), 0).unwrap_err();
    assert!(e.to_string().contains(nested), "{e}");

    let mut j = json_of("JSON");
    j.push_row(|r| {
        ["a", "b"].into_iter().try_for_each(|p| {
            r.dynamic(p, array, |c| {
                c.push_default();
                Ok(())
            })
        })
    })
    .unwrap();
    let mut wire = json_bytes(&j);
    let at = |w: &[u8]| {
        w.windows(array.len())
            .rposition(|w| w == array.as_bytes())
            .unwrap()
    };
    let at = at(&wire);
    wire.splice(at - 1..at + array.len(), wire_str(nested.as_bytes()));
    let mut j = json_of("JSON(max_dynamic_paths=1)");
    let mut r = Reader::new(&wire);
    j.read_prefix(&mut r).unwrap();
    j.read(&mut r, 1).unwrap();
    let e = j.check_write(Some((26, 8))).unwrap_err();
    assert!(e.to_string().contains(nested), "{e}");
}

/// The default of an Enum is its lowest value, as the server's; it may have
/// no 0.
#[test]
fn enum_default_is_its_lowest_value() {
    let e = "Enum8('b' = 2, 'a' = 1)";
    let any = format!("SimpleAggregateFunction(any, {e})");
    let tuple = format!("Tuple({e}, UInt8)");
    for (ty, want) in [
        (e, vec![1]),
        (&any, vec![1]),
        ("Enum8('z' = 0, 'n' = -2)", vec![0xFE]),
        ("Enum16('a' = 300, 'b' = 258)", vec![2, 1]),
        (&tuple, vec![1, 0]),
    ] {
        let bytes = |c: &AnyColumn| {
            let mut w = Vec::new();
            c.write(&mut w);
            w
        };
        let t = crate::codec::types::parse(ty).unwrap();
        let mut c = AnyColumn::for_type(&t).unwrap();
        c.push_default();
        assert_eq!(bytes(&c), want, "{ty}");
        // A typed JSON path that a row lacks, in a shared value too (which has
        // no SimpleAggregateFunction).
        let mut j = json_of(&format!("JSON(p {ty})"));
        j.push_row(|_| Ok(())).unwrap();
        let JsonValue::Typed { col, .. } = j.get("p", 0) else {
            panic!()
        };
        assert_eq!(bytes(col), want, "{ty}");
        if ty == any {
            continue;
        }
        let t = crate::codec::types::parse(&format!("JSON(p {ty})")).unwrap();
        let mut w = Vec::new();
        crate::codec::column::shared::write_value_type(&t, &mut w).unwrap();
        w.push(0); // No paths.
        let (_, c) = decode_shared(&w).unwrap();
        let AnyColumn::Json(j) = c else { panic!() };
        let JsonValue::Typed { col, .. } = j.get("p", 0) else {
            panic!()
        };
        assert_eq!(bytes(col), want, "{ty}");
    }
}

/// -0.0 is not 0.0, nor one NaN another: each keeps its bits in a dictionary.
#[test]
fn lowcard_floats_keep_their_bits() {
    let bits = [
        0,
        1 << 63,
        0x7FF8 << 48,
        0xFFF8 << 48,
        (0x7FF8 << 48) | 1,
        0,
    ];
    for ty in [
        "LowCardinality(Float64)",
        "LowCardinality(Nullable(Float64))",
        "SimpleAggregateFunction(any, LowCardinality(Float64))",
    ] {
        let t = crate::codec::types::parse(ty).unwrap();
        let new = || match AnyColumn::for_type(&t).unwrap() {
            AnyColumn::LowCardinality(c) => c,
            c => panic!("{c:?}"),
        };
        let mut c = new();
        for b in bits {
            c.push_value(|c| {
                let AnyColumn::F64(c) = c else { panic!() };
                c.push(f64::from_bits(b));
                Ok(())
            })
            .unwrap();
        }
        let mut w = Vec::new();
        c.write_prefix(&mut w);
        c.write(&mut w);
        let mut got = new();
        let mut r = Reader::new(&w);
        got.read_prefix(&mut r).unwrap();
        got.read(&mut r, bits.len()).unwrap();
        let values = match got.dict() {
            AnyColumn::Nullable(n) => n.inner(),
            d => d,
        };
        let AnyColumn::F64(values) = values else {
            panic!()
        };
        for (i, b) in bits.into_iter().enumerate() {
            assert_eq!(values.values()[got.key(i)].to_bits(), b, "{ty}, row {i}");
        }
    }
}

#[test]
fn nullable_enum_null_holds_zero() {
    let ty = crate::codec::types::parse("Nullable(Enum8('n' = -1, 'p' = 2))").unwrap();
    let AnyColumn::Nullable(mut col) = AnyColumn::for_type(&ty).unwrap() else {
        panic!()
    };
    col.push_null();
    let mut bytes = Vec::new();
    col.write(&mut bytes);
    assert_eq!(bytes, [1, 0]);
}

#[test]
fn shared_nullable_enum_null_holds_zero() {
    let ty = crate::codec::types::parse("Nullable(Enum16('n' = -300, 'p' = 258))").unwrap();
    let mut value = Vec::new();
    super::shared::write_value_type(&ty, &mut value).unwrap();
    value.push(1);
    let (got_type, col) = decode_shared(&value).unwrap();
    assert_eq!(ty, got_type);
    let mut bytes = Vec::new();
    col.write(&mut bytes);
    assert_eq!(bytes, [1, 0, 0]);
}

#[test]
fn json_replaced_enum_column_keeps_its_default() {
    let mut json = json_of("JSON(p Enum8('a' = 1, 'b' = 2))");
    json.push_row(|row| {
        row.typed("p", |col| {
            let mut plain = Num::<i8>::new();
            plain.push(2);
            *col = AnyColumn::I8(plain);
            Ok(())
        })
    })
    .unwrap();
    json.push_row(|_| Ok(())).unwrap();
    json.check_write(None).unwrap();
    let JsonValue::Typed {
        col: AnyColumn::I8(col),
        ..
    } = json.get("p", 1)
    else {
        panic!()
    };
    assert_eq!(col.values(), &[2, 1]);
}

#[test]
fn json_replaced_tuple_keeps_its_enum_default() {
    let mut json = json_of("JSON(p Tuple(a Enum8('a' = 1, 'b' = 2)))");
    json.push_row(|row| {
        row.typed("p", |col| {
            let AnyColumn::Tuple(t) = col else { panic!() };
            let mut plain = Num::<i8>::new();
            plain.push(2);
            t.columns_mut()[0] = AnyColumn::I8(plain);
            Ok(())
        })
    })
    .unwrap();
    json.push_row(|_| Ok(())).unwrap();
    let JsonValue::Typed {
        col: AnyColumn::Tuple(t),
        ..
    } = json.get("p", 1)
    else {
        panic!()
    };
    let AnyColumn::I8(col) = &t.columns()[0] else {
        panic!()
    };
    assert_eq!(col.values(), &[2, 1]);
}

#[test]
fn num_default_is_num_new() {
    #[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
    #[repr(transparent)]
    struct Byte(u8);

    impl Default for Byte {
        fn default() -> Self {
            Self(7)
        }
    }

    impl FixedWidth for Byte {
        fn accepts(ty: &ChType) -> bool {
            matches!(ty, ChType::UInt8)
        }
    }

    let mut col = Num::<Byte>::default();
    col.push_default();
    let mut new = Num::<Byte>::new();
    new.push_default();
    assert_eq!(col.values(), new.values());
}

#[test]
fn enum_default_survives_clear_and_decode() {
    let ty_name = "Enum16('p' = 258, 'n' = -300)";
    let ty = crate::codec::types::parse(ty_name).unwrap();
    let mut col = AnyColumn::for_type(&ty).unwrap();
    col.push_default();
    col.push_zero();
    let mut col = col.clone();
    col.take_rows(&Pick::Rows(&[1]), &mut Budget::default())
        .unwrap();
    col.clear();
    col.push_default();
    let AnyColumn::I16(col) = col else { panic!() };
    assert_eq!(col.values(), &[-300]);

    let make_dynamic = || {
        let AnyColumn::Dynamic(col) =
            AnyColumn::for_type(&ChType::Dynamic { max_types: None }).unwrap()
        else {
            panic!()
        };
        col
    };
    let mut dynamic = make_dynamic();
    dynamic
        .push(ty_name, |col| {
            col.push_default();
            Ok(())
        })
        .unwrap();
    let mut bytes = Vec::new();
    dynamic.write_prefix(&mut bytes);
    dynamic.write(&mut bytes);
    let mut decoded = make_dynamic();
    let mut reader = Reader::new(&bytes);
    decoded.read_prefix(&mut reader).unwrap();
    decoded.read(&mut reader, 1).unwrap();
    let DynValue::Typed { col, .. } = decoded.get(0) else {
        panic!()
    };
    let mut col = col.clone();
    col.push_default();
    let AnyColumn::I16(col) = col else { panic!() };
    assert_eq!(col.values(), &[-300, -300]);

    let mut shared = Vec::new();
    super::shared::write_value_type(&ty, &mut shared).unwrap();
    shared.extend_from_slice(&258i16.to_le_bytes());
    let (_, mut col) = decode_shared(&shared).unwrap();
    col.push_default();
    let AnyColumn::I16(col) = col else { panic!() };
    assert_eq!(col.values(), &[258, -300]);
}

#[test]
fn json_column_of_another_enum_takes_the_paths_default() {
    let column = |ty: &str| {
        let ty = crate::codec::types::parse(ty).unwrap();
        AnyColumn::for_type(&ty).unwrap()
    };
    for (path, other, want) in [
        ("Enum8('a' = 1, 'b' = 5)", "Enum8('x' = 3, 'b' = 5)", 1i16),
        ("Int8", "Enum8('x' = 3, 'b' = 5)", 0),
        (
            "Enum16('a' = -300, 'b' = 5)",
            "Enum16('x' = 3, 'b' = 5)",
            -300,
        ),
        ("Int16", "Enum16('x' = 3, 'b' = 5)", 0),
        (
            "SimpleAggregateFunction(any, Enum8('a' = 1, 'b' = 5))",
            "Enum8('x' = 3, 'b' = 5)",
            1,
        ),
    ] {
        for tuple in [false, true] {
            let wrap = |ty: &str| match tuple {
                true => format!("Tuple({ty})"),
                false => ty.to_string(),
            };
            let mut json = json_of(&format!("JSON(p {})", wrap(path)));
            let mut put = column(&wrap(other));
            put.push_default();
            json.push_row(|row| {
                row.typed("p", |col| {
                    *col = put;
                    Ok(())
                })
            })
            .unwrap();
            json.push_row(|_| Ok(())).unwrap();
            let JsonValue::Typed { col, .. } = json.get("p", 1) else {
                panic!()
            };
            let col = match col {
                AnyColumn::Tuple(t) => &t.columns()[0],
                col => col,
            };
            let got: Vec<i16> = match col {
                AnyColumn::I8(c) => c.values().iter().map(|&x| x.into()).collect(),
                AnyColumn::I16(c) => c.values().to_vec(),
                _ => panic!(),
            };
            assert_eq!(got, [3, want], "{path} {tuple}");
        }
    }
}

#[test]
fn binary_enum_type_has_its_values_in_order() {
    let ty = [0x17, 2, 1, b'b', 5, 1, b'a', 0xff];
    let got = super::shared::read_type(&mut Reader::new(&ty), 0).unwrap();
    assert_eq!(got.to_string(), "Enum8('a' = -1, 'b' = 5)");
    let ty = [0x18, 2, 1, b'b', 5, 0, 1, b'a', 0xff, 0xff];
    let got = super::shared::read_type(&mut Reader::new(&ty), 0).unwrap();
    assert_eq!(got.to_string(), "Enum16('a' = -1, 'b' = 5)");
}

#[test]
fn default_of_an_enum_with_values_in_any_order() {
    let values = |v: &[i16]| v.iter().map(|&x| (format!("v{x}"), x)).collect();
    let mut col = AnyColumn::for_type(&ChType::Enum16(values(&[5, -300, 1]))).unwrap();
    col.push_default();
    let AnyColumn::I16(col) = &col else { panic!() };
    assert_eq!(col.values(), &[-300]);
}

/// What [`Column::check_values`] finds in `c`: rows and numbers.
fn bad_numbers(c: &AnyColumn, ty: &str) -> Vec<(usize, i16)> {
    let mut found = Vec::new();
    c.check_values(
        &crate::codec::types::parse(ty).unwrap(),
        &mut |row, x, _| {
            found.push((row, x));
            Ok(())
        },
    )
    .unwrap();
    found
}

fn i8s(c: &mut AnyColumn) -> &mut Num<i8> {
    let AnyColumn::I8(c) = c else { panic!() };
    c
}

#[test]
fn every_number_an_enum_does_not_have_is_found() {
    let sets: [&[i16]; 6] = [
        &[],
        &[0],
        &[-1, 63, 64],
        &[i16::MIN, i16::MAX],
        &[i16::MAX],
        &[1000, -2],
    ];
    let mut all = Num::<i16>::new();
    (i16::MIN..=i16::MAX).for_each(|x| all.push(x));
    for set in sets {
        let ty = ChType::Enum16(set.iter().map(|x| (x.to_string(), *x)).collect());
        let mut found = Vec::new();
        all.check_values(&ty, &mut |row, x, _| {
            assert_eq!(all.values()[row], x);
            found.push(x);
            Ok(())
        })
        .unwrap();
        let want: Vec<i16> = (i16::MIN..=i16::MAX).filter(|x| !set.contains(x)).collect();
        assert!(found == want, "{set:?}");
        let made = Num::of_enum(&set.iter().map(|x| (x.to_string(), *x)).collect::<Vec<_>>());
        assert!(want.iter().all(|&x| !made.allows(x)), "{set:?}");
        assert!(set.iter().all(|&x| made.allows(x)), "{set:?}");
    }
    assert!(Num::<i16>::new().allows(5));
    let mut c = AnyColumn::for_type(&ChType::Int8).unwrap();
    i8s(&mut c).push(5);
    assert_eq!(bad_numbers(&c, "Int8"), []);
}

/// The row is that of the column, not of the one the number is in; the
/// numbers under a NULL are left alone at any depth.
#[test]
fn a_number_no_enum_has_is_found_in_its_row() {
    let e = "Enum8('a' = 1)";
    let of = |ty: &str| AnyColumn::for_type(&crate::codec::types::parse(ty).unwrap()).unwrap();

    let ty = format!("Array(Array({e}))");
    let mut c = of(&ty);
    let AnyColumn::Array(a) = &mut c else {
        panic!()
    };
    for row in [&[][..], &[&[1][..], &[]], &[], &[&[], &[1, 5], &[6]]] {
        a.push_with(|c| {
            let AnyColumn::Array(c) = c else { panic!() };
            for xs in row {
                c.push_with(|c| i8s(c).extend_from_slice(xs));
            }
        });
    }
    assert_eq!(bad_numbers(&c, &ty), [(3, 5), (3, 6)]);

    let ty = format!("Variant({e}, String)");
    let mut c = of(&ty);
    let AnyColumn::Variant(v) = &mut c else {
        panic!()
    };
    let put = |x: i8| {
        move |c: &mut AnyColumn| {
            i8s(c).push(x);
            Ok(())
        }
    };
    v.push(e, put(1)).unwrap();
    v.push_null();
    v.push("String", |c| {
        c.push_default();
        Ok(())
    })
    .unwrap();
    v.push(e, put(5)).unwrap();
    assert_eq!(bad_numbers(&c, &ty), [(3, 5)]);

    let ty = format!("Nullable(Tuple({e}, Array({e})))");
    let mut c = of(&ty);
    let AnyColumn::Nullable(n) = &mut c else {
        panic!()
    };
    for x in [5, 6] {
        n.push_with(|c| {
            let AnyColumn::Tuple(t) = c else { panic!() };
            let [a, b] = &mut t.columns_mut()[..] else {
                panic!()
            };
            i8s(a).push(x);
            let AnyColumn::Array(b) = b else { panic!() };
            b.push_with(|c| i8s(c).push(x));
        });
    }
    assert_eq!(bad_numbers(&c, &ty), [(0, 5), (1, 6), (0, 5), (1, 6)]);
    let AnyColumn::Nullable(n) = &mut c else {
        panic!()
    };
    n.parts_mut().0[0] = 1;
    assert_eq!(bad_numbers(&c, &ty), [(1, 6), (1, 6)]);
}

/// The dynamic paths of a JSON are checked by the insert, and a value bound
/// for the shared data when it is pushed.
#[test]
fn a_number_no_enum_has_is_refused_in_json_paths() {
    let e = "Enum8('a' = 1)";
    let put = |x: i8| {
        move |c: &mut AnyColumn| {
            i8s(c).push(x);
            Ok(())
        }
    };
    let ty = "JSON(max_dynamic_paths=1)";
    let mut j = json_of(ty);
    j.push_row(|r| r.dynamic("p", e, put(1))).unwrap();
    let err = j.push_row(|r| r.dynamic("q", e, put(5))).unwrap_err();
    let err = err.to_string();
    assert!(err.contains("5 is not a value of Enum8('a' = 1)"), "{err}");
    j.push_row(|r| r.dynamic("p", e, put(5))).unwrap();
    assert_eq!(bad_numbers(&AnyColumn::Json(Box::new(j)), ty), [(1, 5)]);
}
