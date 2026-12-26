# TideCache

Windows Cloud Files API (`cldapi.dll` + `cldflt.sys`) HDD-to-SSD tiering cache in Rust. Hot byte ranges hydrate on demand into SSD; cold ranges dehydrate to reclaim space; complete source data lives permanently on HDD.

## Hard invariants

- **Interactive desktop session**: Run `tidecache-cli`, `tidecache-tray`, and all CFAPI tests/benchmarks in the user's interactive desktop session. When an automation shell runs in `SessionId == 0`, dispatch CFAPI commands via a temporary self-cleaning interactive `ScheduledTask` (see `docs/cfapi-gotchas.md#session-0-restriction`) and verify captured output before replying.
- **HDD single source of truth**: Preserve cold data on HDD. Flush dirty SSD edits atomically to HDD and confirm `InSync` before any dehydration.
- **TBW discipline**: Reuse existing `.sandbox*` fixtures instead of regenerating large test files; keep `<= 4 KiB` callbacks at exact `4 KiB` (`1×`, zero backward pad), cap larger sequential SSD speculation (`<= 2× req_len`, max `128 KiB` Normal / `64 KiB` Soft / `0` Hard), and decouple large sequential HDD read-ahead (`512 KiB` slabs) into `RamReadCache`.
- **Sandbox boundary**: Confine unattended tests and benchmarks to `.sandbox*` / `.tidecache_bench_sandbox` directories and remove temporary mounts, VHDXs, and registrations on exit.
- **Closed-loop verification**: Verify every new IPC action, trigger flag, or health signal end-to-end against a live `run_mount_engine`, asserting the observable downstream effect (`/api/status` or disk state).
- **Upgrade & cache compatibility**: Assess impact on existing `Sync Root` placeholders, hydrated data, and persisted state (`config.toml`, TBW/heat/auto-passthrough state) before changing behavior. Apply compatible runtime-only upgrades in place after graceful shutdown (`CfDisconnectSyncRoot`). For any breaking change (Sync Root registration flags, `ProviderId` GUID, `FileIdentity` format, or incompatible state schema), warn the user explicitly and wait for confirmation before migrating or resetting—never silently wipe a live cache.
- **Phase-gated changes**: Present a short design proposal with checkable acceptance criteria and wait for user approval before starting a new phase or major feature.

## Context pointers

- **CFAPI & Win32 gotchas** — read [`docs/cfapi-gotchas.md`](docs/cfapi-gotchas.md) when touching CFAPI callbacks/sizing, Session 0 `ScheduledTask` dispatch, placeholder attributes/enumeration (`PHCM_EXPOSE_PLACEHOLDERS`), `ReadDirectoryChangesW` / `ColdStoreWatcher`, junction flips / `SetWinEventHook` / USN, `FILE_FLAG_NO_BUFFERING`, or GNU toolchain dependency pins.
- **Cross-module invariants** — read [`docs/architecture.md`](docs/architecture.md) when touching hydration/`RamReadCache`, write-back/recovery, live reconcile, S3-FIFO/TBW eviction, Cold-default `EntryController` / Phase 12 smart auto-switch / auto-passthrough, logging/config/IPC/tray/UI topology, or telemetry.
- **Phase gates & history** — read [`docs/roadmap.md`](docs/roadmap.md) when planning a new phase, auditing the 4×3 concurrency matrix, checking benchmark baselines (Phases 0–12), or locating archived proposals in `docs/archive/`.
- **Process attribution** — read [`docs/process-attribution.md`](docs/process-attribution.md) when changing `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO`, `ProcessTracker` / `top_fetch_processes`, or cold-scan defense boundaries.
- **Local agent skills** — stored at `%USERPROFILE%\.agents\skills\<name>\SKILL.md` (outside this repo). Route workflows via `ask-matt`, or read matching skills on demand (e.g., `diagnosing-bugs`, `code-review`, `tdd`, `to-spec`, `to-tickets`, `writing-for-agents`).

## Build & verify

- Toolchain: `stable-x86_64-pc-windows-gnu` (`%USERPROFILE%\.cargo\bin` on `PATH`).
- Build:
  - Engine + tray: `cargo build --release` -> `target/release/tidecache-cli.exe`, `target/release/tidecache-tray.exe` (`autobins = false`; library crate remains `tidecache`).
  - UI: `cargo build --release --manifest-path ui/Cargo.toml` -> `ui/target/release/tidecache-ui.exe` (`ui/build.rs` embeds `ui/assets/tidecache.ico` as a raw AMD64 COFF `.rsrc` object; sync to `target/release/tidecache-ui.exe` when packaging).
- Concurrency matrix gate: When modifying `entry.rs`, `writeback.rs`, `reconcile.rs`, or `auto_passthrough.rs`, audit the **4 × 3 lifecycle-window × game-launch timing matrix** in [`docs/architecture.md`](docs/architecture.md) and [`docs/roadmap.md`](docs/roadmap.md).
- Unit tests (0 B disk wear): `cargo test` and `cargo test --manifest-path ui/Cargo.toml`.
- Live CFAPI suites (interactive desktop session; wrap with the `ScheduledTask` recipe in [`docs/cfapi-gotchas.md`](docs/cfapi-gotchas.md) when `SessionId == 0`):
  - `tidecache-cli poc-test --sandbox-dir E:\TideCache\.sandbox_poc --size-mb 1024`
  - `tidecache-cli phase{1,2,4,5,6,7}-test --sandbox-dir E:\TideCache\.sandbox_poc`
  - `tidecache-cli phase8-test --sandbox-dir E:\TideCache\.sandbox_p8`
  - `tidecache-cli phase11-test`
  - `tidecache-cli scenario-test [--vhdx-sync-root V:\sync_guard] [--gate <1..10>]`
  - `tidecache-cli bench --cold-sandbox F:\.tidecache_bench_sandbox --sync-root E:\TideCache\.sandbox_bench_sync --size-mb 256`
