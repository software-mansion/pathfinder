//! The disk usage section: a summary per build, then the sizes of the tables
//! and indexes and how much they grow.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::{build_labels, table};
use crate::disk_usage::{DiskUsage, DiskUsageResults, ObjectSize, Sizes};
use crate::sync::SYNC_BLOCKS;

pub(super) fn section(results: &DiskUsageResults) -> String {
    let Some(baseline) = results.builds.first() else {
        return "No results.".into();
    };
    let mut out = summary(results);
    if baseline.table_sizes.is_some() {
        let _ = write!(out, "\n\n### Table sizes\n\n{}", table_sizes(results));
    }
    if has_growth(results) {
        let _ = write!(
            out,
            "\n\n### Table growth per 1000 blocks\n\n{}",
            table_growth(results)
        );
    }
    out
}

/// A row per build with the change of its data and how fast it grows.
fn summary(results: &DiskUsageResults) -> String {
    let builds = &results.builds;
    let baseline = &builds[0];
    let mut header = vec!["Label"];
    if baseline.table_sizes.is_some() {
        header.push("Existing data");
    }
    if has_growth(results) {
        header.push("Growth per 1000 blocks");
    }
    let rows = builds
        .iter()
        .zip(build_labels(&labels(builds)))
        .enumerate()
        .map(|(i, (build, label))| {
            let mut row = vec![label];
            if let Some(sizes) = &build.table_sizes {
                let mut cell = if build.revision == results.snapshot_revision {
                    format!("not migrated (revision {})", results.snapshot_revision)
                } else {
                    format!(
                        "migrated {} -> {}",
                        results.snapshot_revision, build.revision
                    )
                };
                let used = sizes.used_bytes();
                let base = baseline.table_sizes.as_ref().map(Sizes::used_bytes);
                if let Some(base) = base.filter(|&base| i > 0 && base != used) {
                    let (difference, percent) = size_change(used as f64, base as f64);
                    let _ = write!(cell, ": {difference}");
                    if let Some(percent) = percent {
                        let _ = write!(cell, " ({percent})");
                    }
                }
                row.push(cell);
            }
            if has_growth(results) {
                let base = (i > 0).then(|| growth_per_1000_blocks(baseline)).flatten();
                row.push(
                    growth_per_1000_blocks(build)
                        .map_or("-".into(), |value| size_with_change(value, base)),
                );
            }
            row
        });
    table(header, rows)
}

/// The tables and indexes that differ from the baseline, or a note that no
/// build migrated the database.
fn table_sizes(results: &DiskUsageResults) -> String {
    let builds = &results.builds;
    let sizes: Vec<&Sizes> = builds
        .iter()
        .filter_map(|build| build.table_sizes.as_ref())
        .collect();
    let objects = report_order(&sizes);
    let all = |sizes: &[&Sizes], header: &[String], totals: &[Vec<String>]| {
        let mut rows = object_rows(&objects, sizes);
        rows.extend_from_slice(totals);
        details(
            &format!("All {} tables and indexes", objects.len()),
            &table(header, rows),
        )
    };
    let (migrated, kept): (Vec<&DiskUsage>, Vec<&DiskUsage>) = builds
        .iter()
        .partition(|build| build.revision != results.snapshot_revision);

    if migrated.is_empty() {
        return format!(
            "No build migrated the database, which stays at schema revision {}.\n\n{}",
            results.snapshot_revision,
            all(&sizes[..1], &["Table/index".into(), "Size".into()], &[]),
        );
    }

    let mut out = String::new();
    for build in &migrated {
        let _ = write!(
            out,
            "{} migrated the database from schema revision {} to {}. ",
            build.label, results.snapshot_revision, build.revision
        );
    }
    if !kept.is_empty() {
        let labels: Vec<&str> = kept.iter().map(|build| build.label.as_str()).collect();
        let _ = write!(out, "{} left it as is. ", labels.join(", "));
    }

    let header = header(labels(builds));
    let totals = [
        row(
            "(free pages)",
            sizes.iter().map(|sizes| Some(sizes.free_bytes)),
        ),
        row(
            "**Total**",
            sizes.iter().map(|sizes| Some(sizes.file_bytes)),
        ),
    ];
    let changed: Vec<&ObjectSize> = objects
        .iter()
        .copied()
        .filter(|object| {
            let base = sizes[0].get(&object.name);
            sizes.iter().any(|sizes| sizes.get(&object.name) != base)
        })
        .collect();
    let _ = write!(
        out,
        "{} of {} tables and indexes differ from the baseline.\n\n",
        changed.len(),
        objects.len()
    );
    if !changed.is_empty() {
        let mut rows = object_rows(&changed, &sizes);
        rows.extend_from_slice(&totals);
        let _ = write!(out, "{}\n\n", table(&header, rows));
    }
    out + &all(&sizes, &header, &totals)
}

