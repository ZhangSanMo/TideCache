# TideCache Roadmap & Phase Gates

Each phase starts with a short design proposal and checkable acceptance criteria approved by the user before implementation.

## Phase 0: Feasibility POC (Current)

Verify 5 binary gates inside `E:\TideCache\.sandbox*` using standard user privileges:

1. **Sync Root lifecycle**: `CfRegisterSyncRoot` → `CfConnectSyncRoot` → `CfDisconnectSyncRoot` → `CfUnregisterSyncRoot` all succeed with no UAC and no leftover registration. *(Verified on Win10 19045)*
2. **Zero-footprint placeholders**: Multi-level directories and a 1 GiB file map to placeholders whose logical size matches source and `GetCompressedFileSizeW` is `< 64 KiB` (0 B target). *(Verified on 16 MiB: 0 B)*
3. **Partial hydration**: Reading a random 4 MiB range returns exact SHA-256 match and increases `GetCompressedFileSizeW` by ~4–8 MiB (never whole-file hydration). *(Verified on 16 MiB: 4.00–4.06 MiB)*
4. **Dehydration & re-hydration**: `CfDehydratePlaceholder` drops `GetCompressedFileSizeW` back to `0 B`; re-reading the same range transparently re-hydrates with matching SHA-256. *(Verified on 16 MiB: 0 B)*
5. **Crash recovery**: Hard-killing the `mount` process leaves already-hydrated inner ranges readable offline; restarting `mount` and calling `CfConnectSyncRoot` resumes `FETCH_DATA` hydration for unhydrated ranges. *(Pending clean reboot + 1 GiB run)*

## Phase 1: High-Performance I/O Loop & Data Safety

1. **Concurrent fetch & aligned reads**: Multithreaded `FETCH_DATA` handling with block alignment (64 KiB–1 MiB) and sequential read-ahead coalescing to minimize HDD seeks.
2. **Write path & dirty protection**: Monitor Sync Root mutations (`ReadDirectoryChangesW` / USN / `CF_IN_SYNC_STATE`). Block dehydration on dirty files until asynchronously flushed back to HDD and marked `InSync`.
3. **Incremental sync**: Propagate HDD additions, updates, and deletions into SSD placeholders.

## Phase 2: Automatic Cold/Hot Watermark Management (TBW-Aware)

1. **SSD quota tracking**: Enforce configurable SSD cap (e.g., 50 / 100 GiB) using real `GetCompressedFileSizeW` accounting.
2. **Eviction & TBW protection**: Track access recency/frequency (LRU / S3-FIFO) with scan-pollution resistance and minimum residency to avoid write amplification; dehydrate coldest `InSync` ranges from high watermark down to low watermark.
3. **Pin & exclude rules**: Support per-extension and per-directory Pin (keep on SSD) and Never-Cache rules.

## Phase 3: Benchmarks & Real-World Validation

1. **Automated benchmarks**: Compare Direct HDD vs. TideCache cold read vs. TideCache hot read across 4K random, 1M sequential, and multithreaded workloads.
2. **Real-world compatibility**: Validate with actual games, anti-cheat engines, and launcher verify/update workflows.
