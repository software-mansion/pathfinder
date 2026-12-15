//! Starts each binary on its own copy of the database, which also migrates it.

use std::fs::File;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rustix::process::{kill_process, Pid, Signal};

use crate::run::{sanitize_label, Binary};

const MONITOR_ADDRESS: &str = "127.0.0.1:9090";
const RPC_ADDRESS: &str = "127.0.0.1:9545";

/// Pathfinder gives its tasks 10 s, then saves its state and closes the
/// database, which can take a while more on a large one.
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(60);

/// Starknet network of the database, named like Pathfinder's `--network`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum StarknetNetwork {
    Mainnet,
    SepoliaTestnet,
    SepoliaIntegration,
}

impl StarknetNetwork {
    fn name(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::SepoliaTestnet => "sepolia-testnet",
            Self::SepoliaIntegration => "sepolia-integration",
        }
    }

    /// The file Pathfinder opens in its data directory.
    fn db_file(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet.sqlite",
            Self::SepoliaTestnet => "testnet-sepolia.sqlite",
            Self::SepoliaIntegration => "integration-sepolia.sqlite",
        }
    }

    /// Public endpoints. There is none for integration.
    pub fn default_ethereum_url(self) -> Option<&'static str> {
        match self {
            Self::Mainnet => Some("wss://ethereum-rpc.publicnode.com"),
            Self::SepoliaTestnet => Some("wss://ethereum-sepolia-rpc.publicnode.com"),
            Self::SepoliaIntegration => None,
        }
    }
}

/// The database the nodes start on, and what they need to open it.
#[derive(Debug, Clone, Copy)]
pub struct Database<'a> {
    pub path: &'a Path,
    pub starknet_network: StarknetNetwork,
    pub ethereum_url: &'a str,
}

/// Where a node listens.
#[derive(Debug, Clone, Copy)]
pub struct Addresses {
    pub monitor: SocketAddr,
    pub rpc: SocketAddr,
}

/// Whether a node syncs new blocks. Not `Sync`, which would hide the trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    Off,
    /// From the public feeder gateway of its network.
    On,
}

impl SyncMode {
    fn flag_value(self) -> &'static str {
        match self {
            Self::Off => "false",
            Self::On => "true",
        }
    }
}

/// A running Pathfinder on its own copy of the database. Dropping it stops the
/// process and removes the copy, also on errors and panics.
pub struct Node {
    child: Child,
    addresses: Addresses,
    db: PathBuf,
    // Dropped after the process is stopped in `Drop for Node`.
    data_dir: DataDir,
}

impl Node {
    pub fn spawn(
        binary: &Path,
        db: &Database<'_>,
        data_dir: PathBuf,
        addresses: Addresses,
        log: &Path,
        sync: SyncMode,
    ) -> Result<Self> {
        // Otherwise a leftover node would answer for this one.
        for address in [addresses.monitor, addresses.rpc] {
            TcpListener::bind(address).with_context(|| format!("{address} is already in use"))?;
        }

        let data_dir = DataDir::create(data_dir)?;
        // Reflinks on XFS, so it's instant and only changed pages take space.
        let db_copy = data_dir.0.join(db.starknet_network.db_file());
        std::fs::copy(db.path, &db_copy).context("copying the database")?;

        let log = File::create(log).with_context(|| format!("creating {}", log.display()))?;
        let child = Command::new(binary)
            .arg("--data-directory")
            .arg(&data_dir.0)
            .args(["--network", db.starknet_network.name()])
            .args(["--sync.enable", sync.flag_value()])
            .args(["--monitor-address", &addresses.monitor.to_string()])
            .args(["--http-rpc", &addresses.rpc.to_string()])
            // Otherwise traces of the few blocks the requests use stay cached,
            // and tracing them measures only the cache.
            .args(["--rpc.block-trace-cache-size", "1"])
            // Not an argument, so an API key in the URL doesn't show in `ps`.
            .env("PATHFINDER_ETHEREUM_API_URL", db.ethereum_url)
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .with_context(|| format!("running {}", binary.display()))?;

        Ok(Self {
            child,
            addresses,
            db: db_copy,
            data_dir,
        })
    }

    /// Wait until `/ready` answers. The monitor port only opens after the
    /// migration, right before the node becomes ready.
    pub fn wait_until_ready(&mut self) -> Result<()> {
        let url = format!("http://{}/ready", self.addresses.monitor);
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(1)))
            .build()
            .into();
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!("exited before it was ready: {status}");
            }
            if agent.get(&url).call().is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Fails if the process has exited, e.g. after a crash under load or a
    /// Ctrl+C in the terminal, which stops the node too.
    pub fn ensure_running(&mut self) -> Result<()> {
        match self.child.try_wait()? {
            Some(status) => bail!("exited: {status}"),
            None => Ok(()),
        }
    }

    /// SIGTERM, so the node saves its state and checkpoints the WAL. SIGKILL
    /// after `timeout`, which is an error, since the database may be off.
    pub fn stop(&mut self, timeout: Duration) -> Result<()> {
        if self.child.try_wait()?.is_some() {
            return Ok(());
        }
        kill_process(Pid::from_child(&self.child), Signal::TERM)?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.child.try_wait()?.is_some() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.child.kill()?;
        self.child.wait()?;
        bail!("did not stop within {timeout:?}, killed it")
    }

    /// This node's copy of the database.
    pub fn db_path(&self) -> &Path {
        &self.db
    }

    /// Base URL of the HTTP RPC server.
    pub fn rpc_base_url(&self) -> String {
        format!("http://{}", self.addresses.rpc)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir.0
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.stop(STOP_TIMEOUT);
    }
}

/// Removed on drop.
struct DataDir(PathBuf);

impl DataDir {
    fn create(path: PathBuf) -> Result<Self> {
        // Left over from an interrupted run.
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for DataDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Start `binary` on a fresh copy of `db` with a cold page cache, and wait
/// until it is ready.
pub fn start(binary: &Binary, db: &Database<'_>, log: &Path) -> Result<Node> {
    start_with(binary, db, log, SyncMode::Off)
}

/// Like `start`, but the node syncs new blocks from the public feeder
/// gateway of its network.
pub fn start_syncing(binary: &Binary, db: &Database<'_>, log: &Path) -> Result<Node> {
    start_with(binary, db, log, SyncMode::On)
}

fn start_with(binary: &Binary, db: &Database<'_>, log: &Path, sync: SyncMode) -> Result<Node> {
    drop_page_cache();
    let data_dir = db
        .path
        .with_file_name(format!("node-{}", sanitize_label(&binary.label)));
    let addresses = Addresses {
        monitor: MONITOR_ADDRESS.parse()?,
        rpc: RPC_ADDRESS.parse()?,
    };
    let mut node = Node::spawn(&binary.path, db, data_dir, addresses, log, sync)
        .with_context(|| format!("starting {}", binary.label))?;
    node.wait_until_ready()
        .with_context(|| format!("{}, see {}", binary.label, log.display()))?;
    Ok(node)
}

/// The copies share blocks on disk, so without this a node could read what
/// the previous one cached. Needs root, which `sudo -n` gives on the VM.
fn drop_page_cache() {
    let dropped = Command::new("sudo")
        .args([
            "-n",
            "sh",
            "-c",
            "sync && echo 3 > /proc/sys/vm/drop_caches",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !dropped {
        eprintln!("warning: could not drop the page cache");
    }
}
