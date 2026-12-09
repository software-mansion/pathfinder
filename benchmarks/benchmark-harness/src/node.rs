//! Starts each binary on its own copy of the database, which also migrates it.

use std::fs::File;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rustix::process::{kill_process, Pid, Signal};
use serde::{Deserialize, Serialize};

use crate::run::{sanitize_label, Binary};

const MONITOR_ADDRESS: &str = "127.0.0.1:9090";
/// Pathfinder waits up to 10 s for its tasks, then saves state and closes
/// the database.
const STOP_TIMEOUT: Duration = Duration::from_secs(60);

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

/// How one binary started on its copy of the database.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Startup {
    pub label: String,
    /// From starting the process until `/ready` answers, migration included.
    pub ready_s: f64,
    /// Database file plus WAL, after the node shut down.
    pub db_size_bytes: u64,
}

/// Start `binary` on a copy of `db`, wait until it is ready, then stop it.
pub fn startup(
    binary: &Binary,
    db: &Path,
    starknet_network: StarknetNetwork,
    ethereum_url: &str,
    log_dir: &Path,
) -> Result<Startup> {
    let name = sanitize_label(&binary.label);
    drop_page_cache();
    let mut node = Node::start(
        &binary.path,
        db,
        db.with_file_name(format!("node-{name}")),
        starknet_network,
        ethereum_url,
        MONITOR_ADDRESS.parse()?,
        &log_dir.join(format!("{name}.log")),
    )
    .with_context(|| format!("starting {}", binary.label))?;
    let ready = node
        .wait_until_ready()
        .with_context(|| format!("{}, see {name}.log", binary.label))?;
    node.stop(STOP_TIMEOUT)?;

    Ok(Startup {
        label: binary.label.clone(),
        ready_s: ready.as_secs_f64(),
        db_size_bytes: node.db_size(),
    })
}

/// A running Pathfinder on its own copy of the database. Dropping it stops the
/// process and removes the copy, also on errors and panics.
pub struct Node {
    child: Child,
    started: Instant,
    monitor: SocketAddr,
    db: PathBuf,
    // Dropped after the process is stopped in `Drop for Node`.
    data_dir: DataDir,
}

impl Node {
    pub fn start(
        binary: &Path,
        db: &Path,
        data_dir: PathBuf,
        starknet_network: StarknetNetwork,
        ethereum_url: &str,
        monitor: SocketAddr,
        log: &Path,
    ) -> Result<Self> {
        // Otherwise a leftover node would answer `/ready` for this one.
        TcpListener::bind(monitor).with_context(|| format!("{monitor} is already in use"))?;

        let data_dir = DataDir::create(data_dir)?;
        // Reflinks on XFS, so it's instant and only changed pages take space.
        let db_copy = data_dir.0.join(starknet_network.db_file());
        std::fs::copy(db, &db_copy).context("copying the database")?;

        let log = File::create(log)?;
        let started = Instant::now();
        let child = Command::new(binary)
            .arg("--data-directory")
            .arg(&data_dir.0)
            .args(["--network", starknet_network.name()])
            .args(["--sync.enable", "false"])
            .args(["--monitor-address", &monitor.to_string()])
            .args(["--ethereum.url", ethereum_url])
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;

        Ok(Self {
            child,
            started,
            monitor,
            db: db_copy,
            data_dir,
        })
    }

    /// Time from the start until `/ready` answers. The monitor port only
    /// opens after the migration, right before the node becomes ready.
    pub fn wait_until_ready(&mut self) -> Result<Duration> {
        let url = format!("http://{}/ready", self.monitor);
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!("exited before it was ready: {status}");
            }
            if ureq::get(&url).call().is_ok() {
                return Ok(self.started.elapsed());
            }
            std::thread::sleep(Duration::from_millis(250));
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

    /// Database file plus WAL.
    pub fn db_size(&self) -> u64 {
        let size = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
        let mut wal = self.db.clone().into_os_string();
        wal.push("-wal");
        size(&self.db) + size(Path::new(&wal))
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
