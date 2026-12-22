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

With `--db`, every binary gets its own copy of the database, and runs all scenarios that need one on it.
It migrates the copy once, when it first opens it.

### Sync

`sync` measures how fast Pathfinder syncs new blocks.
In this scenario, Pathfinder syncs 2000 blocks after the snapshot, from the public feeder gateway.
The time starts once the node is ready, so its start is left out.
The report shows the time, and the blocks and transactions per second.

### RPC load

Measures how fast Pathfinder answers JSON-RPC requests, method by method.

Each method runs for 30 s after a 10 s warmup, twice:
- with one client, which gives its latency (p50, p99),
- with one client per CPU at once, which gives its throughput (requests per second).

Requests are built from blocks sampled from `--rpc-blocks` with `--rpc-seed`, and saved in `corpus/`.
Every binary gets the same requests, and must answer all of them.
Old blocks don't change, so the same seed and range give the same requests on newer snapshots.

`starknet_getEvents` is measured twice, with an address and key filter over 100 blocks, and with a key only filter over 1000 blocks.
Traces aren't cached (`--rpc.block-trace-cache-size 1`), so the trace methods execute the transactions.
A request without a result counts as an error, and the report marks a method with errors as invalid.

### Disk usage

Measures how much disk Pathfinder's database takes.

It has two scenarios:
- `table-sizes`, the size of each table and index once Pathfinder has opened the snapshot, so a migration shows up as a change,
- `table-growth`, how much each table and index grows per 1000 blocks, while `sync` syncs new blocks, so it needs `sync` too.

A table can shrink, since the node also prunes old trie state, so some values can be negative.

### Compilation

`compile` reports how long `pathfinder compile` takes to compile a Sierra class to CASM.
It uses seven mainnet classes, downloaded from the mainnet feeder gateway:
- OpenZeppelin account,
- AVNU exchange,
- STRK token (StarkGate),
- Ekubo core,
- Braavos account,
- Argent account,
- Starknet staking.

Each class is compiled 2 times unmeasured, then 10 times measured.
The report shows the median and the standard deviation.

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
- `<label>-open.log`, `<label>-sync.log` and `<label>-rpc.log` hold the
  output of each node, with `--db`. A migration is in `<label>-rpc.log`, or in
  `<label>-open.log`, which is only written if the RPC load didn't run or failed.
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
