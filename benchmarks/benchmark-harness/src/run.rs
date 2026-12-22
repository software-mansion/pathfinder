use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use clap::Args;
use time::macros::format_description;
use time::OffsetDateTime;

use crate::compile::CompileResults;
use crate::metadata::RunMetadata;
use crate::node::{Database, StarknetNetwork};
use crate::rpc::{RpcArgs, RpcLoad, RpcResults};
use crate::snapshot::{self, SnapshotRun};
use crate::{compile, report};

#[derive(Args, Debug, Clone)]
pub struct RunArgs {
    /// A binary to measure, as `LABEL=PATH`, e.g.
    /// `my-feature=./target/release/pathfinder`. Repeat the flag for each
    /// binary.
    #[arg(
        long = "binary",
        value_name = "LABEL=PATH",
        required = true,
        value_parser = parse_binary
    )]
    pub binaries: Vec<Binary>,

    /// Directory to create the run directory in. Defaults to `benchmarks/runs`,
    /// next to the harness crate, wherever the command is run from.
    #[arg(long, value_name = "DIR")]
    pub output_dir: Option<PathBuf>,

    /// Extra information to record in the metadata, as `KEY=VALUE`, e.g.
    /// `run_url=https://...`. Repeat the flag for each pair. The key
    /// `<label>.commit` fills in the commit of the binary with that label.
    #[arg(long = "context", value_name = "KEY=VALUE", value_parser = parse_context)]
    pub context: Vec<(String, String)>,

    /// Database to start each binary on, e.g. an unpacked snapshot. Every
    /// binary gets its own copy, so this file is never modified.
    #[arg(long, value_name = "PATH")]
    pub db: Option<PathBuf>,

    /// Starknet network of the `--db` database.
    #[arg(long, value_enum, default_value = "mainnet")]
    pub starknet_network: StarknetNetwork,

    /// Ethereum endpoint for the nodes. Defaults to a public one, except for
    /// `sepolia-integration`. Not recorded, since it may hold an API key.
    #[arg(long, value_name = "URL")]
    pub ethereum_url: Option<String>,

    /// Scenarios to run, comma separated.
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        default_value = "sync,rpc,table-sizes,table-growth,compile"
    )]
    pub scenarios: Vec<Scenario>,

    #[command(flatten)]
    pub rpc: RpcArgs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Scenario {
    /// How fast each build syncs new blocks from the public feeder gateway.
    Sync,
    /// Latency and throughput of RPC methods.
    Rpc,
    /// Size of each table and index once a build has opened the database,
    /// migrations included.
    TableSizes,
    /// How much each table and index grows per new block. Measured while
    /// syncing, so it needs `sync`.
    TableGrowth,
    /// Sierra to CASM compilation of well-known mainnet classes. Needs no
    /// database.
    Compile,
}

/// A binary to measure, from `--binary LABEL=PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binary {
    /// Name of the binary, referring e.g. to a version or a branch.
    pub label: String,
    /// Path to the executable.
    pub path: PathBuf,
}

pub fn run(args: &RunArgs) -> Result<PathBuf> {
    let has_scenario = |scenario| args.scenarios.contains(&scenario);
    let snapshot_scenarios = snapshot::Scenarios::new(&args.scenarios)?;
    let binaries = resolve_binaries(&args.binaries)?;
    let context = resolve_context(&args.context)?;
    // Checked before anything is created.
    let db = args
        .db
        .as_deref()
        .map(|db| resolve_db(db, args))
        .transpose()?;
    let rpc = (db.is_some() && has_scenario(Scenario::Rpc))
        .then(|| args.rpc.resolve(args.starknet_network))
        .transpose()?;
    let output_dir = args.output_dir.clone().unwrap_or_else(default_output_dir);
    let mut metadata = RunMetadata::collect(&binaries, context)?;
    let run_dir = create_run_dir(&output_dir, &run_name(&binaries, metadata.started_at))?;

    // A failed scenario doesn't stop the others, and the results so far are
    // still written.
    let mut errors = Vec::new();
    if let Some(db) = &db {
        let mut rpc_load = rpc
            .as_ref()
            .map(|settings| RpcLoad::new(db, settings, &run_dir))
            .transpose()?;
        let mut snapshot_run = snapshot_scenarios
            .any()
            .then(|| SnapshotRun::new(db, snapshot_scenarios, &run_dir))
            .transpose()?;
        let mut rpc_failed = false;
        // All scenarios of a build run on one copy of the database, as a
        // migration can take hours. The copy is removed before the next build.
        for binary in &binaries {
            let label = &binary.label;
            let mut node = None;
            // The other builds are compared with the first, so after a failure
            // the rest is skipped.
            if let Some(rpc_load) = rpc_load.as_mut().filter(|_| !rpc_failed) {
                match rpc_load.measure(binary) {
                    Ok(stopped) => node = Some(stopped),
                    Err(error) => {
                        rpc_failed = true;
                        errors.push(error.context(format!("RPC load: {label}")));
                    }
                }
            }
            if let Some(snapshot_run) = &mut snapshot_run {
                if let Err(error) = snapshot_run.measure(binary, node) {
                    errors.push(error.context(format!("disk usage and sync: {label}")));
                }
            }
        }
        let rpc_results = rpc_load.map(RpcLoad::into_results);
        metadata.rpc = rpc
            .zip(rpc_results)
            .map(|(settings, results)| RpcResults { settings, results });
        if let Some(results) = snapshot_run.map(SnapshotRun::into_results) {
            metadata.disk_usage = results.disk_usage;
            metadata.sync = results.sync;
        }
    }

    if has_scenario(Scenario::Compile) {
        let mut classes = Vec::new();
        if let Err(error) = compile::run(&binaries, &mut classes) {
            errors.push(error.context("compilation"));
        }
        metadata.compile = Some(CompileResults { classes });
    }

    metadata.finish();
    metadata.write(&run_dir)?;
    report::write(&metadata, &run_dir)?;
    if !errors.is_empty() {
        let errors: Vec<String> = errors.iter().map(|error| format!("{error:#}")).collect();
        bail!(
            "{}\npartial results in {}",
            errors.join("\n"),
            run_dir.display()
        );
    }

    Ok(run_dir)
}

