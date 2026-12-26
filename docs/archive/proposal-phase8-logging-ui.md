# Phase 8 Design & Handoff Plan: Logging, Config, Tray Daemon, IPC & Iced UI

> Status: **Implemented, Verified & Archived** (Phases 8A–8D complete; superseded in part by Phases 9–12, e.g., `reconcile.interval_secs = 0`, `%LOCALAPPDATA%\TideCache\state\`, `[entry]`, and `[pin]`-only rules). Active runtime invariants now live in [`../architecture.md`](../architecture.md) and [`../roadmap.md`](../roadmap.md).
> Historical baseline: `main` at `dd4a6b9` (Phase 0–7 complete, 9/9 unit tests + Phase 1/2/4/5/6/7 suites PASS, 0 warnings).
> Decisions locked: **Config file (`config.toml`) is mandatory**; **UI stack is `iced` (native Rust)** isolated from the core daemon.

## 1. Non-Negotiable Constraints

1. **Interactive User Session only (NO Windows Service / Session 0)**: `cldflt.sys` denies hydration with `os error 395` in Session 0. Autostart MUST run in the user's interactive desktop session (`schtasks /IT /RL LIMITED` logon trigger, or `Startup` shortcut).
2. **Never touch HDD power / sleep settings**: No `powercfg`, APM/spindown edits, or periodic `Path::exists()` probes against `cold_store` that would wake a spun-down HDD.
3. **SSD & HDD wear discipline**:
   - No per-read/per-write disk logging on hot I/O paths.
   - Zero heap allocation on disabled log levels (`AtomicU8` level guard inside `tc_log!` before `format!`).
   - Log writer thread blocks on `Condvar::wait` when idle (0 polling wakeups, 0 idle writes).
   - Default log and instance-discovery paths live in `%LOCALAPPDATA%\TideCache\` (never inside `sync_root` or on HDD).
   - Keep `state-persist-interval-secs` (default `1800s`).
4. **Toolchain compatibility (`x86_64-pc-windows-gnu`)**: Core engine/daemon/CLI stay strictly free of MSVC Build Tools, `raw-dylib`/`dlltool.exe`, and async runtimes (`tokio`). Keep `clap` with `default-features = false`.
5. **Single graceful shutdown path**: All exits (tray "Quit Safely", CLI `stop`, HTTP `/api/actions/shutdown`, `Ctrl+C`, `WM_QUERYENDSESSION`/`WM_ENDSESSION`) MUST execute `FetchEngine::shutdown()` -> `WritebackService::stop()` -> `tbw.persist()` -> `heat.save_to_file()` -> `CfDisconnectSyncRoot`.
6. **Crash isolation for `cldflt.sys`**: Hard-killing or panicking an active `CfConnectSyncRoot` provider can leave `WaitReason=Executive` kernel threads until reboot. Never host heavy GUI/GPU driver stacks (`iced`/`wgpu`) inside the provider process.
7. **Phase-gated execution**: Confirm scope and acceptance criteria with the user before implementing each sub-milestone (8A / 8B / 8C / 8D).

## 2. Target Process Topology

| Binary | Subsystem | Role | Key Constraint |
|---|---|---|---|
| `tidecache-cli.exe` | Console | CLI, tests, benchmarks, `status` / `stop` / `trigger` / `autostart` | Zero GUI deps; keeps existing automated tests unchanged |
| `tidecache-tray.exe` | Windows (`#![windows_subsystem = "windows"]`) | **In-process** mount engine + local HTTP/JSON IPC + Win32 `Shell_NotifyIconW` tray | Single provider process (no parent/child kill race); handles `WM_QUERYENDSESSION` + `ShutdownBlockReasonCreate` + `TaskbarCreated` |
| `tidecache-ui.exe` | Windows (`iced`, isolated crate `ui/`) | On-demand native stats & log dashboard talking only to `127.0.0.1` IPC | Closing window exits process (0 idle RAM/GPU); GPU/`wgpu` panic never affects `CfConnectSyncRoot` |

Core modules move into `src/lib.rs` so `tidecache-cli.exe` and `tidecache-tray.exe` share the exact same engine code.

## 3. Existing Metrics Already Available

No core cache rewrite is needed:

| Source | Fields / Methods |
|---|---|
| `FetchEngine::stats()` (`src/fetch_engine.rs`) | `requests`, `aligned`, `seq_coalesced`, `req_bytes`, `xfer_bytes`, `waf()`, `dedup`, `cancel_saved`, `errors`, `cancels` |
| `DirtyTracker` (`src/writeback.rs`) | `writebacks_completed`, `renames_propagated`, `deletes_propagated` (add lightweight `pending_len()` accessor) |
| `TbwBudget` (`src/tbw.rs`) | `today_written()`, `session_written()`, `daily_limit()`, `level()` (`normal` / `soft` / `hard`) |
| `AccessTracker` (`src/eviction.rs`) | `ghost_hits`, `rehydration_churn`, tracked entry counts (`Small` / `Main` / `Ghost`) |
| `EvictionStats` (`src/eviction.rs`) | `total_physical_before`, `total_physical_after`, `evicted_files`, `region_evicted`, `nc_idle_evicted`, `bytes_reclaimed`, `skipped_pinned`, `skipped_dirty`, `skipped_residency`, `skipped_tbw_frozen`, `skipped_small_resident` |
| `ReconcileStats` (`src/reconcile.rs`) | `dirs_added`, `files_added`, `files_updated`, `files_deleted`, `conflicts_preserved`, `errors_skipped` |

## 4. Minimal Dependencies Plan

- **Core crate (`Cargo.toml`)**: add only `serde` (`derive`), `serde_json`, `toml` (pure Rust, zero FFI). Extend `windows 0.58` features with `Win32_UI_Shell`, `Win32_UI_WindowsAndMessaging`, `Win32_Graphics_Gdi` (native tray icon + menus, zero third-party tray crates).
- **UI crate (`ui/Cargo.toml`, Phase 8D only)**: separate Cargo package/member depending on `iced` (isolated so GNU toolchain spikes or binary bloat never block `tidecache` / `tidecache-tray`). Prefer `tiny-skia` software renderer check alongside `wgpu` for maximum Windows 10 driver stability and minimal idle overhead.

## 5. Sub-Milestone Breakdown

### 8A. Structured Logging & Rolling Retention (`src/logging.rs`)

- **Global sink**: `OnceLock<Arc<Logger>>` with:
  - Fixed-capacity in-memory ring buffer (`VecDeque<LogEntry>`, default `1000` entries) for zero-I/O UI/CLI queries.
  - Optional rotating file sink (`--log-file` / `--log-dir`, default `%LOCALAPPDATA%\TideCache\logs\tidecache.log`; `5 MiB × 3`, max `15 MiB` total).
- **Zero-alloc hot path**: `tc_log!(Level::Debug, module, ...)` checks `AtomicU8` level before evaluating `format!`.
- **Idle-silent writer thread**: Blocks on `Condvar::wait` when queue is empty; batches on `wait_timeout(3s)` after new entries arrive; flushes immediately on `WARN`/`ERROR`/shutdown.
- **Error throttling**: Sliding `10s` dedup window keyed by `(module, error_code_or_kind, rel_path)` (ignoring dynamic offsets/lengths), emitting `(suppressed xK)` on window rollover and shutdown.
- **Panic hook**: Register `std::panic::set_hook` to log panic message/location and synchronously flush before exit.
- **Wear-safe levels**:
  - `INFO`: lifecycle (start/stop/disconnect), TBW tier transitions, reconcile summaries, eviction summaries (`evicted > 0`), writeback errors/retries, cold-store errors.
  - `DEBUG`: per-chunk `[FETCH]` / `[DIRTY]` traces (off by default; `--verbose` maps to `--log-level debug` for backward compatibility).
- **Migration**: Replace scattered `verbose` + `eprintln!` calls in `main.rs`, `fetch_engine.rs`, `writeback.rs`, `eviction.rs`, `reconcile.rs`.

### 8B. Config (`config.toml`), Live Metrics & Local HTTP/JSON IPC (`src/config.rs`, `src/metrics.rs`, `src/ipc.rs`)

- **Configuration (`config.toml`)**:
  - Default path: `%APPDATA%\TideCache\config.toml`; explicit override via `--config <path>`.
  - Precedence: **CLI flag > `config.toml` > built-in defaults**.
  - Support `reload-rules` via `RwLock<Arc<RuleEngine>>` (or equivalent atomic swap) without restarting mount.
  - Target schema:
    ```toml
    [mount]
    cold_store = "F:\\Games"
    sync_root = "E:\\TideCacheRoot"
    workers = 4
    random_align_kb = 16
    rules_file = "E:\\TideCache\\rules.toml"

    [writeback]
    enabled = true
    debounce_ms = 1500

    [reconcile]
    interval_secs = 60

    [cache]
    max_cache_mb = 51200
    high_watermark = 85
    low_watermark = 70
    emergency_watermark = 95
    min_residency_secs = 120
    never_cache_idle_secs = 30
    freq_cooldown_ms = 1000
    evict_interval_secs = 10
    heat_state_file = "F:\\Games\\.tidecache_heat.state"
    state_persist_interval_secs = 1800

    [tbw]
    daily_budget_mb = 20480
    state_file = "F:\\Games\\.tidecache_tbw.state"

    [logging]
    level = "info" # error | warn | info | debug
    dir = "%LOCALAPPDATA%\\TideCache\\logs"
    max_file_mb = 5
    max_files = 3
    ```
- **Read-only cache footprint & passive HDD health**:
  - **Never** walk SSD or probe HDD inside status/timeseries handlers.
  - Cache footprint = `last_scanned_physical_bytes + hydrated_since_scan - reclaimed_since_scan` (with `last_scan_ts`).
  - `cold_store_health` = **passively derived** from real `FetchEngine`/`WritebackService`/`Reconcile` I/O errors (`ERROR_PATH_NOT_FOUND`, `ERROR_NOT_READY`, `ERROR_DEV_NOT_EXIST`), auto-recovering on next successful cold I/O.
- **In-memory timeseries ring buffer**: Sample every `10s`, retain `360` points (`1 hour`, ~30 KB RAM, 0 disk I/O): delta hydrated bytes, interval WAF, dirty queue depth, estimated cache bytes, error delta.
- **Transport (single unified layer)**: Lightweight `std::net::TcpListener` bound strictly to `127.0.0.1:0` (ephemeral port, no `tokio`, no firewall prompt, no duplicate Named Pipe).
  - Auth & security: 32-byte random Bearer token per session + strict `Host` check (`127.0.0.1`/`localhost`) against DNS rebinding.
  - Discovery file (written once on start, deleted on exit): `%LOCALAPPDATA%\TideCache\instances\<provider_guid_short>.json` containing `{ pid, sync_root, cold_store, port, token, started_at }`, with stale-PID cleanup on startup.
- **JSON API**:
  - `GET /api/status` (includes `reconcile_running`, `evict_running`, `cold_store_health`, config summary)
  - `GET /api/logs?level=&limit=200&q=`
  - `GET /api/timeseries?window=1h`
  - `GET /api/diag-bundle` (sanitized status + config summary + active rules + last 500 logs)
  - `POST /api/actions/reconcile` & `POST /api/actions/evict` (**non-blocking + single-flight**; ignores duplicate concurrent triggers)
  - `POST /api/actions/reload-rules`
  - `POST /api/actions/shutdown` (triggers unified graceful drain)
- **CLI companions**: `tidecache status [--sync-root ...] [--json]`, `tidecache stop [--sync-root ...]`, `tidecache trigger <reconcile|evict>`.

### 8C. Shared Engine Library, In-Process Win32 Tray & Autostart (`src/lib.rs`, `src/tray.rs`, `src/bin/tidecache-tray.rs`)

- **In-process tray binary**: `tidecache-tray.exe` (`#![windows_subsystem = "windows"]`) runs the mount loop, IPC server, and Win32 tray window in one process.
- **Shutdown & Explorer resilience**:
  - Hidden message window handles `WM_QUERYENDSESSION` / `WM_ENDSESSION`, invokes `ShutdownBlockReasonCreate` during dirty writeback drain, and releases only after `CfDisconnectSyncRoot`.
  - Listens for registered `TaskbarCreated` message to re-add tray icon after `explorer.exe` restart.
- **Tray icon states** (embedded ICOs):
  - **Green**: healthy, `normal` TBW.
  - **Amber**: `soft` TBW throttling, dirty queue flushing, or recent `WARN`.
  - **Red**: `hard` TBW limit, `cold_store_health == degraded/unreachable`, or error state.
- **Tray menu**:
  - Status summary line (`Cache: 12.4 / 50 GB · TBW: 1.2 / 20 GB`)
  - Open Dashboard (spawns `tidecache-ui.exe` with instance discovery path, or focuses existing UI window)
  - Sync Now / Reclaim Space / Reload Rules
  - Open Sync Root / Open Config / Open Log Folder
  - Quit Safely
- **Single-instance integration**: Reuse `InstanceGuard` Named Mutex; second launch opens/focuses `tidecache-ui.exe` via discovery JSON instead of failing cryptically.
- **Autostart**: `tidecache autostart install|uninstall --config <path>` registers standard-user interactive logon task (`schtasks /IT /RL LIMITED`, never Session 0).

### 8D. Native `iced` Stats & Log UI (`ui/` -> `tidecache-ui.exe`)

- **Pre-implementation GNU toolchain spike**: Before writing full UI views, verify `iced` compiles cleanly on `stable-x86_64-pc-windows-gnu` without MSVC Build Tools or `dlltool.exe` errors; prefer `tiny-skia` renderer if `wgpu` pulls incompatible bindings or causes driver overhead.
- **Architecture**: Pure IPC client polling `127.0.0.1` (`status` / `logs` / `timeseries`); pauses polling when minimized/occluded; never reads HDD or Sync Root directly.
- **MVP Views**:
  1. **Overview**: Cache Used / Quota (High/Low/Emergency watermark bar + last exact scan timestamp), TBW Budget (`Normal` / `Soft` / `Hard`), Hit WAF, Dirty Queue Pending, Cold Store Health badge.
  2. **Trends** (Canvas/widget chart from `timeseries`): Hydration bytes/interval, WAF, estimated cache footprint vs watermarks, errors.
  3. **Rules & Heat**: Read-only active `[pin]` / `[never_cache]` rules, `ghost_hits`, `rehydration_churn`, Reload Rules button.
  4. **Logs**: Level filter (`ERROR` / `WARN` / `INFO` / `DEBUG`), substring search, copy/export diagnostic bundle (`/api/diag-bundle`).
  5. **Actions**: Sync Now, Reclaim Space Now, Quit Safely (with in-progress indicators).

## 6. Verification Gates (Phase 8)

1. **Idle zero-wear & zero-wakeup**: Idle 15 min with `INFO` logging; verify log file grows by `0 B`, writer thread has 0 polling CPU wakeups, and `GET /api/status` / `timeseries` trigger 0 HDD opens/reads.
2. **Log rotation, dedup & panic flush**: Burst identical missing-file errors -> verify `(suppressed xK)` and strict `<= 15 MiB` rotation; trigger test panic -> verify crash line persists before exit.
3. **Config precedence**: Verify `CLI flag > config.toml > defaults`, and `tidecache-tray.exe --config <path>` runs with zero positional mount flags.
4. **IPC security & single-flight**: Missing/wrong Bearer token -> `401`; forged `Host` header -> `403`; concurrent `POST /api/actions/reconcile` executes only once.
5. **Shutdown / logoff safety**: Send `WM_QUERYENDSESSION` + `WM_ENDSESSION` while dirty files sit in debounce window -> verify `ShutdownBlockReasonCreate`, full HDD flush, `InSync` restored, clean `CfDisconnectSyncRoot`, exit `0`.
6. **Explorer restart recovery**: Restart `explorer.exe` -> tray icon auto-restores and remains interactive.
7. **UI crash & idle isolation**: Kill `tidecache-ui.exe` mid-use -> `tidecache-tray.exe` stays healthy and continues serving hydrations; close UI -> 0 resident UI RAM/GPU.
8. **UI accuracy**: Match `Cache Used`, `TBW Today`, `WAF`, `wb/ren/del` against `tidecache status --json` and shutdown summary line.
9. **Regression**: `cargo test` and `phase1`/`2`/`4`/`5`/`6`/`7` pass with 0 warnings on `x86_64-pc-windows-gnu`.
