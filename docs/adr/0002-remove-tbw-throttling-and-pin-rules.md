# ADR-0002: Remove Tiered TBW Throttling and Manual `[pin]` Rule Engine

- **Status**: Accepted
- **Date**: 2026-12-26

## Context

TideCache accumulated several overlapping protection and tuning layers:
- **Tiered TBW budget (`tbw.rs`)**: `70%` Soft throttling (doubling `min_residency_secs` and capping read-ahead) and `100%` Hard throttling (freezing routine watermark eviction below the `95%` emergency watermark).
- **Manual `[pin]` rule engine (`rules.rs`)**: standalone `rules.toml` with a custom TOML parser, custom glob matcher, `[[pin_presets]]`, `[[profiles]]`, and an asynchronous `reload-rules` IPC handshake.

In practice, Hard TBW throttling froze routine eviction until the SSD hit the emergency threshold—turning into a negative optimization that caused abrupt emergency reclamation—while bulk SSD wear accidents were already prevented by **Cold Mode**, **Passthrough Directories**, and **Write Alerts**. Meanwhile, `[pin]` rules and presets added substantial configuration, UI, and IPC surface for marginal real-world benefit over S3-FIFO.

## Decision

1. **Remove tiered TBW throttling (`Soft`/`Hard` eviction freeze and residency doubling)**, retaining only lightweight write-byte counters for status visibility.
2. **Remove `[pin]` rules, `rules.rs`, `rules.toml`, `reload-rules` IPC, `[[profiles]]`, and `[[pin_presets]]` completely.** Rely on S3-FIFO (with in-memory Ghost Queue, active-handle boost, 16 MiB partial region dehydration, and graceful-shutdown-only heat persistence) plus **Disk Guard** for automatic cache management, and **Passthrough Directories** for explicit exclusions.

## Consequences

- **Positive**: Eliminates the Hard-TBW eviction-freeze negative optimization, removes hundreds of lines of custom parsing, config presets, and UI/IPC state, and keeps the user mental model minimal.
- **Negative**: Users can no longer force-pin specific extensions/paths permanently on SSD or enforce a hard daily SSD write cap; hot data retention relies on S3-FIFO + Ghost Queue + shutdown heat persistence.
