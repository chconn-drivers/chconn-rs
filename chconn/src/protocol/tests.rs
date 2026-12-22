use super::*;
use crate::codec::block::{BlockOpts, encode_block};
use crate::codec::column::AnyColumn;
use crate::codec::compress::Compression;
use crate::codec::reader::Reader;
use crate::codec::write::{put_i32, put_string, put_u8, put_u64, put_uvarint};
use crate::error::{DecodeError, Error};
use crate::protocol::hello::HelloExtra;

fn s(w: &mut Vec<u8>, v: &str) {
    put_string(w, v.as_bytes());
}

fn empty_block(revision: u64) -> Vec<u8> {
    let mut w = Vec::new();
    let cols: Vec<AnyColumn> = Vec::new();
    encode_block(
        &mut w,
        BlockOpts {
            revision,
            with_info: true,
        },
        &[],
        &cols,
    );
    w
}

/// A server hello at `rev` (from 54401) with the given chunked capabilities
/// for what the server sends and receives.
fn server_hello_caps(rev: u64, send: &str, recv: &str) -> Vec<u8> {
    let mut w = Vec::new();
    put_uvarint(&mut w, 0);
    s(&mut w, "ClickHouse");
    put_uvarint(&mut w, 26);
    put_uvarint(&mut w, 8);
    put_uvarint(&mut w, rev);
    if rev >= REV_VERSIONED_PARALLEL_REPLICAS {
        put_uvarint(&mut w, 8);
    }
    s(&mut w, "Europe/Berlin");
    s(&mut w, "ch-host");
    put_uvarint(&mut w, 3); // patch
    if rev >= REV_CHUNKED_PACKETS {
        s(&mut w, send);
        s(&mut w, recv);
    }
    if rev >= REV_PASSWORD_COMPLEXITY_RULES {
        put_uvarint(&mut w, 1); // one password rule
        s(&mut w, "pattern");
        s(&mut w, "message");
    }
    if rev >= REV_INTERSERVER_SECRET_V2 {
        put_u64(&mut w, 0xdead_beef); // nonce
    }
    if rev >= REV_SERVER_SETTINGS {
        for (k, v) in [("max_threads", "4"), ("readonly", "0")] {
            s(&mut w, k);
            put_uvarint(&mut w, 1);
            s(&mut w, v);
        }
        s(&mut w, "");
    }
    if rev >= REV_QUERY_PLAN_SERIALIZATION {
        put_uvarint(&mut w, 1);
    }
    if rev >= REV_VERSIONED_CLUSTER_FUNCTION {
        put_uvarint(&mut w, 2);
    }
    w
}

fn server_hello(rev: u64) -> Vec<u8> {
    server_hello_caps(rev, "notchunked", "notchunked")
}

#[test]
fn server_hello_by_revision() {
    for rev in [
        54464,
        54470,
        54471,
        54474,
        54477,
        54479,
        CLIENT_REVISION,
        54492,
    ] {
        let bytes = server_hello(rev);
        let mut r = Reader::new(&bytes);
        let ServerPacket::Hello(info, extra) = decode_packet_head(&mut r, rev, false).unwrap()
        else {
            panic!("not a hello");
        };
        assert_eq!(info.revision, rev);
        assert_eq!(info.display_name, "ch-host");
        assert_eq!(extra, HelloExtra::default(), "rev {rev}");
        // Past the client's revision the server's extra fields are not sent.
        let want = if rev > CLIENT_REVISION {
            bytes.len() - r.position()
        } else {
            0
        };
        assert_eq!(r.remaining(), want, "rev {rev}");
        for end in 0..bytes.len() - want {
            let mut r = Reader::new(&bytes[..end]);
            assert!(matches!(
                decode_packet_head(&mut r, rev, false),
                Err(DecodeError::NeedMore(_))
            ));
        }
    }
}

