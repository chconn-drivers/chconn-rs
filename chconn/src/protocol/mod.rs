//! Native TCP protocol packets: what the client sends and what the server answers.

mod hello;
mod query;
mod server;

pub use hello::ServerInfo;
pub(crate) use hello::{Chunked, encode_addendum, encode_hello};
pub(crate) use query::{
    QueryPacket, encode_cancel, encode_data, encode_data_head, encode_ping, encode_query,
};
pub use server::Progress;
pub(crate) use server::{ServerPacket, decode_packet_head, read_table_columns};

/// Client protocol revision advertised in the hello; the negotiated revision is
/// `min(CLIENT_REVISION, server revision)`.
pub const CLIENT_REVISION: u64 = 54491;

/// Client packet codes.
pub(crate) mod client {
    pub const HELLO: u64 = 0;
    pub const QUERY: u64 = 1;
    pub const DATA: u64 = 2;
    pub const CANCEL: u64 = 3;
    pub const PING: u64 = 4;
}

/// Server packet codes.
pub(crate) mod srv {
    pub const HELLO: u64 = 0;
    pub const DATA: u64 = 1;
    pub const EXCEPTION: u64 = 2;
    pub const PROGRESS: u64 = 3;
    pub const PONG: u64 = 4;
    pub const END_OF_STREAM: u64 = 5;
    pub const PROFILE_INFO: u64 = 6;
    pub const TOTALS: u64 = 7;
    pub const EXTREMES: u64 = 8;
    pub const LOG: u64 = 10;
    pub const TABLE_COLUMNS: u64 = 11;
    pub const PROFILE_EVENTS: u64 = 14;
    pub const TIMEZONE_UPDATE: u64 = 17;
}

// Revision gates (all <= CLIENT_REVISION).
pub(crate) const REV_CLIENT_INFO: u64 = 54032;
pub(crate) const REV_SERVER_TIMEZONE: u64 = 54058;
pub(crate) const REV_QUOTA_KEY_IN_CLIENT_INFO: u64 = 54060;
pub(crate) const REV_SERVER_DISPLAY_NAME: u64 = 54372;
pub(crate) const REV_VERSION_PATCH: u64 = 54401;
pub(crate) const REV_CLIENT_WRITE_INFO: u64 = 54420;
pub(crate) const REV_SETTINGS_AS_STRINGS: u64 = 54429;
pub(crate) const REV_INTERSERVER_SECRET: u64 = 54441;
pub(crate) const REV_OPENTELEMETRY: u64 = 54442;
pub(crate) const REV_DISTRIBUTED_DEPTH: u64 = 54448;
pub(crate) const REV_INITIAL_QUERY_START_TIME: u64 = 54449;
pub(crate) const REV_PARALLEL_REPLICAS: u64 = 54453;
pub(crate) const REV_QUOTA_KEY: u64 = 54458;
pub(crate) const REV_PARAMETERS: u64 = 54459;
pub(crate) const REV_SERVER_QUERY_TIME_IN_PROGRESS: u64 = 54460;
pub(crate) const REV_PASSWORD_COMPLEXITY_RULES: u64 = 54461;
pub(crate) const REV_INTERSERVER_SECRET_V2: u64 = 54462;
pub(crate) const REV_TOTAL_BYTES_IN_PROGRESS: u64 = 54463;
pub(crate) const REV_ROWS_BEFORE_AGGREGATION: u64 = 54469;
pub(crate) const REV_CHUNKED_PACKETS: u64 = 54470;
pub(crate) const REV_VERSIONED_PARALLEL_REPLICAS: u64 = 54471;
pub(crate) const REV_EXTERNALLY_GRANTED_ROLES: u64 = 54472;
pub(crate) const REV_SERVER_SETTINGS: u64 = 54474;
pub(crate) const REV_QUERY_AND_LINE_NUMBERS: u64 = 54475;
pub(crate) const REV_JWT_IN_INTERSERVER: u64 = 54476;
pub(crate) const REV_QUERY_PLAN_SERIALIZATION: u64 = 54477;
pub(crate) const REV_VERSIONED_CLUSTER_FUNCTION: u64 = 54479;
pub(crate) const REV_COMPRESSED_LOGS_PROFILE_EVENTS: u64 = 54481;
pub(crate) const REV_CLIENT_AGENT: u64 = 54485;
pub(crate) const REV_INTERNAL_QUERY_FLAG: u64 = 54486;
pub(crate) const REV_INTERSERVER_CURRENT_ROLES: u64 = 54488;

/// Client name sent in the hello and in the query's client info.
pub(crate) const CLIENT_NAME: &str = "chconn-rs";

/// Crate version as (major, minor, patch).
pub(crate) fn client_version() -> (u64, u64, u64) {
    let p = |s: &str| s.parse().unwrap_or(0);
    (
        p(env!("CARGO_PKG_VERSION_MAJOR")),
        p(env!("CARGO_PKG_VERSION_MINOR")),
        p(env!("CARGO_PKG_VERSION_PATCH")),
    )
}

#[cfg(test)]
mod tests;
