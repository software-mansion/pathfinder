//! The sync section: how long each build took to sync the same blocks, and
//! how many blocks and transactions per second that is.

use super::{build_labels, table, with_change};
use crate::sync::{SyncResult, SyncResults};

/// How fast a build synced.
struct Speed {
    time_s: f64,
    blocks_per_s: f64,
    transactions_per_s: f64,
}

impl Speed {
    fn new(results: &SyncResults, build: &SyncResult) -> Self {
        Self {
            time_s: build.time_s,
            blocks_per_s: results.blocks as f64 / build.time_s,
            transactions_per_s: build.transactions as f64 / build.time_s,
        }
    }
}

/// `labels` are all the builds of the run, the baseline first.
pub(super) fn section(results: &SyncResults, labels: &[&str]) -> String {
    let Some(first) = results.builds.first() else {
        return "No results.".into();
    };
    let speed = |label: &str| {
        let build = results.builds.iter().find(|build| build.label == label)?;
        Some(Speed::new(results, build))
    };
    let baseline = speed(labels[0]);
    let rows =
        labels
            .iter()
            .zip(build_labels(labels))
            .enumerate()
            .map(|(i, (&label, label_cell))| {
                let Some(speed) = speed(label) else {
                    return vec![label_cell, "-".into(), "-".into(), "-".into()];
                };
                let base = baseline.as_ref().filter(|_| i > 0);
                vec![
                    label_cell,
                    with_change(speed.time_s, base.map(|base| base.time_s), duration),
                    with_change(
                        speed.blocks_per_s,
                        base.map(|base| base.blocks_per_s),
                        |value| format!("{value:.2}"),
                    ),
                    with_change(
                        speed.transactions_per_s,
                        base.map(|base| base.transactions_per_s),
                        |value| format!("{value:.0}"),
                    ),
                ]
            });
    let header = ["Build", "Time", "Blocks/s", "Transactions/s"].map(String::from);

    format!(
        "Each build synced the {} blocks after block {}, with {} transactions, from the public \
         feeder gateway. The time starts once the node is ready, so its start is left out. It \
         also depends on how fast the gateway responds, which changes from one build's sync to \
         the next, so a difference of a few percent may come from the gateway, not the build. \
         Changes are against the baseline.\n\n{}",
        results.blocks,
        results.from_block,
        first.transactions,
        table(header, rows)
    )
}

/// E.g. `9m 12s`.
fn duration(seconds: f64) -> String {
    let seconds = seconds.round() as u64;
    format!("{}m {:02}s", seconds / 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_sync_speed_with_the_baseline() {
        let build = |label: &str, time_s| SyncResult {
            label: label.into(),
            transactions: 400_000,
            time_s,
        };
        let results = SyncResults {
            from_block: 1_000_000,
            blocks: 2000,
            builds: vec![build("v0.24.3", 500.0), build("main", 400.0)],
        };
        let report = section(&results, &["v0.24.3", "main", "failed"]);
        let report = report
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n");
        let expected = [
            "| v0.24.3 (baseline) | 8m 20s | 4.00 | 800 |",
            "| main | 6m 40s (-20%) | 5.00 (+25%) | 1000 (+25%) |",
            "| failed | - | - | - |",
        ];
        assert!(report.contains(&expected.join("\n")), "{report}");
    }
}
