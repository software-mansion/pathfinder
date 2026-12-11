# Benchmark harness

`bench` runs Pathfinder performance benchmarks and records where and how they ran. It is a standalone crate, not part of the Pathfinder workspace.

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
- `--db PATH`: a database, e.g. an unpacked
  [snapshot](https://rpc.pathfinder.swmansion.com/snapshots/latest). Each
  binary starts on its own copy with sync off, which also migrates it. The
  report shows how long until it was ready and the database size. The
  snapshot must not be newer than the oldest binary.
- `--starknet-network NETWORK`: Starknet network of the database: `mainnet` (default),
  `sepolia-testnet` or `sepolia-integration`.
- `--ethereum-url URL`: Ethereum endpoint for the nodes. Defaults to
  `wss://ethereum-rpc.publicnode.com` on mainnet and
  `wss://ethereum-sepolia-rpc.publicnode.com` on testnet. Required on
  integration.
- `--scenarios LIST`: what to run on the database, comma separated. All of
  `startup`, `table-sizes`, `table-growth` and `rpc` by default.

### Database size

`table-sizes` reports how big each table and index is once a binary has
opened the database. A binary that migrates it changes the existing data, so
this shows what a migration does. A binary that doesn't migrate it leaves the
data as in the snapshot. The harness tells them apart by the schema revision
Pathfinder keeps in the database, and reads the sizes with SQLite's `dbstat`,
which reads the whole file.

`table-growth` reports how much each table and index grows per 1000 new
blocks. Each binary syncs 2000 blocks after the end of the database from the
public feeder gateway of its network, which shows how it writes new data, e.g.
a new format for new transactions only. The node keeps going until it's
stopped, so it syncs a few more.

Both compare every binary with the first one, the baseline.

### RPC load

Each JSON-RPC method gets requests of its own, e.g.
`starknet_traceTransaction`. `starknet_getEvents` is measured twice: with
`(address + key)`, one contract's events over 100 blocks, and with
`(key only)`, events from any contract over 1000 blocks. After a warmup each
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

Each run gets its own directory, named after its start time and the binary labels, e.g. `benchmarks/runs/2026-12-07_14-10-22_v0.24.3_vs_main/`:

- `metadata.json`: timestamps, harness commit, binaries, context and the
  machine (OS, CPU, memory, and the GCP machine type and zone when run on GCP).
- `report.md`: the same as Markdown tables.
- `<label>.log`, `<label>-db.log`, `<label>-table-growth.log`, `<label>-rpc.log`:
  output of each node, with `--db`.
- `corpus/<method>.json`: the requests of each RPC method.

## Running on GCP

The `Benchmark` workflow builds the given refs and runs the harness on a fresh
GCP VM. Results are uploaded as an artifact.

```sh
gh workflow run benchmark.yml -f refs=main
gh workflow run benchmark.yml -f refs="main v0.24.3"
gh workflow run benchmark.yml -f refs=main -f starknet_network=sepolia-integration -f ethereum_url=wss://...
```

The VM gets 4 local SSDs in RAID 0, and the latest snapshot of the chosen Starknet
network is unpacked there before the run. Its date goes into the run context.

It needs:

- A service account the workflow can impersonate through
  [Workload Identity Federation](https://github.com/google-github-actions/auth#setup),
  with `roles/compute.instanceAdmin.v1`, `roles/compute.osAdminLogin` and
  `roles/iap.tunnelResourceAccessor`.
- A subnet named `pathfinder-bench-subnet`, whose firewall only allows SSH
  from IAP (`35.235.240.0/20`).
- Repository variables `BENCHMARK_GCP_WIF_PROVIDER`,
  `BENCHMARK_GCP_SERVICE_ACCOUNT` and `BENCHMARK_GCP_ZONE`.
