# TideCache（潮汐缓存）

基于 Windows 原生 Cloud Files API（`cldapi.dll` + `cldflt.sys`）与 Rust 构建的 **HDD → SSD 冷热分层加速引擎**：

- **零自定义内核驱动、零 UAC 提权**：直接依托原生 `cldflt.sys` 与 NTFS 稀疏占位符，规避驱动签名与反作弊拦截。
- **默认冷入口（Zero-TBW 更新）与无感切热**：统一三路径模型（`entry_path` 固定 NTFS Junction、`cold_store` 机械盘源目录、`sync_root` SSD 热缓存），日常更新/校验直落 HDD（`0 B` SSD TBW），应用启动时经 `SetWinEventHook` 亚毫秒原子切换至 SSD 热加速，退出冷却后自动回冷并内置脏文件/活跃进程/断盘/并发防呆闸门。
- **字节区间级局部水合（Partial Hydration）**：大体积资源包（如 10–50 GB `.pak`）仅将实际读取的热区间水合到 SSD，其余区间保持稀疏空洞。
- **HDD 为唯一真相源 & 保护 SSD TBW**：内置 S3-FIFO（含 Ghost 队列与 `16 MiB` 局部脱水）、热度持久化、`4 KiB` 慢启动 + 等比预读上限、独立 `RamReadCache`（`512 KiB` HDD 分片）、分级 TBW 熔断（70% 软限 / 100% 硬限）、`NOT_CONTENT_INDEXED` 防索引以及脏文件双保险回写。

## 环境要求

- Windows 10 20H2（Build 19042）及以上 / Windows 11，NTFS 分区，**普通用户交互桌面会话运行**（不支持 Session 0）
- Rust `stable-x86_64-pc-windows-gnu`（或 `msvc`）

## 编译与日常挂载

```powershell
# 1. 编译 Release
cargo build --release

# 2. 注册并初始化 SSD Sync Root 占位符（假设 F:\Games 为机械盘冷源，E:\TideCacheRoot 为 SSD 缓存挂载点）
.\target\release\tidecache-cli.exe register --sync-root E:\TideCacheRoot
.\target\release\tidecache-cli.exe sync-placeholders --cold-store F:\Games --sync-root E:\TideCacheRoot

# 3. 启动守护挂载（开启写回、事件驱动同步、50 GiB 水位淘汰、每日 20 GiB TBW 预算与规则引擎）
.\target\release\tidecache-cli.exe mount `
  --cold-store F:\Games `
  --sync-root E:\TideCacheRoot `
  --workers 4 `
  --enable-writeback `
  --reconcile-interval-secs 0 `
  --max-cache-mb 51200 `
  --high-watermark 85 `
  --low-watermark 70 `
  --emergency-watermark 95 `
  --min-residency-secs 120 `
  --daily-tbw-budget-mb 20480 `
  --tbw-state-file F:\Games\.tidecache_tbw.state `
  --rules-file .\rules.example.toml
