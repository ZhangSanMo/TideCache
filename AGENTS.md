# TideCache

Windows Cloud Files API (`cldapi.dll` + `cldflt.sys`) SSD tiering cache for HDD, written in Rust. Hot byte ranges hydrate on demand into SSD; cold ranges dehydrate to reclaim space; complete source data always lives on HDD.

## Hard invariants

- **Desktop session only**: Run as a standard-user interactive desktop process (tray/CLI), never as a Session 0 Windows service or elevated process.
- **HDD is the single source of truth**: Keep original cold data intact on HDD. Only dehydrate files confirmed `InSync`; write dirty changes back to HDD before clearing dirty state.
- **Protect SSD TBW**: Reuse deterministic test files in `.sandbox*` instead of regenerating large files on repeated runs; minimize write amplification in admission and eviction policies.
- **Sandbox isolation**: Restrict unattended tests strictly to `E:\TideCache\.sandbox*`. Never touch system drives, disk offline/iSCSI settings, or user data outside the sandbox.
- **Phase-gated workflow**: Before coding a new phase, deliver a concise design proposal and checkable acceptance criteria, and wait for user confirmation.

## Context pointers

- Read [`docs/roadmap.md`](docs/roadmap.md) when planning a phase, checking phase completion gates, or verifying acceptance criteria.
- Read [`docs/cfapi-gotchas.md`](docs/cfapi-gotchas.md) when modifying Cloud Files API calls (`sync_root.rs`, `placeholder.rs`, `callback.rs`), troubleshooting `cldflt.sys` hangs/errors, or adding Cargo dependencies under `x86_64-pc-windows-gnu`.

## Build & test

- Toolchain: `stable-x86_64-pc-windows-gnu` (add `%USERPROFILE%\.cargo\bin` to `PATH`).
- Build: `cargo build --release`
- Run POC test from an interactive desktop session (not Session 0):
  `target\release\tidecache.exe poc-test --sandbox-dir E:\TideCache\.sandbox_poc --size-mb 16`
