//! The database section: a summary per binary, then the tables and indexes of
//! the existing data and their growth.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::{binary_labels, table};
use crate::db_size::{BinaryDbSize, DbSizeResults, Sizes, GROWTH_BLOCKS};

pub(super) fn section(results: &DbSizeResults, labels: &[&str]) -> String {
    let binaries: Vec<&BinaryDbSize> = labels
        .iter()
        .filter_map(|&label| results.binaries.iter().find(|binary| binary.label == label))
        .collect();
    let baseline = binaries[0];
    let mut out = summary(results, &binaries);
    if baseline.existing.is_some() {
        let _ = write!(
            out,
            "\n\n### Existing data\n\n{}",
            existing(results, &binaries)
        );
    }
    if baseline.growth.is_some() {
        let _ = write!(
            out,
            "\n\n### Growth per 1000 blocks\n\n{}",
            growth(results, &binaries)
        );
    }
    out
}

/// A row per binary with the change of its data and how fast it grows.
fn summary(results: &DbSizeResults, binaries: &[&BinaryDbSize]) -> String {
    let baseline = binaries[0];
    let mut header = vec!["Label"];
    if baseline.existing.is_some() {
        header.push("Existing data");
    }
    if baseline.growth.is_some() {
        header.push("Growth per 1000 blocks");
    }
    let labels: Vec<&str> = binaries
        .iter()
        .map(|binary| binary.label.as_str())
        .collect();
    let rows = binaries
        .iter()
        .zip(binary_labels(&labels))
        .map(|(binary, label)| {
            let is_baseline = binary.label == baseline.label;
            let mut row = vec![label];
            if let Some(existing) = &binary.existing {
                let mut cell = if binary.revision == results.revision {
                    format!("not migrated (revision {})", results.revision)
                } else {
                    format!("migrated {} -> {}", results.revision, binary.revision)
                };
                let base = baseline.existing.as_ref().map(Sizes::used_bytes);
                let used = existing.used_bytes();
                if let Some(base) = base.filter(|&base| !is_baseline && base != used) {
                    let (difference, percent) = change(used as f64, base as f64);
                    let _ = write!(cell, ": {difference}");
                    if let Some(percent) = percent {
                        let _ = write!(cell, " ({percent})");
                    }
                }
                row.push(cell);
            }
            if baseline.growth.is_some() {
                let per_1000 = |binary: &BinaryDbSize| {
                    binary
                        .growth
                        .as_ref()
                        .map(|growth| per_1000_blocks(growth.sizes.used_bytes(), growth.blocks))
                };
                let base = (!is_baseline).then(|| per_1000(baseline)).flatten();
                row.push(per_1000(binary).map_or("-".into(), |value| with_change(value, base)));
            }
            row
        });
    table(header, rows)
}

/// The tables and indexes that differ from the baseline, or a note that no
/// binary migrated the database.
fn existing(results: &DbSizeResults, binaries: &[&BinaryDbSize]) -> String {
    let sizes: Vec<&Sizes> = binaries
        .iter()
        .filter_map(|binary| binary.existing.as_ref())
        .collect();
    let all = Objects::new(&sizes);
    let (migrated, kept): (Vec<&BinaryDbSize>, Vec<&BinaryDbSize>) = binaries
        .iter()
        .partition(|binary| binary.revision != results.revision);

    if migrated.is_empty() {
        let rows = all.rows(&sizes[..1], |value, _| {
            value.map_or("-".into(), |value| bytes(value as f64))
        });
        return format!(
            "No binary migrated the database, which stays at schema revision {}.\n\n{}",
            results.revision,
            details(
                &format!("All {} tables and indexes", all.names.len()),
                &table(["Table/index", "Size"], rows)
            ),
        );
    }

    let mut out = String::new();
    for binary in &migrated {
        let _ = write!(
            out,
            "{} migrated the database from schema revision {} to {}. ",
            binary.label, results.revision, binary.revision
        );
    }
    if !kept.is_empty() {
        let labels: Vec<&str> = kept.iter().map(|binary| binary.label.as_str()).collect();
        let _ = write!(out, "{} left it as is. ", labels.join(", "));
    }

    let labels: Vec<&str> = binaries
        .iter()
        .map(|binary| binary.label.as_str())
        .collect();
    let header: Vec<String> = std::iter::once("Table/index".to_string())
        .chain(binary_labels(&labels))
        .collect();
    let cell = |value: Option<i64>, base: Option<i64>| {
        value.map_or("-".into(), |value| {
            with_change(value as f64, base.map(|base| base as f64))
        })
    };
    let changed = all.changed(&sizes);
    let _ = write!(
        out,
        "{} of {} tables and indexes differ from the baseline.\n\n",
        changed.names.len(),
        all.names.len()
    );
    if !changed.names.is_empty() {
        let mut rows = changed.rows(&sizes, cell);
        rows.extend(totals(&sizes, cell));
        let _ = write!(out, "{}\n\n", table(&header, rows));
    }
    let mut rows = all.rows(&sizes, cell);
    rows.extend(totals(&sizes, cell));
    out + &details(
        &format!("All {} tables and indexes", all.names.len()),
        &table(&header, rows),
    )
}

