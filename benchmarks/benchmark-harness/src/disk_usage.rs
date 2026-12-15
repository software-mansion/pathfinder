//! Disk usage. How big each table and index of the existing data is once a
//! build has opened it, which shows what its migrations do, and how much each
//! one grows per new block, which shows how it writes new data.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::node::{self, Database, Node};
use crate::run::{sanitize_label, Binary};

/// Blocks each build syncs for `table-growth`.
pub const GROWTH_BLOCKS: u64 = 2000;
/// Longest a node may take to sync them.
const SYNC_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// The disk usage results of a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskUsageResults {
    /// Schema revision of the database the builds start on.
    pub snapshot_revision: i64,
    /// Its latest block.
    pub snapshot_latest_block: u64,
    pub builds: Vec<DiskUsage>,
}

/// The disk usage of one build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskUsage {
    pub label: String,
    /// Schema revision once the build has opened the database. A different
    /// one than the database had means it migrated it.
    pub revision: i64,
    /// Sizes of the existing data, as the build left it, if `table-sizes`
    /// ran.
    pub table_sizes: Option<Sizes>,
    pub table_growth: Option<Growth>,
}

/// How much the database grew while a build synced new blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Growth {
    /// Blocks synced. A few more than asked for, as the node keeps going
    /// until it is stopped.
    pub blocks: u64,
    /// Transactions in those blocks. Blocks differ a lot in size, so this
    /// compares growth across runs on different snapshots.
    pub transactions: u64,
    /// How many bytes each table and index grew.
    pub sizes: Sizes,
}

/// Sizes in bytes, of a database or of how it changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sizes {
    pub objects: Vec<ObjectSize>,
    /// Pages the file holds but nothing uses, e.g. left by a migration that
    /// rewrote a table.
    pub free_bytes: i64,
    pub file_bytes: i64,
}

/// A table or an index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectSize {
    pub name: String,
    /// The table itself, or the one an index belongs to.
    pub table: String,
    pub index: bool,
    pub bytes: i64,
}

impl DiskUsageResults {
    /// The revision and latest block of `db`, with no builds yet.
    pub fn new(db: &Database<'_>) -> Result<Self> {
        let snapshot = open_snapshot(db.path)?;
        Ok(Self {
            snapshot_revision: schema_revision(&snapshot)?,
            snapshot_latest_block: latest_block(&snapshot)?,
            builds: Vec::new(),
        })
    }
}

impl Sizes {
    /// The size of the table or index `name`, if there is one.
    pub fn get(&self, name: &str) -> Option<i64> {
        self.objects
            .iter()
            .find(|object| object.name == name)
            .map(|object| object.bytes)
    }

    /// What the tables and indexes take, without the free pages.
    pub fn used_bytes(&self) -> i64 {
        self.objects.iter().map(|object| object.bytes).sum()
    }

    /// How much each size changed from `before`.
    fn minus(&self, before: &Self) -> Self {
        let objects = self
            .objects
            .iter()
            .map(|object| ObjectSize {
                bytes: object.bytes - before.get(&object.name).unwrap_or(0),
                ..object.clone()
            })
            .collect();
        Self {
            objects,
            free_bytes: self.free_bytes - before.free_bytes,
            file_bytes: self.file_bytes - before.file_bytes,
        }
    }
}

/// Measure the existing data of every build if `table_sizes`, and how the
/// database grows per new block if `table_growth`, adding to `results` as it
/// goes.
pub fn run(
    binaries: &[Binary],
    db: &Database<'_>,
    table_sizes: bool,
    table_growth: bool,
    run_dir: &Path,
    results: &mut DiskUsageResults,
) -> Result<()> {
    let snapshot = open_snapshot(db.path)?;
    let (snapshot_revision, snapshot_latest_block) =
        (results.snapshot_revision, results.snapshot_latest_block);
    // Read only if a build leaves the data as is, as it takes a while.
    let mut snapshot_sizes: Option<Sizes> = None;

    for binary in binaries {
        let label = &binary.label;
        let log = |name: &str| run_dir.join(format!("{}-{name}.log", sanitize_label(label)));

        eprintln!("Opening the database with {label}");
        // Kept for syncing, so a migration runs once.
        let mut node = node::start(binary, db, &log("open"))?;
        node.stop(node::STOP_TIMEOUT)?;
        let copy = open_copy(node.db_copy_path())?;
        let revision = schema_revision(&copy)?;
        let sizes = if revision == snapshot_revision {
            match &snapshot_sizes {
                Some(sizes) => sizes.clone(),
                None => {
                    eprintln!("Reading the table sizes of the database");
                    snapshot_sizes.insert(read_sizes(&snapshot)?).clone()
                }
            }
        } else {
            eprintln!("Reading the table sizes after {label} migrated the database");
            read_sizes(&copy)?
        };
        drop(copy);

        // Added before syncing, so the sizes are kept if syncing fails.
        results.builds.push(DiskUsage {
            label: label.clone(),
            revision,
            table_sizes: table_sizes.then(|| sizes.clone()),
            table_growth: None,
        });
        if table_growth {
            eprintln!("Syncing {GROWTH_BLOCKS} blocks with {label}");
            let growth = measure_growth(
                &mut node,
                binary,
                db,
                &log("table-growth"),
                snapshot_latest_block,
                &sizes,
            )
            .with_context(|| format!("syncing with {label}"))?;
            if let Some(result) = results.builds.last_mut() {
                result.table_growth = Some(growth);
            }
        }
    }
    Ok(())
}

