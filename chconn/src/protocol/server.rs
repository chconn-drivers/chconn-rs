use super::hello::{HelloExtra, ServerInfo, decode_server_hello, text};
use super::{
    CLIENT_REVISION, REV_CLIENT_WRITE_INFO, REV_COMPRESSED_LOGS_PROFILE_EVENTS,
    REV_ROWS_BEFORE_AGGREGATION, REV_SERVER_QUERY_TIME_IN_PROGRESS, REV_TOTAL_BYTES_IN_PROGRESS,
    srv,
};
use crate::codec::block::{BlockOpts, decode_block_any};
use crate::codec::column::AnyColumn;
use crate::codec::reader::Reader;
use crate::error::{DecodeError, ServerException};

/// One progress report of a running query. Counters are deltas since the
/// previous report, as the server sends them, not running totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Progress {
    /// Rows read.
    pub rows: u64,
    /// Bytes read.
    pub bytes: u64,
    /// Rows the server expects to read in all, when it knows.
    pub total_rows: u64,
    /// Rows written.
    pub written_rows: u64,
    /// Bytes written.
    pub written_bytes: u64,
    /// Server-side elapsed time in nanoseconds; 0 when the server does not
    /// report it.
    pub elapsed_ns: u64,
}

/// Query profile summary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ProfileInfo {
    pub rows: u64,
    pub blocks: u64,
    pub bytes: u64,
    pub applied_limit: bool,
    pub rows_before_limit: u64,
    pub calculated_rows_before_limit: bool,
    pub applied_aggregation: bool,
    pub rows_before_aggregation: u64,
}

