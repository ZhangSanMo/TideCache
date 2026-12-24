# TideCache

Windows Cloud Files API (`cldapi.dll` + `cldflt.sys`) HDD-to-SSD tiering cache in Rust. Hot byte ranges hydrate on demand into SSD; cold ranges dehydrate to reclaim space; complete source data lives permanently on HDD.

## Hard invariants

- **Interactive desktop session**: Run `tidecache-cli`, `tidecache-tray`, and all CFAPI integration tests/benchmarks in the user's interactive desktop session (never directly in Session 0). When an automation shell runs in `SessionId == 0`, dispatch CFAPI commands directly via a temporary interactive `ScheduledTask` (see `docs/cfapi-gotchas.md#session-0-restriction`) and clean up the task on exit—never hand the command back to the user.
- **HDD single source of truth**: Preserve cold data on HDD. Flush dirty SSD edits atomically to HDD and confirm `InSync` before any dehydration.
- **TBW discipline**: Reuse existing `.sandbox*` fixtures instead of regenerating large test files; bound read-ahead proportionally (`<= 2× req_len`, max `256 KiB`) and prefer `4 KiB` / `16 KiB` alignment over `64 KiB` on random reads.
- **Sandbox boundary**: Confine unattended tests and benchmarks to `.sandbox*` / `.tidecache_bench_sandbox` directories and clean up temporary mounts and registrations on exit.
- **Closed-loop verification**: Every new IPC action, trigger flag, or health signal needs an end-to-end test driving a live `run_mount_engine` and asserting the observable downstream effect (`/api/status` or disk state), rather than unit-testing `DummyProvider` or flag writes alone.
- **Upgrade & cache compatibility**: Before every upgrade or behavioral change, assess impact on existing `Sync Root` placeholders, hydrated data, and persisted state files (`config.toml`, TBW/heat state). Compatible runtime-only changes upgrade in place after graceful shutdown (`CfDisconnectSyncRoot`). Any breaking change (e.g., Sync Root registration flags, `ProviderId` GUID, `FileIdentity` format, or incompatible state schema) MUST explicitly warn the user first and require confirmation before running a guided migration or clean reset—never silently wipe or break live caches.
- **Phase-gated changes**: Before starting a new phase or major feature, present a short design proposal with checkable acceptance criteria and wait for user approval.

## Context pointers

- **CFAPI & Win32 gotchas** — read [`docs/cfapi-gotchas.md`](docs/cfapi-gotchas.md) before changing Cloud Files calls, running CFAPI tests/benchmarks from Session 0, or editing per-file `CfExecute` locking (`cf_exec_locks`), targeted `invalidate_path`, `PrefetchQueue.active_key` dedup, `CANCEL_FETCH_DATA` ordering, placeholder attributes (`NOT_CONTENT_INDEXED`), sparse-unit WAF accounting, `FILE_FLAG_NO_BUFFERING` I/O, or `Cargo.toml` dependencies under `x86_64-pc-windows-gnu`.
- **Cross-module invariants** — read [`docs/architecture.md`](docs/architecture.md) before changing hydration, write-back timestamps, live reconcile, region/Ghost S3-FIFO eviction, Pin rules, tiered TBW throttling, IPC/discovery, `cold_store_health`, or `reload-rules` semantics.
- **Phase gates & history** — read [`docs/roadmap.md`](docs/roadmap.md) when planning a new phase or checking verified acceptance metrics and known test timing caveats.
- **Phase 8 spec** — read [`docs/phase8-logging-ui-plan.md`](docs/phase8-logging-ui-plan.md) when changing logging, `config.toml`, CLI (`tidecache-cli.exe`), tray daemon (`tidecache-tray.exe`), or isolated `iced` UI (`tidecache-ui.exe`).
- **Process attribution** — read [`docs/process-attribution.md`](docs/process-attribution.md) when changing `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO` callback extraction, `ProcessTracker` / `top_fetch_processes`, or evaluating cold-scan defense boundaries.
- **Zero-TBW cold passthrough (deferred)** — read [`docs/proposal-zero-tbw-cold-passthrough.md`](docs/proposal-zero-tbw-cold-passthrough.md) when evaluating or prototyping symlink/ETW cold-by-default tiering or directory-level `[passthrough]` Junction bypass.
- **Phase 10 core engine optimization (implemented, pending field `diag-bundle`)** — read [`docs/proposal-phase10-core-optimization.md`](docs/proposal-phase10-core-optimization.md) for 10A–10D core mechanism upgrades (async writeback watcher, reconcile lock grading & event-driven HDD `ColdStoreWatcher`, S3-FIFO active-hit boost & orphan-range fallback, priority/coalescing `FetchEngine` + decoupled async `RamReadCache`, non-blocking maintenance workers, and 7×24 polish).

## Build & verify

- Toolchain: `stable-x86_64-pc-windows-gnu` (`%USERPROFILE%\.cargo\bin` on `PATH`).
- Build:
  - Engine + tray: `cargo build --release` -> `target/release/tidecache-cli.exe`, `target/release/tidecache-tray.exe` (`autobins = false`; library crate remains `tidecache`).
  - UI: `cargo build --release --manifest-path ui/Cargo.toml` -> `ui/target/release/tidecache-ui.exe` (`ui/build.rs` embeds `ui/assets/tidecache.ico` as a raw AMD64 COFF `.rsrc` object without `windres.exe`/`rc.exe`; sync to `target/release/tidecache-ui.exe` when packaging).
- Unit tests (0 B disk wear): `cargo test` and `cargo test --manifest-path ui/Cargo.toml`.
- Verify (from an interactive desktop session; if `(Get-Process -Id $PID).SessionId -eq 0`, wrap with the self-cleaning interactive `ScheduledTask` recipe in [`docs/cfapi-gotchas.md`](docs/cfapi-gotchas.md)):
  - `tidecache-cli poc-test --sandbox-dir E:\TideCache\.sandbox_poc --size-mb 1024`
  - `tidecache-cli phase1-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache-cli phase2-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache-cli phase4-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache-cli phase5-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache-cli phase6-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache-cli phase7-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache-cli phase8-test --sandbox-dir E:\TideCache\.sandbox_p8`
  - `tidecache-cli bench --cold-sandbox F:\.tidecache_bench_sandbox --sync-root E:\TideCache\.sandbox_bench_sync --size-mb 256`
