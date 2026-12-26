# TideCache

Windows Cloud Files API (`cldapi.dll` + `cldflt.sys`) HDD-to-SSD tiering cache in Rust. Hot byte ranges hydrate on demand into SSD; cold ranges dehydrate to reclaim space; complete source data lives permanently on HDD.

## Hard invariants

- **Interactive desktop session**: Run `tidecache-cli`, `tidecache-tray`, and all CFAPI tests/benchmarks in the user's interactive desktop session. When an automation shell runs in `SessionId == 0`, dispatch CFAPI commands directly via a temporary self-cleaning interactive `ScheduledTask` (see `docs/cfapi-gotchas.md#session-0-restriction`) and verify the captured output before replying.
- **HDD single source of truth**: Preserve cold data on HDD. Flush dirty SSD edits atomically to HDD and confirm `InSync` before any dehydration.
- **TBW discipline**: Reuse existing `.sandbox*` fixtures instead of regenerating large test files; bound read-ahead proportionally (`<= 2× req_len`, max `256 KiB`) and prefer `4 KiB` / `16 KiB` alignment over `64 KiB` on random reads.
- **Sandbox boundary**: Confine unattended tests and benchmarks to `.sandbox*` / `.tidecache_bench_sandbox` directories and clean up temporary mounts and registrations on exit.
- **Closed-loop verification**: Every new IPC action, trigger flag, or health signal needs an end-to-end test driving a live `run_mount_engine` and asserting the observable downstream effect (`/api/status` or disk state), rather than unit-testing `DummyProvider` or flag writes alone.
- **Upgrade & cache compatibility**: Before every upgrade or behavioral change, assess impact on existing `Sync Root` placeholders, hydrated data, and persisted state files (`config.toml`, TBW/heat state). Compatible runtime-only changes upgrade in place after graceful shutdown (`CfDisconnectSyncRoot`). Any breaking change (e.g., Sync Root registration flags, `ProviderId` GUID, `FileIdentity` format, or incompatible state schema) MUST explicitly warn the user first and require confirmation before running a guided migration or clean reset—never silently wipe or break live caches.
- **Phase-gated changes**: Before starting a new phase or major feature, present a short design proposal with checkable acceptance criteria and wait for user approval.

## Context pointers

- **CFAPI & Win32 gotchas** — read [`docs/cfapi-gotchas.md`](docs/cfapi-gotchas.md) for Session 0 interactive `ScheduledTask` dispatch (`explorer.exe` owner fallback), `CfExecute` sizing/`cf_exec_locks`, `CANCEL_FETCH_DATA` ordering, placeholder attributes, sparse-unit WAF, `ReadDirectoryChangesW` / `ColdStoreWatcher` rules, `FSCTL_SET_REPARSE_POINT` / `SetWinEventHook`, `FILE_FLAG_NO_BUFFERING`, and `x86_64-pc-windows-gnu` dependency pins.
- **Cross-module invariants** — read [`docs/architecture.md`](docs/architecture.md) for Cold-default `EntryController` (three-path validation, policy arbitration, foolproofing gates), hydration/`RamReadCache`, targeted invalidation, write-back/`SelfWriteSuppressor`, live reconcile, S3-FIFO/heat-state defaults, tiered TBW throttling, IPC (`reload-rules`, `set-mode`), `cold_store_health`, and telemetry.
- **Phase gates & history** — read [`docs/roadmap.md`](docs/roadmap.md) when planning a new phase, checking verified acceptance/benchmark baselines (Phases 0–12, including the 4×3 lifecycle-window × game-launch concurrency matrix), or locating archived proposals in `docs/archive/`.
- **Phase 8 spec** — read [`docs/phase8-logging-ui-plan.md`](docs/phase8-logging-ui-plan.md) when changing logging, `config.toml`, `tidecache-cli.exe`, `tidecache-tray.exe`, or `tidecache-ui.exe`.
- **Process attribution** — read [`docs/process-attribution.md`](docs/process-attribution.md) when changing `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO` callback extraction, `ProcessTracker` / `top_fetch_processes`, or cold-scan defense boundaries.
- **Local agent skills** — stored at `%USERPROFILE%\.agents\skills\<name>\SKILL.md` (not under this repo). Check `ask-matt` to route workflows, or read matching skills on demand (e.g., `diagnosing-bugs`, `code-review`, `tdd`, `to-spec`, `to-tickets`, `writing-for-agents` when editing docs/skills).

## Build & verify

- Toolchain: `stable-x86_64-pc-windows-gnu` (`%USERPROFILE%\.cargo\bin` on `PATH`).
- Build:
  - Engine + tray: `cargo build --release` -> `target/release/tidecache-cli.exe`, `target/release/tidecache-tray.exe` (`autobins = false`; library crate remains `tidecache`).
  - UI: `cargo build --release --manifest-path ui/Cargo.toml` -> `ui/target/release/tidecache-ui.exe` (`ui/build.rs` embeds `ui/assets/tidecache.ico` as a raw AMD64 COFF `.rsrc` object without `windres.exe`/`rc.exe`; sync to `target/release/tidecache-ui.exe` when packaging).
- Concurrency matrix gate: Whenever modifying `entry.rs`, `writeback.rs`, `reconcile.rs`, or `auto_passthrough.rs`, audit the **4 × 3 lifecycle-window × game-launch timing matrix** (startup pre-reconcile, `Cold -> Hot` align, idle `Hot -> Cold` flush, update-retreat `Hot -> Cold` × game launched before / during / after each window) documented in [`docs/architecture.md`](docs/architecture.md) and [`docs/roadmap.md`](docs/roadmap.md).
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
  - `tidecache-cli phase11-test`
  - `tidecache-cli scenario-test [--vhdx-sync-root V:\sync_guard] [--gate <1..10>]`
  - `tidecache-cli bench --cold-sandbox F:\.tidecache_bench_sandbox --sync-root E:\TideCache\.sandbox_bench_sync --size-mb 256`