/// A direction is chunked only when the server requires it.
#[test]
fn server_hello_chunked_capabilities() {
    let caps = [
        ("chunked", true),
        ("notchunked", false),
        ("chunked_optional", false),
        ("notchunked_optional", false),
    ];
    for (send, server_sends) in caps {
        for (recv, server_receives) in caps {
            let bytes = server_hello_caps(CLIENT_REVISION, send, recv);
            let mut r = Reader::new(&bytes);
            let ServerPacket::Hello(_, extra) =
                decode_packet_head(&mut r, CLIENT_REVISION, false).unwrap()
            else {
                panic!("not a hello");
            };
            let want = Chunked {
                send: server_receives,
                recv: server_sends,
            };
            assert_eq!(extra.chunked, want, "{send} {recv}");
        }
    }
}

#[test]
fn server_hello_54464() {
    let bytes = server_hello(54464);
    let mut r = Reader::new(&bytes);
    let ServerPacket::Hello(info, _) = decode_packet_head(&mut r, 54464, false).unwrap() else {
        panic!("not a hello");
    };
    assert_eq!(info.name, "ClickHouse");
    assert_eq!(info.version, (26, 8, 3));
    assert_eq!(info.revision, 54464);
    assert_eq!(info.timezone, "Europe/Berlin");
    assert_eq!(info.display_name, "ch-host");
    assert_eq!(r.remaining(), 0);
}

#[test]
fn server_hello_old_revision_has_no_optional_fields() {
    let mut w = Vec::new();
    put_uvarint(&mut w, 0);
    s(&mut w, "ClickHouse");
    put_uvarint(&mut w, 1);
    put_uvarint(&mut w, 1);
    put_uvarint(&mut w, 54000);
    let mut r = Reader::new(&w);
    let ServerPacket::Hello(info, _) = decode_packet_head(&mut r, 54000, false).unwrap() else {
        panic!("not a hello");
    };
    assert_eq!(info.timezone, "");
    assert_eq!(info.display_name, "");
    assert_eq!(info.version, (1, 1, 0));
    assert_eq!(r.remaining(), 0);
}

#[test]
fn server_hello_truncated_needs_more() {
    let bytes = server_hello(54464);
    let mut r = Reader::new(&bytes[..bytes.len() - 1]);
    assert!(matches!(
        decode_packet_head(&mut r, 54464, false),
        Err(DecodeError::NeedMore(_))
    ));
}

fn exception(w: &mut Vec<u8>, code: i32, name: &str, text: &str, more: bool) {
    put_i32(w, code);
    s(w, name);
    s(w, text);
    s(w, "stack");
    put_u8(w, more as u8);
}

#[test]
fn exception_with_nested() {
    let mut w = Vec::new();
    put_uvarint(&mut w, 2);
    exception(&mut w, 60, "DB::Exception", "DB::Exception: no table", true);
    exception(&mut w, 1000, "std::out_of_range", " inner ", false);
    let mut r = Reader::new(&w);
    let ServerPacket::Exception(e) = decode_packet_head(&mut r, 54464, false).unwrap() else {
        panic!("not an exception");
    };
    assert_eq!(e.code, 60);
    assert_eq!(e.name, "DB::Exception");
    assert_eq!(e.message, "no table");
    assert_eq!(e.stack_trace, "stack");
    let n = e.nested.expect("nested");
    assert_eq!((n.code, n.message.as_str()), (1000, "inner"));
    assert!(n.nested.is_none());
    assert_eq!(r.remaining(), 0);
}

#[test]
fn exception_chain_is_capped() {
    for (len, ok) in [(32, true), (33, false)] {
        let mut w = Vec::new();
        put_uvarint(&mut w, 2);
        for i in 0..len {
            exception(&mut w, i, "E", "m", i + 1 < len);
        }
        let mut r = Reader::new(&w);
        let res = decode_packet_head(&mut r, 54464, false);
        assert_eq!(res.is_ok(), ok, "len {len}");
        if !ok {
            assert!(matches!(res, Err(DecodeError::Corrupt(_))));
        }
    }
}