/// The tables and indexes that grew, per 1000 blocks.
fn table_growth(results: &DiskUsageResults) -> String {
    // Not those whose sync failed.
    let builds: Vec<&DiskUsage> = results
        .builds
        .iter()
        .filter(|build| build.table_growth.is_some())
        .collect();
    let per_1000: Vec<Sizes> = builds
        .iter()
        .filter_map(|build| {
            let growth = build.table_growth.as_ref()?;
            let mut sizes = growth.sizes.clone();
            for object in &mut sizes.objects {
                object.bytes = per_1000_blocks(object.bytes, growth.blocks).round() as i64;
            }
            Some(sizes)
        })
        .collect();
    let sizes: Vec<&Sizes> = per_1000.iter().collect();
    let synced: Vec<String> = builds
        .iter()
        .filter_map(|build| {
            let growth = build.table_growth.as_ref()?;
            Some(format!(
                "{} {} blocks with {} transactions",
                build.label, growth.blocks, growth.transactions
            ))
        })
        .collect();

    let mut objects = report_order(&sizes);
    objects.retain(|object| {
        sizes
            .iter()
            .any(|sizes| sizes.get(&object.name).unwrap_or(0) != 0)
    });
    let mut rows = object_rows(&objects, &sizes);
    rows.push(row(
        "**Total**",
        sizes.iter().map(|sizes| Some(sizes.used_bytes())),
    ));
    format!(
        "Each build synced {SYNC_BLOCKS} blocks after block {} from the public feeder gateway, \
         and a few more before it stopped: {}. Free pages are left out, since a node reuses them. \
         A table can shrink, since a node also deletes rows, e.g. Merkle trie state older than it \
         keeps.\n\n{}",
        results.snapshot_latest_block,
        synced.join(", "),
        table(
            header(builds.iter().map(|build| build.label.as_str()).collect()),
            rows
        ),
    )
}

/// Whether any build synced, so the report has growth.
fn has_growth(results: &DiskUsageResults) -> bool {
    results
        .builds
        .iter()
        .any(|build| build.table_growth.is_some())
}

/// Every table and index in report order: tables from the largest, each
/// followed by its indexes.
fn report_order<'a>(sizes: &[&'a Sizes]) -> Vec<&'a ObjectSize> {
    let mut largest: BTreeMap<&str, (&ObjectSize, i64)> = BTreeMap::new();
    for object in sizes.iter().flat_map(|sizes| &sizes.objects) {
        let entry = largest
            .entry(&object.name)
            .or_insert((object, object.bytes));
        entry.1 = entry.1.max(object.bytes);
    }
    let table_size = |object: &ObjectSize| largest.get(object.table.as_str()).map(|entry| entry.1);
    let mut objects: Vec<(&ObjectSize, i64)> = largest.values().copied().collect();
    objects.sort_by_key(|&(object, size)| {
        (
            Reverse(table_size(object)),
            object.table.as_str(),
            object.index,
            Reverse(size),
            object.name.as_str(),
        )
    });
    objects.into_iter().map(|(object, _)| object).collect()
}

/// A row per table or index, with its size in each build.
fn object_rows(objects: &[&ObjectSize], sizes: &[&Sizes]) -> Vec<Vec<String>> {
    objects
        .iter()
        .map(|object| {
            let title = match object.index {
                true => format!("{} (index)", object.name),
                false => object.name.clone(),
            };
            row(title, sizes.iter().map(|sizes| sizes.get(&object.name)))
        })
        .collect()
}