```

## 实测性能（TOSHIBA HDWD120 2TB SATA HDD → KIOXIA-EXCERIA G2 NVMe SSD，`deb7b21`）

使用 `FILE_FLAG_NO_BUFFERING` 绕过 Windows RAM 缓存直测真实磁盘 I/O（100% 校验一致，0 错误，全场景 `WAF = 1.00x`）：

### 标准内置基准（`tidecache-cli bench`，256 MiB 单包）

| 负载 | Direct HDD (`F:`) | TideCache Cold（首次热化） | TideCache Hot (`E:` NVMe) | Hot vs HDD 提升 |
| --- | --- | --- | --- | --- |
| **4K 随机读 (128 ops)** | `0.5 MB/s` / `133 IOPS` / P50 `7.72 ms` | `0.4 MB/s` / `99 IOPS` / P50 `8.01 ms` | **`2.2 MB/s`** / **`552 IOPS`** / P50 **`0.20 ms`** | **4.2× IOPS / 38.6× 低延迟** |
| **1M 顺序读 (64 MiB)** | `191.5 MB/s` / P50 `4.25 ms` | `153.3 MB/s` / P50 **`3.51 ms`** | **`340.5 MB/s`** / P50 **`0.90 ms`** | **1.8× 吞吐** |
| **4 线程混合 64K (8 MiB)** | `8.1 MB/s` / `130 IOPS` / P50 `30.50 ms` | **`8.8 MB/s`** / `141 IOPS` / P50 **`26.80 ms`** | **`204.0 MB/s`** / **`3,263 IOPS`** / P50 **`0.72 ms`** | **25.2× 吞吐 / 42.4× 低延迟** |

- SSD 实际占用：`89.12 MiB / 256 MiB`；RAM 缓存命中 `2,927 / 3,210` 次（`73.8 MiB`）。
- 4K 热读 P95 为 `15.16 ms`（P50 `0.20 ms`），源于冷读后 2 个 `64 KiB` 尾块触发补回填（`+131,072 B`）。

### 扩展多场景实测（268.5 MiB 多形态样本）

| 场景 | Direct HDD (`F:`) | TideCache Cold（首次热化） | TideCache Hot (`E:` NVMe Direct) | Hot vs HDD 提升 |
| --- | --- | --- | --- | --- |
| **混合 4K/64K/256K 随机跳转 (96 ops)** | `15.0 MB/s` / `142 IOPS` / P50 `7.95 ms` | `9.8 MB/s` / `93 IOPS` / P50 `11.18 ms` | **`485.5 MB/s`** / **`4,603 IOPS`** / P50 **`0.15 ms`** | **32.4× 吞吐 / 53.0× 低延迟** |
| **128M 连续顺序流 (1M × 128)** | `177.7 MB/s` / P50 `5.50 ms` | **`186.3 MB/s`** / P50 **`5.38 ms`** | **`1,145.8 MB/s`** / P50 **`0.78 ms`** | **6.4× 吞吐** |
| **8 文件 × 16M 4T 并发 64K** | `11.7 MB/s` / `188 IOPS` / P50 `19.62 ms` | `7.4 MB/s` / `118 IOPS` / P50 `30.25 ms` | **`151.9 MB/s`** / **`2,431 IOPS`** / P50 **`0.58 ms`** | **13.0× 吞吐 / 33.8× 低延迟** |
| **200 × 64K 零碎小文件 (4T)** | `73.8 MB/s` / `1,181 IOPS` / P50 `1.21 ms` | `23.2 MB/s` / `371 IOPS` / P50 `1.22 ms`（P95 `52.04 ms`） | **`430.3 MB/s`** / **`6,885 IOPS`** / P50 **`0.58 ms`** | **5.8× 吞吐** |

- **异步回写（20 × 256 KiB = 5 MiB，`debounce = 300ms`）**：应用写入 `12.4 ms`（`402.8 MB/s`），`1.11s` 内 20/20 完整落盘冷盘。
- **遥测**：`requests=5,276`，`ram_hits=4,925`（`123.4 MiB / 156.7 MiB`），`waf=1.00x`，`errors=0`。

## 集成验收与基准命令

```powershell
# Phase 0–11 自动化门禁验收（严格限定在 .sandbox 目录内）
.\target\release\tidecache-cli.exe poc-test --sandbox-dir E:\TideCache\.sandbox_poc --size-mb 1024
.\target\release\tidecache-cli.exe phase1-test --sandbox-dir E:\TideCache\.sandbox_poc
.\target\release\tidecache-cli.exe phase2-test --sandbox-dir E:\TideCache\.sandbox_poc
.\target\release\tidecache-cli.exe phase4-test --sandbox-dir E:\TideCache\.sandbox_poc
.\target\release\tidecache-cli.exe phase8-test --sandbox-dir E:\TideCache\.sandbox_p8
.\target\release\tidecache-cli.exe phase11-test

# Phase 3 真实磁盘基准测试（自动清理临时沙盒）
.\target\release\tidecache-cli.exe bench --cold-sandbox F:\.tidecache_bench_sandbox --sync-root E:\TideCache\.sandbox_bench_sync --size-mb 256
```

## 项目文档

- [跨模块架构与不变量](docs/architecture.md)
- [分阶段路线图与验收门控](docs/roadmap.md)
- [Cloud Files API 与工具链实战陷阱](docs/cfapi-gotchas.md)
- [Pin 规则配置模板](rules.example.toml)
- [Agent 协作指南](AGENTS.md)
