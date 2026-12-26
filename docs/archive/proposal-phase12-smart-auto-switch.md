# Phase 12 Design Proposal: Hot-Start Smart Update Retreat, Auto-Passthrough & Minimalist UI

> Status: **Implemented, Verified & Archived** (2026-12-25, Phases 12A + 12B + 12C + 4×3 concurrency hardenings + Gate 10; 2026-12-26 dogfooding hardening subsequently replaced `.log`-extension retreat heuristics with pure behavior-based `retreat_blocking_pending_count` and universal `SkippedStaleCold`). Active runtime invariants now live in [`../architecture.md`](../architecture.md) and [`../roadmap.md`](../roadmap.md).

## 1. 背景与核心诉求

当前 Phase 11 的冷热入口（`Cold <-> Hot`）依赖两项手动维护的 glob 配置：
- `ignore_exes`：手动枚举 `*update*.exe, *patch*.exe, TinyDL*.exe, TenioDL.exe, tcls_core.exe, ...`
- `passthrough_dirs`：手动枚举 `Logs, **/Game/Logs, Replays`

在真实使用（尤其是 WeGame、TCLS、米哈游启动器、Steam 等现代游戏启动器）中，单纯“把启动器拦在冷盘”并**不理想**：
1. **启动器冷启动太慢**：现代启动器（CEF/Electron/Qt）包含大量零碎 DLL、UI 资源与本地脚本，在机械盘（Cold）上冷启动往往卡顿十多秒。
2. **启动器热启动后点更新会伤盘**：如果放行启动器热启动，用户发现有更新并点击“更新”时，几 GB~几十 GB 的补丁会直接写向 SSD `sync_root` 造成双写与 TBW 损耗。
3. **更新完又要立刻进游戏**：更新一结束，用户马上会点“开始游戏”，希望此时已经自动切回热盘（SSD），不漏掉游戏首屏与 `.pak` 加速。
4. **配置与 UI 负担重**：「规则与配置」页裸露两条长 glob 文本框，维护繁琐且与引擎自动管理理念不协调。

**Phase 12 核心目标**（以“每次更新开头牺牲几十 MB 可忽略 SSD TBW”换取极速体验与零日常配置）：
- **热启动不卡顿**：启动器与游戏一律 `0 ms` 自动切热，秒开启动器。
- **更新自动退冷（护盘）**：热态下监测到更新写风暴，自动安全退回冷盘（`Hot -> Cold`），后续绝大部分补丁直写机械盘（0 TBW）。
- **更完自动回热（开玩）**：冷盘写入静默 + 增量对账完成后，若启动器仍在运行则自动切回热盘（`Cold -> Hot`），直接准备启动游戏。
- **零名单维护 & 优雅 UI**：彻底免去手动维护 `ignore_exes` 与 `passthrough_dirs`，主界面极简清爽，折叠区支持叠加补充与一键撤销。

---

## 2. 核心机制一：热启 → 写风暴退冷 → 更完自动回热（替代 `ignore_exes`）

完全放弃基于 exe 名称的复杂黑白名单和会错杀双角色程序的“永久拉黑”，改用四阶段闭环状态机：

### 2.1 阶段 1：启动器 / 游戏启动 → `0 ms` 自动切热
- **引擎不内置硬编码忽略名单**（彻底透明、无隐藏黑箱），所有忽略规则完全由 `config.toml` 中的 `entry.ignore_exes` 驱动。
- 新生成的默认配置（`EntrySection::default().ignore_exes`）精简为极简透明默认值：`*unins*.exe, *卸载*.exe, *crash*.exe, *bugreport*.exe`（不再默认塞入 `*update* / *patch* / TinyDL / TenioDL / tcls_*`）；用户随时可在配置或折叠抽屉里增删甚至清空。
- 只要目录内有未被 `ignore_exes` 命中的交互进程启动，且当前未处于冷态更新写入期，**立刻 `0 ms` 切换 `Cold -> Hot`**，并将该 PID 纳入 `active_pids`。
- **体感**：启动器几百个零碎资源全部走 SSD 加速，秒开；如果没有更新，直接点“开始游戏”全程已在热盘。

