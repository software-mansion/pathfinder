//! The scenarios that start each build on a copy of the snapshot: table
//! sizes, sync and table growth. A build opens the snapshot once, which runs
//! its migrations, then syncs on the same copy, so a migration runs once.

use std::path::Path;

use anyhow::{ensure, Context, Result};
use rusqlite::Connection;

use crate::database::{open_copy, open_snapshot, schema_revision};
use crate::disk_usage::{self, DiskUsage, DiskUsageResults, Sizes};
use crate::node::{self, Database, Node};
use crate::run::{sanitize_label, Binary, Scenario};
use crate::sync::{self, SyncResults, SYNC_BLOCKS};

/// Which of the scenarios to run.
#[derive(Debug, Clone, Copy)]
pub struct Scenarios {
    table_sizes: bool,
    sync: bool,
    table_growth: bool,
}

/// The results of the scenarios, each `Some` if it runs.
#[derive(Debug)]
pub struct Results {
    /// Table sizes and table growth.
    pub disk_usage: Option<DiskUsageResults>,
    pub sync: Option<SyncResults>,
}

impl Scenarios {
    /// The ones among `scenarios`. Fails for table growth without sync, since
    /// it's measured while syncing.
    pub fn new(scenarios: &[Scenario]) -> Result<Self> {
        let table_sizes = scenarios.contains(&Scenario::TableSizes);
        let sync = scenarios.contains(&Scenario::Sync);
        let table_growth = scenarios.contains(&Scenario::TableGrowth);
        ensure!(
            sync || !table_growth,
            "table-growth is measured while syncing, so it needs the sync scenario too"
        );
        Ok(Self {
            table_sizes,
            sync,
            table_growth,
        })
    }

    pub fn any(self) -> bool {
        self.table_sizes || self.sync
    }
}

impl Results {
    /// What `scenarios` need to start from, with no builds yet.
    pub fn new(db: &Database<'_>, scenarios: Scenarios) -> Result<Self> {
        let disk_usage = scenarios.table_sizes || scenarios.table_growth;
        Ok(Self {
            disk_usage: disk_usage.then(|| DiskUsageResults::new(db)).transpose()?,
            sync: scenarios.sync.then(|| SyncResults::new(db)).transpose()?,
        })
    }
}

/// Run `scenarios` with every build, adding to `results` as it goes. A build
/// that fails doesn't stop the others.
pub fn run(
    binaries: &[Binary],
    db: &Database<'_>,
    scenarios: Scenarios,
    run_dir: &Path,
    results: &mut Results,
) -> Result<()> {
    let snapshot = open_snapshot(db.path)?;
    // Read only if a build leaves the data as is, as it takes a while.
    let mut snapshot_sizes: Option<Sizes> = None;
    let mut errors = Vec::new();
    for binary in binaries {
        let measured = measure_build(
            binary,
            db,
            scenarios,
            run_dir,
            &snapshot,
            &mut snapshot_sizes,
            results,
        );
        if let Err(error) = measured {
            errors.push(format!("{}: {error:#}", binary.label));
        }
    }
    ensure!(errors.is_empty(), errors.join("\n"));
    Ok(())
}

/// Run `scenarios` with `binary`, adding to `results`.
fn measure_build(
    binary: &Binary,
    db: &Database<'_>,
    scenarios: Scenarios,
    run_dir: &Path,
    snapshot: &Connection,
    snapshot_sizes: &mut Option<Sizes>,
    results: &mut Results,
) -> Result<()> {
    let label = &binary.label;
    let log = |name: &str| run_dir.join(format!("{}-{name}.log", sanitize_label(label)));

    eprintln!("Opening the database with {label}");
    // Kept for syncing, so a migration runs once.
    let mut node = node::start(binary, db, &log("open"))?;
    node.stop(node::STOP_TIMEOUT)?;
    let sizes_before_sync = match &mut results.disk_usage {
        Some(disk_usage) => {
            let (revision, sizes) = sizes_after_open(
                &node,
                label,
                disk_usage.snapshot_revision,
                snapshot,
                snapshot_sizes,
            )?;
            // Added before syncing, so the sizes are kept if syncing fails.
            disk_usage.builds.push(DiskUsage {
                label: label.clone(),
                revision,
                table_sizes: scenarios.table_sizes.then(|| sizes.clone()),
                table_growth: None,
            });
            Some(sizes)
        }
        None => None,
    };

    let Some(sync) = &mut results.sync else {
        return Ok(());
    };
    eprintln!("Syncing {SYNC_BLOCKS} blocks with {label}");
    let result =
        sync::measure(&mut node, binary, db, &log("sync"), sync.from_block).context("syncing")?;
    sync.builds.push(result);

    if scenarios.table_growth {
        if let (Some(before), Some(disk_usage)) = (sizes_before_sync, &mut results.disk_usage) {
            let copy = open_copy(node.db_copy_path())?;
            let growth = disk_usage::growth(&copy, sync.from_block, &before)?;
            if let Some(build) = disk_usage.builds.last_mut() {
                build.table_growth = Some(growth);
            }
        }
    }
    Ok(())
}

/// The schema revision and the sizes of the copy of the stopped `node`. If it
/// wasn't migrated, these are the snapshot's, read once for all builds.
fn sizes_after_open(
    node: &Node,
    label: &str,
    snapshot_revision: i64,
    snapshot: &Connection,
    snapshot_sizes: &mut Option<Sizes>,
) -> Result<(i64, Sizes)> {
    let copy = open_copy(node.db_copy_path())?;
    let revision = schema_revision(&copy)?;
    if revision != snapshot_revision {
        eprintln!("Reading the table sizes after {label} migrated the database");
        return Ok((revision, disk_usage::read_sizes(&copy)?));
    }
    let sizes = match snapshot_sizes {
        Some(sizes) => sizes.clone(),
        None => {
            eprintln!("Reading the table sizes of the database");
            snapshot_sizes
                .insert(disk_usage::read_sizes(snapshot)?)
                .clone()
        }
    };
    Ok((revision, sizes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_growth_needs_sync() {
        use Scenario::{Sync, TableGrowth, TableSizes};
        assert!(Scenarios::new(&[TableSizes, TableGrowth]).is_err());
        assert!(Scenarios::new(&[TableGrowth, Sync]).is_ok());
        assert!(Scenarios::new(&[TableSizes]).is_ok());
    }
}
