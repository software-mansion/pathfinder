//! The scenarios that start each build on a copy of the snapshot: table
//! sizes and table growth. A build opens the snapshot once, which runs its
//! migrations, then syncs on the same copy, so a migration runs once.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use rusqlite::Connection;

use crate::database::{latest_block, open_copy, open_snapshot, schema_revision};
use crate::disk_usage::{self, DiskUsage, DiskUsageResults, Growth, Sizes, GROWTH_BLOCKS};
use crate::node::{self, Database, Node};
use crate::run::{sanitize_label, Binary};

/// Longest a node may take to sync them.
const SYNC_TIMEOUT: Duration = Duration::from_secs(60 * 60);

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
    // Read only if a build leaves the data as is, as it takes a while.
    let mut snapshot_sizes: Option<Sizes> = None;

    for binary in binaries {
        let label = &binary.label;
        let log = |name: &str| run_dir.join(format!("{}-{name}.log", sanitize_label(label)));

        eprintln!("Opening the database with {label}");
        // Kept for syncing, so a migration runs once.
        let mut node = node::start(binary, db, &log("open"))?;
        node.stop(node::STOP_TIMEOUT)?;
        let (revision, sizes) = sizes_after_open(
            &node,
            label,
            results.snapshot_revision,
            &snapshot,
            &mut snapshot_sizes,
        )?;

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
                results.snapshot_latest_block,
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
    disk_usage::growth(&open_copy(node.db_copy_path())?, from, before)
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
