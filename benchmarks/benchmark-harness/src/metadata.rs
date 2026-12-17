use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::compile::CompileResults;
use crate::disk_usage::DiskUsageResults;
use crate::rpc::RpcResults;
use crate::run::Binary;
use crate::sync::SyncResults;

/// Version of the `metadata.json` format.
pub const SCHEMA_VERSION: u32 = 1;

/// Commit of the harness itself, set by `build.rs`.
pub const HARNESS_COMMIT: &str = env!("BENCHMARK_HARNESS_COMMIT");

/// GCP metadata server. The IP, unlike `metadata.google.internal`, works
/// whatever DNS the VM uses. See
/// https://cloud.google.com/compute/docs/metadata/querying-metadata.
const GCP_METADATA_URL: &str = "http://169.254.169.254/computeMetadata/v1/instance";

/// How long to wait for the GCP metadata server before deciding we are not
/// on GCP.
const GCP_METADATA_TIMEOUT: Duration = Duration::from_secs(1);

/// Everything `metadata.json` holds about one run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMetadata {
    pub schema_version: u32,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub finished_at: Option<OffsetDateTime>,
    pub duration_s: Option<f64>,
    pub harness_commit: String,
    /// Free-form `--context KEY=VALUE` pairs, e.g. `profile` or `run_url`.
    pub context: BTreeMap<String, String>,
    pub builds: Vec<Build>,
    pub machine: Machine,
    pub compile: Option<CompileResults>,
    pub rpc: Option<RpcResults>,
    pub disk_usage: Option<DiskUsageResults>,
    pub sync: Option<SyncResults>,
}

/// One measured Pathfinder build.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Build {
    pub label: String,
    /// Full commit SHA, from `--context <label>.commit=...`.
    pub commit: Option<String>,
}

/// The machine the run happened on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Machine {
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub arch: String,
    pub cpu_model: Option<String>,
    pub cpu_logical_count: usize,
    pub cpu_physical_count: Option<usize>,
    pub memory_total_mib: u64,
    /// `None` when not running on GCP.
    pub gcp: Option<Gcp>,
}

/// What the GCP metadata server says about the VM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Gcp {
    pub machine_type: String,
    pub zone: String,
    /// The actual CPU family, which can differ between VMs of the same
    /// machine type.
    pub cpu_platform: String,
}

impl RunMetadata {
    /// Collect the metadata at the start of a run.
    pub fn collect(binaries: &[Binary], context: BTreeMap<String, String>) -> Result<Self> {
        let started_at = OffsetDateTime::now_utc();
        let builds = binaries
            .iter()
            .map(|binary| Build::new(&binary.label, &context))
            .collect();

        Ok(Self {
            schema_version: SCHEMA_VERSION,
            started_at,
            finished_at: None,
            duration_s: None,
            harness_commit: HARNESS_COMMIT.to_string(),
            context,
            builds,
            machine: Machine::collect()?,
            compile: None,
            rpc: None,
            disk_usage: None,
            sync: None,
        })
    }

    pub fn finish(&mut self) {
        let now = OffsetDateTime::now_utc();
        self.duration_s = Some((now - self.started_at).as_seconds_f64());
        self.finished_at = Some(now);
    }

    /// Write `metadata.json` into the run directory.
    pub fn write(&self, run_dir: &Path) -> Result<()> {
        let path = run_dir.join("metadata.json");
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, json + "\n").with_context(|| format!("writing {}", path.display()))
    }
}

impl Build {
    fn new(label: &str, context: &BTreeMap<String, String>) -> Self {
        Self {
            label: label.to_string(),
            commit: context.get(&format!("{label}.commit")).cloned(),
        }
    }
}

impl Machine {
    fn collect() -> Result<Self> {
        use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

        let sys = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::nothing())
                .with_memory(MemoryRefreshKind::nothing().with_ram()),
        )
        .context("reading system information")?;

        Ok(Self {
            os: System::long_os_version().ok(),
            kernel: System::kernel_version().ok(),
            arch: std::env::consts::ARCH.to_string(),
            cpu_model: sys
                .cpus()
                .first()
                .map(|cpu| cpu.brand().trim().to_string())
                .filter(|brand| !brand.is_empty()),
            cpu_logical_count: sys.cpus().len(),
            cpu_physical_count: System::physical_core_count().ok(),
            memory_total_mib: sys.total_memory() / (1024 * 1024),
            gcp: Gcp::collect(),
        })
    }
}

impl Gcp {
    /// Ask the metadata server. Returns `None` when it does not answer,
    /// which means we are not on GCP.
    fn collect() -> Option<Self> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(GCP_METADATA_TIMEOUT))
            .build()
            .into();
        let get = |key: &str| -> Option<String> {
            agent
                .get(format!("{GCP_METADATA_URL}/{key}"))
                .header("Metadata-Flavor", "Google")
                .call()
                .ok()?
                .body_mut()
                .read_to_string()
                .ok()
        };

        Some(Self {
            // Comes back as `projects/<number>/machineTypes/<type>`.
            machine_type: last_segment(&get("machine-type")?),
            // Comes back as `projects/<number>/zones/<zone>`.
            zone: last_segment(&get("zone")?),
            cpu_platform: get("cpu-platform")?,
        })
    }
}

/// `projects/123/zones/europe-west4-a` -> `europe-west4-a`.
fn last_segment(value: &str) -> String {
    let value = value.trim();
    value
        .rsplit_once('/')
        .map_or(value, |(_, last)| last)
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn last_segment_strips_gcp_prefix() {
        assert_eq!(
            last_segment("projects/123/machineTypes/c4-standard-16\n"),
            "c4-standard-16"
        );
        assert_eq!(last_segment("europe-west4-a"), "europe-west4-a");
    }

    #[test]
    fn collects_build_commit() {
        let dir = tempfile::tempdir().unwrap();

        let context = BTreeMap::from([("old.commit".to_string(), "abc123".to_string())]);
        let mut meta = RunMetadata::collect(
            &[Binary {
                label: "old".into(),
                path: PathBuf::from("/bin/pathfinder"),
            }],
            context,
        )
        .unwrap();
        meta.finish();
        meta.write(dir.path()).unwrap();

        let build = &meta.builds[0];
        assert_eq!(build.commit.as_deref(), Some("abc123"));

        let written: RunMetadata = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("metadata.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written.schema_version, SCHEMA_VERSION);
        assert!(written.duration_s.is_some());
    }
}
