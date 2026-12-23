# TideCache Cross-Module Invariants

Non-obvious design contracts shared across modules. Consult before changing I/O, eviction, or write-back paths.

## Read & hydration path (`callback.rs` → `fetch_engine.rs`)

- **FFI isolation**: Every `cldflt.sys` callback wraps its body in `catch_unwind` and dispatches work onto the bounded worker pool (`FetchEngine`) so kernel callbacks return immediately.
- **Per-worker pooling**: Each HDD worker owns a reusable `512 KiB` transfer buffer and a bounded open-handle cache (`<= 16` handles, `2 s` TTL + EOF check) to avoid per-request allocation and `CreateFileW` churn while staying fresh across file updates.
- **TBW-bounded read-ahead**: Requests align to `64 KiB`; sequential streaks coalesce up to `1 MiB` extra. Read-ahead disables automatically for `NeverCache` files (`rules.rs`) and whenever `TbwBudget::is_budget_exceeded()` is true (`tbw.rs`).
- **Graceful drain**: `mount` calls `FetchEngine::shutdown()` before `WritebackService::stop()` and `CfDisconnectSyncRoot` so no in-flight IRP is orphaned in `cldflt.sys`.

## Write-back & dual-guard dirty protection (`writeback.rs`, `placeholder.rs`, `callback.rs`)

- **Dirty detection**: `ReadDirectoryChangesW` watches the Sync Root and marks files dirty only when kernel `CF_IN_SYNC_STATE != IN_SYNC` (ignoring hydration writes performed by `cldflt.sys`).
- **Atomic flush**: After `--debounce-ms`, dirty files stream to `.<name>.tidecache.tmp` on HDD, `sync_all()`, atomically rename over the cold target, and restore `InSync` (via `CfSetInSyncState`, or `CfConvertToPlaceholder` for newly created plain files).
- **Dual-guard dehydration**: Both `safe_dehydrate_placeholder` (user-mode eviction) and `notify_dehydrate_callback` (kernel callback) refuse dehydration if a file is tracked dirty, `NotInSync`, or matched by `[pin]`.

## Live reconcile (`reconcile.rs`, `main.rs`)

- **In-process execution**: Live HDD → SSD reconciliation runs inside the connected `mount` process (`--reconcile-interval-secs` / `--reconcile-trigger`) so it owns the `CfConnectSyncRoot` session and shares `DirtyTracker`.
- **Conflict preservation**: If an SSD file is dirty or `NotInSync`, reconcile never overwrites or deletes it even when the HDD copy changed or disappeared.

## Watermark eviction & S3-FIFO (`eviction.rs`, `rules.rs`, `tbw.rs`)

- **Real physical accounting**: Quota checks sum `GetCompressedFileSizeW` across the Sync Root; eviction triggers at `high_watermark` and stops at `low_watermark`.
- **Burst-coalesced S3-FIFO**: `AccessTracker` promotes a file from `Small` to `Main` only when re-accessed after `--freq-cooldown-ms`, keeping one-hit sequential scans in `Small`. Eviction order: `NeverCache` → `Small` → `Main` (lowest `freq`, oldest access first), skipping `Pin`, dirty/`NotInSync`, and files younger than `--min-residency-secs`.
- **Rule precedence**: `[pin]` always overrides `[never_cache]` when a path matches both (`rules.example.toml`).
