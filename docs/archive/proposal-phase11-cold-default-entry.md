# Phase 11 Proposal: Cold-Default Entry & Config-Driven Zero-TBW Updates

Status: **Implemented, Verified & Archived** (2026-12-25, Phases 11A + 11B + 11C + Cold/Hot Foolproofing Hardening). Active runtime invariants now live in [`../architecture.md`](../architecture.md) and [`../roadmap.md`](../roadmap.md).

## Problem & Design Goal

Under CFAPI (`cldflt.sys`), writes into `sync_root` land directly on SSD before `WritebackService` flushes them to HDD. Game/app updates, integrity checks, and background downloads through `sync_root` therefore incur unnecessary SSD TBW, while manually switching launchers to HDD paths is tedious.

**Goal**: Adopt a **single, unified three-path product model** (no legacy dual-mode baggage in config/tray/UI) that is **100% application-agnostic**:
1. Updates, integrity checks, and idle scans hit **HDD directly (`0 B` SSD TBW)** by default without manual toggling or per-app/per-launcher adapters.
2. Active runs switch to **SSD CFAPI** transparently in sub-millisecond time without breaking open handles or anti-cheat.
3. Every operational edge case ("杂事" — internal updaters, exit cooldowns, pure-cold subdirs, optional USN acceleration) is controlled explicitly by declarative `config.toml` fields rather than opaque heuristics.

## Hardware PoC Baselines (Verified on Win10 19045, `F:` HDD ↔ `E:` NVMe)

All three OS primitives were verified on the target host in isolated `.sandbox*` fixtures (zero leftover mounts/tasks):

1. **In-place atomic Junction flip (`FSCTL_SET_REPARSE_POINT`, same `IO_REPARSE_TAG_MOUNT_POINT`)**: 100 flips (`F:` ↔ `E:`) under 4-thread concurrent reads (`101,434` reads) completed with **`0` errors**, **`P50 = 107.0 µs` (`0.107 ms`)**, and existing open handles remained valid (`heldHandle = COLD`).
2. **Cross-volume Junction → CFAPI hydration**: `F:\...\entry` flipped in-place to `E:\...\sync` (live `tidecache-cli mount`) cleanly triggered `cldflt.sys` hydration (`0 B → 262,144 B`, byte-exact match) while a pre-existing cold handle stayed intact.
3. **Standard-user window-event auto-trigger (`SetWinEventHook(EVENT_OBJECT_CREATE)`)**: Under `RunLevel Limited` (no admin, `0%` idle CPU via `MsgWaitForMultipleObjects`), pure path-containment matching (`exe` inside `cold_store` or `entry_path`) hit **`5/5`**, with **`P50 = 12.56 ms`** launch-to-flipped (`0.10 ms` inside callback).

## Architecture: One Core Primitive + Explicit Config Controls

### 1. Unified Three-Path Model (First-Class Product Architecture)

All user-facing configuration (`config.toml`, `--setup` wizard, `tidecache-tray`, `tidecache-ui`) uses one unified three-path topology:

- **`entry_path`** (e.g. `F:\Games\MyGame`): Fixed NTFS Directory Junction exposed to the OS and launchers. Placing `entry_path` on the **same HDD volume (`F:`)** as `cold_store` preserves full HDD free-space reporting and turns updater staging moves (`MoveFileEx`) into same-volume `O(1)` metadata renames with `0 B` SSD TBW.
- **`cold_store`** (e.g. `F:\TideCacheCold\MyGame`): Single source of truth on HDD.
- **`sync_root`** (e.g. `E:\TideCacheRoot\MyGame`): CFAPI hot cache on SSD.

*(Internal orthogonality: the low-level `run_mount_engine` remains a pure `cold_store ↔ sync_root` CFAPI core with the `entry` controller layered cleanly around it, so existing `phase1`–`phase8` and `bench` suites continue running unchanged without carrying legacy product branches in Tray/UI/Config.)*

### 2. Two-State Machine & Safety Gates (`src/entry.rs`)