/// Sync `GROWTH_BLOCKS` blocks past `from` on the copy of the stopped `node`,
/// then compare the sizes with `before`, those of the copy as it was.
fn measure_growth(
    node: &mut Node,
    binary: &Binary,
    db: &Database<'_>,
    log: &Path,
    from: u64,
    before: &Sizes,
) -> Result<Growth> {
    node::restart_syncing(node, binary, db, log)?;
    wait_for_block(node, from + GROWTH_BLOCKS).with_context(|| format!("see {}", log.display()))?;
    node.stop(node::STOP_TIMEOUT)?;
    let copy = open_copy(node.db_copy_path())?;
    Ok(Growth {
        blocks: latest_block(&copy)? - from,
        transactions: transactions_after(&copy, from)?,
        sizes: read_sizes(&copy)?.minus(before),
    })
}

/// Poll the node's database until it has committed `block`.
fn wait_for_block(node: &mut Node, block: u64) -> Result<()> {
    let started = Instant::now();
    loop {
        node.ensure_running()?;
        // May fail while the node starts.
        let current = open_copy(node.db_copy_path())
            .and_then(|db| latest_block(&db))
            .ok();
        if current >= Some(block) {
            return Ok(());
        }
        ensure!(
            started.elapsed() < SYNC_TIMEOUT,
            "block {block} not reached within {SYNC_TIMEOUT:?}, last at {current:?}"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// A node's copy, after or while the node writes to it. Read only, so the
/// harness never writes to it, e.g. a WAL checkpoint after the node crashed.
fn open_copy(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", path.display()))
}

/// The database the nodes start on, so that nothing is written next to it.
/// Not for a node's copy, as part of it may still be in the WAL.
fn open_snapshot(path: &Path) -> Result<Connection> {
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
fn schema_revision(db: &Connection) -> Result<i64> {
    Ok(db.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

fn latest_block(db: &Connection) -> Result<u64> {
    let block: i64 = db
        .query_row(
            "SELECT number FROM block_headers ORDER BY number DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .context("reading the latest block")?;
    Ok(u64::try_from(block)?)
}

fn transactions_after(db: &Connection, block: u64) -> Result<u64> {
    let count: i64 = db
        .query_row(
            "SELECT coalesce(sum(transaction_count), 0) FROM block_headers WHERE number > ?",
            [i64::try_from(block)?],
            |row| row.get(0),
        )
        .context("counting the new transactions")?;
    Ok(u64::try_from(count)?)
}

/// Every table and index, from SQLite's `dbstat`, which reads the whole file.
fn read_sizes(db: &Connection) -> Result<Sizes> {
    let mut statement = db.prepare(
        "SELECT stat.name, coalesce(object.tbl_name, stat.name), object.type IS 'index',
                stat.pgsize
         FROM dbstat AS stat LEFT JOIN sqlite_schema AS object ON object.name = stat.name
         WHERE stat.aggregate = TRUE",
    )?;
    let objects = statement
        .query_map([], |row| {
            Ok(ObjectSize {
                name: row.get(0)?,
                table: row.get(1)?,
                index: row.get(2)?,
                bytes: row.get(3)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let pragma =
        |name: &str| -> Result<i64> { Ok(db.pragma_query_value(None, name, |row| row.get(0))?) };
    let page_size = pragma("page_size")?;
    Ok(Sizes {
        objects,
        free_bytes: pragma("freelist_count")? * page_size,
        file_bytes: pragma("page_count")? * page_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_sizes_of_tables_and_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA user_version = 77;
             CREATE TABLE block_headers (number INTEGER PRIMARY KEY, transaction_count INTEGER, \
             data BLOB);
             CREATE INDEX block_headers_data ON block_headers (data);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
             INSERT INTO block_headers SELECT i, 2, randomblob(500) FROM n;",
        )
        .unwrap();
        drop(db);

        let db = open_snapshot(&path).unwrap();
        assert_eq!(schema_revision(&db).unwrap(), 77);
        assert_eq!(latest_block(&db).unwrap(), 1000);
        assert_eq!(transactions_after(&db, 990).unwrap(), 20);
        let sizes = read_sizes(&db).unwrap();
        let object = |name: &str| sizes.objects.iter().find(|o| o.name == name).unwrap();
        assert!(object("block_headers").bytes > 500_000);
        assert!(!object("block_headers").index);
        assert!(object("block_headers_data").index);
        assert_eq!(object("block_headers_data").table, "block_headers");
        assert_eq!(sizes.used_bytes() + sizes.free_bytes, sizes.file_bytes);

        // Nothing changed.
        let growth = sizes.minus(&sizes);
        assert!(growth.objects.iter().all(|object| object.bytes == 0));
    }
}
