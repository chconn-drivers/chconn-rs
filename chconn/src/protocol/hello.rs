use super::{
    CLIENT_NAME, CLIENT_REVISION, REV_CHUNKED_PACKETS, REV_INTERSERVER_SECRET_V2,
    REV_PASSWORD_COMPLEXITY_RULES, REV_QUERY_PLAN_SERIALIZATION, REV_QUOTA_KEY,
    REV_SERVER_DISPLAY_NAME, REV_SERVER_SETTINGS, REV_SERVER_TIMEZONE, REV_VERSION_PATCH,
    REV_VERSIONED_CLUSTER_FUNCTION, REV_VERSIONED_PARALLEL_REPLICAS, client, client_version,
};
use crate::codec::reader::Reader;
use crate::codec::write::{put_string, put_uvarint};
use crate::error::DecodeError;

/// What the server said about itself in its hello.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerInfo {
    pub name: String,
    /// (major, minor, patch).
    pub version: (u64, u64, u64),
    /// The server's own protocol revision; the connection uses
    /// `min(CLIENT_REVISION, revision)`. Over HTTP a server does not tell it:
    /// it is always 54491, the revision that results are asked for in.
    pub revision: u64,
    pub timezone: String,
    pub display_name: String,
}

pub(crate) fn encode_hello(w: &mut Vec<u8>, database: &str, user: &str, password: &str) {
    let (major, minor, _) = client_version();
    put_uvarint(w, client::HELLO);
    put_string(w, CLIENT_NAME.as_bytes());
    put_uvarint(w, major);
    put_uvarint(w, minor);
    put_uvarint(w, CLIENT_REVISION);
    put_string(w, database.as_bytes());
    put_string(w, user.as_bytes());
    put_string(w, password.as_bytes());
}

/// Whether each direction of a connection frames its packets in chunks
/// (revision 54470 on): what the server's hello requires, as the client
/// answers it in the addendum.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Chunked {
    /// The client's packets.
    pub send: bool,
    /// The server's packets.
    pub recv: bool,
}

/// What a server hello says beyond [`ServerInfo`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct HelloExtra {
    /// The framing the client takes, from the server's capabilities: a
    /// direction is chunked only when the server requires it (`chunked`);
    /// when it leaves the choice to the client (`…_optional`) or does not
    /// chunk, it is not.
    pub chunked: Chunked,
}

/// The addendum the client sends after the server hello: an empty quota key,
/// as in the query's client info; the framing it takes for each direction;
/// and its parallel replicas protocol version (0: it is never a replica).
pub(crate) fn encode_addendum(w: &mut Vec<u8>, revision: u64, chunked: Chunked) {
    let v = revision.min(CLIENT_REVISION);
    if v >= REV_QUOTA_KEY {
        put_string(w, b"");
    }
    if v >= REV_CHUNKED_PACKETS {
        let name = |c: bool| if c { &b"chunked"[..] } else { b"notchunked" };
        put_string(w, name(chunked.send));
        put_string(w, name(chunked.recv));
    }
    if v >= REV_VERSIONED_PARALLEL_REPLICAS {
        put_uvarint(w, 0);
    }
}

pub(super) fn text(r: &mut Reader<'_>) -> Result<String, DecodeError> {
    Ok(String::from_utf8_lossy(r.string()?).into_owned())
}

/// Whether a server capability (`proto_caps`) requires chunks: only a
/// strict `chunked` does; an `_optional` one takes what the client asks.
fn requires_chunks(cap: &[u8]) -> bool {
    cap.starts_with(b"chunked") && !cap.ends_with(b"_optional")
}

/// Decodes the server hello body (after packet code 0).
pub(super) fn decode_server_hello(
    r: &mut Reader<'_>,
) -> Result<(ServerInfo, HelloExtra), DecodeError> {
    let name = text(r)?;
    let major = r.uvarint()?;
    let minor = r.uvarint()?;
    let revision = r.uvarint()?;
    let v = revision.min(CLIENT_REVISION);
    if v >= REV_VERSIONED_PARALLEL_REPLICAS {
        r.uvarint()?; // parallel replicas protocol version
    }
    let timezone = if v >= REV_SERVER_TIMEZONE {
        text(r)?
    } else {
        String::new()
    };
    let display_name = if v >= REV_SERVER_DISPLAY_NAME {
        text(r)?
    } else {
        String::new()
    };
    let patch = if v >= REV_VERSION_PATCH {
        r.uvarint()?
    } else {
        0
    };
    let mut extra = HelloExtra::default();
    if v >= REV_CHUNKED_PACKETS {
        // The server's capabilities for what it sends, then what it receives.
        extra.chunked.recv = requires_chunks(r.string()?);
        extra.chunked.send = requires_chunks(r.string()?);
    }
    if v >= REV_PASSWORD_COMPLEXITY_RULES {
        // Each rule is two strings, so a huge count runs out of input at once.
        for _ in 0..r.uvarint()? {
            r.string()?; // pattern
            r.string()?; // message
        }
    }
    if v >= REV_INTERSERVER_SECRET_V2 {
        r.bytes(8)?; // nonce
    }
    if v >= REV_SERVER_SETTINGS {
        skip_settings(r)?;
    }
    if v >= REV_QUERY_PLAN_SERIALIZATION {
        r.uvarint()?; // query plan serialization version
    }
    if v >= REV_VERSIONED_CLUSTER_FUNCTION {
        r.uvarint()?; // cluster function protocol version
    }
    let info = ServerInfo {
        name,
        version: (major, minor, patch),
        revision,
        timezone,
        display_name,
    };
    Ok((info, extra))
}

/// Skips settings written as strings with flags: a name, flags and a value
/// each, up to an empty name. Each takes at least three bytes, so a long
/// list runs out of input rather than looping.
fn skip_settings(r: &mut Reader<'_>) -> Result<(), DecodeError> {
    while !r.string()?.is_empty() {
        r.uvarint()?; // flags
        r.string()?; // value
    }
    Ok(())
}
