# 进程感知归因（Process Attribution）

TideCache 通过 Windows Cloud Files API 原生标志 `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO` 实现零提权、零热路径开销的**冷模式穿透（Cold-Mode Penetration）**进程归因，在 `/api/status`、滚动日志与桌面 UI 中实时提示触发冷模式水合的异常进程名与 PID。

## 实现架构

1. **连接标志（`src/sync_root.rs`）**
   - `SyncConnection::connect` 使用 `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO` 连接 **Sync Root**，与现有占位符、**Cold Store** 及热缓存 100% 原地兼容。
2. **仅冷模式提取（`src/callback.rs`）**
   - 在 **Hot Mode** 正常读热路径中，回调完全跳过 `ProcessInfo` 读取与字符串拷贝，保持零锁竞争和零额外分配。
   - 仅当 `ctx.fetch_engine.is_cold_mode()` 为 `true` 时，`fetch_data_callback` 安全读取 `info.ProcessInfo`（判空 + UTF-16 最大 1024 字符保护），将 NT 设备路径归一化为简短展示名（`<kernel/null>`、`<system:4>` 或小写 exe 文件名，对 `svchost.exe`/`dllhost.exe`/`rundll32.exe`/`backgroundtaskhost.exe`/`taskhostw.exe` 附带简短命令行特征）。
3. **穿透追踪与告警（`src/fetch_engine.rs`、`src/ipc.rs`、`ui/src/main.rs`）**
   - `ColdPenetrationTracker` 维护轻量级 `ColdPenetrationSnapshot`（`cold_penetration_active`、`cold_penetration_bytes`、`cold_penetration_requests`、`cold_penetration_process`、`cold_penetration_pid`），并在单流滚动日志中输出限频 `[WARN] [FETCH]` 记录。
   - 桌面 UI 概览页在检测到冷模式穿透时展示琥珀色实时警告徽标，直接指明异常进程名与 PID，帮助用户修正直连 **Sync Root** 的快捷方式或后台扫描器。

## 设计边界与刻意排除项（Non-Goals）

本模块只做**冷模式穿透可观测性**，刻意不包含以下机制：

- **不做热路径 Top-N 进程/路径/桶统计**：热模式纯按需 `1.0x` 水合（见 `docs/adr/0001-pure-demand-hydration-with-ram-readahead.md`）已消除读放大，不在热路径引入额外的进程表锁与内存聚合开销。
- **不做 CFAPI 回调内黑名单拒读（`[deny_fetch]`）**：
  - 在读路径返回假 I/O 错误会破坏 Win32 语义，易触发重试风暴、日志写爆或反作弊异常；
  - 杀软/反作弊内核驱动（如 `WdFilter.sys`）常表现为 `PID 4` 或 `ProcessInfo == null`，进程名黑名单无法拦截。

## 冷扫治理分层

1. **冷模式穿透定位（本模块）**：通过 UI 实时警告与滚动日志确认绕过 **Entry Path** 直接访问 **Sync Root** 的进程与 PID。
2. **OS 原生排除**：Windows Search 由 `FILE_ATTRIBUTE_NOT_CONTENT_INDEXED` 兜底；Windows Defender 或第三方备份/杀软直接将 **Sync Root** 加入对应软件排除列表。
3. **目录物理隔离**：对日志、下载缓存等高写入目录，通过 `[entry].passthrough_dirs` 配置为 **Passthrough Directory**（NTFS Directory Junction），物理绕过 `cldflt.sys`，对所有进程（含内核驱动）天然 `0 B` TBW 且零 I/O 报错；同时在热模式下通过 **Write Alert**（`src/write_alert.rs`）对异常写入突增目录发出告警。