#[derive(Debug)]
pub(crate) enum ServerPacket {
    Hello(ServerInfo, HelloExtra),
    /// The temporary table name was read; the block follows and the caller decodes it.
    Data,
    Exception(ServerException),
    Progress(Progress),
    Pong,
    EndOfStream,
    ProfileInfo(#[cfg_attr(not(test), expect(dead_code))] ProfileInfo),
    Totals,
    Extremes,
    Log,
    TableColumns,
    ProfileEvents,
    TimezoneUpdate(#[cfg_attr(not(test), expect(dead_code))] String),
}

/// Longest exception chain accepted.
const MAX_EXCEPTION_CHAIN: usize = 32;

/// Reads an exception chain iteratively, then links it front to back.
fn read_exception(r: &mut Reader<'_>) -> Result<ServerException, DecodeError> {
    let mut chain: Vec<ServerException> = Vec::new();
    loop {
        if chain.len() == MAX_EXCEPTION_CHAIN {
            return Err(DecodeError::Corrupt(format!(
                "exception chain longer than {MAX_EXCEPTION_CHAIN}"
            )));
        }
        let code = r.i32()?;
        let name = text(r)?;
        let raw = text(r)?;
        let stack_trace = text(r)?;
        // Drop a leading "<name>:" and the whitespace around the message.
        let msg = raw.strip_prefix(&format!("{name}:")).unwrap_or(&raw);
        let message = msg.trim().to_string();
        chain.push(ServerException {
            code,
            name,
            message,
            stack_trace,
            nested: None,
        });
        match r.u8()? {
            0 => break,
            1 => {}
            f => {
                return Err(DecodeError::Corrupt(format!("exception nesting flag {f}")));
            }
        }
    }
    let mut e = chain.pop().expect("chain has at least one entry");
    while let Some(mut outer) = chain.pop() {
        outer.nested = Some(Box::new(e));
        e = outer;
    }
    Ok(e)
}

fn read_progress(r: &mut Reader<'_>, v: u64) -> Result<Progress, DecodeError> {
    let rows = r.uvarint()?;
    let bytes = r.uvarint()?;
    let total_rows = r.uvarint()?;
    if v >= REV_TOTAL_BYTES_IN_PROGRESS {
        // Total bytes to read: not exposed.
        r.uvarint()?;
    }
    let (written_rows, written_bytes) = if v >= REV_CLIENT_WRITE_INFO {
        (r.uvarint()?, r.uvarint()?)
    } else {
        (0, 0)
    };
    let elapsed_ns = if v >= REV_SERVER_QUERY_TIME_IN_PROGRESS {
        r.uvarint()?
    } else {
        0
    };
    Ok(Progress {
        rows,
        bytes,
        total_rows,
        written_rows,
        written_bytes,
        elapsed_ns,
    })
}

fn read_profile_info(r: &mut Reader<'_>, v: u64) -> Result<ProfileInfo, DecodeError> {
    let mut p = ProfileInfo {
        rows: r.uvarint()?,
        blocks: r.uvarint()?,
        bytes: r.uvarint()?,
        applied_limit: r.u8()? != 0,
        rows_before_limit: r.uvarint()?,
        calculated_rows_before_limit: r.u8()? != 0,
        ..ProfileInfo::default()
    };
    if v >= REV_ROWS_BEFORE_AGGREGATION {
        p.applied_aggregation = r.u8()? != 0;
        p.rows_before_aggregation = r.uvarint()?;
    }
    Ok(p)
}

/// Reads the body of a TableColumns packet: a table name and its columns'
/// description, which nobody uses.
pub(crate) fn read_table_columns(r: &mut Reader<'_>) -> Result<(), DecodeError> {
    r.string()?;
    r.string()?;
    Ok(())
}

/// Reads a block nobody uses.
pub(crate) fn skip_block(r: &mut Reader<'_>, opts: BlockOpts) -> Result<(), DecodeError> {
    let mut cols: Vec<AnyColumn> = Vec::new();
    decode_block_any(r, opts, &mut cols, &mut None)?;
    Ok(())
}

/// Decodes one server packet up to its block: `Data` returns after the table
/// name (the caller decodes the block); Totals and Extremes are consumed
/// whole unless `compressed`, when they too return after the table name and
/// the caller reads their framed block; so are Log and ProfileEvents, whose
/// blocks are framed only from revision 54481 on, and TableColumns, whose
/// table name and columns are then framed too: it returns after the code.
/// `revision` is the negotiated revision.
///
/// On any error the reader position is unspecified; on `NeedMore` the caller
/// retries from the start of the packet with more bytes.
pub(crate) fn decode_packet_head(
    r: &mut Reader<'_>,
    revision: u64,
    compressed: bool,
) -> Result<ServerPacket, DecodeError> {
    let v = revision.min(CLIENT_REVISION);
    let opts = BlockOpts {
        revision: v,
        with_info: true,
    };
    // Table name, then a block nobody reads.
    let skip_packet = |r: &mut Reader<'_>| -> Result<(), DecodeError> {
        r.string()?;
        skip_block(r, opts)
    };
    // Totals and Extremes blocks are framed when compression is on.
    let skip_unless_framed = |r: &mut Reader<'_>| -> Result<(), DecodeError> {
        if compressed {
            r.string()?;
            return Ok(());
        }
        skip_packet(r)
    };
    // Log and ProfileEvents blocks and TableColumns, from revision 54481 on.
    let logs_framed = compressed && v >= REV_COMPRESSED_LOGS_PROFILE_EVENTS;
    let skip_log = |r: &mut Reader<'_>| -> Result<(), DecodeError> {
        if logs_framed {
            r.string()?;
            return Ok(());
        }
        skip_packet(r)
    };
    let code = r.uvarint()?;
    Ok(match code {
        srv::HELLO => {
            let (info, extra) = decode_server_hello(r)?;
            ServerPacket::Hello(info, extra)
        }
        srv::DATA => {
            r.string()?;
            ServerPacket::Data
        }
        srv::EXCEPTION => ServerPacket::Exception(read_exception(r)?),
        srv::PROGRESS => ServerPacket::Progress(read_progress(r, v)?),
        srv::PONG => ServerPacket::Pong,
        srv::END_OF_STREAM => ServerPacket::EndOfStream,
        srv::PROFILE_INFO => ServerPacket::ProfileInfo(read_profile_info(r, v)?),
        srv::TOTALS => {
            skip_unless_framed(r)?;
            ServerPacket::Totals
        }
        srv::EXTREMES => {
            skip_unless_framed(r)?;
            ServerPacket::Extremes
        }
        srv::LOG => {
            skip_log(r)?;
            ServerPacket::Log
        }
        srv::TABLE_COLUMNS => {
            if !logs_framed {
                read_table_columns(r)?;
            }
            ServerPacket::TableColumns
        }
        srv::PROFILE_EVENTS => {
            skip_log(r)?;
            ServerPacket::ProfileEvents
        }
        srv::TIMEZONE_UPDATE => ServerPacket::TimezoneUpdate(text(r)?),
        other => {
            return Err(DecodeError::Protocol(format!(
                "unknown or unsupported server packet {other}"
            )));
        }
    })
}
