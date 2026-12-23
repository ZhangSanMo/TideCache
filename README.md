# TideCache（潮汐缓存）

基于 Windows 原生 Cloud Files API（`cldapi.dll` + `cldflt.sys`）与 Rust 构建的 **HDD → SSD 冷热分层加速引擎**：

- **零自定义内核驱动、零 UAC 提权**：直接依托原生 `cldflt.sys` 与 NTFS 稀疏占位符，规避驱动签名与反作弊拦截。
- **字节区间级局部水合（Partial Hydration）**：大体积资源包（如 10–50 GB `.pak`）仅将实际读取的热区间水合到 SSD，其余区间保持稀疏空洞。
- **HDD 为唯一真相源 & 保护 SSD TBW**：内置 S3-FIFO（含 Ghost 队列与 `16 MiB` 局部脱水）、HDD 侧热度持久化、`NeverCache` 空闲主动回收、自适应 `4K/16K/64K` 对齐、等比预读上限、分级 TBW 熔断（70% 软限 / 100% 硬限）、`NOT_CONTENT_INDEXED` 防索引以及脏文件双保险回写。

## 环境要求

- Windows 10 20H2（Build 19042）及以上 / Windows 11，NTFS 分区，**普通用户交互桌面会话运行**（不支持 Session 0）
- Rust `stable-x86_64-pc-windows-gnu`（或 `msvc`）

## 编译与日常挂载

```powershell
# 1. 编译 Release
cargo build --release

# 2. 注册并初始化 SSD Sync Root 占位符（假设 F:\Games 为机械盘冷源，E:\TideCacheRoot 为 SSD 缓存挂载点）
.\target\release\tidecache.exe register --sync-root E:\TideCacheRoot
.\target\release\tidecache.exe sync-placeholders --cold-store F:\Games --sync-root E:\TideCacheRoot

# 3. 启动守护挂载（开启写回、在线增量同步、50 GiB 水位淘汰、每日 20 GiB TBW 预算与规则引擎）
.\target\release\tidecache.exe mount `
  --cold-store F:\Games `
  --sync-root E:\TideCacheRoot `
  --workers 4 `
  --random-align-kb 16 `
  --enable-writeback `
  --reconcile-interval-secs 60 `
  --max-cache-mb 51200 `
  --high-watermark 85 `
  --low-watermark 70 `
  --emergency-watermark 95 `
  --min-residency-secs 120 `
  --never-cache-idle-secs 30 `
  --daily-tbw-budget-mb 20480 `
  --tbw-state-file F:\Games\.tidecache_tbw.state `
  --heat-state-file F:\Games\.tidecache_heat.state `
  --rules-file .\rules.example.toml
```

## 实测性能（TOSHIBA HDWD120 2TB SATA HDD → KIOXIA-EXCERIA G2 NVMe SSD）

使用 `FILE_FLAG_NO_BUFFERING` 绕过 Windows RAM 缓存直测真实磁盘 I/O（256 MiB 样本，100% 校验一致，0 错误）：

| 负载 | Direct HDD (`F:`) | TideCache Cold（首次热化） | TideCache Hot (`E:` NVMe) | Hot vs HDD 提升 |
| --- | --- | --- | --- | --- |
| **4K 随机读 (128 ops)** | `140 IOPS` / P50 `7.94 ms` | `74 IOPS` / P50 `12.60 ms` | **`5,676 IOPS`** / P50 **`0.122 ms`** | **40.7× IOPS / 65.1× 低延迟** |
| **1M 顺序读 (64 MiB)** | `195.8 MB/s` / P50 `4.02 ms` | `103.0 MB/s` / P50 `3.35 ms` | **`399.0 MB/s`** / P50 **`0.872 ms`** | **2.0× 吞吐** |
| **4 线程混合读 (8 MiB)** | `9.6 MB/s` / P50 `26.80 ms` | `4.0 MB/s` / P50 `59.29 ms` | **`24.8 MB/s`** / P50 **`0.596 ms`** | **2.6× 吞吐 / 45.0× 低延迟** |

## 集成验收与基准命令

```powershell
# Phase 0 / Phase 1 / Phase 2 / Phase 4 自动化门禁验收（严格限定在 .sandbox 目录内）
.\target\release\tidecache.exe poc-test --sandbox-dir E:\TideCache\.sandbox_poc --size-mb 1024
.\target\release\tidecache.exe phase1-test --sandbox-dir E:\TideCache\.sandbox_poc
.\target\release\tidecache.exe phase2-test --sandbox-dir E:\TideCache\.sandbox_poc
.\target\release\tidecache.exe phase4-test --sandbox-dir E:\TideCache\.sandbox_poc

# Phase 3 真实磁盘基准测试（自动清理临时沙盒）
.\target\release\tidecache.exe bench --cold-sandbox F:\.tidecache_bench_sandbox --sync-root E:\TideCache\.sandbox_bench_sync --size-mb 256
```

## 项目文档

- [跨模块架构与不变量](docs/architecture.md)
- [分阶段路线图与验收门控](docs/roadmap.md)
- [Cloud Files API 与工具链实战陷阱](docs/cfapi-gotchas.md)
- [Pin / Never-Cache 规则配置模板](rules.example.toml)
- [Agent 协作指南](AGENTS.md)