### 2.2 阶段 2：点击更新 → 热态写风暴安全退冷（`Hot -> Cold` Update Retreat）
当用户在已处于 `Hot` 模式的启动器里点击“更新”（或启动器后台开始静默自动更新）时：

1. **写风暴触发检测（`WritebackWorker` / `DirtyTracker`）**
   - 在热态下维护一个轻量的 **10 秒滑动窗口脏写统计**：统计经由 `sync_root` 写入并进入脏队列的累计字节数（以及新增/覆写文件数）。
   - 当 10 秒内满足 **`热态脏写 >= 48 MiB`**（默认值，可在 `config.toml` 中通过 `retreat_write_mb` 覆写），触发 **`Update Retreat（热态退冷）`**。
2. **快速排空与安全门禁（守住数据一致性底线）**
   - **零延迟急刷盘**：临时将 `WritebackWorker` 防抖延迟从 `1500 ms` 降为 `0 ms`，将已关闭的脏文件以最快速度刷回 `cold_store`。
   - **跳过 `active_pids` 软门禁**：因为启动器本身还开着，不能等启动器退出才切冷。
   - **精细化脏文件门禁（短时轮询窗口，最长 3~5 秒）**：
     - 放行常开只写的小日志文件（如 `.log` 且 `< 5 MiB`，它们句柄留在 `sync_root` 上，后续关闭时仍由 `WritebackWorker` 正常刷回冷盘，不会引发更新器重命名失败）；
     - 要求**非日志类脏文件归零（`non_log_dirty == 0`）**后，立即原子切换 `entry_path` Junction 指向 `cold_store`（`Cold`），置位 **`update_retreat_active = true`**，并点亮 **`cold_write_mute`**！
3. **代价与效果**
   - **TBW 代价**：仅更新最开头触发检测的那 `~48–64 MiB` 先经过 SSD（对 600 TBW SSD 不足 `0.00001%`）。
   - **护盘效果**：切冷后，后续新创建/新打开的所有补丁分片、解压包、替换文件全部**直写机械盘（0 TBW）**。
4. **诚实说明的 Windows OS 边界（单文件死锁保护）**
   - 现代主流更新器（WeGame/TenioDL、Steam、米哈游分卷包、解压覆盖）均采用多分片/多文件写入，分片关闭间隙即可触发排空并顺利退冷，后面 95%+ 流量全走机械盘。
   - 若极少数更新器只打开**唯一一个超大 `.tmp` 文件全程不关闭**一直灌写 10 GB，Windows 下已打开句柄无法随 Junction 迁移，且 `non_log_dirty > 0` 安全门禁会**拒绝强切**以防止更新损坏；该次更新自动回退由 `TbwBudget` 关闭预读并控 WAF=`1.0×`，同时若其位于固定下载子目录，可由下文自动直通机制一劳永逸解决。

### 2.3 阶段 3：更新持续期 → 冷态写静默锁（`Cold Write-Mute`）
- 退冷后，复用现成的零写入 `ColdStoreWatcher`（`ReadDirectoryChangesW`）：
  - 只要冷盘仍在持续接收补丁写入，持续刷新 `last_cold_write_at`，保持 `Cold` 不动，并零写入记录增量变更路径队列 `DeferredColdChanges`。

