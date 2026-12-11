//! Database size. How big each table and index of the existing data is once a
//! binary has opened it, which shows what its migrations do, and how much each
//! one grows per new block, which shows how it writes new data.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::node::{self, Database, Node};
use crate::run::{sanitize_label, Binary};

/// Blocks each binary syncs for `db-growth`.
pub const GROWTH_BLOCKS: u64 = 2000;
/// Longest a node may take to sync them.
const SYNC_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// The database size results of a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DbSizeResults {
    /// Schema revision of the database the binaries start on.
    pub revision: i64,
    /// Its last block.
    pub head: u64,
    pub binaries: Vec<BinaryDbSize>,
}

/// The database size of one binary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryDbSize {
    pub label: String,
    /// Schema revision once the binary has opened the database. A different
    /// one than the database had means it migrated it.
    pub revision: i64,
    /// Sizes of the existing data, as the binary left it, if `table-sizes`
    /// ran.
    pub existing: Option<Sizes>,
    pub growth: Option<Growth>,
}

/// How much the database grew while a binary synced new blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Growth {
    /// Blocks synced. A few more than asked for, as the node keeps going
    /// until it is stopped.
    pub blocks: u64,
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

impl Sizes {
    /// What the tables and indexes take, without the free pages.
    pub fn used_bytes(&self) -> i64 {
        self.objects.iter().map(|object| object.bytes).sum()
    }

    /// How much each size changed from `before`.
    fn minus(&self, before: &Self) -> Self {
        let objects_before: BTreeMap<_, _> = before
            .objects
            .iter()
            .map(|object| (object.name.as_str(), object.bytes))
            .collect();
        let objects = self
            .objects
            .iter()
            .map(|object| ObjectSize {
                bytes: object.bytes
                    - objects_before
                        .get(object.name.as_str())
                        .copied()
                        .unwrap_or(0),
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

/// Measure the existing data of every binary if `table_sizes`, and how the
/// database grows per new block if `growth`.
pub fn run(
    binaries: &[Binary],
    db: &Database<'_>,
    table_sizes: bool,
    growth: bool,
    run_dir: &Path,
) -> Result<DbSizeResults> {
    let snapshot = open(db.path, true)?;
    let revision = schema_revision(&snapshot)?;
    let head = head(&snapshot)?;
    // Read only if a binary leaves the data as is, as it takes a while.
    let mut snapshot_sizes = None;

    let mut results = Vec::new();
    for binary in binaries {
        let label = &binary.label;
        let log = |name: &str| run_dir.join(format!("{}-{name}.log", sanitize_label(label)));

        eprintln!("Opening the database with {label}");
        let (mut node, _) = node::start(binary, db, &log("db"))?;
        node.stop(node::STOP_TIMEOUT)?;
        let copy = open(node.db_path(), false)?;
        let binary_revision = schema_revision(&copy)?;
        let existing = if binary_revision == revision {
            match &snapshot_sizes {
                Some(sizes) => Sizes::clone(sizes),
                None => {
                    eprintln!("Reading the table sizes of the database");
                    snapshot_sizes.insert(sizes(&snapshot)?).clone()
                }
            }
        } else {
            eprintln!("Reading the table sizes after {label} migrated the database");
            sizes(&copy)?
        };
        drop((copy, node));

        let growth = growth
            .then(|| {
                eprintln!("Syncing {GROWTH_BLOCKS} blocks with {label}");
                grow(binary, db, &log("db-growth"), head, &existing)
                    .with_context(|| format!("syncing with {label}"))
            })
            .transpose()?;

        results.push(BinaryDbSize {
            label: label.clone(),
            revision: binary_revision,
            existing: table_sizes.then_some(existing),
            growth,
        });
    }
    Ok(DbSizeResults {
        revision,
        head,
        binaries: results,
    })
}

/// Sync `GROWTH_BLOCKS` blocks past `head` on a fresh copy, then compare the sizes
/// with `existing`, the data before.
fn grow(
    binary: &Binary,
    db: &Database<'_>,
    log: &Path,
    head: u64,
    existing: &Sizes,
) -> Result<Growth> {
    let mut node = node::start_syncing(binary, db, log)?;
    wait_for_block(&mut node, head + GROWTH_BLOCKS)
        .with_context(|| format!("see {}", log.display()))?;
    node.stop(node::STOP_TIMEOUT)?;
    let copy = open(node.db_path(), false)?;
    Ok(Growth {
        blocks: self::head(&copy)? - head,
        sizes: sizes(&copy)?.minus(existing),
    })
}

/// Poll the node's database until it has committed `block`.
fn wait_for_block(node: &mut Node, block: u64) -> Result<()> {
    let started = Instant::now();
    loop {
        node.ensure_running()?;
        // Fails while the node migrates it.
        let current = open(node.db_path(), false).and_then(|db| head(&db)).ok();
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

/// `immutable` for the database the nodes start on, so that nothing is
/// written next to it. A node's copy is opened as usual, since part of it may
/// still be in the WAL.
fn open(path: &Path, immutable: bool) -> Result<Connection> {
    let db = if immutable {
        Connection::open_with_flags(
            format!("file:{}?immutable=1", path.display()),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
    } else {
        Connection::open(path)
    };
    db.with_context(|| format!("opening {}", path.display()))
}

/// The revision Pathfinder keeps in the database. Every migration raises it
/// in the same transaction as its changes.
fn schema_revision(db: &Connection) -> Result<i64> {
    Ok(
        db.query_row("SELECT user_version FROM pragma_user_version", [], |row| {
            row.get(0)
        })?,
    )
}

fn head(db: &Connection) -> Result<u64> {
    let head: i64 = db
        .query_row(
            "SELECT number FROM block_headers ORDER BY number DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .context("reading the last block")?;
    Ok(u64::try_from(head)?)
}

/// Every table and index, from SQLite's `dbstat`, which reads the whole file.
fn sizes(db: &Connection) -> Result<Sizes> {
    let mut statement = db.prepare(
        "SELECT stat.name, coalesce(object.tbl_name, stat.name), object.type IS 'index', stat.pgsize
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
    let pragma = |name: &str| -> Result<i64> {
        Ok(
            db.query_row(&format!("SELECT * FROM pragma_{name}"), [], |row| {
                row.get(0)
            })?,
        )
    };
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
             CREATE TABLE block_headers (number INTEGER PRIMARY KEY, data BLOB);
             CREATE INDEX block_headers_data ON block_headers (data);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
             INSERT INTO block_headers SELECT i, randomblob(500) FROM n;",
        )
        .unwrap();
        drop(db);

        let db = open(&path, true).unwrap();
        assert_eq!(schema_revision(&db).unwrap(), 77);
        assert_eq!(head(&db).unwrap(), 1000);
        let sizes = sizes(&db).unwrap();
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
