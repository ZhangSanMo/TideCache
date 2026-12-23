# Phase 8 Design & Handoff Plan: Logging, Background Daemon, System Tray & Stats UI

> Target branch baseline: `main` at `dd4a6b9` (Phase 0–7 complete, 9/9 unit tests + Phase 1/2/4/5/6/7 integration & stress suites all PASS, 0 warnings).
> This document is a self-contained handoff spec for implementing Phase 8 in a new session.

## 1. Non-Negotiable Constraints (Carry Over)

1. **Interactive User Session only (NO Windows Service / Session 0)**: `cldflt.sys` denies hydration with `os error 395` in Session 0. Background autostart MUST run in the user's interactive desktop session (e.g., Task Scheduler logon trigger with `/IT /RL LIMITED`, or `HKCU\...\Run` / Startup folder).
2. **Never touch HDD power / sleep settings**: Do not call `powercfg`, change APM/spindown timeouts, or alter OS disk power policies. Respect the user's own HDD configuration.
3. **SSD & HDD wear discipline**:
   - No per-read/per-write disk logging on hot I/O paths.
   - Buffer logs in memory and flush on interval, size threshold, `WARN`/`ERROR`, or graceful shutdown.
   - Keep `state-persist-interval-secs` (default `1800s`) so idle periods generate zero unnecessary writes.
4. **Toolchain compatibility (`x86_64-pc-windows-gnu`)**: Avoid dependencies requiring MSVC Build Tools or `raw-dylib`/`dlltool.exe` (keep `clap` with `default-features = false`).
5. **Single source of truth for shutdown**: All exits (tray "Exit", CLI `stop`, `Ctrl+C`, `CTRL_BREAK`, logoff, OS shutdown) MUST flow through the existing graceful drain path (`FetchEngine::shutdown()` -> `WritebackService::stop()` -> `tbw.persist()` -> `heat.save_to_file()` -> `CfDisconnectSyncRoot`).
6. **Phase-gated implementation**: Before writing code for each sub-milestone (8A / 8B / 8C / 8D), confirm scope and acceptance criteria with the user.

## 2. Existing Metrics Already Available in Code

No core cache rewrite is needed — the engine already exposes live counters:

| Source | Fields / Methods |
|---|---|
| `FetchEngine::stats()` (`src/fetch_engine.rs`) | `requests`, `aligned`, `seq_coalesced`, `req_bytes`, `xfer_bytes`, `waf()`, `dedup`, `cancel_saved`, `errors`, `cancels` |
| `DirtyTracker` (`src/writeback.rs`) | `writebacks_completed`, `renames_propagated`, `deletes_propagated`, current dirty/pending queue depth (add a lightweight `pending_len()` accessor if needed) |
| `TbwBudget` (`src/tbw.rs`) | `today_written()`, `daily_limit()`, `level()` (`normal` / `soft` / `hard`) |
| `AccessTracker` (`src/eviction.rs`) | `ghost_hits`, `rehydration_churn`, tracked entry counts (`Small` / `Main` / `Ghost`) |
| `EvictionStats` (`src/eviction.rs`) | `total_physical_before`, `total_physical_after`, `evicted_files`, `region_evicted`, `nc_idle_evicted`, `bytes_reclaimed`, `skipped_pinned`, `skipped_dirty`, `skipped_residency`, `skipped_tbw_frozen`, `skipped_small_resident` |
| `ReconcileStats` (`src/reconcile.rs`) | `dirs_added`, `files_added`, `files_updated`, `files_deleted`, `conflicts_preserved`, `errors_skipped` |

## 3. Recommended Sub-Milestone Breakdown

### 8A. Structured Logging & Rolling Retention (`src/logging.rs`)

- **Dual sink**:
  - **In-memory ring buffer** (e.g., last 500–1000 structured entries) so the UI can display live/recent logs with **zero disk I/O**.
  - **Optional rotating file sink** (`--log-file` or `--log-dir`, e.g., daily or `5 MiB × 3` rotation, max `15 MiB` total).
- **Log levels**: `ERROR`, `WARN`, `INFO`, `DEBUG` (`--log-level`, default `INFO`).
- **Wear-safe policy**:
  - At `INFO`: only lifecycle events (start/stop/disconnect), TBW tier transitions (`SOFT`/`HARD`), reconcile summaries, eviction summaries (when `evicted > 0`), writeback errors/retries, and missing cold-source errors.
  - Per-chunk `[FETCH]` / `[DIRTY]` events stay at `DEBUG` (disabled by default in production).
  - Flush asynchronously/batched (e.g., every 2–5s when dirty, or immediately on `ERROR`/`WARN` and shutdown).
- **Error-throttling**: Deduplicate repeated identical errors (e.g., missing HDD file spammed by an app) within a short window (`N` seconds) with a `(suppressed xK)` counter to avoid log storms.

### 8B. Local Status Snapshot & Control IPC (`src/ipc.rs`)

- **Transport**: Prefer **Win32 Named Pipe** (`\\.\pipe\tidecache-<provider_guid_short>`) with current-user DACL — zero open TCP port, zero firewall prompt, works cleanly across CLI / Tray / UI.
- **Alternative (if browser UI is chosen)**: Loopback HTTP server bound strictly to `127.0.0.1:<port>` with random ephemeral port + token or fixed configurable port.
- **Core JSON endpoints / commands**:
  - `status`: uptime, `sync_root`, `cold_store`, `fetch` stats, `writeback` stats + dirty count, `tbw` budget/level, `cache` footprint & eviction counts, `reconcile` last summary, current rules summary.
  - `logs?limit=200&level=info`: read directly from the in-memory ring buffer (0 disk writes).
  - `timeseries?window=1h`: lightweight in-memory ring buffer sampled every 5–10s (bytes hydrated, WAF, dirty count, cache used MB, errors) for UI charts.
  - `actions`: `reconcile_now`, `evict_now`, `reload_rules` (optional), `shutdown` (reuses graceful drain).