### 2.4 阶段 4：更新完成 → 自动对账并切回热盘（`Cold -> Hot` Auto-Return）
更新写入结束后，三条路径无缝衔接：
- **路径 A（全自动回热）**：`ColdStoreWatcher` 检测到冷盘连续 **8 秒无写入**（避开短暂网络波动或分片校验间隙），后台增量对账瞬间对齐新文件；检测到启动器仍在 `active_pids` 中 → **自动切换 `Cold -> Hot`**，清除 `update_retreat_active`。此时界面已就绪，用户点击“开始游戏”直接 100% 吃满 SSD（包括首句柄 `.pak`）！
- **路径 B（迫不及待秒开游戏）**：更新刚停 1~2 秒用户就立刻点了“开始游戏” → 若有新的游戏主进程在目录内创建窗口且近 2 秒无冷盘写入风暴 → **不等 8 秒直接立刻增量对账并切回 `Hot`**！
- **路径 C（更完直接关启动器）**：用户更新完顺手关掉启动器 → `active_pids` 清空 → 保持 `Cold`，清除 `update_retreat_active`，0 浪费。

### 2.5 阶段 5：玩完退出（或启动器托盘常驻）
- 游戏与启动器全部关闭 → `active_pids` 清空 → 经 `auto_cold_delay_secs`（默认 30 秒）自动 `Hot -> Cold`。
- 即使启动器长时间挂在托盘停留在 `Hot` 模式，闲置状态 **SSD 写入为 0 B**；若后台突然触发自动更新，阶段 2 的**写风暴退冷**会再次自动接管，形成完整自洽闭环。

---

## 3. 核心机制二：大写入目录自动直通（替代 `passthrough_dirs`）

### 3.1 TBW 权衡与策略
- 普通游戏 `Logs` 目录单次仅写几 MB~几十 MB，一年累计不足 20 GB（< 600 TBW 的 `0.003%`），**不再要求用户手动配置小日志目录**。
- 引擎只自动抓大头：`Replays`（录屏）、`CrashDumps`、更新器临时下载目录（如 `Patch/`、`Temp/`、`Downloads/`）。

### 3.2 自动识别与安全生效
1. **轻量统计（零额外磁盘 I/O）**：在 `WritebackWorker` + `FetchEngine` 内存中按相对父目录维护有界统计表（上限 512 项）：`writeback_bytes` 与 `cfapi_read_hits`。
2. **晋升条件**：
   - `writeback_bytes >= 256 MiB`（`config.toml` 可覆写 `auto_passthrough_threshold_mb`，默认 `256`，`0` 关闭）；
   - `cfapi_read_hits == 0`（纯写入，从未通过 CFAPI 被读取过）；
   - **安全过滤**：非根目录，且不含核心资产扩展名（`.exe`, `.dll`, `.pak`, `.vpk`, `.sav`, `.save`, `.ini`, `.cfg`）。
3. **安全生效与可逆**：
   - 仅在下次空闲 `Hot -> Cold` 刷盘无锁后，自动在 `sync_root` 中转换为指向 `cold_store` 的 NTFS Junction，并持久化至 `%LOCALAPPDATA%\TideCache\state\auto_passthrough.json`。
   - **特别价值**：一旦某个更新器的固定下载目录（如 `Temp/`、`Patch/`）被自动直通，今后哪怕在热态下更新，连开头那 48 MiB 都直接落机械盘！
   - 用户可随时在 UI 折叠区一键 `×` 撤销（记入 `excluded` 列表不再自动添加）。

---

## 4. UI 层的减负与优雅设计（`tidecache-ui`）

延续现有浅色卡片风格（`Theme::Light`、`card_style`、`badge_style`、中英双语 `Lang::Zh / Lang::En`），核心原则：**“主界面零长输入框、运行状态透明可感、补充规则叠加不冲突、自动决策一键可逆”**。

### 4.1 「规则与配置」页（`view_config`）重构

