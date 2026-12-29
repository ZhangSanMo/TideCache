# TideCache

Windows Cloud Files API (`cldapi.dll` + `cldflt.sys`) HDD-to-SSD tiering cache in Rust. Hot byte ranges hydrate on demand into SSD; cold ranges dehydrate to reclaim space; complete source data lives permanently on HDD.

## Hard invariants

- **Interactive desktop session**: Run `tidecache-cli`, `tidecache-tray`, and all CFAPI tests/benchmarks in the user's interactive desktop session. When an automation shell runs in `SessionId == 0`, dispatch CFAPI commands via a temporary self-cleaning interactive `ScheduledTask` (see `docs/cfapi-gotchas.md#session-0-restriction`) and verify captured output before replying.
- **HDD single source of truth**: Preserve cold data on HDD. Flush dirty SSD edits atomically to HDD and confirm `InSync` before any dehydration.
- **TBW discipline**: Reuse existing `.sandbox*` fixtures instead of regenerating large test files; enforce pure `1.0x` on-demand `4 KiB`-aligned SSD hydration (zero SSD speculative read-ahead, ADR-0001), and decouple sequential HDD read-ahead (`512 KiB` slabs) into `RamReadCache`.
- **Sandbox boundary**: Confine unattended tests and benchmarks to `.sandbox*` / `.tidecache_bench_sandbox` directories and remove temporary mounts, VHDXs, and registrations on exit.
- **Closed-loop verification**: Verify every new IPC action, trigger flag, or health signal end-to-end against a live `run_mount_engine`, asserting the observable downstream effect (`/api/status` or disk state).
- **Upgrade & cache compatibility**: Assess impact on existing `Sync Root` placeholders, hydrated data, and persisted state (`config.toml`, TBW/heat/write-alert state) before changing behavior. Apply compatible runtime-only upgrades in place after graceful shutdown (`CfDisconnectSyncRoot`). For any breaking change (Sync Root registration flags, `ProviderId` GUID, `FileIdentity` format, or incompatible state schema), warn the user explicitly and wait for confirmation before migrating or resetting—never silently wipe a live cache.
- **Phase-gated changes**: Present a short design proposal with checkable acceptance criteria and wait for user approval before starting a new phase or major feature.

## Context pointers

- **Domain glossary & ADRs** — read [`GLOSSARY.md`](GLOSSARY.md) and [`docs/adr/`](docs/adr/) for canonical domain terminology and architecture decisions (ADR-0001 pure 1.0x demand hydration + RAM read-ahead, ADR-0002 removing TBW throttling and `[pin]` rules).
- **CFAPI & Win32 gotchas** — read [`docs/cfapi-gotchas.md`](docs/cfapi-gotchas.md) when touching CFAPI callbacks/sizing, Session 0 `ScheduledTask` dispatch, placeholder attributes/enumeration (`PHCM_EXPOSE_PLACEHOLDERS`), `ReadDirectoryChangesW` / `ColdStoreWatcher`, junction flips / `SetWinEventHook`, `FILE_FLAG_NO_BUFFERING`, or GNU toolchain dependency pins.
- **Cross-module invariants** — read [`docs/architecture.md`](docs/architecture.md) when touching hydration/`RamReadCache`, write-back/recovery, live reconcile, S3-FIFO/Disk Guard eviction, Cold-default `EntryController` / `Passthrough Directories` / `Write Alert`, or logging/config/IPC/tray/UI topology.
- **Phase gates & history** — read [`docs/roadmap.md`](docs/roadmap.md) when planning a new phase, checking benchmark baselines, or locating archived proposals in `docs/archive/`.
- **Process attribution** — read [`docs/process-attribution.md`](docs/process-attribution.md) when changing `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO`, Cold-Mode Penetration attribution, or cold-scan defense boundaries.
- **Local agent skills** — stored at `%USERPROFILE%\.agents\skills\<name>\SKILL.md` (outside this repo). Route workflows via `ask-matt`, or read matching skills on demand (e.g., `diagnosing-bugs`, `code-review`, `tdd`, `to-spec`, `to-tickets`, `writing-for-agents`).

## Build & verify

- Toolchain: `stable-x86_64-pc-windows-gnu` (`%USERPROFILE%\.cargo\bin` on `PATH`).
- Build:
  - Engine + tray: `cargo build --release` -> `target/release/tidecache-cli.exe`, `target/release/tidecache-tray.exe` (`autobins = false`; library crate remains `tidecache`).
  - UI: `cargo build --release --manifest-path ui/Cargo.toml` -> `ui/target/release/tidecache-ui.exe` (`ui/build.rs` embeds `ui/assets/tidecache.ico` as a raw AMD64 COFF `.rsrc` object; sync to `target/release/tidecache-ui.exe` when packaging).
- Unit tests (0 B disk wear): `cargo test` and `cargo test --manifest-path ui/Cargo.toml`.
- Live CFAPI suites (interactive desktop session; wrap with the `ScheduledTask` recipe in [`docs/cfapi-gotchas.md`](docs/cfapi-gotchas.md) when `SessionId == 0`):
  - `tidecache-cli scenario-test [--vhdx-sync-root V:\sync_guard] [--gate <1..11>]`
  - `tidecache-cli bench --cold-sandbox F:\.tidecache_bench_sandbox --sync-root E:\TideCache\.sandbox_bench_sync --size-mb 256`
- Release: build both crates into a separate `CARGO_TARGET_DIR` (a running `tidecache-tray.exe` locks `target/release/tidecache-tray.exe`), zip the three exes with `README.md` and `LICENSE` as `TideCache-v<version>-windows-x64.zip`, then create the GitHub Release for the pushed `v<version>` tag and upload the zip via API. Load `GH_TOKEN` from `.env` inside the process (gitignored; never echo it, pass it in argv, or commit it).

## Agent skills

### Issue tracker

Local markdown files under `.scratch/<feature>/` (specs in `spec.md`, tickets in `issues/<NN>-<slug>.md`). See `docs/agents/issue-tracker.md`.

### Triage labels

Default canonical triage roles (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout (`GLOSSARY.md` and `docs/adr/` at repo root). See `docs/agents/domain.md`.
