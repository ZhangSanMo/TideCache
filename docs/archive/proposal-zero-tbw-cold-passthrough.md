# Proposal: Zero-TBW Cold Passthrough Architecture

Status: **Archived (Deferred; zero-TBW updates & directory passthrough superseded by Phase 11)**. Recorded 2026-12-23 as historical design context for file-level ETW/symlink inversion; Phase 11 (`docs/archive/proposal-phase11-cold-default-entry.md`) delivers zero-TBW updates and `passthrough_dirs` without elevation or Developer Mode.

## Problem

Under Cloud Files API (`cldflt.sys`), every read on an unhydrated placeholder forces `CfExecute(TRANSFER_DATA)` to allocate and write SSD clusters (**allocate-on-miss**). Because of this limitation, the legacy `[never_cache]` rule (which only disabled read-ahead and dehydrated after idle timeout, still writing 100% of cold reads to SSD) was removed from the rule engine (`src/rules.rs` now supports `[pin]` only). Full-disk scans, integrity checks, or one-shot reads inside `Sync Root` still write cold data to SSD.

## Why Deferred for Gaming Workloads

Before taking on a breaking rewrite, four first-principles constraints weigh against full inversion for the primary gaming use case:

- **Large-file paradox (`>= 64 MiB`)**: Modern games store 80–95% of data in multi-GB archives (`.pak`, `.wad.client`, `.ucas`). Once a single hot 16 MiB region promotes an archive from symlink to a CFAPI partial placeholder, all subsequent cold reads to other offsets in that archive still hit `cldflt.sys` allocate-on-miss—limiting actual TBW savings while retaining dual storage engines.
- **Cold-start regression & ETW `mmap` complexity**: Requiring `freq >= 2` before async promotion pushes first-launch / new-map loads onto HDD latency and creates HDD read contention during background copy. Tracking memory-mapped (`mmap`) paging I/O via ETW requires a stateful `FileObject → path` map that is sensitive to high-load event drops.
- **Privilege split & patcher/anti-cheat fragility**: Splits a single-process tray app into an elevated/Session 0 ETW daemon plus an interactive user-session CFAPI daemon, plus Windows Developer Mode for file symlinks. Game updaters using `tmp → ReplaceFile` / `DeleteFile` on symlinks risk HDD orphan/drift if `ReadDirectoryChangesW` overflows, and mutating a file's identity across symlink (`F:\`) → local file (`E:\`) → CFAPI placeholder increases anti-cheat risk.
- **TBW materiality**: Modern 1–2 TB TLC NVMe drives (600–1200 TBW) tolerate ~330+ GB/day over 5 years. Excluding `Sync Root` from Windows Defender/indexers and sizing `high_watermark` to fit the active 1–3 game working set avoids most avoidable TBW without architectural surgery.

## Target Architecture (Inverted Cold-by-Default)

If triggered by real TBW telemetry or non-gaming mixed cold/hot workloads, invert the default state inside `Sync Root`: every cold file starts as a direct NTFS symlink to `cold_store`, and only verified hot data promotes to SSD.

1. **Cold state (0 B SSD TBW)**: Populate `Sync Root` with NTFS file symlinks pointing directly to `cold_store` (`F:\Game\...`). Windows resolves `CreateFile` in-kernel straight to HDD—unknown one-shot reads, scans, and integrity checks write zero bytes to SSD, and cold files stay readable when TideCache is stopped.
2. **Side-channel heat sensing (ETW)**: Subscribe to Windows native ETW kernel file events (`Microsoft-Windows-Kernel-File` / `NT Kernel Logger` `FileIo`) filtered to `cold_store`. Capture `(path, offset, length)` asynchronously with zero I/O-path interception and feed existing S3-FIFO (`Small` / `Main` / `Ghost`) + 16 MiB region heat tracking.
3. **Async promotion (Cold → Hot)**: Promote once S3-FIFO advances a file or region to `Main` (`freq >= 2` across cooldown) or on explicit directory `Pin`:
   - **Small/medium files (`< 64 MiB`)**: Copy HDD → SSD temp file, then atomically replace the symlink with the local NTFS file for native SSD reads.
   - **Large files (`>= 64 MiB`)**: Replace the symlink with a CFAPI partial placeholder and pre-hydrate only the hot 16 MiB regions identified by ETW.