#[test]
fn exception_nested_flag_other_than_0_or_1_is_corrupt() {
    let mut w = Vec::new();
    put_uvarint(&mut w, 2);
    exception(&mut w, 60, "DB::Exception", "outer", false);
    *w.last_mut().unwrap() = 2;
    let mut r = Reader::new(&w);
    let e = decode_packet_head(&mut r, 54464, false).unwrap_err();
    assert!(matches!(e, DecodeError::Corrupt(_)), "{e:?}");
}

#[test]
fn progress_fields_by_revision() {
    let mut w = Vec::new();
    put_uvarint(&mut w, 3);
    for v in [1u64, 2, 3, 4, 5, 6, 7] {
        put_uvarint(&mut w, v);
    }
    let get = |rev: u64, bytes: &[u8]| {
        let mut r = Reader::new(bytes);
        let ServerPacket::Progress(p) = decode_packet_head(&mut r, rev, false).unwrap() else {
            panic!("not progress");
        };
        (p, r.remaining())
    };
    let (p, left) = get(54464, &w);
    assert_eq!((p.rows, p.bytes, p.total_rows), (1, 2, 3));
    assert_eq!((p.written_rows, p.written_bytes, p.elapsed_ns), (5, 6, 7));
    assert_eq!(left, 0);

    // 54459: no total_bytes (54463) and no elapsed (54460): rows, bytes, total_rows, written x2.
    let (p, left) = get(54459, &w[..6]);
    assert_eq!(p.total_rows, 3);
    assert_eq!((p.written_rows, p.written_bytes, p.elapsed_ns), (4, 5, 0));
    assert_eq!(left, 0);

    // 54460: adds elapsed only.
    let (p, left) = get(54460, &w[..7]);
    assert_eq!((p.written_rows, p.written_bytes, p.elapsed_ns), (4, 5, 6));
    assert_eq!(left, 0);

    // Below 54420: only the three counters.
    let (p, left) = get(54000, &w[..4]);
    assert_eq!((p.rows, p.total_rows, p.written_rows), (1, 3, 0));
    assert_eq!(left, 0);
}

#[test]
fn unknown_packet_is_protocol_error() {
    let mut r = Reader::new(&[99]);
    let e = decode_packet_head(&mut r, 54464, false).unwrap_err();
    assert!(matches!(e, DecodeError::Protocol(_)));
    assert!(matches!(Error::from(e), Error::Protocol(_)));
}

#[test]
fn simple_packets() {
    let mut r = Reader::new(&[4]);
    assert!(matches!(
        decode_packet_head(&mut r, 54464, false),
        Ok(ServerPacket::Pong)
    ));
    let mut r = Reader::new(&[5]);
    assert!(matches!(
        decode_packet_head(&mut r, 54464, false),
        Ok(ServerPacket::EndOfStream)
    ));

    let mut w = Vec::new();
    put_uvarint(&mut w, 17);
    s(&mut w, "Asia/Tokyo");
    let mut r = Reader::new(&w);
    let ServerPacket::TimezoneUpdate(tz) = decode_packet_head(&mut r, 54464, false).unwrap() else {
        panic!();
    };
    assert_eq!(tz, "Asia/Tokyo");

    let mut w = Vec::new();
    put_uvarint(&mut w, 11);
    s(&mut w, "t");
    s(&mut w, "cols");
    let mut r = Reader::new(&w);
    assert!(matches!(
        decode_packet_head(&mut r, 54464, false),
        Ok(ServerPacket::TableColumns)
    ));
    assert_eq!(r.remaining(), 0);

    let mut w = Vec::new();
    put_uvarint(&mut w, 6);
    for v in [10u64, 2, 300] {
        put_uvarint(&mut w, v);
    }
    put_u8(&mut w, 1);
    put_uvarint(&mut w, 99);
    put_u8(&mut w, 0);
    let mut r = Reader::new(&w);
    let ServerPacket::ProfileInfo(p) = decode_packet_head(&mut r, 54464, false).unwrap() else {
        panic!();
    };
    assert_eq!(
        (p.rows, p.blocks, p.bytes, p.rows_before_limit),
        (10, 2, 300, 99)
    );
    assert!(p.applied_limit && !p.calculated_rows_before_limit);
    assert_eq!(r.remaining(), 0);

    // From revision 54469 on: applied aggregation and rows before it.
    w.push(1);
    put_uvarint(&mut w, 7);
    let mut r = Reader::new(&w);
    let ServerPacket::ProfileInfo(p) = decode_packet_head(&mut r, 54469, false).unwrap() else {
        panic!();
    };
    assert!(p.applied_aggregation);
    assert_eq!((p.rows, p.rows_before_aggregation), (10, 7));
    assert_eq!(r.remaining(), 0);
}