`entry_path` has exactly two states: **`Cold`** (target = `cold_store`) and **`Hot`** (target = `sync_root`).

- **Startup, crash self-healing & offline-edit lazy alignment**:
  - On `mount` startup, if `entry_path` points to `Hot` (`sync_root`) while no tracked in-directory process is alive (e.g. after BSOD/power loss), drain any leftover `NOT_IN_SYNC` dirty files to HDD, verify `InSync`, and flip back to `entry.default_mode` (`Cold`).
  - To catch edits made to `cold_store` while TideCache was **stopped** without waking a spun-down HDD on idle boot, set an in-memory `needs_startup_reconcile = true` flag on startup and defer the single alignment pass until the **first `Cold → Hot` transition** (or run immediately if `default_mode = "hot"`). Once aligned, clear the flag.
- **`Cold → Hot` transition**:
  1. Ensure recent or offline HDD changes are aligned to SSD placeholders: if `needs_startup_reconcile` is set or `ColdStoreWatcher` observed cold writes / overflow since the last sync, run targeted incremental `reconcile` (or USN delta when `use_usn_sync = true` with a valid persisted `NextUsn`); untouched files preserve hydrated SSD extents and S3-FIFO heat.
  2. Atomically overwrite `entry_path` via `FSCTL_SET_REPARSE_POINT` (`FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS`) to `sync_root` (`~0.1 ms`).
- **External `cold_store` edits while in `Hot`**: Handled passively by existing `ColdStoreWatcher` — clean `InSync` files refresh as `0 B` placeholders + `invalidate_path`, locked files record `locked_skipped`, and dirty `NotInSync` SSD files are protected by conflict preservation.
- **`Hot → Cold` transition (Dirty-Drain Gate)**:
  1. Trigger immediate `WritebackService` flush and check `DirtyTracker` / `NOT_IN_SYNC` count.
  2. If dirty files remain exclusively locked (`DeferredLocked`): refuse automatic return (retry after backoff) and return `409 Conflict` on manual switch unless the user explicitly passes `--force` / confirms force-switch.
  3. Once `dirty == 0`, atomically flip `entry_path` back to `cold_store` (`~0.1 ms`).
- **Offline safety**: While `entry_path` is in `Cold`, stopping or upgrading TideCache leaves the entire directory natively readable and writable on HDD (`0` availability impact).

### 3. Declarative Config Schema (`src/config.rs`)

`entry_path` becomes a first-class required field in `[mount]` (alongside `cold_store` and `sync_root`), and `[entry]` holds explicit, flat knobs for operational chores:

```toml
[mount]
entry_path = "F:\\Games\\MyGame"       # Fixed NTFS Junction exposed to apps/launchers
cold_store = "F:\\TideCacheCold\\MyGame"
sync_root  = "E:\\TideCacheRoot\\MyGame"

[entry]
# Startup & idle resting mode: "cold" (default, 0-TBW updates) or "hot".
default_mode = "cold"

# Auto-switch Cold -> Hot when any GUI process whose exe lives inside `entry_path` or `cold_store`
# creates its first window (SetWinEventHook, standard-user, 0% idle CPU).
auto_hot_on_launch = true

# Glob patterns (basename or relative path) of in-directory executables that MUST NOT
# trigger auto-hot (e.g. bundled updaters, crash reporters, redistributables).
ignore_exes = ["*updater*.exe", "*patch*.exe", "*setup*.exe", "*unins*.exe", "*crash*.exe"]

# Seconds after all tracked in-directory processes exit before auto-returning Hot -> Cold.
# 0 disables automatic return to Cold.
auto_cold_delay_secs = 30

# Relative subdirectories permanently bypassed to HDD via NTFS Junctions inside `sync_root`
# (e.g. logs, replays, download staging). Always 0 B SSD TBW even in Hot mode.
passthrough_dirs = []

# Optional (requires Administrator privileges): use NTFS USN Journal (`FSCTL_READ_USN_JOURNAL`)
# to accelerate post-update placeholder sync when `ReadDirectoryChangesW` overflows or on restart.
# Falls back cleanly to standard incremental `reconcile` when false or unprivileged.
use_usn_sync = false
```

