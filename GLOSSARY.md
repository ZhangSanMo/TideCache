# TideCache Domain Glossary

Canonical domain vocabulary for TideCache. Terms describe domain concepts only, independent of implementation details.

## Cold Store（冷存储）

The authoritative, permanent storage location on HDD holding the complete dataset. Cold Store is always the single source of truth; no cache operation may lose or corrupt Cold Store data.

## Sync Root（热缓存根）

The SSD-backed cache mirror that presents Cold Store files as zero-footprint placeholders and materializes hot byte ranges on demand.

## Entry Path（统一入口）

The single stable filesystem path exposed to applications and launchers. It switches atomically between pointing directly at the Cold Store (**Cold Mode**) and pointing at the Sync Root (**Hot Mode**).

## Cold Mode / Hot Mode（冷模式 / 热模式）

- **Cold Mode**: Entry Path resolves directly to the Cold Store. Reads and writes bypass SSD completely (zero SSD wear), making it the default resting state and the safe state for bulk updates or patches.
- **Hot Mode**: Entry Path resolves to the Sync Root so applications benefit from SSD-accelerated reads while edits are safely staged and flushed back to the Cold Store.

## Passthrough Directory（直通目录）

A user-configured relative directory (or path pattern) inside the Sync Root that permanently bypasses SSD caching and points directly to the corresponding Cold Store directory, even while in Hot Mode (typically used for high-churn logs or download staging folders). Distinct from **Auto-Passthrough**, which is managed dynamically by Fault-Driven Self-Healing.

## Auto-Passthrough（自动直通）

A temporary, reversible passthrough demotion applied automatically at runtime by the Fault-Driven Self-Healing oversized-file safety valve when a single file exceeds the cache safety threshold. Unlike user-configured **Passthrough Directories**, Auto-Passthrough takes effect immediately and can be reverted at any time without editing static configuration.

## Hydration / Dehydration（水合 / 脱水）

- **Hydration**: Populating previously empty placeholder byte ranges on SSD from the Cold Store on demand when read.
- **Dehydration**: Reclaiming physical SSD space by emptying already-synced placeholder byte ranges back to zero-footprint stubs while preserving logical file visibility.

## Dirty File & Write-Back（脏文件与回写）

A file modified on SSD whose latest bytes have not yet been durably committed to the Cold Store. **Write-Back** flushes Dirty Files atomically to the Cold Store and restores synced status. Dirty Files are strictly immune to Dehydration and reconciliation overwrites.

## Cold-Mode Penetration（冷模式穿透）

An anomalous condition where a process reads from or launches directly inside the Sync Root while TideCache is in Cold Mode, causing unintended SSD hydration or bypassing the Entry Path.

## Write Alert（异常写入告警）

A lightweight per-directory notification triggered in Hot Mode when a directory's write volume significantly exceeds its historical daily baseline, prompting the user to acknowledge it or mute that directory for the current boot.

## S3-FIFO & Ghost Queue（S3-FIFO 与幽灵队列）

The cache replacement policy separating one-hit scans (`Small`) from repeatedly needed hot items (`Main`). Because hits on already-hydrated SSD files are invisible to the cache layer, the **Ghost Queue** records recently evicted identifiers so any prompt re-hydration is immediately recognized as genuinely hot and promoted straight to `Main`.

## Partial Region Dehydration（局部区域脱水）

Evicting cold byte ranges of a large file independently without dehydrating the file's hot regions.

## Disk Guard（盘满保护）

Emergency space reclamation that overrides normal cache quotas and residency protections whenever physical free space on the SSD volume drops critically low, while strictly preserving Dirty Files.

## Fault-Driven Self-Healing & WholeOnly（故障自愈与整文件模式）

Zero-config recovery from Windows `cldflt.sys` partial-hydration alignment faults (Win32 Error 327). All files default to on-demand partial hydration; when an application crash is attributed to recently partially-hydrated files, the matching `(game_root, ext)` scope is automatically promoted to **WholeOnly** (strict `0%`/`100%` residency with no partial dehydration and launch-time pre-warming), or safely demoted via **Auto-Passthrough** if an oversized file exceeds the cache safety threshold.
