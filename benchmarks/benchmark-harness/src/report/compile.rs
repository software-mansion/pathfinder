//! The compilation section: the median time of each class per build.

use super::{build_labels, ms, table, with_change};
use crate::compile::{ClassResult, CompileResults, MEASURED_RUNS, WARMUP_RUNS};

pub(super) fn section(results: &CompileResults) -> String {
    let labels: Vec<&str> = results.classes[0]
        .builds
        .iter()
        .map(|build| build.label.as_str())
        .collect();
    let header = std::iter::once("Class".to_string()).chain(build_labels(&labels));

    let mut classes: Vec<(&ClassResult, Vec<f64>)> = results
        .classes
        .iter()
        .map(|class| (class, medians_ms(class)))
        .collect();
    // The slowest first.
    classes.sort_by(|(_, a), (_, b)| b[0].total_cmp(&a[0]));
    let rows = classes.into_iter().map(|(class, medians)| {
        let times = medians
            .iter()
            .enumerate()
            .map(|(i, &time)| with_change(time, (i > 0).then_some(medians[0]), ms));
        std::iter::once(source(class))
            .chain(times)
            .collect::<Vec<_>>()
    });

    format!(
        "Median time of `pathfinder compile` over {MEASURED_RUNS} runs per class, after \
         {WARMUP_RUNS} unmeasured ones. The builds take turns on every run. Changes are against \
         the baseline.\n\n{}",
        table(header, rows)
    )
}

/// The repository, at the revision the class was built from if it's known,
/// e.g. `[org/repo](https://github.com/org/repo/tree/v1.0.0) (v1.0.0)`.
fn source(class: &ClassResult) -> String {
    let github = format!("https://github.com/{}", class.repo);
    match &class.revision {
        Some(revision) => format!("[{}]({github}/tree/{revision}) ({revision})", class.repo),
        None => format!("[{}]({github})", class.repo),
    }
}

/// The median time of each build, in milliseconds.
fn medians_ms(class: &ClassResult) -> Vec<f64> {
    class
        .builds
        .iter()
        .map(|build| median(&build.times_s) * 1000.0)
        .collect()
}

fn median(values: &[f64]) -> f64 {
    let mut values = values.to_vec();
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    match values.len() % 2 {
        0 => (values[middle - 1] + values[middle]) / 2.0,
        _ => values[middle],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile::CompileTimes;

    fn class(
        repo: &str,
        revision: Option<&str>,
        baseline_s: [f64; 3],
        target_s: [f64; 3],
    ) -> ClassResult {
        ClassResult {
            repo: repo.into(),
            revision: revision.map(Into::into),
            class_hash: "0x1".into(),
            builds: vec![
                CompileTimes {
                    label: "v0.24.3".into(),
                    times_s: baseline_s.to_vec(),
                },
                CompileTimes {
                    label: "my-branch".into(),
                    times_s: target_s.to_vec(),
                },
            ],
        }
    }

    #[test]
    fn compares_median_times_with_the_baseline() {
        let report = section(&CompileResults {
            classes: vec![
                class("org/fast", Some("v1.0.0"), [0.1, 0.3, 0.2], [0.2, 0.2, 0.2]),
                class("org/slow", None, [1.0, 0.9, 5.0], [0.9, 0.8, 0.7]),
            ],
        });
        let report = report
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n");
        // The slowest first, each a median.
        let expected = [
            "| [org/slow](https://github.com/org/slow) | 1000.00 ms | 800.00 ms (-20%) |",
            "| [org/fast](https://github.com/org/fast/tree/v1.0.0) (v1.0.0) | 200.00 ms | 200.00 \
             ms (+0%) |",
        ];
        assert!(report.contains(&expected.join("\n")));
    }
}