#[test]
fn data_head_stops_before_block() {
    let mut w = Vec::new();
    put_uvarint(&mut w, 1);
    s(&mut w, "");
    let head = w.len();
    w.extend(empty_block(54464));
    let mut r = Reader::new(&w);
    assert!(matches!(
        decode_packet_head(&mut r, 54464, false),
        Ok(ServerPacket::Data)
    ));
    assert_eq!(r.position(), head);
}

#[test]
fn block_packets_consume_their_block() {
    for code in [7u64, 8, 10, 14] {
        let mut w = Vec::new();
        put_uvarint(&mut w, code);
        s(&mut w, "");
        w.extend(empty_block(54464));
        let mut r = Reader::new(&w);
        let p = decode_packet_head(&mut r, 54464, false).unwrap();
        assert!(
            matches!(
                p,
                ServerPacket::Totals
                    | ServerPacket::Extremes
                    | ServerPacket::Log
                    | ServerPacket::ProfileEvents
            ),
            "code {code}"
        );
        assert_eq!(r.remaining(), 0, "code {code}");
    }
}

/// Log and ProfileEvents blocks are framed from revision 54481 on.
#[test]
fn compressed_heads_stop_before_the_framed_block() {
    for rev in [54480, 54481] {
        let logs = rev >= 54481;
        for (code, framed) in [(1u64, true), (7, true), (8, true), (10, logs), (14, logs)] {
            let mut w = Vec::new();
            put_uvarint(&mut w, code);
            s(&mut w, "t");
            let head = w.len();
            w.extend(empty_block(rev));
            let mut r = Reader::new(&w);
            decode_packet_head(&mut r, rev, true).unwrap();
            let want = if framed { head } else { w.len() };
            assert_eq!(r.position(), want, "rev {rev} code {code}");
            // Without compression every block is whole.
            let mut r = Reader::new(&w);
            decode_packet_head(&mut r, rev, false).unwrap();
            let want = if code == 1 { head } else { w.len() };
            assert_eq!(r.position(), want, "rev {rev} code {code}");
        }
        // TableColumns: from 54481 its table name and columns are framed too.
        let mut w = Vec::new();
        put_uvarint(&mut w, 11);
        s(&mut w, "t");
        s(&mut w, "columns");
        for compressed in [false, true] {
            let mut r = Reader::new(&w);
            let p = decode_packet_head(&mut r, rev, compressed).unwrap();
            assert!(matches!(p, ServerPacket::TableColumns));
            let want = if compressed && logs { 1 } else { w.len() };
            assert_eq!(r.position(), want, "rev {rev}");
        }
    }
}

#[test]
fn encode_hello_bytes() {
    let mut got = Vec::new();
    encode_hello(&mut got, "db", "u", "p");
    let mut want = Vec::new();
    put_uvarint(&mut want, 0);
    s(&mut want, "chconn-rs");
    let (major, minor, _) = client_version();
    put_uvarint(&mut want, major);
    put_uvarint(&mut want, minor);
    put_uvarint(&mut want, CLIENT_REVISION);
    s(&mut want, "db");
    s(&mut want, "u");
    s(&mut want, "p");
    assert_eq!(got, want);
}