/// The free pages and the whole file, compared with the baseline.
fn totals(sizes: &[&Sizes], cell: impl Fn(Option<i64>, Option<i64>) -> String) -> [Vec<String>; 2] {
    let row = |title: &str, value: fn(&Sizes) -> i64| {
        let base = sizes.first().map(|sizes| value(sizes));
        std::iter::once(title.to_string())
            .chain(
                sizes
                    .iter()
                    .enumerate()
                    .map(|(i, sizes)| cell(Some(value(sizes)), base.filter(|_| i > 0))),
            )
            .collect()
    };
    [
        row("(free pages)", |sizes| sizes.free_bytes),
        row("**Total**", |sizes| sizes.file_bytes),
    ]
}

/// The tables and indexes that grew, per 1000 blocks.
fn growth(results: &DbSizeResults, binaries: &[&BinaryDbSize]) -> String {
    let grown: Vec<(&str, u64, Sizes)> = binaries
        .iter()
        .filter_map(|binary| {
            let growth = binary.growth.as_ref()?;
            let mut sizes = growth.sizes.clone();
            for object in &mut sizes.objects {
                object.bytes = per_1000_blocks(object.bytes, growth.blocks).round() as i64;
            }
            Some((binary.label.as_str(), growth.blocks, sizes))
        })
        .collect();
    let synced: Vec<String> = grown
        .iter()
        .map(|(label, blocks, _)| format!("{label}: {blocks}"))
        .collect();
    let sizes: Vec<&Sizes> = grown.iter().map(|(_, _, sizes)| sizes).collect();
    let labels: Vec<&str> = grown.iter().map(|(label, _, _)| *label).collect();
    let header: Vec<String> = std::iter::once("Table/index".to_string())
        .chain(binary_labels(&labels))
        .collect();
    let cell = |value: Option<i64>, base: Option<i64>| {
        value.map_or("-".into(), |value| {
            with_change(value as f64, base.map(|base| base as f64))
        })
    };
    let grew = Objects::new(&sizes).nonzero(&sizes);
    let mut rows = grew.rows(&sizes, cell);
    let total = |sizes: &&Sizes| sizes.used_bytes();
    let base = sizes.first().map(total);
    rows.push(
        std::iter::once("**Total**".to_string())
            .chain(
                sizes
                    .iter()
                    .enumerate()
                    .map(|(i, sizes)| cell(Some(total(sizes)), base.filter(|_| i > 0))),
            )
            .collect(),
    );
    format!(
        "Each binary synced {GROWTH_BLOCKS} blocks after block {} from the public feeder gateway, and a \
         few more before it stopped (blocks synced: {}). Free pages are left out, since a node \
         reuses them.\n\n{}",
        results.head,
        synced.join(", "),
        table(&header, rows),
    )
}

/// Table and index names in report order: tables from the largest, each
/// followed by its indexes.
struct Objects {
    names: Vec<String>,
    /// Name to its table and whether it's an index.
    kinds: BTreeMap<String, (String, bool)>,
}

