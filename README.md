# amaru-indexer

A SQLite indexer for Amaru chain data, running as a small read-only companion process
alongside a stock [Amaru](https://github.com/pragma-org/amaru) node. It indexes payment
and stake addresses with their UTxOs into a SQLite database that can be queried read-only
by local tools (wallets, dashboards, the Amaru GUI) while the node keeps syncing.

The indexer never embeds or controls the node: it polls the chain database read-only,
applies new best-chain blocks as they appear, and undoes orphaned ones on fork switches.
The node process stays fully independent — upgrade it, restart it, or kill it without
the indexer caring, and an indexer crash can never take the node down.

Maintained by [JimmyLee16](https://github.com/JimmyLee16). Built on top of
[Amaru](https://github.com/pragma-org/amaru) by PRAGMA (Apache-2.0).

## Requirements

- A stock `amaru` node syncing the network you want to index
  ([upstream releases](https://github.com/pragma-org/amaru/releases)), or at least its
  chain and ledger databases on disk
- That's it — the indexer binary is otherwise self-contained

Because the indexer only depends on the on-disk storage formats rather than the node
itself, it keeps working across node upgrades; a rebuild is only needed when upstream
changes those formats.

## Building

This crate is developed outside the Amaru workspace and depends on Amaru crates through a
pinned git revision (see `Cargo.toml`); they are not published on crates.io. The first
build compiles the storage dependency tree including RocksDB — expect it to take a while.

```console
cargo build --release
```

The toolchain is pinned in `rust-toolchain.toml` (nightly, matching upstream Amaru).

Prebuilt binaries for Windows, Linux (x86_64/ARM64) and macOS are published on the
[releases page](../../releases).

## Usage

```console
# Index continuously alongside an independently running node
amaru-indexer follow --network mainnet --sqlite indexer.mainnet.sqlite

# Build or rebuild the index from an existing ledger without following the chain
amaru-indexer seed --network mainnet --sqlite indexer.mainnet.sqlite --rebuild

# Inspect index metadata and row counts
amaru-indexer verify --sqlite indexer.mainnet.sqlite

# Query reward balance, deposit and delegation of a stake credential
amaru-indexer account --network mainnet --input stake1u8v...

# Export a compressed consistent snapshot of the index
amaru-indexer export-snapshot --sqlite indexer.mainnet.sqlite --output-dir snapshots
```

`follow` reconciles or seeds the index on startup, then polls the chain database
read-only (`--poll-interval-ms`, default 5000). New best-chain blocks are applied as they
appear and orphaned blocks are undone on fork switches, so the index trails the volatile
tip by at most one poll interval. Each block application is a single SQLite transaction,
so killing the process at any time never corrupts the index; restarts catch up within
seconds without a reseed.

The ledger/chain database paths default to the stock node's layout
(`./ledger.<network>.db`, `./chain.<network>.db`); pass `--ledger-dir`/`--chain-dir`
when they live elsewhere.

## Current scope (MVP)

| Capability | Source | Notes |
|---|---|---|
| Live UTxOs per address / stake address / credential | SQLite index | millisecond lookups |
| Lovelace balance aggregation (live/spent counts) | SQLite index | grouped per stake credential across all its addresses |
| Native asset holdings per address, decoded and aggregated | `assets_cbor` blobs already stored per UTxO | raw quantities per (policy, asset name); no decimal/ticker metadata, that is off-chain data |
| Reward balance, stake deposit, pool delegation, DRep delegation | ledger accounts state | point query via `amaru-indexer account`, always tip-accurate |
| Spent status of UTxOs created since the index was built | SQLite index | rows are kept with spent markers |
| Continuous indexing following the chain tip | chain database, read-only | restarts catch up in seconds, no reseed |

Deliberate MVP limitation: the index is seeded from the *current* UTxO set, so it knows
every address that currently holds funds, but not addresses that were emptied before the
seed point. It is not a full-history index.

## What else could be indexed

Everything below is data the node already has locally — either in the chain database
(every block body), the ledger state database, or both. The feasibility notes describe
what an end-user could build on top of this crate's infrastructure, roughly ordered by
increasing cost.

### Tier 1 — cheap extensions of the current design

These reuse data the indexer already parses or the ledger state it already opens.
Mostly new tables or point queries, no architectural change.

| Feature | Data source | Effort notes |
|---|---|---|
| Block feed: recent blocks, height, tx count, size, slot leader | chain database | slot leader also in ledger `slots` column |
| Stake pool directory: params, pledge, cost, margin, relays, reward account, owners | ledger `pools` column | current tip state, point queries or full iteration |
| Pool blocks minted per epoch | ledger `slots` column (`slot_leader` per slot) | aggregate per pool/epoch |
| Treasury / reserves / fee pot | ledger `pots` column | single point read |
| DRep directory and registration state | ledger `dreps` column | governance tip state |
| Active governance proposals | ledger `proposals` column | Conway era |
| CC member state | ledger `cc_members` column | governance tip state |
| Transactions per address *since the index was built* | the spent/produced rows already written | needs a tx hash index table; limited window, grows over time |
| Withdrawals of a stake address (since seed) | transaction bodies in blocks | withdrawals are visible in tx bodies |

### Tier 2 — transaction-level indexing

Explorers center on transactions: hash lookup, inputs/outputs, fees, metadata,
certificates, mint/burn, scripts. All of this is present in block bodies
(`TransactionBody` in amaru-kernel exposes inputs, outputs, fee, validity interval,
certificates, withdrawals, mint, collateral, reference inputs, votes, proposals,
treasury donation, and auxiliary data hash). The cost is architectural:

- a `transactions` table keyed by hash plus junction tables (tx ↔ addresses,
  tx ↔ assets, tx ↔ certificates) — the dominant storage and write-amplification cost
- full-history mode: spent UTxO rows must be kept forever, and the seed must index
  from genesis (or a mithril-bootstrap point) instead of the current UTxO snapshot
- mainnet is billions of transaction-address relationships; expect the database to
  grow from ~5 GB (current-only) to hundreds of GB, and indexing throughput becomes
  the bottleneck rather than disk

This tier covers most of what cardanoscan/cexplorer show for a single transaction
or address history page — but it is a different product than the MVP, closer to a
db-sync-class indexer.

### Tier 3 — derived epoch-level data

| Feature | Data source | Effort notes |
|---|---|---|
| Reward history per stake address per epoch | ledger rules internals | reward distribution is computed at epoch boundaries inside the ledger state transition; only the *current* balance is stored, so history requires observing epoch-boundary calculations or replaying them |
| Pool performance/ROI over time | same as above + `slots` | needs per-epoch aggregation pipeline |
| Delegation history per stake address | certificates in blocks | tier 2 prerequisite for full history; cheap since-seed |
| Epoch summaries (fees, blocks, active stake) | chain + ledger snapshots | moderate |

### Out of scope for a local indexer

These are things explorers show that a local node fundamentally cannot provide,
because the data does not exist on-chain or in the node databases:

- **Off-chain metadata**: token registry entries (ticker, name, decimals, logo),
  pool metadata content (the on-chain certificate only carries a URL + hash;
  explorers fetch and cache the JSON), transaction labels, address tags
  ("Binance", "Minswap"…) — all require external services
- **Market data**: ADA/token prices, fiat conversion, charts
- **Rich APIs and caching layers**: explorers pre-compute leaderboards, richest
  addresses, graphs — possible locally in principle, but it is unbounded product
  work rather than indexing
- **Mempool visibility**: Amaru does not relay or store pending transactions the
  way explorer backends do

## Orientation rule of thumb

- Wallet-style lookups ("my balance, my UTxOs, my rewards, is this tx confirmed"):
  the MVP already covers this.
- "What happened on-chain recently" dashboards: tier 1.
- Full transaction explorer parity: tier 2, a deliberate big investment.
- Analytics over epochs (rewards, pool ROI): tier 3.
- Anything requiring off-chain data: out of scope regardless of indexing effort.

## Platform notes

**Windows**: the pinned Amaru git dependency contains deeply nested conformance test files
(amaru-uplc). Cargo's git checkout can exceed the legacy 260-character path limit when
`CARGO_HOME` sits deep in the filesystem. If `cargo build` fails with `path too long`,
either point `CARGO_HOME` at a short path (e.g. `C:\cgh`) or enable long paths in Windows.
Linux and macOS are unaffected.