fn client_info(w: &mut Vec<u8>, rev: u64) {
    put_u8(w, 1);
    s(w, "");
    s(w, "");
    s(w, "[::ffff:127.0.0.1]:0");
    if rev >= REV_INITIAL_QUERY_START_TIME {
        put_u64(w, 0);
    }
    put_u8(w, 1);
    s(w, "");
    s(w, "");
    s(w, "chconn-rs");
    let (major, minor, patch) = client_version();
    put_uvarint(w, major);
    put_uvarint(w, minor);
    put_uvarint(w, CLIENT_REVISION);
    if rev >= REV_QUOTA_KEY_IN_CLIENT_INFO {
        s(w, "");
    }
    if rev >= REV_DISTRIBUTED_DEPTH {
        put_uvarint(w, 0);
    }
    if rev >= REV_VERSION_PATCH {
        put_uvarint(w, patch);
    }
    if rev >= REV_OPENTELEMETRY {
        put_u8(w, 0);
    }
    if rev >= REV_PARALLEL_REPLICAS {
        for _ in 0..3 {
            put_uvarint(w, 0);
        }
    }
    if rev >= REV_QUERY_AND_LINE_NUMBERS {
        put_uvarint(w, 0);
        put_uvarint(w, 0);
    }
    if rev >= REV_JWT_IN_INTERSERVER {
        put_u8(w, 0);
    }
    if rev >= 54485 {
        s(w, ""); // client agent
    }
    if rev >= 54486 {
        put_u8(w, 0); // is internal
    }
    if rev >= 54488 {
        put_u8(w, 0); // no current roles
    }
}

#[test]
fn encode_query_bytes() {
    let settings = vec![("max_threads".to_string(), "4".to_string())];
    let params = vec![("p".to_string(), "it's".to_string())];
    let q = QueryPacket {
        query_id: "qid",
        sql: "SELECT {p:String}",
        settings: &settings,
        params: &params,
        compression: false,
    };
    let mut got = Vec::new();
    encode_query(&mut got, 54464, &q).unwrap();

    let mut want = Vec::new();
    put_uvarint(&mut want, 1);
    s(&mut want, "qid");
    client_info(&mut want, 54464);
    s(&mut want, "max_threads");
    put_u8(&mut want, 3);
    s(&mut want, "'4'");
    s(&mut want, "");
    s(&mut want, ""); // interserver secret
    put_uvarint(&mut want, 2); // stage complete
    put_u8(&mut want, 0); // compression off
    s(&mut want, "SELECT {p:String}");
    s(&mut want, "p");
    put_u8(&mut want, 2);
    s(&mut want, "'it\\'s'");
    s(&mut want, "");
    assert_eq!(got, want);
}

#[test]
fn encode_query_settings_are_escaped_and_gated() {
    let settings = vec![("k".to_string(), "a'b\\c".to_string())];
    let q = QueryPacket {
        query_id: "",
        sql: "S",
        settings: &settings,
        params: &[],
        compression: false,
    };
    let mut got = Vec::new();
    encode_query(&mut got, 54464, &q).unwrap();
    let mut esc = Vec::new();
    s(&mut esc, "'a\\'b\\\\c'");
    assert!(got.windows(esc.len()).any(|w| w == esc.as_slice()));

    // Revision 54428 (< settings-as-strings, < parameters, < interserver secret):
    // settings and params are not sent at all.
    let mut old = Vec::new();
    encode_query(&mut old, 54428, &q).unwrap();
    let mut want = Vec::new();
    put_uvarint(&mut want, 1);
    s(&mut want, "");
    client_info(&mut want, 54428);
    s(&mut want, ""); // settings terminator
    put_uvarint(&mut want, 2);
    put_u8(&mut want, 0);
    s(&mut want, "S");
    assert_eq!(old, want);
}

#[test]
fn encode_data_none_is_empty_block() {
    let mut got = Vec::new();
    encode_data(
        &mut got,
        54464,
        None,
        Compression::None,
        &mut Default::default(),
    );
    let mut want = vec![2, 0];
    want.extend(empty_block(54464));
    assert_eq!(got, want);
}

