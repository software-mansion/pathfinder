# Benchmark harness

`bench` runs Pathfinder performance benchmarks and records where and how they ran. It is a standalone crate, not part of the Pathfinder workspace.

<!-- TODO: Add scenarios -->

## Usage

```sh
bench run \
  --binary my-feature=/path/to/my-feature-binary \
  --binary main=/path/to/main-binary \
  --context my-feature.ref=my-feature \
  --context my-feature.commit=$(git rev-parse my-feature) \
  --context main.ref=main \
  --context main.commit=$(git rev-parse main) \
```

- `--binary LABEL=PATH`: a binary to measure. Repeat for each binary. Labels must be unique.
- `--context KEY=VALUE`: extra information to record. Repeatable. The keys
  `<label>.ref` and `<label>.commit` set the git ref and commit of the binary
  with that label.
- `--output-dir DIR`: where to create the run directory. Defaults to
  `benchmarks/runs`.

## Output

Each run gets its own directory, named after its start time and the binary labels, e.g. `benchmarks/runs/2026-12-07_14-10-22_v0.24.3_vs_main/`:

- `metadata.json`: timestamps, harness commit, binaries, context and the
  machine (OS, CPU, memory, and the GCP machine type and zone when run on GCP).
- `report.md`: the same as Markdown tables.
