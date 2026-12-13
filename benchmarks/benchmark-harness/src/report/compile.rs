//! The compilation section: the median time of each class per build, with
//! the standard deviation.

use super::{build_labels, table, with_change};
use crate::compile::{ClassResult, CompileResults, CompileTimes, MEASURED_RUNS, WARMUP_RUNS};

pub(super) fn section(results: &CompileResults) -> String {
    let labels: Vec<&str> = results.classes[0]
        .builds
        .iter()
        .map(|build| build.label.as_str())
        .collect();
    let header = std::iter::once("Class".to_string()).chain(build_labels(&labels));

    let mut classes: Vec<(&ClassResult, Vec<Times>)> = results
        .classes
        .iter()
        .map(|class| (class, class.builds.iter().map(Times::new).collect()))
        .collect();
    // The slowest first.
    classes.sort_by(|(_, a), (_, b)| b[0].median.total_cmp(&a[0].median));
    let rows = classes.into_iter().map(|(class, times)| {
        let baseline = times[0].median;
        let cells = times.iter().enumerate().map(|(i, times)| {
            with_change(times.median, (i > 0).then_some(baseline), |median| {
                format!("{median:.2} +- {:.2} ms", times.std_dev)
            })
        });
        std::iter::once(source(class))
            .chain(cells)
            .collect::<Vec<_>>()
    });

    format!(
        "Median time of `pathfinder compile` over {MEASURED_RUNS} runs per class, after \
         {WARMUP_RUNS} unmeasured ones, +- the standard deviation. The builds take turns on every \
         run. Changes are of the median, against the baseline.\n\n{}",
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

/// One build's times for a class, in milliseconds.
struct Times {
    median: f64,
    std_dev: f64,
}

impl Times {
    fn new(build: &CompileTimes) -> Self {
        let times: Vec<f64> = build.times_s.iter().map(|time| time * 1000.0).collect();
        Self {
            median: median(&times),
            std_dev: std_dev(&times),
        }
    }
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

/// The sample standard deviation.
fn std_dev(values: &[f64]) -> f64 {
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    let squares: f64 = values.iter().map(|value| (value - mean).powi(2)).sum();
    (squares / (n - 1.0)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // The slowest first, each a median with the standard deviation.
        let expected = [
            "| [org/slow](https://github.com/org/slow) | 1000.00 +- 2338.80 ms | 800.00 +- 100.00 \
             ms (-20%) |",
            "| [org/fast](https://github.com/org/fast/tree/v1.0.0) (v1.0.0) | 200.00 +- 100.00 ms \
             | 200.00 +- 0.00 ms (+0%) |",
        ];
        assert!(report.contains(&expected.join("\n")));
    }
}
