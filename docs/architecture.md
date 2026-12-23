# TideCache Cross-Module Invariants

Non-obvious design contracts shared across modules. Consult before changing I/O, eviction, or write-back paths.

## Read & hydration path (`callback.rs` → `fetch_engine.rs`)

- **FFI isolation & ordered cancellation**: Every `cldflt.sys` callback wraps its body in `catch_unwind` and dispatches work onto the bounded worker pool (`FetchEngine`). `submit()` and `cancel_range()` share a monotonic `event_seq`; mid-transfer abort only skips **speculative tail chunks** beyond `required_end` for cancels newer than `job.submit_seq`, ensuring reused `TransferKey` values never stall fresh `FETCH_DATA` requests.
- **Per-worker pooling**: Each HDD worker owns a reusable `512 KiB` transfer buffer and a bounded open-handle cache (`<= 16` handles, `2 s` TTL + EOF check) to avoid per-request allocation and `CreateFileW` churn while staying fresh across file updates.
- **Adaptive alignment & proportional TBW-bounded read-ahead**: Random first reads align to `--random-align-kb` (default `16 KiB`), sequential streaks (`streak >= 2`) align to `64 KiB` with proportional read-ahead (`<= 2× req_len`, capped at `256 KiB` in Normal / `64 KiB` in Soft TBW); `NeverCache` files (`rules.rs`) and Hard TBW mode (`tbw.rs`) drop alignment to `4 KiB` (NTFS cluster) with zero read-ahead. Active `in_flight` ranges trim overlapping speculative tails, and the `512 KiB` transfer loop aborts mid-transfer on `CANCEL_FETCH_DATA`.
- **Graceful drain**: `mount` calls `FetchEngine::shutdown()` before `WritebackService::stop()` and `CfDisconnectSyncRoot` so no in-flight IRP is orphaned in `cldflt.sys`.

## Write-back & dual-guard dirty protection (`writeback.rs`, `placeholder.rs`, `callback.rs`)

- **Dirty detection**: `ReadDirectoryChangesW` watches the Sync Root and marks files dirty only when kernel `CF_IN_SYNC_STATE != IN_SYNC` (ignoring hydration writes performed by `cldflt.sys`).
- **Atomic flush**: After `--debounce-ms`, dirty files stream to `.<name>.tidecache.tmp` on HDD, preserve the SSD file's `LastWriteTime` (`File::set_modified`) before `sync_all()` + atomic rename (preventing false `reconcile` dehydration), and restore `InSync` (via `CfSetInSyncState`, or `CfConvertToPlaceholder` for newly created plain files).
- **Dual-guard dehydration**: Both `safe_dehydrate_placeholder` (user-mode eviction) and `notify_dehydrate_callback` (kernel callback) refuse dehydration if a file is tracked dirty, `NotInSync`, or matched by `[pin]`.

## Live reconcile (`reconcile.rs`, `main.rs`)

- **In-process execution**: Live HDD → SSD reconciliation runs inside the connected `mount` process (`--reconcile-interval-secs` / `--reconcile-trigger`) so it owns the `CfConnectSyncRoot` session and shares `DirtyTracker`.
- **Conflict preservation**: If an SSD file is dirty or `NotInSync`, reconcile never overwrites or deletes it even when the HDD copy changed or disappeared.

## Watermark eviction & S3-FIFO (`eviction.rs`, `rules.rs`, `tbw.rs`)

- **Real physical accounting & delta-gated scans**: Periodic eviction skips full `GetCompressedFileSizeW` directory walks when zero new bytes were hydrated since the last scan and no `NeverCache` file is idle (with a 5-min safety rescan). Watermark eviction triggers at `high_watermark` and stops at `low_watermark`.
- **Proactive `NeverCache` & region-level S3-FIFO**: `NeverCache` files dehydrate proactively after `--never-cache-idle-secs` (even below high watermark). Large files (`>= 64 MiB`) track `16 MiB` region heat and dehydrate cold regions partially via `CfDehydratePlaceholder(offset, len)` without wiping hot regions. `AccessTracker` includes a bounded Ghost queue (re-accessed evicted items promote straight to `Main`) and optional HDD-side heat persistence (`--heat-state-file`).
- **Tiered TBW protection**: `TbwBudget` applies 70% Soft throttling (`64 KiB` read-ahead cap, `2× min_residency_secs`) and 100% Hard throttling (`4 KiB` alignment, zero read-ahead, routine eviction frozen below `--emergency-watermark`).
- **Anti-indexer & dual-disk lifespan guards**: Placeholders apply `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED` across create, update, and convert; eviction skips `< 4 KiB` MFT-resident files and symlinks/junctions with per-file fault tolerance; periodic HDD heat-state persistence is throttled by `--state-persist-interval-secs` (default `1800s`) so spun-down HDDs are not woken on every eviction tick.
- **Process & session safety (`sync_root.rs`, `main.rs`)**: `CF_POPULATION_POLICY_ALWAYS_FULL` prevents root-level new-file deadlocks; `InstanceGuard` (Named Mutex) blocks duplicate mounts on the same Sync Root; `SetConsoleCtrlHandler` triggers full `FetchEngine::shutdown()` → `WritebackService::stop()` final dirty drain → state persist → `CfDisconnectSyncRoot`.
- **Rule precedence**: `[pin]` always overrides `[never_cache]` when a path matches both (`rules.example.toml`); path prefixes enforce segment boundaries (`log` matches `log\...`, never `login.dll`).

