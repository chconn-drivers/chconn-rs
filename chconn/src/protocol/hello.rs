use super::{
    CLIENT_NAME, CLIENT_REVISION, REV_INTERSERVER_SECRET_V2, REV_PASSWORD_COMPLEXITY_RULES,
    REV_QUOTA_KEY, REV_SERVER_DISPLAY_NAME, REV_SERVER_TIMEZONE, REV_VERSION_PATCH, client,
    client_version,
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
    /// `min(CLIENT_REVISION, revision)`.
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

/// The addendum the client sends after the server hello: an empty quota key,
/// as in the query's client info.
pub(crate) fn encode_addendum(w: &mut Vec<u8>, revision: u64) {
    if revision.min(CLIENT_REVISION) >= REV_QUOTA_KEY {
        put_string(w, b"");
    }
}

pub(super) fn text(r: &mut Reader<'_>) -> Result<String, DecodeError> {
    Ok(String::from_utf8_lossy(r.string()?).into_owned())
}

/// Decodes the server hello body (after packet code 0).
pub(super) fn decode_server_hello(r: &mut Reader<'_>) -> Result<ServerInfo, DecodeError> {
    let name = text(r)?;
    let major = r.uvarint()?;
    let minor = r.uvarint()?;
    let revision = r.uvarint()?;
    let v = revision.min(CLIENT_REVISION);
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
    Ok(ServerInfo {
        name,
        version: (major, minor, patch),
        revision,
        timezone,
        display_name,
    })
}
