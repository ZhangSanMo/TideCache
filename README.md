<div align="center">

# TideCache（潮汐缓存）

**给机械硬盘装上 NVMe 引擎——零内核驱动、零 UAC 提权、按字节局部加速的 Windows 冷热分层缓存**

[![Platform](https://img.shields.io/badge/Platform-Windows%2010%2020H2%2B%20%7C%20Windows%2011-0078D6?logo=windows)](https://learn.microsoft.com/en-us/windows/win32/cfapi/cloud-filter-api-portal)
[![Language](https://img.shields.io/badge/Built%20with-Rust-DEA584?logo=rust)](https://www.rust-lang.org/)
[![Driver](https://img.shields.io/badge/Kernel%20Driver-None%20(Native%20CFAPI)-2EA043)](#工作原理)
[![WAF](https://img.shields.io/badge/SSD%20WAF-1.00x%20On--Demand-blue)](#实测性能)
[![UI](https://img.shields.io/badge/UI-中文%20%2F%20English-8957E5)](#快速上手)
[![License: MITNC-1.1](https://img.shields.io/badge/License-MITNC--1.1-red.svg)](LICENSE)

[核心特性](#核心特性) · [方案对比](#方案对比) · [工作原理](#工作原理) · [实测性能](#实测性能) · [快速上手](#快速上手) · [常见问题](#常见问题) · [编译与测试](#从源码编译与测试) · [许可协议](#许可协议)

<br/>

<img src="docs/assets/ui-overview.png" alt="TideCache 总览面板" width="840" />

</div>

现代大型游戏、创意工程与本地资产库动辄 50–200 GB。固态硬盘容量昂贵且捉襟见肘，机械硬盘便宜耐存却加载龟速。**TideCache** 基于 Windows 原生 Cloud Files API（与 OneDrive 同源的 `cldflt.sys` 过滤框架）与 Rust 构建，让你用 **HDD 的容量与成本**，获得接近 **NVMe SSD 的加载体验**——无需安装任何第三方内核驱动，不触碰反作弊底线，且更新下载 **0 B 写入 SSD**。

---

## 核心特性

- **零内核驱动、零 UAC 提权，反作弊友好**
  完全依托 Windows 原生 `cldapi.dll` 与 `cldflt.sys` 稀疏占位符机制，以普通用户权限运行。无第三方内核驱动签名风险、无蓝屏隐患，天然规避反作弊系统拦截。
- **默认冷入口与智能冷热切换（更新 0 TBW）**
  日常静默处于 **冷模式（Cold）**，游戏下载、补丁更新与文件校验直落机械硬盘（`0 B` SSD 写入）；启动应用或游戏时通过 `SetWinEventHook` 毫秒级自动切换至 **热模式（Hot）**，退出冷却后自动归冷。
- **字节区间级局部水合（Partial Hydration，`WAF = 1.00×`）**
  面对 10–50 GB 的 `.pak` / `.wad` 大体积资源包，仅将实际读取的 `4 KiB` 热区间按需水合到 SSD，未读数据保持 `0 B` 稀疏空洞；搭配独立的 `512 KiB` 共享内存预读缓存（`RamReadCache`），提速顺序读取且零额外 SSD 写放大。
- **零配置故障自愈（`cldflt.sys` Error 327 防护）**
  默认保持纯粹的按需局部水合；若特定游戏因 Windows `cldflt.sys` 非对齐跨页读取缺陷触发崩溃，引擎自动结合系统事件日志归因并将对应资源类型晋升为整文件双态模式（`0% / 100%`，禁止局部脱水并在启动时后台预热），超大单文件自动降级为可逆直通目录，均可在 UI 一键重置。
- **HDD 为唯一真相源，断电级数据安全**
  所有修改在 SSD 暂存后经防抖与原子替换安全回写至 HDD；脏文件（Dirty / `NotInSync`）受内核与用户态双重脱水免疫保护；意外断电或重启时，4 线程零句柄扫描自动抢救未落盘修改并自愈入口状态。
- **精细化空间治理与盘满保护（Disk Guard）**
  基于真实物理占用（`GetCompressedFileSizeW`）的水位淘汰，内置 **S3-FIFO + 幽灵队列**（抗顺序扫描污染，热文件重访直通 `Main`）与大文件 **`16 MiB` 局部区域脱水**；SSD 剩余空间告急时自动触发 **Disk Guard** 紧急回收，同时严格保护脏数据。
- **轻量原生托盘与双语桌面面板**
  `tidecache-tray.exe` 单进程托管引擎、托盘与本地 `127.0.0.1` 加密 IPC；`tidecache-ui.exe`（`iced` + `tiny-skia`）提供中英双语实时监控、策略切换、直通目录配置、异常写入告警（Write Alert）与诊断包导出，关闭窗口后 **0 内存/GPU 驻留开销**。

---

## 方案对比

| 特性维度 | **TideCache** | 块级驱动缓存（PrimoCache / StoreMI 等） | 手动软链接迁移工具 | 纯机械硬盘（HDD） |
| --- | --- | --- | --- | --- |
| **第三方内核驱动 / 提权** | **无需驱动、无需管理员** | 需要内核驱动与管理员权限 | 无需驱动（部分需管理员） | 无 |
| **反作弊兼容性** | **原生系统机制，友好** | 存在驱动拦截或蓝屏风险 | 友好（部分启动器不认软链） | 友好 |
| **缓存粒度** | **字节区间级（4 KiB）** | 磁盘扇区/块级 | 整个游戏目录（几十上百 GB） | 无缓存 |
| **游戏更新 / 校验 SSD 损耗** | **0 B（默认冷入口直落 HDD）** | 高（大量写入经过缓存层） | 需手动来回搬运 | 0 B |
| **单盘故障 / 卸载数据安全** | **HDD 始终完整独立，零锁定** | 脏写缓存未刷盘有损毁风险 | 较安全 | 安全 |
| **空间利用率** | **极高（仅缓存实际读到的热点）** | 较低（易被无关读写污染） | 极低（冷热资产整包占用） | — |

---

## 工作原理

TideCache 采用 **统一三路径模型**，你只需要将游戏库或启动器指向固定的 `entry_path`，后续冷热切换对上层应用完全透明：

```mermaid
flowchart LR
    App["应用 / 游戏启动器"] --> Entry["entry_path（固定统一入口）"]

    Entry -. "默认 Cold 模式（下载 / 更新 / 静默）<br/>0 B SSD 写入" .-> Cold["cold_store（HDD 冷存储）<br/>唯一真相源 · 完整数据"]
    Entry == "自动 Hot 模式（游玩 / 运行中）<br/>毫秒级原子切换" ==> Sync["sync_root（SSD 热缓存）<br/>稀疏占位符 · 按需局部水合"]

    Cold -- "1.00x 按需读取 + 512 KiB RAM 预读" --> Sync
    Sync -- "防抖原子回写（脏文件脱水免疫）" --> Cold
    Sync -. "passthrough_dirs（日志等高写入目录直通）" .-> Cold
```

| 路径角色 | 说明 | 示例 |
| --- | --- | --- |
| **`entry_path`**（统一入口） | 暴露给游戏和启动器的固定路径（NTFS 目录联接），在冷/热模式间原地原子切换 | `D:\Games` |
| **`cold_store`**（冷存储） | 位于机械硬盘的真实数据目录，永久保存完整文件，随时可脱离 TideCache 独立使用 | `D:\Games_Cold` |
| **`sync_root`**（热缓存根） | 位于 SSD 的 Cloud Files 同步根，仅对实际读取的热字节占用物理空间 | `E:\TideCacheRoot` |

> **安全机制补充**：对于日志、下载暂存等高写入目录，可配置 `passthrough_dirs`（支持 `Logs`、`**/Game/Logs` 等路径通配符）在热模式下也永久直通 HDD；若热模式下某目录出现突发异常写入，**Write Alert** 会主动提示，支持一键确认或本次启动静音；若冷模式下有进程绕过入口直接访问 `sync_root`，**冷模式穿透检测**会即时捕获并标注具体进程与 PID。

---

## 实测性能

> 测试平台：**TOSHIBA HDWD120 2TB SATA HDD** → **KIOXIA-EXCERIA G2 NVMe SSD**  
> 测试方法：全程启用 `FILE_FLAG_NO_BUFFERING` 绕过 Windows 内存页缓存，直测真实磁盘 I/O；全场景 **100% 校验一致、0 错误、`WAF = 1.00×`**。

<p align="center">
  <img src="docs/assets/benchmark.svg" alt="TideCache 实测性能对比" width="840" />
</p>

- **极低 SSD 空间占用**：256 MiB 标准包全套压测仅占用 **`89.12 MiB`** 物理 SSD 空间；**异步回写（20 × 256 KiB = 5 MiB，`debounce = 300ms`）**应用写入仅耗时 `12.4 ms`（`402.8 MB/s`），`1.11 s` 内 20/20 完整原子落盘至 HDD。

<details>
<summary>展开查看完整多场景实测数据表（268.5 MiB 多形态样本，含 Cold 首次热化与 IOPS）</summary>

| 测试场景 | Direct HDD | TideCache Cold（首次热化） | TideCache Hot（NVMe） | Hot vs HDD 提升 |
| --- | --- | --- | --- | --- |
| **混合 4K/64K/256K 随机跳转 (96 ops)** | `15.0 MB/s` · `142 IOPS` · P50 `7.95 ms` | `9.8 MB/s` · `93 IOPS` · P50 `11.18 ms` | **`485.5 MB/s`** · **`4,603 IOPS`** · P50 **`0.15 ms`** | **32.4× 吞吐 / 53.0× 低延迟** |
| **128M 连续顺序流 (1M × 128)** | `177.7 MB/s` · P50 `5.50 ms` | **`186.3 MB/s`** · P50 **`5.38 ms`** | **`1,145.8 MB/s`** · P50 **`0.78 ms`** | **6.4× 吞吐** |
| **8 文件 × 16M 4 线程并发 64K** | `11.7 MB/s` · `188 IOPS` · P50 `19.62 ms` | `7.4 MB/s` · `118 IOPS` · P50 `30.25 ms` | **`151.9 MB/s`** · **`2,431 IOPS`** · P50 **`0.58 ms`** | **13.0× 吞吐 / 33.8× 低延迟** |
| **200 × 64K 零碎小文件 (4T)** | `73.8 MB/s` · `1,181 IOPS` · P50 `1.21 ms` | `23.2 MB/s` · `371 IOPS` · P50 `1.22 ms` | **`430.3 MB/s`** · **`6,885 IOPS`** · P50 **`0.58 ms`** | **5.8× 吞吐** |

- **遥测统计**：`requests = 5,276`，`ram_hits = 4,925`（`123.4 MiB / 156.7 MiB`），`waf = 1.00×`，`errors = 0`。

</details>

<details>
<summary>展开查看标准内置基准（<code>tidecache-cli bench</code>，256 MiB 单包）</summary>

| 负载 | Direct HDD | TideCache Cold（首次热化） | TideCache Hot（NVMe） | Hot vs HDD 提升 |
| --- | --- | --- | --- | --- |
| **4K 随机读 (128 ops)** | `0.5 MB/s` · `133 IOPS` · P50 `7.72 ms` | `0.4 MB/s` · `99 IOPS` · P50 `8.01 ms` | **`2.2 MB/s`** · **`552 IOPS`** · P50 **`0.20 ms`** | **4.2× IOPS / 38.6× 低延迟** |
| **1M 顺序读 (64 MiB)** | `191.5 MB/s` · P50 `4.25 ms` | `153.3 MB/s` · P50 **`3.51 ms`** | **`340.5 MB/s`** · P50 **`0.90 ms`** | **1.8× 吞吐** |
| **4 线程混合 64K (8 MiB)** | `8.1 MB/s` · `130 IOPS` · P50 `30.50 ms` | **`8.8 MB/s`** · `141 IOPS` · P50 **`26.80 ms`** | **`204.0 MB/s`** · **`3,263 IOPS`** · P50 **`0.72 ms`** | **25.2× 吞吐 / 42.4× 低延迟** |

- SSD 实际占用：`89.12 MiB / 256 MiB`；RAM 缓存命中 `2,927 / 3,210` 次（`73.8 MiB`）。
- 4K 热读 P95 为 `15.16 ms`（P50 `0.20 ms`），源于冷读后 2 个 `64 KiB` 尾块触发补回填（`+131,072 B`）。

</details>

---

## 快速上手

### 下载安装

从 [GitHub Releases](https://github.com/ZhangSanMo/TideCache/releases/latest) 下载 `TideCache-v0.1.0-windows-x64.zip`，解压后直接运行 `tidecache-ui.exe`（内含 `tidecache-ui.exe`、`tidecache-tray.exe`、`tidecache-cli.exe`）。也可从源码编译，见[从源码编译与测试](#从源码编译与测试)。

### 环境要求

- **操作系统**：Windows 10 20H2（Build 19042）及以上 / Windows 11
- **文件系统**：`entry_path` 与 `sync_root` 所在分区需为 **NTFS**
- **运行会话**：普通用户交互桌面会话（无需管理员权限，不支持 Windows Service / Session 0）

### 推荐方式：图形界面向导（三步完成）

1. **启动面板**：直接运行 `tidecache-ui.exe`（若尚未配置，将自动进入首次配置向导；已配置则自动拉起 `tidecache-tray.exe` 后台托盘引擎）。
2. **设定三路径与缓存上限**：
   - 将原机械盘目录改名作为 **`cold_store`**（例如 `D:\Games_Cold`）
   - 将原路径留空作为 **`entry_path`**（例如 `D:\Games`），确保原有快捷方式与游戏启动器无需修改路径
   - 在 SSD 上指定一个空目录作为 **`sync_root`**（例如 `E:\TideCacheRoot`），设置期望的缓存上限（如 `max_cache_mb`）
3. **日常无感使用**：关闭 `tidecache-ui.exe` 窗口后，仅由极轻量的 `tidecache-tray.exe` 驻留系统托盘。可在托盘菜单或面板中随时切换 **自动 / 手动冷 / 手动热**、配置直通目录（如 `**/Logs`）、查看缓存命中率与 TBW 统计，或开启开机自启。

<p align="center">
  <img src="docs/assets/ui-config.png" alt="TideCache 存储路径、淘汰水位与直通目录配置" width="840" />
</p>

### 命令行管理（CLI）

```powershell
# 生成默认配置文件（%APPDATA%\TideCache\config.toml）
.\tidecache-cli.exe init-config

# 启动托盘守护进程（或直接启动 tidecache-ui.exe 自动拉起）
.\tidecache-tray.exe

# 查看运行状态与遥测（支持 --json 输出）
.\tidecache-cli.exe status

# 查询或切换模式（status | auto | cold | hot）
.\tidecache-cli.exe mode status
.\tidecache-cli.exe mode hot

# 手动触发对账 / 淘汰 / 重启
.\tidecache-cli.exe trigger reconcile
.\tidecache-cli.exe trigger evict

# 配置普通用户登录自启 / 取消自启 / 安全退出
.\tidecache-cli.exe autostart install
.\tidecache-cli.exe autostart uninstall
.\tidecache-cli.exe stop
```

<details>
<summary>展开查看核心配置参考（<code>%APPDATA%\TideCache\config.toml</code>）</summary>

```toml
[mount]
entry_path = "D:\\Games"
cold_store = "D:\\Games_Cold"
sync_root = "E:\\TideCacheRoot"
workers = 0                     # 0 = 自动适配 (2~4 线程)

[entry]
default_mode = "cold"           # 静默默认冷模式（0 TBW 更新）
auto_hot_on_launch = true       # 启动目录内 GUI 应用/游戏自动切热
auto_cold_delay_secs = 30       # 进程全部退出后延迟归冷秒数
passthrough_dirs = ["**/Logs"]  # 支持通配符，热模式下永久直通 HDD

[writeback]
enabled = true
debounce_ms = 1500              # 脏文件防抖回写延迟

[reconcile]
interval_secs = 0               # 0 = 不轮询，避免唤醒休眠机械盘
watch_cold_store = true         # 被动事件监听冷盘外部变更

[cache]
max_cache_mb = 65536            # SSD 缓存软上限（MiB，0 表示不限）
ram_cache_mb = 0                # 0 = 自动适配共享内存预读缓存 (64~512 MiB)
high_watermark = 85             # 触发淘汰高水位 (%)
low_watermark = 70              # 淘汰目标低水位 (%)
min_residency_secs = 120        # 新水合文件最小驻留保护时间
```

状态与日志默认位于 `%LOCALAPPDATA%\TideCache\`（`logs\tidecache.log` 采用 `5 MiB × 3` 滚动日志，静默期 0 写入）。

</details>

---

## 常见问题

**Q：使用 TideCache 会触发游戏反作弊（如 Vanguard、ACE、EAC）封号吗？**  
不会注入游戏进程，也不安装任何第三方内核驱动。TideCache 仅调用 Windows 10/11 原生内置的 Cloud Files API（`cldflt.sys`，与系统自带 OneDrive 相同），以普通用户权限运行。

**Q：意外断电、程序崩溃，或以后不想用了会丢数据吗？**  
不会。**`cold_store`（机械硬盘）始终是唯一真相源**。正常运行时的修改会原子回写至机械盘；异常断电重启后会自动扫描并抢救未落盘的脏文件；卸载或停用时，只需安全退出并移除 `entry_path` 联接，将 `cold_store` 改回原目录名即可，数据 100% 完整无锁定。

**Q：Steam / WeGame 更新几十 GB 游戏会狂写 SSD 吗？**  
静默状态下 TideCache 处于 **Cold Mode**，入口直通机械硬盘，产生 **`0 B` SSD 写入**。进行大型游戏下载、大版本更新或完整性校验前，**建议在托盘或面板中先切换为「手动冷（Manual Cold）」锁定冷盘再更新**，避免启动器窗口触发自动切热而占用 SSD 空间与写入寿命；更新完成后切回「自动（Auto）」即可。游戏启动切入热模式后，也只会按 `1.00×` 精确水合实际读取的数据块。

**Q：如果 SSD 空间快满了怎么办？**  
除了按 `max_cache_mb` 与 `high_watermark / low_watermark` 自动淘汰冷数据外，内置的 **Disk Guard** 会在物理盘剩余空间低于安全阈值（`>= 20 GiB` 分区取 `max(5%, 10 GiB)`，小分区取 `< 5%`）时自动介入紧急释放，同时严格保留未回写的脏文件。

---

## 从源码编译与测试

### 编译

需要 Rust 工具链（`stable-x86_64-pc-windows-gnu` 或 `msvc`）：

```powershell
# 1. 编译核心引擎与托盘程序（输出至 target/release/tidecache-cli.exe, tidecache-tray.exe）
cargo build --release

# 2. 编译独立监控界面（输出至 ui/target/release/tidecache-ui.exe）
cargo build --release --manifest-path ui/Cargo.toml
```

### 单元测试与实机验收

```powershell
# 零磁盘写入单元测试
cargo test
cargo test --manifest-path ui/Cargo.toml

# 实机 CFAPI 场景验收套件（需交互式桌面会话，覆盖写回/穿透/冲突/断电恢复/3x3 并发矩阵等）
.\target\release\tidecache-cli.exe scenario-test

# 真实磁盘基准测试（自动清理临时沙盒）
.\target\release\tidecache-cli.exe bench --cold-sandbox D:\.tidecache_bench_sandbox --sync-root E:\TideCache\.sandbox_bench_sync --size-mb 256
```

---

## 架构与开发文档

- [领域术语表（Glossary）](GLOSSARY.md)
- [跨模块架构与核心不变量](docs/architecture.md)
- [ADR-0001：纯 1.0× 按需水合与解耦 RAM 预读](docs/adr/0001-pure-demand-hydration-with-ram-readahead.md)
- [ADR-0002：移除 TBW 节流与 Pin 规则](docs/adr/0002-remove-tbw-throttling-and-pin-rules.md)
- [分阶段演进路线与验收门控](docs/roadmap.md)
- [Windows Cloud Files API 实战陷阱](docs/cfapi-gotchas.md)
- [进程感知归因与冷扫治理](docs/process-attribution.md)
- [Agent 协作指南](AGENTS.md)

---

## 许可协议

本项目采用 **[MIT + No Capture License (MITNC-1.1)](LICENSE)**（`SPDX: LicenseRef-MITNC-1.1`，Source-Available 协议）：

- 对绝大多数个人、团队、研究者与商业用户，享有与标准 MIT 一致的免费使用、修改、分发与商用权限。
- 明确保留对实行“不对等 AI 研究限制或 VIP 封闭门控”之受控集团（及其爬虫、训练/评测管线与模型）的一切权利（含欧盟指令 2019/790 Art. 4(3) 文本与数据挖掘保留条款）。
- 不限制独立非受限用户自行使用任何 AI 工具辅助开发；完整条款请参阅根目录 [`LICENSE`](LICENSE)。
