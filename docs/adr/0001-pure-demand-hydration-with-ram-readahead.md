# ADR-0001: Pure On-Demand SSD Hydration with RAM-Only Sequential Read-Ahead

- **Status**: Accepted
- **Date**: 2026-12-26

## Context

TideCache previously performed two layers of sequential read-ahead during CFAPI `FETCH_DATA` callbacks:
1. **RAM read-ahead (`RamReadCache`)**: reading `512 KiB` sequential slabs from HDD into an in-memory LRU cache with async next-slab prefetching.
2. **SSD speculative hydration**: expanding sequential `> 4 KiB` callbacks up to `2× req_len` (capped at `128 KiB`) and writing those speculative bytes to the SSD placeholder.

In addition, the read hot path maintained per-request `ProcessTracker` aggregation, `RequiredLength` size-bucket histograms, and Top-N high-WAF path tables.

## Decision

1. **Remove SSD speculative read-ahead completely.** Keep strict `4 KiB` alignment (exact on-demand hydration, target `WAF = 1.0x`) and rely exclusively on `RamReadCache` to absorb sequential HDD seeks in RAM.
2. **Remove hot-path `ProcessTracker` Top-N aggregation, size-bucket histograms, and Top-N path tracking.** Retain lightweight process/PID attribution solely when `Cold Mode` is active to detect and report **Cold-Mode Penetration** with zero hot-path overhead in Hot Mode.

## Consequences

- **Positive**: Eliminates speculative SSD write amplification (true `1.0x` demand hydration), simplifies `fetch_engine.rs`, and removes mutex/HashMap/string-normalization overhead from every Hot-Mode read callback.
- **Negative**: Sequential cold reads may incur slightly more `FETCH_DATA` round-trips, which are served from `RamReadCache` in memory rather than hitting HDD. Detailed per-bucket WAF histograms and Top-N process/path breakdowns are no longer exported in diagnostics.