/// The database and the Ethereum endpoint to start the nodes with.
fn resolve_db<'a>(path: &'a Path, args: &'a RunArgs) -> Result<Database<'a>> {
    ensure!(path.is_file(), "database {} not found", path.display());
    let ethereum_url = args
        .ethereum_url
        .as_deref()
        .or(args.starknet_network.default_ethereum_url())
        .context("--ethereum-url is required for this network")?;
    Ok(Database {
        path,
        starknet_network: args.starknet_network,
        ethereum_url,
    })
}

/// Parse `--binary LABEL=PATH`, e.g. `v0.24.3=./target/release/pathfinder`.
fn parse_binary(value: &str) -> Result<Binary, String> {
    match value.split_once('=') {
        Some((label, path)) if !label.is_empty() && !path.is_empty() => Ok(Binary {
            label: label.to_string(),
            path: PathBuf::from(path),
        }),
        _ => Err("expected LABEL=PATH, e.g. v0.24.3=./pathfinder".into()),
    }
}

/// Parse `--context KEY=VALUE`, e.g. `run_url=https://...`.
fn parse_context(value: &str) -> Result<(String, String), String> {
    match value.split_once('=') {
        Some((key, value)) if !key.is_empty() => Ok((key.to_string(), value.to_string())),
        _ => Err("expected KEY=VALUE, e.g. run_url=https://...".into()),
    }
}

/// Turn the `--context` pairs into a map, rejecting keys given twice.
fn resolve_context(pairs: &[(String, String)]) -> Result<BTreeMap<String, String>> {
    let mut context = BTreeMap::new();
    for (key, value) in pairs {
        ensure!(
            context.insert(key.clone(), value.clone()).is_none(),
            "context key {key} given twice"
        );
    }
    Ok(context)
}

/// Check that the labels are unique and the files exist, and make the paths
/// absolute.
fn resolve_binaries(binaries: &[Binary]) -> Result<Vec<Binary>> {
    let mut seen = HashSet::new();
    binaries
        .iter()
        .map(|binary| {
            let label = &binary.label;
            ensure!(
                seen.insert(sanitize_label(label)),
                "binary label {label} given twice"
            );

            let path = absolute_path(&binary.path);
            ensure!(path.is_file(), "{label}: {} not found", path.display());

            Ok(Binary {
                label: label.clone(),
                path,
            })
        })
        .collect()
}

fn absolute_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Name of the run directory: the start time, then the binary labels, e.g.
/// `2026-12-04_14-48-20_v0.24.3_vs_main`. The date comes first so that
/// runs sort by time, and there are no `:` so the name works with `scp`.
fn run_name(binaries: &[Binary], now: OffsetDateTime) -> String {
    let date_time = now
        .format(format_description!(
            "[year]-[month]-[day]_[hour]-[minute]-[second]"
        ))
        .expect("the format has only date and time components");
    let labels = binaries
        .iter()
        .map(|binary| sanitize_label(&binary.label))
        .collect::<Vec<_>>()
        .join("_vs_");

    format!("{date_time}_{labels}")
}

/// Replace characters unsafe in a directory name, e.g. `/`, with `-`.
pub(crate) fn sanitize_label(label: &str) -> String {
    label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// `benchmarks/runs`, one level above the harness crate. The path is fixed at
/// build time, so a binary copied to another machine should get
/// `--output-dir` instead.
fn default_output_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../runs")
}

/// Create `<output_dir>/<run_name>`, failing if it exists.
fn create_run_dir(output_dir: &Path, run_name: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(output_dir)
        .with_context(|| format!("creating {}", output_dir.display()))?;
    let run_dir = absolute_path(output_dir).join(run_name);
    std::fs::create_dir(&run_dir)
        .with_context(|| format!("creating run directory {}", run_dir.display()))?;
    Ok(run_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_context_splits_on_first_equals() {
        assert_eq!(
            parse_context("run_url=https://x/?a=b").unwrap(),
            ("run_url".to_string(), "https://x/?a=b".to_string())
        );
        assert_eq!(
            parse_context("note=").unwrap(),
            ("note".into(), String::new())
        );
        assert!(parse_context("=value").is_err());
        assert!(parse_context("no-equals").is_err());
    }

    #[test]
    fn run_name_puts_date_first_and_sanitizes_labels() {
        let binaries = [
            Binary {
                label: "v0.24.3".into(),
                path: PathBuf::new(),
            },
            Binary {
                label: "feature/foo bar".into(),
                path: PathBuf::new(),
            },
        ];
        let now = time::macros::datetime!(2026-12-04 14:48:20.431 UTC);
        assert_eq!(
            run_name(&binaries, now),
            "2026-12-04_14-48-20_v0.24.3_vs_feature-foo-bar"
        );
    }

    #[test]
    fn create_run_dir_refuses_to_overwrite() {
        let output_dir = tempfile::tempdir().unwrap();
        let output_dir = output_dir.path();
        let run_dir = create_run_dir(output_dir, "run").unwrap();
        assert!(run_dir.is_dir());
        assert!(create_run_dir(output_dir, "run").is_err());
    }
}