1. **主卡片瘦身（移除两条刺眼的长 glob 输入框）**
   - 在 `SSD 缓存上限` / `每日 TBW 预算` 下方，新增一行与「护盘模式」完全统一的分段控制行：
     - 标签：`自动冷热识别：` / `Smart Auto-Switch:`
     - 分段按钮：`智能热启与更新退冷（推荐）` / `传统名单模式`（对应 `smart_auto_hot = true / false`）
     - 一行 `size(11) TEXT_MUTED` 清晰说明：
       - ZH：`启动器与游戏秒切热盘加速；检测到更新写入自动退回冷盘护盘，更新完毕自动切回热盘，无需手动维护名单。`
       - EN：`Starts launchers & games fast on Hot; auto-retreats to Cold during updates to protect TBW, then returns to Hot when done — no manual lists needed.`
   - 主卡片整体高度缩减约 35%，告别满屏通配符噪音。

2. **折叠抽屉：`▸ 手动补充与自动直通`（默认收起，明确“叠加补充”语义）**
   - 标题明确避免“覆写”歧义：
     - 收起态：`▸ 手动补充与自动直通（已自动直通 N 个目录）`
     - 展开态：`▾ 手动补充与自动直通（已自动直通 N 个目录）`
   - 展开后采用 `#F9FBFE` 浅底 + `1px GRID_LINE` 圆角内嵌区块，分为两段：
     - **引擎自动直通目录**：横向 `Pill / Tag` 芯片列表（如 `Replays ×`、`Temp ×`），点击 `×` 立即撤销并排除；为空时显示柔和提示 `暂无自动直通目录（纯写入超 256 MB 时自动识别）`。
     - **手动补充规则（叠加生效，不会关闭智能模式；引擎无隐藏内置名单）**：
       - `自动热启忽略程序 (ignore_exes)`：默认精简为 `*unins*.exe, *卸载*.exe, *crash*.exe, *bugreport*.exe`，可自由增删或清空
       - `额外直通子目录 (passthrough_dirs)`：placeholder `留空即全自动（例：Replays, Temp）`

### 4.2 「概览」页（`view_overview`）无打扰实时微反馈

仅在特定状态激活时，在入口模式卡片右上角展示极简圆角徽章（平时 0 空间占用）：
- **退冷刷盘中**：琥珀色徽章 `检测到更新写入 · 正在安全退冷...`（`Update detected · Retreating to Cold...`）
- **更新退冷保护中**：蓝色徽章 `更新写入中 · 冷盘 0-TBW 保护`（`Updating · Cold 0-TBW Guard`）
- **更新结束等待回热**：淡绿色副行提示 `写入已停止，即将自动切回热盘...`（`Writes settled, returning to Hot...`）

让用户在 WeGame 里点击“更新”→ 看到徽章自动切冷护盘 → 更完自动切回热盘，全程所见即所得、心里有底。

### 4.3 IPC / `StatusSnapshot` 增量字段（向后兼容，`#[serde(default)]`）
- `StatusSnapshot` 新增只读遥测：
  - `smart_auto_hot: bool`
  - `update_retreat_state: String`（`""` | `"retreating"` | `"cold_updating"` | `"returning_hot"`）
  - `auto_passthrough_dirs: Vec<String>`
- 新增操作端点：
  - `POST /api/actions/remove-auto-passthrough?dir=<rel_path>`

---

## 5. 分步实施计划与验收门禁

### Phase 12A：热启 → 写风暴退冷 → 更完自动回热（核心引擎）
- **改动文件**：`src/config.rs`, `src/writeback.rs`, `src/entry.rs`, `src/engine.rs`, `src/ipc.rs`
- **验收门禁**：
  1. 单元测试覆盖：启动器打开 0 ms 切热；10s 热态脏写 ≥ 48 MiB 触发 0 ms 急刷盘 + 跳过 `active_pids` 退冷；小 `.log` 文件不阻塞退冷，非日志脏文件锁定则安全拦截防损坏；冷盘写入期间保持 Cold；写入静默 8s 后（`active_pids` 仍在）自动增量对账并切回 Hot；新游戏进程启动时不等 8s 立即回热；启动器关闭后保持 Cold。
  2. 现有 78/78 单元测试 + 交互式 CFAPI 回归测试全绿，0 warnings。

