//! RPC load. Each method gets requests of its own, first from one client to
//! measure plain latency, then from several at once to measure throughput.
//! Every build gets the same requests, built from the database by the first
//! one.

mod corpus;
mod load;
mod method;

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result};
use clap::Args;
use corpus::Corpus;
pub use load::Phase;
pub use method::Method;
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;

use crate::node::{self, Database, Node, StarknetNetwork};
use crate::run::{sanitize_label, Binary};

/// The newest JSON-RPC version all supported releases serve.
const RPC_PATH: &str = "/rpc/v0_9";
/// How long each method runs before it's measured.
const WARMUP_SECONDS: u64 = 10;

#[derive(Args, Debug, Clone)]
pub struct RpcArgs {
    /// Seed for picking the requests. The same seed and blocks give the same
    /// requests.
    #[arg(long, default_value_t = 1)]
    pub rpc_seed: u64,

    /// Blocks to build the requests from, as `FROM..TO`, both included.
    /// Defaults to a fixed range for mainnet and sepolia-testnet.
    #[arg(long, value_name = "FROM..TO")]
    pub rpc_blocks: Option<BlockRange>,

    /// How long each method is measured, once with one client and once with
    /// one client per logical CPU.
    #[arg(long, value_name = "SECONDS", default_value_t = 30)]
    pub rpc_seconds: u64,
}

impl RpcArgs {
    pub fn resolve(&self, starknet_network: StarknetNetwork) -> Result<Settings> {
        let blocks = self
            .rpc_blocks
            .or_else(|| default_blocks(starknet_network))
            .context("--rpc-blocks is required for this network")?;
        Ok(Settings {
            seed: self.rpc_seed,
            blocks,
            seconds: self.rpc_seconds,
            clients: std::thread::available_parallelism()?.get(),
        })
    }
}

/// `RpcArgs` with the defaults filled in, recorded in the metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub seed: u64,
    pub blocks: BlockRange,
    pub seconds: u64,
    /// Clients in the concurrent phase.
    pub clients: usize,
}

/// The RPC results of a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResults {
    pub settings: Settings,
    pub results: Vec<MethodResult>,
}

/// One method measured on one build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MethodResult {
    pub method: Method,
    pub label: String,
    pub sequential: Phase,
    pub concurrent: Phase,
}

impl MethodResult {
    /// Errors of both phases.
    pub fn errors(&self) -> usize {
        self.sequential.errors + self.concurrent.errors
    }
}

/// Blocks `from..=to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockRange {
    pub from: u64,
    pub to: u64,
}

impl FromStr for BlockRange {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        let (from, to) = value
            .split_once("..")
            .ok_or("expected FROM..TO, e.g. 1000..2000")?;
        let parse = |n: &str| n.parse::<u64>().map_err(|e| format!("{n}: {e}"));
        let range = Self {
            from: parse(from)?,
            to: parse(to)?,
        };
        // Requests that execute run on the state before the block, and block
        // 0 has none.
        if range.from == 0 || range.from > range.to {
            return Err("expected 0 < FROM <= TO".into());
        }
        Ok(range)
    }
}

impl fmt::Display for BlockRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}..{}", self.from, self.to)
    }
}

/// Measures the RPC load, one build after another.
pub struct RpcLoad<'a> {
    db: &'a Database<'a>,
    settings: &'a Settings,
    run_dir: &'a Path,
    runtime: Runtime,
    /// The requests, built by the first build. They go to `corpus/` in the
    /// run directory.
    corpus: Option<Corpus>,
    results: Vec<MethodResult>,
}

impl<'a> RpcLoad<'a> {
    pub fn new(db: &'a Database<'a>, settings: &'a Settings, run_dir: &'a Path) -> Result<Self> {
        Ok(Self {
            db,
            settings,
            run_dir,
            runtime: Runtime::new()?,
            corpus: None,
            results: Vec::new(),
        })
    }

    /// Measure every method on `binary`, adding to the results as it goes.
    /// Returns the stopped node, so its copy of the database can be reused.
    pub fn measure(&mut self, binary: &Binary) -> Result<Node> {
        let settings = self.settings;
        let label = &binary.label;
        let log = self
            .run_dir
            .join(format!("{}-rpc.log", sanitize_label(label)));
        eprintln!("Starting {label} for the RPC load");
        let mut node = node::start(binary, self.db, &log)?;
        let base_url = node.rpc_base_url();

        let corpus = match self.corpus {
            Some(ref corpus) => {
                eprintln!("Checking the requests on {label}");
                corpus::check(&base_url, corpus)?;
                corpus
            }
            None => {
                let generated = corpus::generate(&base_url, settings.seed, settings.blocks)?;
                corpus::write(&generated, &self.run_dir.join("corpus"))?;
                self.corpus.insert(generated)
            }
        };

        for (&method, bodies) in corpus {
            eprintln!("Measuring {method} on {label}");
            let mut measure = |clients, seconds| -> Result<Phase> {
                let phase =
                    load::measure(&self.runtime, &base_url, bodies.clone(), clients, seconds);
                // A crash shows up as errors, and every method after it would
                // fail too.
                node.ensure_running()
                    .with_context(|| format!("see {}", log.display()))?;
                phase.with_context(|| format!("{method} on {label}"))
            };
            measure(1, WARMUP_SECONDS)?;
            self.results.push(MethodResult {
                method,
                label: label.clone(),
                sequential: measure(1, settings.seconds)?,
                concurrent: measure(settings.clients, settings.seconds)?,
            });
        }
        node.stop(node::STOP_TIMEOUT)?;
        Ok(node)
    }

    pub fn into_results(self) -> Vec<MethodResult> {
        self.results
    }
}

/// Some 100 000 blocks from late 2026, held by every snapshot since.
fn default_blocks(starknet_network: StarknetNetwork) -> Option<BlockRange> {
    match starknet_network {
        StarknetNetwork::Mainnet => Some(BlockRange {
            from: 18_900_000,
            to: 18_999_999,
        }),
        StarknetNetwork::SepoliaTestnet => Some(BlockRange {
            from: 19_000_000,
            to: 19_099_999,
        }),
        StarknetNetwork::SepoliaIntegration => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_block_ranges() {
        assert_eq!(
            "10..20".parse::<BlockRange>().unwrap(),
            BlockRange { from: 10, to: 20 }
        );
        assert!("0..20".parse::<BlockRange>().is_err());
        assert!("20..10".parse::<BlockRange>().is_err());
        assert!("10-20".parse::<BlockRange>().is_err());
    }
}