impl Objects {
    fn new(sizes: &[&Sizes]) -> Self {
        let mut kinds = BTreeMap::new();
        let mut largest: BTreeMap<String, i64> = BTreeMap::new();
        for object in sizes.iter().flat_map(|sizes| &sizes.objects) {
            kinds.insert(object.name.clone(), (object.table.clone(), object.index));
            let size = largest.entry(object.name.clone()).or_default();
            *size = (*size).max(object.bytes);
        }
        let by_size = |names: &mut Vec<&String>| {
            names.sort_by_key(|name| (std::cmp::Reverse(largest[*name]), *name));
        };
        let mut tables: Vec<&String> = kinds
            .iter()
            .filter(|(_, (_, index))| !*index)
            .map(|(name, _)| name)
            .collect();
        by_size(&mut tables);
        let mut names = Vec::new();
        for table in &tables {
            names.push((*table).clone());
            let mut indexes: Vec<&String> = kinds
                .iter()
                .filter(|(_, (of, index))| *index && of == *table)
                .map(|(name, _)| name)
                .collect();
            by_size(&mut indexes);
            names.extend(indexes.into_iter().cloned());
        }
        Self { names, kinds }
    }

    /// Only those whose size differs from the baseline's in another binary.
    fn changed(&self, sizes: &[&Sizes]) -> Self {
        let base = |name: &str| sizes.first().and_then(|sizes| size(sizes, name));
        self.only(|name| sizes.iter().any(|sizes| size(sizes, name) != base(name)))
    }

    /// Only those that aren't zero for some binary.
    fn nonzero(&self, sizes: &[&Sizes]) -> Self {
        self.only(|name| {
            sizes
                .iter()
                .any(|sizes| size(sizes, name).unwrap_or(0) != 0)
        })
    }

    fn only(&self, keep: impl Fn(&str) -> bool) -> Self {
        Self {
            names: self
                .names
                .iter()
                .filter(|name| keep(name))
                .cloned()
                .collect(),
            kinds: self.kinds.clone(),
        }
    }

    /// A row per name, with `cell(value, baseline)` per binary.
    fn rows(
        &self,
        sizes: &[&Sizes],
        cell: impl Fn(Option<i64>, Option<i64>) -> String,
    ) -> Vec<Vec<String>> {
        self.names
            .iter()
            .map(|name| {
                let title = match self.kinds[name].1 {
                    true => format!("{name} (index)"),
                    false => name.clone(),
                };
                let base = sizes.first().and_then(|sizes| size(sizes, name));
                std::iter::once(title)
                    .chain(
                        sizes
                            .iter()
                            .enumerate()
                            .map(|(i, sizes)| cell(size(sizes, name), base.filter(|_| i > 0))),
                    )
                    .collect()
            })
            .collect()
    }
}

fn size(sizes: &Sizes, name: &str) -> Option<i64> {
    sizes
        .objects
        .iter()
        .find(|object| object.name == name)
        .map(|object| object.bytes)
}

fn per_1000_blocks(bytes: i64, blocks: u64) -> f64 {
    bytes as f64 * 1000.0 / blocks as f64
}

fn details(summary: &str, body: &str) -> String {
    format!("<details><summary>{summary}</summary>\n\n{body}\n\n</details>")
}

/// `value`, and how it changed from `baseline` if there is one, e.g.
/// `33.80 GiB (-7.40 GiB, -18%)`.
fn with_change(value: f64, baseline: Option<f64>) -> String {
    let Some(baseline) = baseline.filter(|&baseline| baseline != value) else {
        return bytes(value);
    };
    match change(value, baseline) {
        (difference, Some(percent)) => format!("{} ({difference}, {percent})", bytes(value)),
        (difference, None) => format!("{} ({difference})", bytes(value)),
    }
}

/// E.g. `-7.40 GiB` and `-18%`, which is left out if `baseline` is zero.
fn change(value: f64, baseline: f64) -> (String, Option<String>) {
    let difference = value - baseline;
    let sign = if difference < 0.0 { "-" } else { "+" };
    let difference = format!("{sign}{}", bytes(difference.abs()));
    let percent = (baseline != 0.0)
        .then(|| format!("{:+}%", ((value / baseline - 1.0) * 100.0).round() as i64));
    (difference, percent)
}

