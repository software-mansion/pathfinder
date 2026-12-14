# Benchmark harness

The benchmark harness is a tool for running Pathfinder performance benchmarks and recording where and how they ran. It is a standalone crate, not part of the Pathfinder workspace. It allows to compare the performance of different binaries, such as a feature branch and the latest release.

It is a standalone crate, not part of the Pathfinder workspace.

<!-- TODO: Add scenarios -->

## Usage

```sh
bench run \
  --binary my-feature=/path/to/my-feature-binary \
  --binary main=/path/to/main-binary \
  --context my-feature.commit=$(git rev-parse my-feature) \
  --context main.commit=$(git rev-parse main)
```

See `bench run --help` for all options.

## Output

Each run creates a new directory in `--output-dir`, named after its start time and the binary labels, e.g.
`benchmarks/runs/2026-12-07_14-10-22_v0.24.3_vs_main/`. A run never overwrites another.

- `metadata.json` holds what the run recorded. It contains
  - the start and finish time and the duration
  - the harness commit
  - each binary's label and commit, in the order given
  - the `--context` pairs
  - the machine, i.e. OS, kernel, CPU, memory, and on GCP the machine type, zone
    and CPU platform, since VMs of the same type can get different CPUs
  - `schema_version`, which goes up whenever the format changes
- `report.md`, which is a human-readable summary of the run
