use super::{
    CLIENT_NAME, CLIENT_REVISION, REV_CLIENT_AGENT, REV_CLIENT_INFO, REV_DISTRIBUTED_DEPTH,
    REV_EXTERNALLY_GRANTED_ROLES, REV_INITIAL_QUERY_START_TIME, REV_INTERNAL_QUERY_FLAG,
    REV_INTERSERVER_CURRENT_ROLES, REV_INTERSERVER_SECRET, REV_JWT_IN_INTERSERVER,
    REV_OPENTELEMETRY, REV_PARALLEL_REPLICAS, REV_PARAMETERS, REV_QUERY_AND_LINE_NUMBERS,
    REV_QUOTA_KEY_IN_CLIENT_INFO, REV_SETTINGS_AS_STRINGS, REV_VERSION_PATCH, client,
    client_version,
};
use crate::codec::block::{BlockOpts, ColumnHeader, encode_block};
use crate::codec::column::{AnyColumn, ColumnSet};
use crate::codec::compress::{Compression, FrameScratch, put_frames};
use crate::codec::write::{put_string, put_u8, put_u64, put_uvarint};
use crate::error::Error;

/// Stage 2 = QueryProcessingStage::Complete.
const STAGE_COMPLETE: u64 = 2;

/// Setting flag: an unknown name fails the query.
const SETTING_IMPORTANT: u8 = 0x01;
/// Setting/parameter flag: the value is a quoted literal; an unknown name is a custom setting.
const FLAG_CUSTOM: u8 = 0x02;

/// A query to send, at stage Complete. `params` values are the text of the
/// parameter (as an HTTP `param_<name>` would carry it). With `compression`,
/// Data blocks both ways are framed.
pub(crate) struct QueryPacket<'a> {
    pub query_id: &'a str,
    pub sql: &'a str,
    pub settings: &'a [(String, String)],
    pub params: &'a [(String, String)],
    pub compression: bool,
}

/// Escapes `\` and `'` for a single-quoted literal.
fn add_slashes(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

fn put_quoted(w: &mut Vec<u8>, text: &str) {
    put_string(w, format!("'{}'", add_slashes(text)).as_bytes());
}

/// The ClientInfo block of a Query packet; `revision` is the negotiated one.
fn encode_client_info(w: &mut Vec<u8>, revision: u64) {
    let (major, minor, patch) = client_version();
    put_u8(w, 1); // query_kind = INITIAL_QUERY
    put_string(w, b""); // initial user
    put_string(w, b""); // initial query id
    put_string(w, b"[::ffff:127.0.0.1]:0"); // initial address
    if revision >= REV_INITIAL_QUERY_START_TIME {
        put_u64(w, 0);
    }
    put_u8(w, 1); // interface = TCP
    put_string(w, b""); // os user
    put_string(w, b""); // hostname
    put_string(w, CLIENT_NAME.as_bytes());
    put_uvarint(w, major);
    put_uvarint(w, minor);
    put_uvarint(w, CLIENT_REVISION);
    if revision >= REV_QUOTA_KEY_IN_CLIENT_INFO {
        put_string(w, b""); // quota key
    }
    if revision >= REV_DISTRIBUTED_DEPTH {
        put_uvarint(w, 0);
    }
    if revision >= REV_VERSION_PATCH {
        put_uvarint(w, patch);
    }
    if revision >= REV_OPENTELEMETRY {
        put_u8(w, 0); // no trace context
    }
    if revision >= REV_PARALLEL_REPLICAS {
        put_uvarint(w, 0); // collaborate_with_initiator
        put_uvarint(w, 0); // count_participating_replicas
        put_uvarint(w, 0); // number_of_current_replica
    }
    if revision >= REV_QUERY_AND_LINE_NUMBERS {
        put_uvarint(w, 0); // script query number
        put_uvarint(w, 0); // script line number
    }
    if revision >= REV_JWT_IN_INTERSERVER {
        put_u8(w, 0); // no JWT
    }
    if revision >= REV_CLIENT_AGENT {
        put_string(w, b""); // client agent
    }
    if revision >= REV_INTERNAL_QUERY_FLAG {
        put_u8(w, 0); // not an internal query
    }
    if revision >= REV_INTERSERVER_CURRENT_ROLES {
        put_u8(w, 0); // no current roles
    }
}

/// Writes a Query packet. `revision` is the negotiated revision. Settings the
/// server's revision cannot carry are not sent; parameters it cannot carry are an error. The caller
/// follows it with `encode_data(w, revision, None, compression)`.
pub(crate) fn encode_query(
    w: &mut Vec<u8>,
    revision: u64,
    q: &QueryPacket<'_>,
) -> Result<(), Error> {
    if revision < REV_PARAMETERS && !q.params.is_empty() {
        return Err(Error::Protocol(
            "query parameters are not supported by this server".into(),
        ));
    }
    put_uvarint(w, client::QUERY);
    put_string(w, q.query_id.as_bytes());
    if revision >= REV_CLIENT_INFO {
        encode_client_info(w, revision);
    }
    if revision >= REV_SETTINGS_AS_STRINGS {
        // IMPORTANT | CUSTOM with a quoted literal: the server sets a built-in
        // setting from the string, sets a custom one, and fails an unknown name.
        for (name, value) in q.settings {
            put_string(w, name.as_bytes());
            put_u8(w, SETTING_IMPORTANT | FLAG_CUSTOM);
            put_quoted(w, value);
        }
    }
    put_string(w, b""); // settings terminator
    if revision >= REV_EXTERNALLY_GRANTED_ROLES {
        put_string(w, b""); // no extra roles
    }
    if revision >= REV_INTERSERVER_SECRET {
        put_string(w, b"");
    }
    put_uvarint(w, STAGE_COMPLETE);
    put_u8(w, u8::from(q.compression));
    put_string(w, q.sql.as_bytes());
    if revision >= REV_PARAMETERS {
        for (name, text) in q.params {
            put_string(w, name.as_bytes());
            put_u8(w, FLAG_CUSTOM);
            put_quoted(w, text);
        }
        put_string(w, b""); // parameters terminator
    }
    Ok(())
}

/// Writes a Data packet: code, empty table name, then the block, in frames
/// unless `compression` is `None` (`scratch` keeps their buffers). `None` is
/// the empty block that follows every Query and ends an INSERT.
pub(crate) fn encode_data(
    w: &mut Vec<u8>,
    revision: u64,
    block: Option<(&[ColumnHeader], &dyn ColumnSet)>,
    compression: Compression,
    scratch: &mut FrameScratch,
) {
    encode_data_head(w);
    let o = BlockOpts {
        revision,
        with_info: true,
    };
    let none: Vec<AnyColumn> = Vec::new();
    let (headers, cols) = block.unwrap_or((&[], &none));
    if compression == Compression::None {
        encode_block(w, o, headers, cols);
        return;
    }
    scratch.body.clear();
    encode_block(&mut scratch.body, o, headers, cols);
    put_frames(w, &scratch.body, compression, &mut scratch.out);
}

/// Writes what precedes a Data packet's block, which is never framed: the
/// code and the empty table name.
pub(crate) fn encode_data_head(w: &mut Vec<u8>) {
    put_uvarint(w, client::DATA);
    put_string(w, b"");
}

pub(crate) fn encode_ping(w: &mut Vec<u8>) {
    put_uvarint(w, client::PING);
}

pub(crate) fn encode_cancel(w: &mut Vec<u8>) {
    put_uvarint(w, client::CANCEL);
}