/// In the largest unit that keeps it at 1 or more, e.g. `41.20 MiB`.
fn bytes(value: f64) -> String {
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
    use crate::db_size::{Growth, ObjectSize};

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
            object(
                "starknet_transactions_block_number",
                "starknet_transactions",
                index,
            ),
        ];
        let used: i64 = objects.iter().map(|object| object.bytes).sum();
        Sizes {
            objects,
            free_bytes: free,
            file_bytes: used + free,
        }
    }

    fn binary(label: &str, revision: i64, existing: Sizes, growth: Sizes) -> BinaryDbSize {
        BinaryDbSize {
            label: label.into(),
            revision,
            existing: Some(existing),
            growth: Some(Growth {
                blocks: 2000,
                sizes: growth,
            }),
        }
    }

    fn results(binaries: Vec<BinaryDbSize>) -> DbSizeResults {
        DbSizeResults {
            revision: 77,
            head: 19_269_363,
            binaries,
        }
    }

    /// Collapse the padding, so assertions don't depend on column widths.
    fn render(results: &DbSizeResults, labels: &[&str]) -> String {
        section(results, labels)
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn compares_a_migration_with_the_baseline() {
        let report = render(
            &results(vec![
                binary(
                    "v0.24.3",
                    77,
                    sizes(41 * GIB, GIB, 5 * GIB, 0),
                    sizes(24 * MIB, 2 * MIB, MIB, 0),
                ),
                binary(
                    "my-branch",
                    78,
                    sizes(34 * GIB, GIB + 50 * MIB, 5 * GIB, 7 * GIB),
                    sizes(20 * MIB, 2 * MIB, MIB, 0),
                ),
            ]),
            &["v0.24.3", "my-branch"],
        );
        assert!(report.contains(
            "| my-branch | migrated 77 -> 78: -6.95 GiB (-15%) | 11.50 MiB (-2.00 MiB, -15%) |"
        ));
        assert!(report.contains("2 of 3 tables and indexes differ from the baseline."));
        // The changed ones, each index under its table, then the totals.
        let changed = report.split("<details>").next().unwrap();
        assert!(changed.contains(
            "| starknet_transactions | 41.00 GiB | 34.00 GiB (-7.00 GiB, -17%) |\n\
             | starknet_transactions_block_number (index) | 1.00 GiB | 1.05 GiB (+50.00 MiB, +5%) |\n\
             | (free pages) | 0 B | 7.00 GiB (+7.00 GiB) |"
        ));
        assert!(!changed.contains("| block_headers |"));
        assert!(report.contains("| block_headers | 5.00 GiB | 5.00 GiB |"));
        assert!(report.contains("| **Total** | 13.50 MiB | 11.50 MiB (-2.00 MiB, -15%) |"));
    }

    #[test]
    fn says_when_no_binary_migrated() {
        let report = render(
            &results(vec![binary(
                "v0.24.3",
                77,
                sizes(41 * GIB, GIB, 5 * GIB, 0),
                sizes(24 * MIB, 2 * MIB, MIB, 0),
            )]),
            &["v0.24.3"],
        );
        assert!(report.contains("| v0.24.3 | not migrated (revision 77) | 13.50 MiB |"));
        assert!(
            report.contains("No binary migrated the database, which stays at schema revision 77.")
        );
        assert!(report.contains("| starknet_transactions | 41.00 GiB |"));
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(bytes(512.0), "512 B");
        assert_eq!(bytes(1536.0), "1.50 KiB");
        assert_eq!(
            with_change(2.0 * GIB as f64, Some(GIB as f64)),
            "2.00 GiB (+1.00 GiB, +100%)"
        );
        assert_eq!(with_change(MIB as f64, Some(0.0)), "1.00 MiB (+1.00 MiB)");
        assert_eq!(with_change(MIB as f64, Some(MIB as f64)), "1.00 MiB");
    }
}