### Phase 12B：大写入目录自动直通
- **改动文件**：`src/writeback.rs`, `src/fetch_engine.rs`, `src/entry.rs`, `src/ipc.rs`
- **验收门禁**：
  1. 单元测试覆盖：累计回写 ≥ 256 MiB 且读取命中为 0 的目录自动登记；有读命中或含核心资产后缀的目录绝不误直通；仅在空闲 `Hot -> Cold` 刷盘后安全建 Junction；撤销后进入 `excluded` 不重复添加。

### Phase 12C：UI 减负与微反馈闭环
- **改动文件**：`ui/src/main.rs`（及 `ui/src/i18n.rs` 若需）
- **验收门禁**：
  1. 「规则与配置」主视图移除长 glob 输入框，默认收起「手动补充与自动直通」抽屉；展开可一键撤销自动直通芯片与叠加手动规则。
  2. 「概览」页正确显示退冷/更新保护/回热状态徽章，中英双语完整无截断。
  3. `cargo test --manifest-path ui/Cargo.toml` 与 `cargo build --release` 全绿，0 warnings。

---

## 6. 实测验收结果与 4 × 3 生命周期并发矩阵（已完成并加固）

- **验收结果**（2026-12-25，Release 三件套已同步至 `target/release/`，0 warnings）：
  - `cargo test`：**86 / 86 PASS**（含 12A 滑动窗口增量 delta / 退冷 / Path A/B/C、12B 自动直通与撤销、IPC 回归、以及 3 项 4×3 并发矩阵加固单测）。
  - `cargo test --manifest-path ui/Cargo.toml`：**15 / 15 PASS**。
  - 实机交互桌面 CFAPI `tidecache-cli phase11-test`：**6 / 6 PASS**（21.02s，49,176 并发读 0 错误）。
  - 实机交互桌面 CFAPI 永久回归门禁 `tidecache-cli scenario-test --gate 10`：**PASS**（31.79s，覆盖锁定 `patch.tmp` 拦截退冷并触发 15s 退避 → 锁定小日志 `launcher.log` 宽容并 5 MiB 突发写安全退冷 `cold_updating` + 冷盘 SHA-256 精确一致 → 8s 静默 Path A 自动回热 → `Logs\Patch` 自动直通 NTFS Junction 激活 → `POST /api/actions/remove-auto-passthrough` 一键撤销保留冷盘数据）。
- **4 × 3 生命周期窗口 × 游戏启动时机（前 / 中 / 后）审计与加固结论**：
  - 完整矩阵已归档至 [`docs/roadmap.md`](roadmap.md#4--3-lifecycle-window--game-launch-concurrency-matrix-verified--hardened) 与 [`docs/architecture.md`](architecture.md)。
  - **核心一致性**：全部 12 个时机组合中，核心资产/存档/补丁包均无静默损坏或死锁风险（`transition_lock` 串行化所有物理 Junction 翻转与自动直通迁移，`non_log_pending == 0` 守住半截补丁底线）。
  - **3 处边界并发加固（已全部实施并通过单测验证）**：
    1. **3B-During（`entry.rs`）**：`try_update_retreat` 刷脏前快照 `pre_flush_pids`，若 3.5s 刷脏窗口内策略变更或有新受管 PID 启动，则中止退冷（`AbortedByActivity`）留在 Hot。
    2. **2-During（`entry.rs`）**：`UpdateRetreatMeta` 维护单调递增 `cold_write_seq` / `returning_cold_seq` 因果序列号，`try_auto_return_hot` 拿到 `transition_lock` 后若检测到 `ReturningHot` 排队期间冷盘突发新写，立即回退 `ColdUpdating` 并中止翻转。
    3. **3B-After（`writeback.rs`）**：`flush_one_file` 对 `< 5 MiB` `.log` 后台延迟回写前比对 mtime，若 `cold_mt > sync_mt + 1s` 则安全跳过覆盖（`Ok(FlushOutcome::Flushed(0))`）。
