use std::fmt;

/// Result alias using the crate [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An exception reported by the server.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerException {
    pub code: i32,
    pub name: String,
    pub message: String,
    pub stack_trace: String,
    pub nested: Option<Box<ServerException>>,
}

impl fmt::Display for ServerException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "code {}: {}: {}", self.code, self.name, self.message)
    }
}

/// Errors returned by this crate.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The server returned an exception.
    #[error("server exception: {0}")]
    Server(ServerException),
    /// The socket failed, the server closed the connection
    /// ([`UnexpectedEof`](std::io::ErrorKind::UnexpectedEof)), or TLS failed
    /// (a certificate that does not verify, say). The connection is broken.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// The server sent a packet the protocol does not allow here.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The connection is unusable: an earlier query failed, or one left
    /// unfinished could not be cancelled in time (see [`Conn`](crate::Conn)).
    /// Open a new connection.
    #[error("connection is broken: a previous query failed or could not be cancelled")]
    Broken,
    /// The call does not fit the statement or the arguments, such as
    /// `insert()` on a statement that takes no data, or reading from a
    /// [`Select`](crate::Select) whose earlier `next()` was cancelled. The
    /// connection is not broken, but the latter leaves a query running: it is
    /// cancelled and drained by the next call on the connection, once the
    /// select is dropped.
    #[error("invalid use: {0}")]
    Usage(String),
    /// Undecodable bytes; the message names the column or context.
    #[error("corrupt data: {0}")]
    Corrupt(String),
    /// A size or nesting depth beyond what this crate accepts: `what` names
    /// it, `value` is the size found and `max` the largest accepted (for
    /// example, 256 MiB of pending data, or a type nested 32 deep). The
    /// 256 MiB cap applies to the pending bytes of the column being decoded,
    /// not to a whole block.
    #[error("limit exceeded: {what} is {value}, max {max}")]
    Limit {
        what: &'static str,
        value: u64,
        max: u64,
    },
    /// Columns that do not match: `column` names the column (`(block)` for
    /// the column count). `expected` is what the receiving side takes and
    /// `got` what it was given: when reading a result, `expected` is the
    /// Rust column, field or row (or, for a later block whose columns
    /// differ, the first block's) and `got` the server's type, value or
    /// columns; for [`Insert::write`](crate::Insert::write), `expected` is
    /// the server's insert schema and `got` the columns passed in, or a
    /// number that its `Enum` does not have and its row in the block; for
    /// [`RowInsert::write`](crate::RowInsert::write), `expected` is the
    /// column's server type and `got` the field's Rust type, the value out of
    /// range, or the message of the row's failing `Serialize`.
    #[error("schema mismatch in column `{column}`: expected {expected}, got {got}")]
    Schema {
        column: String,
        expected: String,
        got: String,
    },
    /// A ClickHouse type or mode this version cannot handle.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// An INSERT's end was sent but its reply was not read: the inner error
    /// says why (the socket failed, say). The server may or may not have
    /// written the rows; nothing is retried.
    #[error("insert outcome unknown: {0}")]
    InsertOutcomeUnknown(#[source] Box<Error>),
    /// A timeout elapsed: `what` is `"connect"` (TCP connect and handshake),
    /// `"pool acquire"` (waiting for a pooled connection) or `"query"` (see [`Config::query_timeout`](crate::Config::query_timeout)),
    /// `after` the configured limit. A query that timed out while reading is
    /// cancelled and drained by the next call on the connection; one that
    /// timed out while writing breaks it ([`Error::Broken`]).
    #[error("{what} timed out after {after:?}")]
    Timeout {
        what: &'static str,
        after: std::time::Duration,
    },
    /// Over HTTP, an answer that is not from ClickHouse, such as the page of a
    /// proxy: `status` is that of HTTP and `body` the start of the answer. The
    /// connection stays usable, unless it came while an insert was sending its
    /// blocks. After their end it is in an [`Error::InsertOutcomeUnknown`].
    #[error("the answer is not from ClickHouse: HTTP status {status}: {body}")]
    Http { status: u16, body: String },
    /// Bad URL or option.
    #[error("invalid configuration: {0}")]
    Config(String),
}

/// Internal decoding failure. `NeedMore` never escapes the crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DecodeError {
    /// At least this many more bytes are required.
    NeedMore(usize),
    Corrupt(String),
    /// An unknown or unexpected packet.
    Protocol(String),
    Limit {
        what: &'static str,
        value: u64,
        max: u64,
    },
    Unsupported(String),
    Schema {
        column: String,
        expected: String,
        got: String,
    },
}

impl Error {
    /// An error of what is written, as one of `place`.
    pub(crate) fn at(self, place: std::fmt::Arguments<'_>) -> Error {
        match self {
            Error::Usage(m) => Error::Usage(format!("{place}: {m}")),
            e => Error::Usage(format!("{place}: {e}")),
        }
    }
}

impl From<DecodeError> for Error {
    fn from(e: DecodeError) -> Self {
        match e {
            DecodeError::NeedMore(n) => {
                Error::Corrupt(format!("unexpected end of data (needed {n} more bytes)"))
            }
            DecodeError::Corrupt(m) => Error::Corrupt(m),
            DecodeError::Protocol(m) => Error::Protocol(m),
            DecodeError::Limit { what, value, max } => Error::Limit { what, value, max },
            DecodeError::Unsupported(m) => Error::Unsupported(m),
            DecodeError::Schema {
                column,
                expected,
                got,
            } => Error::Schema {
                column,
                expected,
                got,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leftover_need_more_becomes_corrupt() {
        let e: Error = DecodeError::NeedMore(3).into();
        assert!(matches!(e, Error::Corrupt(m) if m.contains("unexpected end of data")));
    }
}