/// `title`, then a value per build, each compared with the first.
fn row(title: impl Into<String>, values: impl IntoIterator<Item = Option<i64>>) -> Vec<String> {
    let values: Vec<Option<i64>> = values.into_iter().collect();
    let base = values.first().copied().flatten();
    let cells = values.iter().enumerate().map(|(i, value)| match value {
        Some(value) => size_with_change(
            *value as f64,
            base.filter(|_| i > 0).map(|base| base as f64),
        ),
        None => "-".into(),
    });
    std::iter::once(title.into()).chain(cells).collect()
}

/// `Table/index`, then the build labels.
fn header(labels: Vec<&str>) -> Vec<String> {
    std::iter::once("Table/index".to_string())
        .chain(build_labels(&labels))
        .collect()
}

fn labels(builds: &[DiskUsage]) -> Vec<&str> {
    builds.iter().map(|build| build.label.as_str()).collect()
}

fn growth_per_1000_blocks(build: &DiskUsage) -> Option<f64> {
    let growth = build.table_growth.as_ref()?;
    Some(per_1000_blocks(growth.sizes.used_bytes(), growth.blocks))
}

fn per_1000_blocks(bytes: i64, blocks: u64) -> f64 {
    bytes as f64 * 1000.0 / blocks as f64
}

fn details(summary: &str, body: &str) -> String {
    format!("<details><summary>{summary}</summary>\n\n{body}\n\n</details>")
}

/// `value`, and how it changed from `baseline` if there is one, e.g.
/// `33.80 GiB (-7.40 GiB, -18%)`.
fn size_with_change(value: f64, baseline: Option<f64>) -> String {
    let Some(baseline) = baseline.filter(|&baseline| baseline != value) else {
        return format_bytes(value);
    };
    match size_change(value, baseline) {
        (difference, Some(percent)) => format!("{} ({difference}, {percent})", format_bytes(value)),
        (difference, None) => format!("{} ({difference})", format_bytes(value)),
    }
}

/// E.g. `-7.40 GiB` and `-18%`, which is left out if `baseline` is zero.
fn size_change(value: f64, baseline: f64) -> (String, Option<String>) {
    let difference = value - baseline;
    let sign = if difference < 0.0 { "-" } else { "+" };
    let difference = format!("{sign}{}", format_bytes(difference.abs()));
    let percent = (baseline != 0.0)
        .then(|| format!("{:+}%", ((value / baseline - 1.0) * 100.0).round() as i64));
    (difference, percent)
}