#[test]
fn encode_query_compression_flag() {
    let q = |compression| QueryPacket {
        query_id: "",
        sql: "S",
        settings: &[],
        params: &[],
        compression,
    };
    let (mut off, mut on) = (Vec::new(), Vec::new());
    encode_query(&mut off, 54464, &q(false)).unwrap();
    encode_query(&mut on, 54464, &q(true)).unwrap();
    // The flag is the byte before the SQL string and the parameters' end.
    let at = off.len() - 4;
    assert_eq!((off[at], on[at]), (0, 1));
    assert_eq!(off[..at], on[..at]);
}

/// The packet code and table name stay outside the frames.
#[cfg(feature = "lz4")]
#[test]
fn encode_data_compressed_frames_the_block() {
    let mut got = Vec::new();
    encode_data(
        &mut got,
        54464,
        None,
        Compression::Lz4,
        &mut Default::default(),
    );
    assert_eq!(got[..2], [2, 0]);
    let mut raw = bytes::BytesMut::from(&got[2..]);
    let mut out = bytes::BytesMut::new();
    assert_eq!(
        crate::codec::compress::take_frame(&mut raw, &mut out),
        Ok(true)
    );
    assert!(raw.is_empty());
    assert_eq!(out[..], empty_block(54464));
}

#[test]
fn encode_ping_is_code_4() {
    let mut p = Vec::new();
    encode_ping(&mut p);
    assert_eq!(p, vec![4]);
}

#[test]
fn encode_query_rejects_params_below_their_revision() {
    let params = vec![("p".to_string(), "1".to_string())];
    let q = QueryPacket {
        query_id: "",
        sql: "S",
        settings: &[],
        params: &params,
        compression: false,
    };
    let mut w = Vec::new();
    assert!(matches!(
        encode_query(&mut w, 54458, &q),
        Err(Error::Protocol(_))
    ));
    assert!(encode_query(&mut w, 54459, &q).is_ok());
}

#[test]
fn encode_addendum_sends_empty_quota_key() {
    let (mut a, mut b) = (Vec::new(), Vec::new());
    encode_addendum(&mut a, 54464, Chunked::default());
    encode_addendum(&mut b, 54457, Chunked::default());
    assert_eq!((a, b), (vec![0], vec![]));
}

#[test]
fn encode_addendum_framing_and_replicas_version() {
    let both = Chunked {
        send: true,
        recv: false,
    };
    for (rev, chunked, want) in [
        (54470, both, &["chunked", "notchunked"][..]),
        (54471, both, &["chunked", "notchunked"]),
        (
            CLIENT_REVISION,
            Chunked::default(),
            &["notchunked", "notchunked"],
        ),
    ] {
        let mut got = Vec::new();
        encode_addendum(&mut got, rev, chunked);
        let mut w = vec![0];
        for v in want {
            s(&mut w, v);
        }
        if rev >= REV_VERSIONED_PARALLEL_REPLICAS {
            put_uvarint(&mut w, 0);
        }
        assert_eq!(got, w, "rev {rev}");
    }
}

/// Every field of the query packet up to the client's revision, and the
/// client info's fields of the revision sent.
#[test]
fn encode_query_by_revision() {
    for rev in [
        54464,
        54472,
        54475,
        54476,
        54485,
        54486,
        54487,
        54488,
        CLIENT_REVISION,
    ] {
        let q = QueryPacket {
            query_id: "q",
            sql: "S",
            settings: &[],
            params: &[],
            compression: true,
        };
        let mut got = Vec::new();
        encode_query(&mut got, rev, &q).unwrap();
        let mut want = Vec::new();
        put_uvarint(&mut want, 1);
        s(&mut want, "q");
        client_info(&mut want, rev);
        s(&mut want, ""); // settings
        if rev >= REV_EXTERNALLY_GRANTED_ROLES {
            s(&mut want, "");
        }
        s(&mut want, ""); // interserver secret
        put_uvarint(&mut want, 2);
        put_u8(&mut want, 1);
        s(&mut want, "S");
        s(&mut want, ""); // parameters
        assert_eq!(got, want, "rev {rev}");
    }
}