4. **Demotion (Hot → Cold)**: After confirming zero dirty edits (`InSync` flushed to HDD), remove the local SSD copy (or dehydrate) and restore the symlink to `cold_store`. Skip locked files and retry when idle.
5. **Write path**: Writes to cold symlinks land directly on HDD (0 SSD TBW, zero writeback); writes to promoted SSD files reuse existing `writeback.rs` atomic flush.

## Key Constraints & Mechanics

- **Live cold → hot swap**: A handle opened through a symlink resolves in `CreateFile` to the HDD target itself, so replacing the symlink atomically while a reader is active leaves the existing handle intact; subsequent opens hit SSD.
- **Privilege split**: ETW kernel file tracing requires an elevated/service session (Session 0 is fine, unlike `cldflt.sys`). Unprivileged file symlinks require Windows **Developer Mode** (`SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE`); directory junctions work without elevation.
- **Delete/rename semantics**: Deleting a symlink removes only the link, not the HDD target; atomic `tmp → rename` overwrites replace a symlink with a local SSD file. The watcher must handle both explicitly.
- **Anti-cheat path resolution**: `GetFinalPathNameByHandleW` on a symlink handle returns the `cold_store` path (`F:\...`). Verify against target games (e.g., League of Legends / Tencent ACE) before adopting as default.
- **Preferred Hybrid Fallback (Directory Junction Passthrough)**: Instead of full inversion or resurrecting CFAPI-level `[never_cache]`, add an explicit directory-level `[passthrough]` rule backed by **NTFS Directory Junctions** inside the current CFAPI engine. Gives known cold directories (replays, logs, installers, archived/inactive games) true 0-TBW bypass with no ETW, no elevation, no Developer Mode, and zero cold-start regression on active games.

## Checkable PoC Gates (Run Before Implementation)

0. **TBW telemetry baseline**: Measure real daily `bytes_transferred` and Top-N WAF paths via Phase 8 diagnostics (`diag-bundle.json`) across a normal week of gaming + patching (with Defender exclusion active) to confirm TBW is material enough to justify a rewrite.
1. **ETW visibility & overhead**: Capture read `(path, offset, length)`—explicitly including memory-mapped (`mmap`) paging reads on large `.pak`/`.wad` archives—on `F:\Game` via ETW in a minimal probe; confirm coverage and low CPU overhead under game load.
2. **Developer Mode & symlink safety**: Verify `SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE` on the target Win10 host and confirm `cldflt.sys` tolerates mixed symlinks/junctions inside `E:\TideCacheRoot`.
3. **Anti-cheat check**: Map a test game directory via symlink and launch a live session (e.g., practice tool) with zero Tencent ACE warnings or failures.
4. **Live swap integrity**: Atomically replace an actively read symlink with a byte-identical local file; verify zero read errors on the open handle and native SSD hits on subsequent opens.

## Compatibility

Breaking change vs. current CFAPI-only `Sync Root` layout and registration semantics. Keep existing CFAPI cache untouched until PoC gates pass and the user approves a guided migration.

## Rejected Alternatives

- **WinFsp virtual FS**: Adds user-mode hop on *hot* SSD hits, requires third-party kernel driver, higher anti-cheat risk, and full engine rewrite.
- **NTFS hard links**: Cannot span volumes (`E:` → `F:`).
- **Custom NTFS minifilter**: Requires EV/WHQL signing; Test Signing blocks game anti-cheat.
- **Storage Spaces tiering**: Requires reformatting existing `F:\Game` into a pool; lacks real-time file-level control.