/// In the largest unit that keeps it at 1 or more, e.g. `41.20 MiB`.
fn format_bytes(value: f64) -> String {
    const UNITS: [&str; 3] = ["GiB", "MiB", "KiB"];
    for (i, unit) in UNITS.iter().enumerate() {
        let size = (1u64 << (10 * (3 - i))) as f64;
        if value.abs() >= size {
            return format!("{:.2} {unit}", value / size);
        }
    }
    format!("{value:.0} B")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk_usage::Growth;

    const GIB: i64 = 1 << 30;
    const MIB: i64 = 1 << 20;

    fn object(name: &str, table: &str, bytes: i64) -> ObjectSize {
        ObjectSize {
            name: name.into(),
            table: table.into(),
            index: name != table,
            bytes,
        }
    }

    fn sizes(transactions: i64, index: i64, headers: i64, free: i64) -> Sizes {
        let objects = vec![
            object("block_headers", "block_headers", headers),
            object(
                "starknet_transactions",
                "starknet_transactions",
                transactions,
            ),
            object("starknet_transactions_idx", "starknet_transactions", index),
        ];
        let used: i64 = objects.iter().map(|object| object.bytes).sum();
        Sizes {
            objects,
            free_bytes: free,
            file_bytes: used + free,
        }
    }

    fn build(label: &str, revision: i64, existing: Sizes, growth: Sizes) -> DiskUsage {
        DiskUsage {
            label: label.into(),
            revision,
            table_sizes: Some(existing),
            table_growth: Some(Growth {
                blocks: 2000,
                transactions: 300_000,
                sizes: growth,
            }),
        }
    }

    fn results(builds: Vec<DiskUsage>) -> DiskUsageResults {
        DiskUsageResults {
            snapshot_revision: 77,
            snapshot_latest_block: 19_269_363,
            builds,
        }
    }

    /// Collapse the padding, so assertions don't depend on column widths.
    fn render(results: &DiskUsageResults) -> String {
        section(results)
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn compares_a_migration_with_the_baseline() {
        let report = render(&results(vec![
            build(
                "v0.24.3",
                77,
                sizes(41 * GIB, GIB, 5 * GIB, 0),
                sizes(24 * MIB, 2 * MIB, MIB, 0),
            ),
            build(
                "my-branch",
                78,
                sizes(34 * GIB, GIB + 50 * MIB, 5 * GIB, 7 * GIB),
                sizes(20 * MIB, 2 * MIB, MIB, 0),
            ),
        ]));
        assert!(report.contains(
            "| my-branch | migrated 77 -> 78: -6.95 GiB (-15%) | 11.50 MiB (-2.00 MiB, -15%) |"
        ));
        assert!(report.contains("2 of 3 tables and indexes differ from the baseline."));
        // The changed ones, each index under its table, then the totals.
        let changed = report.split("<details>").next().unwrap();
        let expected = [
            "| starknet_transactions | 41.00 GiB | 34.00 GiB (-7.00 GiB, -17%) |",
            "| starknet_transactions_idx (index) | 1.00 GiB | 1.05 GiB (+50.00 MiB, +5%) |",
            "| (free pages) | 0 B | 7.00 GiB (+7.00 GiB) |",
        ];
        assert!(changed.contains(&expected.join("\n")));
        assert!(!changed.contains("| block_headers |"));
        assert!(report.contains("| block_headers | 5.00 GiB | 5.00 GiB |"));
        assert!(report.contains("| **Total** | 13.50 MiB | 11.50 MiB (-2.00 MiB, -15%) |"));
    }

    #[test]
    fn says_when_no_build_migrated() {
        let report = render(&results(vec![build(
            "v0.24.3",
            77,
            sizes(41 * GIB, GIB, 5 * GIB, 0),
            sizes(24 * MIB, 2 * MIB, MIB, 0),
        )]));
        assert!(report.contains("| v0.24.3 | not migrated (revision 77) | 13.50 MiB |"));
        assert!(
            report.contains("No build migrated the database, which stays at schema revision 77.")
        );
        assert!(report.contains("| starknet_transactions | 41.00 GiB |"));
    }

    #[test]
    fn leaves_out_a_failed_sync() {
        let mut failed = build(
            "main",
            77,
            sizes(41 * GIB, GIB, 5 * GIB, 0),
            sizes(0, 0, 0, 0),
        );
        failed.table_growth = None;
        let report = render(&results(vec![
            build(
                "v0.24.3",
                77,
                sizes(41 * GIB, GIB, 5 * GIB, 0),
                sizes(24 * MIB, 2 * MIB, MIB, 0),
            ),
            failed,
        ]));
        assert!(report.contains("| v0.24.3 (baseline) | not migrated (revision 77) | 13.50 MiB |"));
        assert!(report.contains("v0.24.3 2000 blocks with 300000 transactions."));
        assert!(report.contains("| main | not migrated (revision 77) | - |"));
        assert!(report.contains("| Table/index | v0.24.3 |\n"));
        assert_eq!(render(&results(Vec::new())), "No results.");
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(format_bytes(512.0), "512 B");
        assert_eq!(format_bytes(1536.0), "1.50 KiB");
        assert_eq!(
            size_with_change(2.0 * GIB as f64, Some(GIB as f64)),
            "2.00 GiB (+1.00 GiB, +100%)"
        );
        assert_eq!(
            size_with_change(MIB as f64, Some(0.0)),
            "1.00 MiB (+1.00 MiB)"
        );
        assert_eq!(size_with_change(MIB as f64, Some(MIB as f64)), "1.00 MiB");
    }
}
