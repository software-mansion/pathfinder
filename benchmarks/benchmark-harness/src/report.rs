//! `report.md`: a human-readable summary of a run, rendered from its
//! metadata.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};
use tabled::builder::Builder;
use tabled::settings::Style;
use time::format_description::well_known::Rfc3339;

use crate::metadata::RunMetadata;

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
            or_dash(binary.git_ref.as_deref()),
            binary.commit.as_deref().map_or("-".into(), code),
            code(&binary.path.display().to_string()),
        ]
    });
    section(
        out,
        "Binaries",
        &table(["Label", "Ref", "Commit", "Path"], binaries),
    )?;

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

    let scenarios = if m.scenarios.is_empty() {
        "No scenarios yet.".to_string()
    } else {
        m.scenarios
            .iter()
            .map(|scenario| format!("- {scenario}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    section(out, "Scenarios", &scenarios)
}

fn section(out: &mut String, title: &str, body: &str) -> std::fmt::Result {
    writeln!(out, "\n## {title}\n\n{body}")
}

/// A Markdown table. Cells are escaped, so a `|` in a value does not break
/// the table.
fn table<const N: usize>(header: [&str; N], rows: impl IntoIterator<Item = [String; N]>) -> String {
    let mut builder = Builder::default();
    builder.push_record(header);
    for row in rows {
        builder.push_record(row.iter().map(|cell| escape(cell)));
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

fn or_dash(value: Option<&str>) -> String {
    value.unwrap_or("-").to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use time::macros::datetime;

    use super::*;
    use crate::metadata::{BinaryMetadata, Gcp, Machine, SCHEMA_VERSION};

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
                path: PathBuf::from("/bin/pathfinder"),
                git_ref: Some("main".into()),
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
            scenarios: vec![],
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
        assert!(report.contains("| main | main | `0123abcd` | `/bin/pathfinder` |"));
        assert!(report.contains("| GCP machine type | c4-standard-16 |"));
        assert!(report.contains("| run_url | https://example.com |"));
        assert!(report.contains("No scenarios yet."));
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