## IPC, health & rules hot-reload (`ipc.rs`, `metrics.rs`, `engine.rs`, `tray.rs`, `ui/src/main.rs`)

- **`reload-rules` request-result contract**: `RuntimeMetrics::has_rules_file` gates `POST /api/actions/reload-rules` (`409 Conflict` when unset). Accepted reloads return `202` with `prev_seq`; `engine.rs` increments `rules_reload_seq` and writes `last_rules_reload_error` (`None` on success, error message on failure while keeping the previous `SharedRules` snapshot). The UI waits for `rules_reload_seq > prev_seq` before confirming success.
- **Passive `cold_store_health`**: `FetchEngine` and `DirtyTracker` (write-back flush and delete propagation) share a `set_cold_health_cb` wired to `RuntimeMetrics::record_cold_io_ok` / `record_cold_io_err`; `reconcile` reports `Degraded` on `errors_skipped > 0`. Status and timeseries handlers perform zero HDD probes.
- **Discovery & timeseries contract**: `find_active_discovery` verifies PID liveness (`OpenProcess` + `GetExitCodeProcess`) and removes stale discovery JSON files automatically. `GET /api/timeseries` accepts both `?window=` (`5m`/`10m`/`15m`/`30m`/`1h`) and `?limit=`.
- **Tray shutdown drain**: `WM_QUERYENDSESSION` registers `ShutdownBlockReasonCreate` before returning `LRESULT(1)`, holding the block until `engine_handle.join()` completes inside `WM_ENDSESSION`.

## Upgrade & Existing Cache Compatibility Contract

- **Compatible (in-place) upgrades**: Changes confined to in-memory runtime scheduling (alignment/read-ahead policy, write-back lock probing/backoff, eviction scoring, IPC/UI/telemetry) keep existing `Sync Root` placeholders, hydrated SSD extents, and HDD data intact. Always stop the running instance gracefully (IPC `shutdown` / tray safe exit so `WritebackService` drains dirty files and `CfDisconnectSyncRoot` completes cleanly) before replacing binaries; never `TerminateProcess` while `CfExecute` is active.
- **Incompatible (breaking) upgrades**: Changes to `CF_SYNC_REGISTRATION` / `CF_SYNC_POLICIES`, deterministic `ProviderId` GUID derivation, placeholder `FileIdentity` encoding, or breaking `config.toml` / state-file schemas require:
  1. Explicitly notifying the user of the incompatibility, affected paths, and whether hydrated cache or dirty files are impacted.
  2. Waiting for user confirmation before performing either a safe migration (drain dirty files → unregister/re-register or re-stamp) or a clean cache reset (ensure zero `NOT_IN_SYNC` dirty files first, then clear/re-reconcile `Sync Root`).
- **Dirty-file safety gate**: Never clear or recreate a `Sync Root` while `NOT_IN_SYNC` / un-flushed dirty files exist; flush and verify `InSync` on HDD first.

## Diagnostic Telemetry & Optimization Feedback Loop (`ipc.rs`, `metrics.rs`, `fetch_engine.rs`, `writeback.rs`)

Diagnostic bundles (`diag-bundle.json`) and logs should expose zero-extra-disk-I/O counters sufficient to separate **real physical waste** from **accounting artifacts** without guesswork:

- **Hydration / WAF attribution**:
  - `RequiredLength` size-bucket histogram (`<=4K`, `4K-16K`, `16K-64K`, `64K-256K`, `>256K`) with per-bucket `req_bytes` and `xfer_bytes` (separates true sequential reads from 4 KiB sparse/`mmap` amplification).
  - WAF breakdown counters: alignment-padding bytes vs. speculative read-ahead bytes vs. overlap/re-transfer bytes (detects repeated writes inside the same 64 KiB window).
  - Bounded Top-N hot/high-WAF relative paths (e.g., top 10 by `xfer_bytes` and extra amplified bytes) to pinpoint which game assets (`.wad`, `.pak`, etc.) drive TBW.
  - `OptionalLength` presence/total from `CF_CALLBACK_PARAMETERS.FetchData` to observe kernel read-ahead hints.
  - Per-interval `req_bytes_delta` and `req_count_delta` in `TimeSeriesPoint` alongside `hydrated_delta_bytes` and `interval_waf`.
- **Write-back efficiency attribution**:
  - Separate `wb_deferred_locked` (skipped pre-copy due to `ERROR_SHARING_VIOLATION` / `os error 32` while an app holds the file open) from real `wb_errors` (HDD I/O, permission, or unexpected CFAPI failures).
  - Track `wb_bytes_written` and `wb_copy_aborted_toctou` (`ModifiedDuringFlush` count) so wasted HDD copies/fsyncs are immediately visible.
  - Never attribute local SSD sharing violations (`0x80070020` / `os error 32`) on `sync_path` to `cold_store_health = degraded`.
- **Active runtime config snapshot**: Include effective runtime parameters (`random_align_kb`, `workers`, `debounce_ms`, `min_residency_secs`, `reconcile_interval_secs`) in `StatusSnapshot` / `diag-bundle.json` so every bundle is self-describing.

