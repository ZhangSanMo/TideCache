# 进程感知归因（Process Attribution）

TideCache 通过 Windows Cloud Files API 原生标志 `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO` 实现零提权、零行为副作用的冷读进程归因，在 `/api/status` 与 `diag-bundle.json` 中暴露按写入字节排序的 `top_fetch_processes`。

## 实现架构

1. **连接标志（`src/sync_root.rs`）**
   - `SyncConnection::connect` 使用 `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO` 连接 `Sync Root`，与现有占位符、冷存储及热缓存 100% 原地兼容。
2. **回调提取（`src/callback.rs`）**
   - `fetch_data_callback` 安全读取 `info.ProcessInfo`（判空 + UTF-16 最大 1024 字符保护）与 `info.PriorityHint`，在提交 `FetchJob` 前完成读取与 intern（`ProcessInfo` 指针仅在回调期间有效）。
   - `CF_PROCESS_INFO.ImagePath` 在 Windows 上返回 NT 设备路径（如 `\Device\HarddiskVolume4\...\foo.exe`），归一化提取小写 basename 作为展示名，同时保留原始 `image_path` 供排查。
   - **通用宿主区分**：仅当 basename 命中 `svchost.exe`、`dllhost.exe`、`rundll32.exe`、`backgroundtaskhost.exe`、`taskhostw.exe` 时，再读取 `CommandLine` 提取简短参数特征（上限 48 字符），避免普通进程的热路径额外拷贝。
   - **显式内核/系统分桶**：
     - `ProcessInfo == null` 或空路径 → `<kernel/null>`（槽位 `0`）
     - `ProcessId == 4` → `<system:4>`（槽位 `1`，零分配快速路径）
     - 超出 256 个不同进程上限 → `<other>`（槽位 `2`）
3. **独立锁与防串账统计（`src/fetch_engine.rs`）**
   - 进程表与计数器由独立的 `Mutex<ProcessTracker>` 维护，不占用 `SharedState` 任务队列锁；`FetchJob` 仅携带 `caller_id: u16`、`caller_pid: Option<u32>` 与 `priority_hint: u8`。
   - `StreamSlot` 记录 `last_caller_id`，仅在同一进程续读命中精确连续边界时累加该进程的 `confirmed_spec_bytes`，防止多进程交替读同一 `.pak`/`.wad` 时各进程 WAF 串账。
4. **诊断输出（`src/ipc.rs`、`src/engine.rs`）**
   - `StatusSnapshot.top_fetch_processes: Vec<TopFetchProcessDto>`（带 `#[serde(default)]` 向后兼容），默认按 `xfer_bytes` 降序返回 Top 10，零额外磁盘 I/O。

## 设计边界与刻意排除项（Non-Goals）

本模块只做**精确可观测性**，刻意不包含以下两类机制：

- **不做行为启发式扫盘降级（滑动窗口禁预读 / 短 idle 主动脱水）**：
  - 现有 `plan_and_register_flight()` 已采用精确连续性慢启动（首读固定 `4 KiB`），随机/文件头扫描本来就不触发预读；而全文件顺序扫描无论 `4 KiB` 还是 `256 KiB` 写入 SSD 的总字节完全相同（省下 `0 B` TBW），禁预读只会将回调放大 64× 并打碎 HDD 顺序读。
  - 现有 `AccessTracker` 的 S3-FIFO（`Small` / `Main` + `freq_cooldown`）已天然隔离一次性扫描；未达水位前主动脱水不省已发生 TBW，反而增加误判后二次水合（Rehydration Churn）风险。
- **不做 CFAPI 回调内黑名单拒读（`[deny_fetch]`）**：
  - 在读路径返回假 I/O 错误破坏 Win32 语义，易触发重试风暴、日志写爆或反作弊异常；
  - 杀软/反作弊内核驱动（如 `WdFilter.sys`）常表现为 `PID 4` 或 `ProcessInfo == null`，进程名黑名单无法拦截。

## 冷扫治理分层

基于 `top_fetch_processes` 的真实账单，按以下正交分层治理异常 TBW：

1. **观测定位（本模块）**：通过 `diag-bundle.json` 确认具体进程以及 `<kernel/null>` / `<system:4>` 的真实写入占比。
2. **OS 原生排除**：Windows Search 由 `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED` 兜底；Windows Defender 或第三方备份/杀软直接将 `Sync Root` 加入对应软件排除列表。
3. **目录物理隔离**：若存在确定性冷目录（归档游戏、录像、日志、安装包）的持续扫盘，优先配置 `[entry].passthrough_dirs`（NTFS Directory Junction，见 [`docs/architecture.md`](architecture.md) 与归档提案 [`docs/archive/proposal-zero-tbw-cold-passthrough.md`](archive/proposal-zero-tbw-cold-passthrough.md)），物理绕过 `cldflt.sys`，对所有进程（含内核驱动）天然 `0 B` TBW 且零 I/O 报错。
