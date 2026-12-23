# TideCache（潮汐缓存）

基于 Windows 原生 Cloud Files API（`cldapi.dll` + `cldflt.sys`）与 Rust 构建的 **HDD → SSD 冷热分层加速引擎**：

- **零自定义内核驱动、零 UAC 提权**：直接依托原生 `cldflt.sys` 与 NTFS 稀疏占位符，规避驱动签名与反作弊拦截。
- **字节区间级局部水合（Partial Hydration）**：大体积资源包（如 10–50 GB `.pak`）仅将实际读取的热区间水合到 SSD，其余区间保持稀疏空洞。
- **HDD 为唯一真相源 & 保护 SSD TBW**：进程崩溃或卸载不破坏 HDD 冷数据；通过准入与水位策略减少无效写入。

## 环境要求

- Windows 10 20H2（Build 19042）及以上 / Windows 11，NTFS 分区，普通用户交互桌面会话运行
- Rust `stable-x86_64-pc-windows-gnu`（或 `msvc`）

## 快速开始

```powershell
# 编译 Release
cargo build --release

# 在桌面交互终端运行 Phase 0 验收（默认复用已有冷数据文件以保护 SSD TBW）
.\target\release\tidecache.exe poc-test --sandbox-dir E:\TideCache\.sandbox_poc --size-mb 16
.\target\release\tidecache.exe poc-test --sandbox-dir E:\TideCache\.sandbox_poc --size-mb 1024
```

## 项目文档

- [分阶段路线图与验收门控](docs/roadmap.md)
- [Cloud Files API 与工具链实战陷阱](docs/cfapi-gotchas.md)
- [Agent 协作指南](AGENTS.md)
