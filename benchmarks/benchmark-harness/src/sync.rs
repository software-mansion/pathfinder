//! Sync speed. How fast a build syncs new blocks from the public feeder
//! gateway, starting from the snapshot.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::database::{latest_block, open_copy, open_snapshot, transactions_in};
use crate::node::{self, Database, Node};
use crate::run::Binary;

/// Blocks each build syncs.
pub const SYNC_BLOCKS: u64 = 2000;
/// Longest a node may take to sync them.
const SYNC_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// How often to check how far the node got, which is also how precise the
/// time is.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The sync results of a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResults {
    /// The snapshot's latest block, which every build syncs from.
    pub from_block: u64,
    /// Blocks every build syncs.
    pub blocks: u64,
    pub builds: Vec<SyncResult>,
}

/// How fast one build synced.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResult {
    pub label: String,
    /// Transactions in the synced blocks, the same for every build.
    pub transactions: u64,
    /// From when the node was ready until it had all the blocks.
    pub time_s: f64,
}

impl SyncResults {
    /// The block `db` ends at, with no builds yet.
    pub fn new(db: &Database<'_>) -> Result<Self> {
        Ok(Self {
            from_block: latest_block(&open_snapshot(db.path)?)?,
            blocks: SYNC_BLOCKS,
            builds: Vec::new(),
        })
    }
}

/// Restart the stopped `node` on its copy and time how long it takes to sync
/// `SYNC_BLOCKS` blocks past `from`. The time starts once the node is ready,
/// so its start is left out. The node is stopped after.
pub fn measure(
    node: &mut Node,
    binary: &Binary,
    db: &Database<'_>,
    log: &Path,
    from: u64,
) -> Result<SyncResult> {
    let to = from + SYNC_BLOCKS;
    node::restart_syncing(node, binary, db, log)?;
    let started = Instant::now();
    wait_for_block(node, to).with_context(|| format!("see {}", log.display()))?;
    let time_s = started.elapsed().as_secs_f64();
    node.stop(node::STOP_TIMEOUT)?;
    Ok(SyncResult {
        label: binary.label.clone(),
        transactions: transactions_in(&open_copy(node.db_copy_path())?, from + 1..=to)?,
        time_s,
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
        std::thread::sleep(POLL_INTERVAL);
    }
}
