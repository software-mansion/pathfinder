//! Disk usage. How big each table and index of the existing data is once a
//! build has opened it, which shows what its migrations do, and how much each
//! one grows per new block, which shows how it writes new data. The scenarios
//! run in `snapshot`.

use anyhow::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::database::{latest_block, open_snapshot, schema_revision, transactions_after};
use crate::node::Database;

/// Blocks each build syncs for `table-growth`.
pub const GROWTH_BLOCKS: u64 = 2000;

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

/// How the copy `db` grew from `before`, after its node synced past `from`.
pub fn growth(db: &Connection, from: u64, before: &Sizes) -> Result<Growth> {
    let latest = latest_block(db)?;
    Ok(Growth {
        blocks: latest - from,
        transactions: transactions_after(db, from)?,
        sizes: read_sizes(db)?.minus(before),
    })
}

/// Every table and index, from SQLite's `dbstat`, which reads the whole file.
pub fn read_sizes(db: &Connection) -> Result<Sizes> {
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
