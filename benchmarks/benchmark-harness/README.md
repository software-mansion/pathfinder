# Benchmark harness

The harness shows how a Pathfinder change affects performance before it ships.
It runs the same measurements on two or more binaries, e.g. a branch and the
latest release, on the same machine, so their results can be compared.

`bench` runs Pathfinder performance benchmarks and records where and how they ran. It is a standalone crate, not part of the Pathfinder workspace.

<!-- TODO: Add scenarios -->

## Usage

```sh
bench run \
  --binary my-feature=/path/to/my-feature-binary \
  --binary main=/path/to/main-binary \
  --context my-feature.commit=$(git rev-parse my-feature) \
  --context main.commit=$(git rev-parse main)
```

- `--binary LABEL=PATH`: a binary to measure. Repeat for each binary. Labels must be unique.
- `--context KEY=VALUE`: extra information to record. Repeatable. The key
  `<label>.commit` sets the commit of the binary with that label.
- `--output-dir DIR`: where to create the run directory. Defaults to
  `benchmarks/runs`.

## Output

Each run creates a new directory in `--output-dir`, named after its start time
and the binary labels, e.g.
`benchmarks/runs/2026-12-07_14-10-22_v0.24.3_vs_main/`. A run never overwrites
another.

- `metadata.json` holds what the run recorded, for tools to read. It contains
  - the start and finish time and the duration
  - the harness commit
  - each binary's label and commit, in the order given
  - the `--context` pairs
  - the machine, i.e. OS, kernel, CPU, memory, and on GCP the machine type, zone
    and CPU platform, since VMs of the same type can get different CPUs
  - `schema_version`, which goes up whenever the format changes
- `report.md` shows the same as Markdown tables, for people to read.
