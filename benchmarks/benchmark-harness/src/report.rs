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

mod db_size;

const GIB: f64 = (1u64 << 30) as f64;

/// Write `report.md` into the run directory.
pub fn write(metadata: &RunMetadata, run_dir: &Path) -> Result<()> {
    let path = run_dir.join("report.md");
    std::fs::write(&path, render(metadata)).with_context(|| format!("writing {}", path.display()))
}

/// Render the report as Markdown.
pub fn render(metadata: &RunMetadata) -> String {
    let mut out = String::new();
    // Writing to a String cannot fail.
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

    let binaries = m.binaries.iter().map(|binary| {
        [
            binary.label.clone(),
            binary.commit.as_deref().map_or("-".into(), code),
        ]
    });
    section(out, "Binaries", &table(["Label", "Commit"], binaries))?;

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
        ["Memory".into(), format!("{} MB", machine.memory_total_mb)],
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

    if !m.startup.is_empty() {
        let startup = m.startup.iter().map(|startup| {
            [
                startup.label.clone(),
                format!("{:.1} s", startup.ready_s),
                format!("{:.1} GiB", startup.db_size_bytes as f64 / GIB),
            ]
        });
        section(
            out,
            "Startup",
            &table(["Label", "Ready after", "DB size"], startup),
        )?;
    }

    let labels: Vec<&str> = m
        .binaries
        .iter()
        .map(|binary| binary.label.as_str())
        .collect();
    if let Some(db_size) = &m.db_size {
        section(out, "Database", &db_size::section(db_size, &labels))?;
    }
    if let Some(rpc) = &m.rpc {
        section(out, "RPC", &rpc_section(rpc, labels))?;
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

/// A metric with a comparison table of its own.
struct KeyMetric {
    title: &'static str,
    value: fn(&MethodResult) -> f64,
    format: fn(f64) -> String,
}

const KEY_METRICS: [KeyMetric; 3] = [
    KeyMetric {
        title: "Seq p50, lower is better",
        value: |result| result.sequential.p50_ms,
        format: ms,
    },
    KeyMetric {
        title: "Seq p99, lower is better",
        value: |result| result.sequential.p99_ms,
        format: ms,
    },
    KeyMetric {
        title: "Conc req/s, higher is better",
        value: |result| result.concurrent.requests_per_s,
        format: per_s,
    },
];

/// The key metrics compared across binaries, then all the numbers, collapsed.
fn rpc_section(rpc: &RpcResults, labels: Vec<&str>) -> String {
    let settings = &rpc.settings;
    let results = RpcTable::new(rpc, labels);
    let mut out = format!(
        "Each method ran {} s with 1 client (Seq), then {} s with {} clients (Conc). Requests \
         from blocks {}, seed {}, in `corpus/`. Changes are against the baseline. A method with \
         errors is invalid.\n",
        settings.seconds, settings.seconds, settings.clients, settings.blocks, settings.seed,
    );
    for metric in &KEY_METRICS {
        let _ = write!(
            out,
            "\n### {}\n\n{}\n",
            metric.title,
            results.compare(metric)
        );
    }
    let _ = write!(out, "\n### Errors\n\n{}\n", results.errors());
    let _ = write!(
        out,
        "\n<details><summary>All results</summary>\n\n{}\n\n</details>",
        results.all()
    );
    out
}

/// The RPC results by method and binary.
struct RpcTable<'a> {
    /// In the order the binaries ran, so the baseline comes first.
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
        self.by_binary(self.methods.iter().copied(), |method, label| {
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
        self.by_binary(failed.into_iter(), |method, label| {
            errors_cell(errors(method, label))
        })
    }

    fn all(&self) -> String {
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
        let header = [
            "Method",
            "Label",
            "Seq p50",
            "Seq p95",
            "Seq p99",
            "Conc req/s",
            "Conc p50",
            "Conc p95",
            "Conc p99",
            "Errors",
        ];
        table(header, rows)
    }

    /// A row per method, with a column per binary.
    fn by_binary(
        &self,
        methods: impl Iterator<Item = Method>,
        cell: impl Fn(Method, &'a str) -> String,
    ) -> String {
        let header = std::iter::once("Method".to_string()).chain(binary_labels(&self.labels));
        let rows = methods.map(|method| {
            let cells = self.labels.iter().map(|&label| cell(method, label));
            std::iter::once(method.to_string())
                .chain(cells)
                .collect::<Vec<_>>()
        });
        table(header, rows)
    }
}

/// The labels, the first marked as the baseline if there are others.
fn binary_labels(labels: &[&str]) -> Vec<String> {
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
fn with_change(value: f64, baseline: Option<f64>, format: fn(f64) -> String) -> String {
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
    use crate::metadata::{BinaryMetadata, Gcp, Machine, SCHEMA_VERSION};
    use crate::node::Startup;
    use crate::rpc::{BlockRange, Phase, Settings};

    fn metadata(gcp: Option<Gcp>) -> RunMetadata {
        RunMetadata {
            schema_version: SCHEMA_VERSION,
            started_at: datetime!(2026-12-04 14:48:20 UTC),
            finished_at: Some(datetime!(2026-12-04 14:48:23 UTC)),
            duration_s: Some(3.0),
            harness_commit: "abc".into(),
            context: BTreeMap::from([("run_url".into(), "https://example.com".into())]),
            binaries: vec![BinaryMetadata {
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
                memory_total_mb: 61440,
                gcp,
            },
            startup: vec![],
            rpc: None,
            db_size: None,
        }
    }

    #[test]
    fn renders_run_binaries_machine_and_context() {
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
        assert!(!report.contains("## Startup"));
    }

    #[test]
    fn renders_startup() {
        let mut metadata = metadata(None);
        metadata.startup = vec![Startup {
            label: "main".into(),
            ready_s: 42.25,
            db_size_bytes: 3 << 29,
        }];
        assert!(normalize(&render(&metadata)).contains("| main | 42.2 s | 1.5 GiB |"));
    }

    fn rpc(results: Vec<MethodResult>) -> RunMetadata {
        let mut metadata = metadata(None);
        metadata.binaries = ["v0.24.3", "main"]
            .into_iter()
            .filter(|&label| results.iter().any(|result| result.label == label))
            .map(|label| BinaryMetadata {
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
        assert!(report.contains("then 30 s with 8 clients (Conc). Requests from blocks 10..20"));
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
    fn renders_rpc_results_of_one_binary() {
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
