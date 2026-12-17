//! Reading Pathfinder's database, either the snapshot or a node's copy of it.

use std::ops::RangeInclusive;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};

/// A node's copy, after or while the node writes to it. Read only, so the
/// harness never writes to it, e.g. a WAL checkpoint after the node crashed.
pub fn open_copy(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", path.display()))
}

/// The database the nodes start on, so that nothing is written next to it.
/// Not for a node's copy, as part of it may still be in the WAL.
pub fn open_snapshot(path: &Path) -> Result<Connection> {
    // These would end the path in the URI.
    let path_text = path.to_str().context("the database path is not UTF-8")?;
    ensure!(
        !path_text.contains(['?', '#', '%']),
        "the database path {path_text} has a '?', '#' or '%'"
    );
    Connection::open_with_flags(
        format!("file:{path_text}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("opening {}", path.display()))
}

/// The revision Pathfinder keeps in the database. Every migration raises it
/// in the same transaction as its changes.
pub fn schema_revision(db: &Connection) -> Result<i64> {
    Ok(db.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

pub fn latest_block(db: &Connection) -> Result<u64> {
    let block: i64 = db
        .query_row(
            "SELECT number FROM block_headers ORDER BY number DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .context("reading the latest block")?;
    Ok(u64::try_from(block)?)
}

/// Transactions in `blocks`, both ends included.
pub fn transactions_in(db: &Connection, blocks: RangeInclusive<u64>) -> Result<u64> {
    let count: i64 = db
        .query_row(
            "SELECT coalesce(sum(transaction_count), 0) FROM block_headers
             WHERE number BETWEEN ? AND ?",
            [
                i64::try_from(*blocks.start())?,
                i64::try_from(*blocks.end())?,
            ],
            |row| row.get(0),
        )
        .context("counting the transactions")?;
    Ok(u64::try_from(count)?)
}