### 4. CLI, IPC, Tray & UI Surfaces

- **CLI (`tidecache-cli.exe`)**:
  - `tidecache-cli mode [cold|hot|status] [--force]` — query or switch active `entry_path` mode via IPC (or offline cold-reset).
  - `tidecache-cli launch [--entry <PATH>] -- <COMMAND> [ARGS...]` — universal app-agnostic wrapper for rare programs that open large archives before creating any window: flips `Cold → Hot` via IPC before spawning `<COMMAND>`, waits for exit, and lets cooldown return to `Cold`.
- **IPC (`src/ipc.rs`, `src/metrics.rs`)**:
  - `StatusSnapshot` exposes: `entry_path: String`, `entry_mode: String` (`"cold" | "hot"`), `entry_active_pids: usize`, `entry_dirty_blocked: bool`.
  - Add `POST /api/actions/set-mode` (`{"mode": "cold"|"hot", "force": bool}`), returning `200`/`202` or `409 Conflict` when dirty files are locked and `force == false`.
- **Tray & UI (`tidecache-tray.exe`, `tidecache-ui.exe`)**:
  - Tray menu: show current mode (`Cold (HDD)` / `Hot (SSD)`) with one-click toggle.
  - UI dashboard: unified `Cold / Hot` status pill + manual toggle button + editable `ignore_exes` / `passthrough_dirs` via existing hot-reload path; `--setup` wizard guides creating all three paths directly.

## Staged Delivery Plan

- **Phase 11A (Core Primitive & Safety)**: `src/entry.rs` (`FSCTL_SET_REPARSE_POINT` atomic flip, `[mount].entry_path` + `[entry]` config, dirty-drain gate, startup crash recovery), IPC `/api/actions/set-mode`, `tidecache-cli mode`, tray/UI toggle.
- **Phase 11B (Zero-Overhead Auto-Trigger & Wrapper)**: `SetWinEventHook` path-containment trigger with `ignore_exes` glob filtering, lightweight 2s exit watcher + `auto_cold_delay_secs` auto-return, and `tidecache-cli launch -- <cmd>`.
- **Phase 11C (Optional Chores)**: `passthrough_dirs` permanent sub-junctions + optional elevated `use_usn_sync` (`FSCTL_READ_USN_JOURNAL` on watcher overflow / post-update quiet window, never polling spun-down HDDs).

## Checkable Acceptance Criteria (Closed-Loop Verification)

All tests run in isolated `.sandbox*` fixtures (unit tests = `0 B` disk wear; live integration gates run via interactive desktop session with zero leftover processes, mounts, or registrations):