- **Safety**: `status`, `logs`, and `timeseries` are strictly read-only and never trigger HDD I/O or wake idle disks.
- **CLI companion**: `tidecache status` queries the running instance and prints a compact summary (or JSON via `--json`).

### 8C. Background Execution & System Tray (`src/tray.rs` or thin companion)

- **Headless / no-console mode**: Provide a clean way to launch without a visible console window (either `#![windows_subsystem = "windows"]` wrapper binary `tidecache-tray.exe` or a separate launcher targeting `tidecache.exe mount ...` with `CREATE_NO_WINDOW`). Keeping `tidecache.exe` as a console CLI makes debugging and automated tests painless!
- **Autostart**: Standard-user interactive session registration (e.g., `Startup` shortcut or Task Scheduler `/IT /RL LIMITED` on logon — **never** Session 0 Service).
- **Tray icon states**:
  - Green: healthy, idle/running (`normal` TBW)
  - Amber: `SOFT` TBW throttling, dirty queue flushing, or recent `WARN`
  - Red: `HARD` TBW limit reached, cold store unreachable, or disconnected/crashed
- **Minimal tray menu**:
  - Status line (e.g., `Cache: 12.4 / 50 GB · TBW: 1.2 / 20 GB`)
  - Open Stats Dashboard
  - Sync Now (`reconcile_now`)
  - Reclaim Space (`evict_now`)
  - Open Sync Root / Open Log Folder
  - Quit Safely (triggers graceful drain and waits for completion)
- **Single-instance integration**: Reuse existing `InstanceGuard` Named Mutex; starting a second instance focuses the existing dashboard or prints a friendly message instead of failing cryptically.

### 8D. Stats UI & Control Dashboard

Choose one stack based on binary size and maintenance preference (all compatible with `x86_64-pc-windows-gnu`):

| Option | Pros | Trade-offs |
|---|---|---|
| **A. Built-in local Web UI (`127.0.0.1`)** *(lowest friction)* | Single static HTML/JS/CSS embedded via `include_str!`, ~0 extra binary bloat, works with zero WebView2/GUI deps, easy rich charts | Opens in user's browser; needs token/localhost guard |
| **B. `eframe` / `egui` native window** | True standalone desktop app, tiny memory, zero browser dependency | Check `x86_64-pc-windows-gnu` OpenGL/wgpu build cleanly; slightly heavier UI polish effort |
| **C. Tauri / WebView2** | Best polished native look | Requires MSVC/WebView2 toolchain considerations and bigger build pipeline |

**Recommended MVP views**:
1. **Overview Cards**: Cache Used / Quota (with High/Low/Emergency watermark bar), Today's TBW Budget (`Normal` / `Soft` / `Hard`), Hit WAF, Dirty Queue Pending, Errors.
2. **Real-Time Trends** (from in-memory ring buffer, 0 disk I/O): Hydration bytes/sec, WAF over time, Cache footprint vs watermarks, Writeback activity.
3. **Rule Inspector**: Read-only view of active `[pin]` / `[never_cache]` rules and `ghost_hits` / `rehydration_churn`.
4. **Logs Viewer**: Filter by level (`ERROR` / `WARN` / `INFO` / `DEBUG`), search, copy/export diagnostic bundle.
5. **Quick Actions**: Reconcile Now, Reclaim Space Now, Quit Safely.

## 4. Planned Verification Gates (Phase 8)

1. **Zero-spam & wear check**: Run idle for 10+ minutes with `INFO` logging enabled; verify log file grows by `0 B` (or heartbeat-only if opted in) and in-memory `logs` endpoint works with 0 disk writes.
2. **Log rotation & error dedup**: Emit burst repeated missing-file errors; verify `(suppressed xK)` throttling and strict max-size rotation (`<= 15 MiB`).
3. **IPC security & read-only check**: Verify `status` / `logs` / `timeseries` return valid JSON without triggering HDD reads or waking disk activity.
4. **Tray & graceful quit**: Trigger "Quit Safely" while dirty files are queued in debounce window; verify all dirty files flush to HDD, `InSync` is restored, and process exits with `0` and no orphan tray icon.
5. **UI accuracy**: Compare displayed `Cache Used`, `TBW Today`, `WAF`, `wb/ren/del` against `tidecache status --json` and the shutdown summary line.
6. **Regression**: Keep `cargo test` (9/9) and `phase1`/`2`/`4`/`5`/`6`/`7` green with 0 warnings.

## 5. First Prompt Suggestion for the New Session

> 请先阅读 `AGENTS.md` 和 `docs/phase8-logging-ui-plan.md`。按 Phase 8 计划，先给我确认 **8A（结构化日志 + 内存环形缓冲 + 轮转）** 和 **8B（本地 IPC 状态快照 + `tidecache status`）** 的最小实现方案，UI 技术栈我选 [A: 内置本地 Web UI / B: egui 原生 / C: 其他]，确认后再动手写代码。
