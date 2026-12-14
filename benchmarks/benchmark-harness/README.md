# Benchmark harness

The benchmark harness is a tool for running Pathfinder performance benchmarks and recording where and how they ran. It allows to compare the performance of different binaries, such as a feature branch and the latest release.

It is a standalone crate, not part of the Pathfinder workspace.

## Usage

```sh
bench run \
  --binary my-feature=/path/to/my-feature-binary \
  --binary main=/path/to/main-binary \
  --context my-feature.commit=$(git rev-parse my-feature) \
  --context main.commit=$(git rev-parse main)
```

See `bench run --help` for all options.

### RPC load

Each JSON-RPC method gets requests of its own, e.g.
`starknet_traceTransaction`. `starknet_getEvents` is measured twice, once
with `(address + key)` for one contract's events over 100 blocks, and once with
`(key only)` for events from any contract over 1000 blocks. After a warmup each
method is measured for `--rpc-seconds` (30) with one client, which gives plain
latency, then as long with one client per logical CPU at once, which gives
throughput. A request without a JSON-RPC result counts as an error, and the
report marks a method with errors as invalid. The report compares every binary
with the first one, the baseline. A node that exits during the load stops the
run. Nodes keep no traces in memory (`--rpc.block-trace-cache-size 1`), so the
trace methods execute the transactions instead of reading the cache.

The first binary builds the requests from blocks of the database, picked
with `--rpc-seed` (1) from `--rpc-blocks FROM..TO` (a fixed range on mainnet
and testnet, required on integration), plus some older blocks for the read
methods. Only requests the node answers are kept. Old blocks don't change, so
the same seed and range give the same requests on newer snapshots too. Every
other binary must answer all of them before it's measured.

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
  - the results of each scenario that ran
  - `schema_version`, which goes up whenever the format changes
- `report.md`, which is a human-readable summary of the run
- `<label>-rpc.log` holds the output of each node, with `--db`.
- `corpus/<method>.json` holds the requests of each RPC method.

## Running on GCP

The `Benchmark` workflow builds the given refs and runs the harness on a fresh GCP VM. Results are uploaded as an artifact.

```sh
gh workflow run benchmark.yml -f refs=main
gh workflow run benchmark.yml -f refs="main v0.24.3"
gh workflow run benchmark.yml -f refs=main -f starknet_network=sepolia-integration
```

Before the run, the latest snapshot of the chosen Starknet network is unpacked on the VM. Its date goes into the run context.

It needs:

- A service account the workflow can impersonate through [Workload Identity Federation](https://github.com/google-github-actions/auth#setup), with `roles/compute.instanceAdmin.v1`, `roles/compute.osAdminLogin` and `roles/iap.tunnelResourceAccessor`.
- A subnet named `pathfinder-bench-subnet`, whose firewall only allows SSH from IAP (`35.235.240.0/20`).
- Repository variables `BENCHMARK_GCP_WIF_PROVIDER`, `BENCHMARK_GCP_SERVICE_ACCOUNT` and `BENCHMARK_GCP_ZONE`.
- Optionally, secrets `BENCHMARK_ETHEREUM_MAINNET_URL` and `BENCHMARK_ETHEREUM_SEPOLIA_URL` in the `benchmark` environment. Without them the nodes use public endpoints, except on `sepolia-integration`, which needs the Sepolia one.