- [x] **Unit tests (`cargo test`)**: `[mount].entry_path` + `[entry]` config parsing, `ignore_exes` glob matching, path-containment normalization (case-insensitive, `\\?\` prefix stripping), and state transition guard logic.
- [x] **Gate 1 (Atomic Flip & Cross-Volume CFAPI Hydration)**: Live `run_mount_engine` with `entry_path` on `F:` and `sync_root` on `E:`; concurrent reads during `Cold ↔ Hot` flips report `0` errors (`50,415` concurrent reads across 20 flips); `Cold` writes land directly on `F:` with `0 B` SSD delta; `Hot` reads hydrate `E:` with 100% SHA-256 match while pre-existing cold handles stay readable (`passthrough_dirs` verified direct to HDD).
- [x] **Gate 2 (Dirty-Drain Gate on `Hot → Cold`)**: Hold an exclusive-write dirty file in `Hot`; assert `POST /api/actions/set-mode` (`cold`, `force=false`) returns `409 Conflict` and keeps `entry_mode == "hot"`; close handle, retry, assert dirty file flushes byte-exact to HDD and flips cleanly to `"cold"`.
- [x] **Gate 3 (Post-Update & Offline-Edit Heat Survival)**: Hydrate file A (`hot`) and file B (`hot`); flip to `Cold`, modify file B and add file C directly through `entry_path` (`0 B` SSD writes); also stop `run_mount_engine`, modify file D offline in `cold_store`, restart in `Cold` (assert zero eager HDD scan on idle boot), then flip `Cold → Hot` and assert file A retains 100% of its hydrated SSD bytes (`262,144 B`) while files B, C, and D appear as `0 B` dehydrated placeholders and read back byte-exact.
- [x] **Gate 4 (Auto-Hot, `ignore_exes` & Auto-Cold)**: Launch a dummy GUI binary inside `entry_path` → assert `entry_mode` flips to `"hot"` via `SetWinEventHook` within `< 100 ms` (`50 ms` measured); launch a binary matching `ignore_exes` → assert `entry_mode` remains `"cold"`; exit GUI binary → assert automatic return to `"cold"` after `auto_cold_delay_secs`.
- [x] **Gate 5 (Crash/Reboot Recovery & `tidecache-cli launch`)**: Leave `entry_path` pointing to `sync_root` with no active process and restart `run_mount_engine` → assert automatic recovery to `default_mode = "cold"`. Verify `tidecache-cli launch` flips `Hot` prior to child start (`0 ms` race) and exits cleanly.
- [x] **Gate 6 (Cold/Hot Foolproofing E2E)**: Real GUI process (`fake_game.exe`) in `Hot` blocks non-forced `ManualCold` with `409 Conflict` + `entry_active_pid_blocked = true` + exe name in `entry_blocked_items`; `watcher_overflows` bump triggers fallback `scan_dirty_placeholders` that rescues a missed `NOT_IN_SYNC` file (`overflow_rescue.bin`) to `cold_store` with exact SHA-256 before flipping `Cold`.
- [x] **Regression**: `cargo test --lib` (`70 passed`, 1 ignored), `cargo test --manifest-path ui/Cargo.toml` (`13 passed`), and `tidecache-cli phase11-test` (`Gates 1–6 PASS`) pass with `0` warnings and `0` regressions.

## Appendix: Migration Guide from Phase 10 (Zero Cache Wipe, ~10 Seconds)

For an existing Phase 10 setup (e.g. `cold_store = F:\Game`, `sync_root = E:\TideCacheRoot`, launcher pointing to `E:\TideCacheRoot` or `F:\Game`):

1. **Graceful stop & dirty drain**:
   - Close any running game/launcher holding files in `sync_root`.
   - Stop `tidecache-tray` cleanly (tray Exit or `tidecache-cli stop`) so `WritebackService` flushes all dirty files to HDD and `CfDisconnectSyncRoot` completes cleanly. Confirm `dirty == 0` in logs before proceeding.
2. **In-place `O(1)` HDD rename (0 bytes copied)**:
   - Rename `F:\Game` → `F:\TideCacheCold\Game` (same NTFS volume `F:`, instant metadata rename).
3. **Create the `entry_path` Junction at the launcher's expected path**:
   - Point your launcher/shortcuts to `F:\Game` (or keep them at `F:\Game` if already there), and let TideCache create the `F:\Game` Junction pointing to `F:\TideCacheCold\Game` (default `Cold` mode).
   - *(Note: If your launcher previously pointed directly to `E:\TideCacheRoot`, update the launcher's install path once to `F:\Game` so updates no longer hit `E:`.)*
4. **Update `config.toml` (preserve existing SSD hot cache)**:
   - Set `[mount]` to:
     ```toml
     entry_path = "F:\\Game"
     cold_store = "F:\\TideCacheCold\\Game"
     sync_root  = "E:\\TideCacheRoot"
     ```
   - Add `[entry]` with `default_mode = "cold"` and your preferred `ignore_exes` / `passthrough_dirs`.
   - **Existing `E:\TideCacheRoot` placeholders and hydrated hot blocks stay 100% intact** (`FileIdentity` stores relative paths, not absolute `cold_store` paths, so changing `cold_store` requires zero re-hydration and zero cache reset).
5. **Restart & verify**:
   - Start `tidecache-tray`; confirm `tidecache-cli status` reports `entry_mode = "cold"`, `cold_store_health = "healthy"`, and `dirty = 0`.
