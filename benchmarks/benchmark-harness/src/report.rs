//! `report.md`: a human-readable summary of a run, rendered from its
//! metadata.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};
use tabled::builder::Builder;
use tabled::settings::Style;
use time::format_description::well_known::Rfc3339;

use crate::metadata::RunMetadata;
use crate::rpc::{Method, MethodResult, RpcResults};

mod compile;
mod disk_usage;
mod sync;

const KEY_METRICS: [KeyMetric; 3] = [
    KeyMetric {
        title: "Latency p50",
        concurrent: false,
        value: |result| result.sequential.p50_ms,
        format: ms,
    },
    KeyMetric {
        title: "Latency p99",
        concurrent: false,
        value: |result| result.sequential.p99_ms,
        format: ms,
    },
    KeyMetric {
        title: "Requests per second",
        concurrent: true,
        value: |result| result.concurrent.requests_per_s,
        format: per_s,
    },
];

/// A metric with a comparison table of its own.
struct KeyMetric {
    title: &'static str,
    /// Measured with all clients, not just one.
    concurrent: bool,
    value: fn(&MethodResult) -> f64,
    format: fn(f64) -> String,
}

/// The RPC results by method and build.
struct RpcTable<'a> {
    /// In the order the builds ran, so the baseline comes first.
    labels: Vec<&'a str>,
    methods: BTreeSet<Method>,
    results: BTreeMap<(Method, &'a str), &'a MethodResult>,
}

impl<'a> RpcTable<'a> {
    fn new(rpc: &'a RpcResults, labels: Vec<&'a str>) -> Self {
        Self {
            labels,
            methods: rpc.results.iter().map(|result| result.method).collect(),
            results: rpc
                .results
                .iter()
                .map(|result| ((result.method, result.label.as_str()), result))
                .collect(),
        }
    }

