# TideCache

Windows Cloud Files API (`cldapi.dll` + `cldflt.sys`) HDD-to-SSD tiering cache in Rust. Hot byte ranges hydrate on demand into SSD; cold ranges dehydrate to reclaim space; complete source data lives permanently on HDD.

## Hard invariants

- **Interactive desktop session**: Run `tidecache` and all integration tests as a standard-user desktop process (never as a Session 0 service or elevated UAC process).
- **HDD single source of truth**: Preserve cold data on HDD. Flush dirty SSD edits atomically to HDD and confirm `InSync` before any dehydration.
- **TBW discipline**: Reuse existing `.sandbox*` fixtures instead of regenerating large test files; bound read-ahead proportionally (`<= 2× req_len`, max `256 KiB`) and prefer `4 KiB` / `16 KiB` alignment over `64 KiB` on random reads.
- **Sandbox boundary**: Confine unattended tests and benchmarks to `.sandbox*` / `.tidecache_bench_sandbox` directories and clean up temporary mounts and registrations on exit.
- **Phase-gated changes**: Before starting a new phase or major feature, present a short design proposal with checkable acceptance criteria and wait for user approval.

## Context pointers

- **CFAPI & Win32 gotchas** — read [`docs/cfapi-gotchas.md`](docs/cfapi-gotchas.md) before changing Cloud Files calls, `CANCEL_FETCH_DATA` ordering, placeholder attributes (`NOT_CONTENT_INDEXED`), sparse-unit WAF accounting, `FILE_FLAG_NO_BUFFERING` I/O, or `Cargo.toml` dependencies under `x86_64-pc-windows-gnu`.
- **Cross-module invariants** — read [`docs/architecture.md`](docs/architecture.md) before changing hydration, write-back timestamps, live reconcile, region/Ghost S3-FIFO eviction, Pin/Never-Cache rules, or tiered TBW throttling.
- **Phase gates & history** — read [`docs/roadmap.md`](docs/roadmap.md) when planning a new phase or checking verified acceptance metrics.
- **Next phase (Phase 8)** — read [`docs/phase8-logging-ui-plan.md`](docs/phase8-logging-ui-plan.md) for the logging, `config.toml`, local HTTP/JSON IPC, in-process Win32 tray daemon (`tidecache-tray.exe`), and isolated `iced` UI (`tidecache-ui.exe`) design & handoff plan.

## Build & verify

- Toolchain: `stable-x86_64-pc-windows-gnu` (`%USERPROFILE%\.cargo\bin` on `PATH`).
- Build: `cargo build --release` (zero warnings expected).
- Unit tests (0 B disk wear): `cargo test` (pure in-memory scheduling, TBW rollover, S3-FIFO, rules, and concurrency fuzzing).
- Verify (from an interactive desktop session, or via `schtasks /IT` when invoked from Session 0):
  - `tidecache poc-test --sandbox-dir E:\TideCache\.sandbox_poc --size-mb 1024`
  - `tidecache phase1-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache phase2-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache phase4-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache phase5-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache phase6-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache phase7-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache bench --cold-sandbox F:\.tidecache_bench_sandbox --sync-root E:\TideCache\.sandbox_bench_sync --size-mb 256`