    fn get(&self, method: Method, label: &'a str) -> Option<&'a MethodResult> {
        self.results.get(&(method, label)).copied()
    }

    fn compare(&self, metric: &KeyMetric) -> String {
        let value = |method, label| self.get(method, label).map(metric.value);
        self.by_build(self.methods.iter().copied(), |method, label| {
            let baseline = self.labels[0];
            let baseline = (label != baseline)
                .then(|| value(method, baseline))
                .flatten();
            value(method, label).map_or("-".into(), |value| {
                with_change(value, baseline, metric.format)
            })
        })
    }

    /// The methods with errors, or a note that there are none.
    fn errors(&self) -> String {
        let errors = |method, label| self.get(method, label).map_or(0, MethodResult::errors);
        let failed: Vec<_> = self
            .methods
            .iter()
            .copied()
            .filter(|&method| self.labels.iter().any(|&label| errors(method, label) > 0))
            .collect();
        if failed.is_empty() {
            return "No errors.".into();
        }
        self.by_build(failed.into_iter(), |method, label| {
            errors_cell(errors(method, label))
        })
    }

    fn all(&self, concurrent_clients: usize) -> String {
        let rows = self.methods.iter().flat_map(|&method| {
            self.labels.iter().filter_map(move |&label| {
                let result = self.get(method, label)?;
                let (seq, conc) = (&result.sequential, &result.concurrent);
                Some([
                    method.to_string(),
                    label.to_string(),
                    ms(seq.p50_ms),
                    ms(seq.p95_ms),
                    ms(seq.p99_ms),
                    per_s(conc.requests_per_s),
                    ms(conc.p50_ms),
                    ms(conc.p95_ms),
                    ms(conc.p99_ms),
                    errors_cell(result.errors()),
                ])
            })
        });
        let (one, all) = (clients(1), clients(concurrent_clients));
        let header = [
            "Method".into(),
            "Label".into(),
            format!("p50, {one}"),
            format!("p95, {one}"),
            format!("p99, {one}"),
            format!("req/s, {all}"),
            format!("p50, {all}"),
            format!("p95, {all}"),
            format!("p99, {all}"),
            "Errors".into(),
        ];
        table(header, rows)
    }

    /// A row per method, with a column per build.
    fn by_build(
        &self,
        methods: impl Iterator<Item = Method>,
        cell: impl Fn(Method, &'a str) -> String,
    ) -> String {
        let header = std::iter::once("Method".to_string()).chain(build_labels(&self.labels));
        let rows = methods.map(|method| {
            let cells = self.labels.iter().map(|&label| cell(method, label));
            std::iter::once(method.to_string())
                .chain(cells)
                .collect::<Vec<_>>()
        });
        table(header, rows)
    }
}

/// Write `report.md` into the run directory.
pub fn write(metadata: &RunMetadata, run_dir: &Path) -> Result<()> {
    let path = run_dir.join("report.md");
    std::fs::write(&path, render(metadata)).with_context(|| format!("writing {}", path.display()))
}

pub fn render(metadata: &RunMetadata) -> String {
    let mut out = String::new();
    let _ = write_report(&mut out, metadata);
    out
}

fn write_report(out: &mut String, m: &RunMetadata) -> std::fmt::Result {
    writeln!(out, "# Benchmark run")?;

    let mut run = vec![["Started".to_string(), format_time(m.started_at)]];
    if let Some(finished_at) = m.finished_at {
        run.push(["Finished".into(), format_time(finished_at)]);
    }
    if let Some(duration_s) = m.duration_s {
        run.push(["Duration".into(), format!("{duration_s:.1} s")]);
    }
    run.push(["Harness commit".into(), code(&m.harness_commit)]);
    run.push(["Metadata schema".into(), m.schema_version.to_string()]);
    section(out, "Run", &table(["Field", "Value"], run))?;

    let builds = m.builds.iter().map(|build| {
        [
            build.label.clone(),
            build.commit.as_deref().map_or("-".into(), code),
        ]
    });
    section(out, "Builds", &table(["Label", "Commit"], builds))?;

    let machine = &m.machine;
    let mut rows = vec![
        ["OS".to_string(), or_unknown(machine.os.as_deref())],
        ["Kernel".into(), or_unknown(machine.kernel.as_deref())],
        ["Architecture".into(), machine.arch.clone()],
        ["CPU".into(), or_unknown(machine.cpu_model.as_deref())],
        [
            "CPU cores".into(),
            format!(
                "{} logical, {} physical",
                machine.cpu_logical_count,
                machine
                    .cpu_physical_count
                    .map_or("unknown".into(), |count| count.to_string()),
            ),
        ],
        ["Memory".into(), format!("{} MiB", machine.memory_total_mib)],
    ];
    match &machine.gcp {
        Some(gcp) => rows.extend([
            ["GCP machine type".into(), gcp.machine_type.clone()],
            ["GCP zone".into(), gcp.zone.clone()],
            ["GCP CPU platform".into(), gcp.cpu_platform.clone()],
        ]),
        None => rows.push(["GCP".into(), "not on GCP".into()]),
    }
    section(out, "Machine", &table(["Field", "Value"], rows))?;

    if !m.context.is_empty() {
        let context = m
            .context
            .iter()
            .map(|(key, value)| [key.clone(), value.clone()]);
        section(out, "Context", &table(["Key", "Value"], context))?;
    }

    let labels: Vec<&str> = m.builds.iter().map(|build| build.label.as_str()).collect();
    if let Some(sync) = &m.sync {
        section(out, "Sync", &sync::section(sync, &labels))?;
    }
    if let Some(rpc) = &m.rpc {
        section(out, "RPC", &rpc_section(rpc, labels.clone()))?;
    }
    if let Some(disk_usage) = &m.disk_usage {
        section(out, "Disk usage", &disk_usage::section(disk_usage))?;
    }
    if let Some(compile) = &m.compile {
        section(out, "Compilation", &compile::section(compile, &labels))?;
    }
    Ok(())
}

fn ms(value: f64) -> String {
    format!("{value:.2} ms")
}

/// Any error makes the timings incomparable, so it can't be missed.
fn errors_cell(count: usize) -> String {
    match count {
        0 => "0".into(),
        _ => format!("{count}, invalid"),
    }
}

fn per_s(value: f64) -> String {
    format!("{value:.0}")
}

/// "1 client" or "8 clients".
fn clients(count: usize) -> String {
    match count {
        1 => "1 client".into(),
        _ => format!("{count} clients"),
    }
}

/// The key metrics compared across builds, then all the numbers, collapsed.
fn rpc_section(rpc: &RpcResults, labels: Vec<&str>) -> String {
    let settings = &rpc.settings;
    let results = RpcTable::new(rpc, labels);
    let mut out = format!(
        "Each method ran {} s with 1 client, which gives its latency, then {} s with {} at once, \
         which gives its throughput. Requests from blocks {}, seed {}, in `corpus/`. Changes are \
         against the baseline. A method with errors is invalid.\n",
        settings.seconds,
        settings.seconds,
        clients(settings.clients),
        settings.blocks,
        settings.seed,
    );
    for metric in &KEY_METRICS {
        let count = if metric.concurrent {
            settings.clients
        } else {
            1
        };
        let _ = write!(
            out,
            "\n### {}, {}\n\n{}\n",
            metric.title,
            clients(count),
            results.compare(metric)
        );
    }
    let _ = write!(out, "\n### Errors\n\n{}\n", results.errors());
    let _ = write!(
        out,
        "\n<details><summary>All results</summary>\n\n{}\n\n</details>",
        results.all(settings.clients)
    );
    out
}

/// The labels, the first marked as the baseline if there are others.
fn build_labels(labels: &[&str]) -> Vec<String> {
    labels
        .iter()
        .enumerate()
        .map(|(i, label)| match i {
            0 if labels.len() > 1 => format!("{label} (baseline)"),
            _ => label.to_string(),
        })
        .collect()
}

/// `value`, and how it changed from `baseline` if there is one.
fn with_change(value: f64, baseline: Option<f64>, format: impl Fn(f64) -> String) -> String {
    match baseline {
        Some(baseline) if baseline > 0.0 => {
            let change = ((value / baseline - 1.0) * 100.0).round() as i64;
            format!("{} ({change:+}%)", format(value))
        }
        _ => format(value),
    }
}

fn section(out: &mut String, title: &str, body: &str) -> std::fmt::Result {
    writeln!(out, "\n## {title}\n\n{body}")
}

/// A Markdown table. Cells are escaped, so a `|` in a value does not break
/// the table.
fn table<R: IntoIterator<Item = String>>(
    header: impl IntoIterator<Item = impl AsRef<str>>,
    rows: impl IntoIterator<Item = R>,
) -> String {
    let mut builder = Builder::default();
    builder.push_record(header.into_iter().map(|cell| cell.as_ref().to_string()));
    for row in rows {
        builder.push_record(row.into_iter().map(|cell| escape(&cell)));
    }
    builder.build().with(Style::markdown()).to_string()
}

fn escape(cell: &str) -> String {
    cell.replace('|', "\\|").replace('\n', " ")
}

fn code(value: &str) -> String {
    format!("`{value}`")
}

fn format_time(time: time::OffsetDateTime) -> String {
    time.format(&Rfc3339)
        .unwrap_or_else(|_| "invalid time".to_string())
}

fn or_unknown(value: Option<&str>) -> String {
    value.unwrap_or("unknown").to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use time::macros::datetime;

    use super::*;
    use crate::metadata::{Build, Gcp, Machine, SCHEMA_VERSION};
    use crate::rpc::{BlockRange, Phase, Settings};

    fn metadata(gcp: Option<Gcp>) -> RunMetadata {
        RunMetadata {
            schema_version: SCHEMA_VERSION,
            started_at: datetime!(2026-12-04 14:48:20 UTC),
            finished_at: Some(datetime!(2026-12-04 14:48:23 UTC)),
            duration_s: Some(3.0),
            harness_commit: "abc".into(),
            context: BTreeMap::from([("run_url".into(), "https://example.com".into())]),
            builds: vec![Build {
                label: "main".into(),
                commit: Some("0123abcd".into()),
            }],
            machine: Machine {
                os: Some("Ubuntu 24.04".into()),
                kernel: Some("6.8.0".into()),
                arch: "x86_64".into(),
                cpu_model: Some("Xeon".into()),
                cpu_logical_count: 16,
                cpu_physical_count: Some(16),
                memory_total_mib: 61440,
                gcp,
            },
            compile: None,
            rpc: None,
            disk_usage: None,
            sync: None,
        }
    }

    #[test]
    fn renders_run_builds_machine_and_context() {
        let report = normalize(&render(&metadata(Some(Gcp {
            machine_type: "c4-standard-16".into(),
            zone: "europe-west4-a".into(),
            cpu_platform: "Intel Emerald Rapids".into(),
        }))));

        assert!(report.contains("| Started | 2026-12-04T14:48:20Z |"));
        assert!(report.contains("| Duration | 3.0 s |"));
        assert!(report.contains("| main | `0123abcd` |"));
        assert!(report.contains("| GCP machine type | c4-standard-16 |"));
        assert!(report.contains("| run_url | https://example.com |"));
    }

    fn rpc(results: Vec<MethodResult>) -> RunMetadata {
        let mut metadata = metadata(None);
        metadata.builds = ["v0.24.3", "main"]
            .into_iter()
            .filter(|&label| results.iter().any(|result| result.label == label))
            .map(|label| Build {
                label: label.into(),
                commit: None,
            })
            .collect();
        metadata.rpc = Some(RpcResults {
            settings: Settings {
                seed: 1,
                blocks: BlockRange { from: 10, to: 20 },
                seconds: 30,
                clients: 8,
            },
            results,
        });
        metadata
    }

    fn result(label: &str, p50_ms: f64, requests_per_s: f64, errors: usize) -> MethodResult {
        let phase = Phase {
            requests: 1000,
            errors,
            requests_per_s,
            p50_ms,
            p95_ms: 2.5,
            p99_ms: 9.0,
        };
        MethodResult {
            method: Method::Call,
            label: label.into(),
            sequential: phase.clone(),
            concurrent: phase,
        }
    }

    #[test]
    fn compares_rpc_results_with_the_baseline() {
        let report = normalize(&render(&rpc(vec![
            result("v0.24.3", 1.0, 800.0, 0),
            result("main", 1.234, 600.4, 3),
        ])));
        assert!(report.contains("then 30 s with 8 clients at once, which gives its throughput."));
        assert!(report.contains("### Latency p50, 1 client"));
        assert!(report.contains("### Requests per second, 8 clients"));
        assert!(
            report.contains("| p50, 1 client | p95, 1 client | p99, 1 client | req/s, 8 clients |")
        );
        assert!(report.contains("| Method | v0.24.3 (baseline) | main |"));
        assert!(report.contains("| starknet_call | 1.00 ms | 1.23 ms (+23%) |"));
        assert!(report.contains("| starknet_call | 0 | 6, invalid |"));
        assert!(report.contains(
            "| starknet_call | main | 1.23 ms | 2.50 ms | 9.00 ms | 600 | 1.23 ms | 2.50 ms | \
             9.00 ms | 6, invalid |"
        ));
    }

    #[test]
    fn shows_the_change_from_the_baseline() {
        assert_eq!(with_change(1.234, Some(1.0), ms), "1.23 ms (+23%)");
        assert_eq!(with_change(600.0, Some(800.0), per_s), "600 (-25%)");
        assert_eq!(with_change(1.0, Some(1.0), ms), "1.00 ms (+0%)");
        // Nothing to compare with.
        assert_eq!(with_change(1.0, Some(0.0), ms), "1.00 ms");
        assert_eq!(with_change(1.0, None, ms), "1.00 ms");
    }

    #[test]
    fn renders_rpc_results_of_one_build() {
        let report = normalize(&render(&rpc(vec![result("main", 1.0, 800.0, 0)])));
        assert!(report.contains("| Method | main |"));
        assert!(report.contains("| starknet_call | 1.00 ms |"));
        assert!(report.contains("No errors."));
    }

    #[test]
    fn says_when_not_on_gcp() {
        assert!(normalize(&render(&metadata(None))).contains("| GCP | not on GCP |"));
    }

    #[test]
    fn escapes_pipes_in_cells() {
        let mut metadata = metadata(None);
        metadata.context = BTreeMap::from([("note".into(), "a|b".into())]);
        assert!(normalize(&render(&metadata)).contains("| note | a\\|b |"));
    }

    /// Collapse the padding `tabled` adds, so assertions do not depend on
    /// column widths.
    fn normalize(report: &str) -> String {
        report
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n")
    }
}
