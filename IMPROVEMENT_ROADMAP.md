# AllStore 架构改进路线图

> 基线版本：**1.1.1**（阶段一～四于 1.0.12 全部完成，D01–D14 已落地；1.0.15–1.0.16 清完两项架构债，1.1.0 完成 240Hz 滚动性能优化与 GitHub 直链下载修复，1.1.1 完成界面文案整理、文档补全与相似名称匹配修复）  
> 定位：纯 Rust / 单 exe / 免运行时的 Windows 软件聚合客户端  
> 用途：本文是 AllStore 后续开发的**唯一改进清单与执行依据**；每个方向都有明确的设计、涉及模块、验收标准和所属阶段，开发按阶段顺序推进，每阶段可独立验证、独立回退。

> 现行模块结构以 README「软件架构」与 CONTRIBUTING 目录表为准：`app.rs` 已拆分为 `src/app/*`，来源实现已迁入 `src/sources/*`，持久化已迁至 `cache.db` / `state.db` 双库；第 1 节保留 1.0.12 基线记录用于对照。

---

## 0. 怎么使用这份文档

1. 按「阶段」推进：**阶段一 → 阶段二 → 阶段三 → 阶段四**，每阶段结束必须跑通 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test` 与 `cargo build --release`，并完成实机验证与版本同步。
2. 每完成一个条目，把第 9 节进度追踪表的状态从 `[ ]` 改为 `[x]`，并在 `CHANGELOG.md` 记录用户可见变化。
3. 不跨阶段提前做依赖下一阶段设计的改动；如果实施中发现设计需要调整，先改本文再改代码。
4. 阶段内保持旧路径可回退：旧 JSON 只在新库验证通过后停用，不一次性删除。

---

## 1. 现状基线

### 1.1 模块与职责

| 模块 | 职责 | 规模 / 备注 |
|---|---|---|
| `app.rs` | Win32 窗口、消息循环、UI 绘制、导航与状态机 | ~304 KB，最大模块 |
| `source.rs` | 多源目录抓取、合并、瘦源补齐、链接探测、来源开关 | ~88 KB，6 个源分支集中于此 |
| `net.rs` | WinHTTP 封装、超时、代理、下载、日志 | ~51 KB |
| `downloads.rs` / `persist.rs` | 下载队列、断点续传、校验、静默安装；JSON 持久化 | 83 KB / 9 KB |
| `update.rs` | 更新检查、快照新鲜期、忽略列表 | 27 KB |
| `store.rs` / `scoop.rs` / `choco.rs` | 各货架的增量/缓存与安装适配 | 16 / 19 / 47 KB |
| `catcache.rs` | 合并目录缓存、30 分钟新鲜期、基线保护 | 6.7 KB |
| `installed.rs` / `library.rs` / `updates_ui.rs` / `settings_ui.rs` | 已装扫描、本地库、更新与设置界面 | 合计 ~190 KB |
| `background.rs` / `headless.rs` / `selfupdate.rs` | 后台 shelf、计划任务 `--check-updates`、自更新 | 10 / 4.5 / 4.8 KB |

### 1.2 当前持久化：`%LOCALAPPDATA%\AllStore\` 下 13 个 JSON

全部采用「读整份 → 内存改 → 序列化 → 临时文件 + rename 覆盖」模型，总计约 2.2 MB：

| 文件 | 内容 | 写入频率与粒度问题 |
|---|---|---|
| `catalog.json` | 合并目录（classes + apps，约 1941 行、1.02 MB） | 每次目录刷新/链接修复整份重写 |
| `store.json` | 微软商店货架（578 KB） | 后台 shelf 到齐后整份替换 |
| `scoop.json` | Scoop 货架（211 KB） | 同上 |
| `choco.json` | Chocolatey 货架（162 KB） | 同上 |
| `github.json` | GitHub 源缓存 | 同上 |
| `urlcheck.json` | 下载地址探测结果（51 KB，24h TTL） | 每批探测完成后整份重写 |
| `mirrors.json` | 镜像可用性（23 KB，14 天 TTL） | 同上 |
| `updates.json` | 更新快照 + 忽略列表（261 KB） | 每次更新检查整份重写 |
| `sources.json` | 来源开关配置 | 设置变更时 |
| `view.json` | 当前导航、滚动位置、筛选 | 页面切换/退出 |
| `window.json` | 窗口矩形与最大化状态 | 退出 |
| `downloads.json` | 下载队列快照 | 队列变化 |

**核心痛点不是 JSON 解析慢，而是写入粒度太粗、缺乏事务与并发隔离：**
- 任一源弱网只回部分行，就必须与整份目录博弈（1.0.10 为此加了 90% 瘦源阈值与 75% 基线保护，属于策略层补丁，不是架构层解决）。
- `--check-updates` 计划任务与主进程可能同时写 `updates.json` / `catalog.json`，目前只靠原子 rename 避免文件截断，无法避免「后写覆盖先写」。
- 每次启动对全量源做条件缺失的重拉，没有 `etag / last_modified / 负缓存`，弱网下请求浪费明显。
- 不支持按字段查询/全文检索，搜索、筛选、排序都在 UI 线程内存中扫 `Vec<App>`。

### 1.3 已完成的稳定性修复（1.0.9 / 1.0.10，作为回归基线）

- 主目录 30 分钟新鲜期 + 后台静默刷新；`FRESH_SNAPSHOT` 统一到 30 分钟。
- WinHTTP 按请求类型分档超时：控制面 `(5s, 8s, 8s, 20s)`，流式下载 `(10s, 15s, 15s, 60s)`。
- `repair_links` 移出首屏关键路径，通过 `WM_APP_REPAIR` 异步替换并保留滚动位置。
- 去掉分类点击的 token 硬门槛；token 未就绪时用本地缓存立即渲染，再异步补全。
- 瘦源阈值 50% → 90%；`catcache::save` 增加 75% 基线保护，阻断缓存逐次退化。
- 后台 shelf 进度不再刷屏覆盖状态栏。

> 后续所有改动不得破坏上述行为；第 9 节的回归项必须持续通过。

---

## 2. 行业对标：软件商店的整体架构

调研覆盖 16 个代表性产品，归纳为四大范式。**软件商店不是「一个带数据库的 UI」，而是「目录源 → 索引分发 → 发现查询 → 下载安装 → 安全与后台」五层流水线**；持久化只是第二、三层中的一环。

### 2.1 四大范式

| 范式 | 代表产品 | 目录与分发 | 安装引擎与事务 | 安全边界 | 更新与后台 |
|---|---|---|---|---|---|
| **A 受管商店** | Apple App Store / Mac App Store、Google Play、Microsoft Store | 中心化审核 + 平台托管；AAB / MSIX 按设备裁剪 | 系统守护进程安装；MSIX 64KB 块差分、PAD 差分、Delivery Optimization P2P | 强制签名 + 审核 + OS 内核沙箱（App Sandbox / UID+SELinux / AppContainer） | 系统级统一驱动 |
| **B 内容寻址 / 不可变** | Flatpak / Flathub、Snap、Nix | OSTree 版本图 / 签名断言 + channel / narinfo + NAR | 原子切换 + 回滚（OSTree deployment、Snap revision、Nix profile 符号链接）；static delta 增量 | bubblewrap+seccomp+portal / AppArmor+interfaces / 构建期沙箱 | snapd 每天 4 次；GNOME Software 按 AppStream 年龄每天 1 次 |
| **C 索引 + 归档** | apt / dnf / pacman / Homebrew | repo 索引（Packages / repomd / `.db`）+ GPG 签名 | 依赖求解 + 全局写锁；整包替换，缓存作回滚防线 | 无包级沙箱，靠包签名 + Polkit/SELinux | 显式命令 |
| **D 元数据联邦 / 聚合** | WinGet、Scoop、Chocolatey、UniGetUI、联想/腾讯/360 软件管家 | 只存元数据或清单，包取自厂商直链；GitHub YAML → `source.msix` 预索引、Git bucket JSON、NuGet OData、自营 CDN | 调原生安装器静默参数 / PowerShell 脚本 / shim；无统一事务 | 哈希校验为主（WinGet `InstallerSha256` + PR 校验；Scoop 仅哈希）；国内客户端靠人工审核 + 云查杀 | 无内建服务，或进程内定时（UniGetUI 1h），国内客户端常驻托盘+服务 |

### 2.2 七个关键架构决策点

1. **目录源**：中心化 API（可控可审核）↔ 开放清单仓库（社区驱动、免托管）↔ 聚合层（不自建索引，只转发）。AllStore 属 D 类聚合，但比 UniGetUI 更深入，已自建下载、校验、静默安装与更新检查。
2. **索引分发**：WinGet 把 YAML 预编译为 `source.msix` 内 SQLite，Schema 2.0 包中心化使索引 ZIP 缩小 79%；Homebrew 用 `mtime` + 条件 GET；Scoop 用 `git pull`；Flathub 生成 static delta。**共性是绝不在每次启动时全量重拉原始清单**。
3. **增量与去重**：下载增量（MSIX 64KB 块 / Steam 1MB chunk / Epic 滚动哈希）与磁盘去重（OSTree / Nix 内容寻址 + 硬链接）两条线。
4. **事务与回滚**分三档：结构级（Nix profile、OSTree、Snap，近 O(1) 切换）> 记录级（apt 3.2 / dnf5 history undo）> 缓存级（pacman 保留旧包手动降级）。WinGet / Scoop / Chocolatey 基本无事务。
5. **安全边界**：哈希只证明「下载物与清单一致」，不证明「发布者可信」；运行隔离只有受管商店与 Flatpak/Snap 具备。
6. **更新检测**：守护进程轮询 + 系统信号 ↔ 显式命令 ↔ 进程内定时（需常驻托盘）。
7. **UI 与后端解耦**：GNOME Software / KDE Discover 只通过 PackageKit / libflatpak / snapd 调用，不直接写盘；PackageKit 保证同一时刻只跑一个事务；UniGetUI 用 `IPackageManager` 抽象 + 全局操作锁（因 WinGet 本地 SQLite 不支持并发）。

### 2.3 对 AllStore 的具体借鉴

| 借鉴来源 | 落到 AllStore | 优先级 |
|---|---|---|
| WinGet `index.db` / `installed.db` + Schema 版本化 | 双库 `cache.db` / `state.db` + `PRAGMA user_version` + 按源事务替换 | P0 |
| Homebrew 条件 GET / Nix 正负面 TTL | `etag / last_modified / fetched_at / last_error` 与负缓存 | P0 |
| PackageKit 单事务 / UniGetUI 全局操作锁 | 单写者串行队列 + 命名互斥锁（覆盖计划任务） | P0 |
| UniGetUI `IPackageManager` 抽象 | 6 个源拆成独立模块实现统一 trait | P1 |
| WinGet `source reset` / 失败可重建 | `cache.db` 自检与一键重建，`state.db` 滚动备份 | P0 |
| UniGetUI 操作历史限长 | 安装/更新历史保留最近 1000 条 | P2 |

---

## 3. 差距矩阵（五层对照）

| 层 | AllStore 现状 | 目标状态 | 差距 | 优先级 |
|---|---|---|---|---|
| **L1 目录源** | 联想 / 腾讯 / GitHub / Store / Scoop / Choco 硬编码分支于 `source.rs`；无 ETag | 统一 `Source` trait；每个源有独立元数据与开关；条件请求 + 负缓存 | 高 | P0/P1 |
| **L2 索引分发与存储** | 13 个整份覆盖 JSON；魔法 TTL 散落源码；无事务 | SQLite 双库 + 按源事务替换 + `source_meta` 统一 TTL/基线 + WAL | **高** | **P0** |
| **L3 发现查询** | 内存 `Vec<App>` 线性过滤、无持久化索引 | `apps` 表 + 索引 + FTS5 搜索；分类与排序可缓存 | 中 | P2 |
| **L4 下载安装** | 已有断点续传、SHA-256/签名校验、静默安装、队列持久化 | 操作队列串行化；安装历史；失败原因结构化；校验策略可配置 | 中 | P1/P2 |
| **L5 安全与后台** | WinHTTP 短超时、`--check-updates` 计划任务、自更新 | 计划任务与 GUI 互斥；缓存自检与重建；诊断面板；日志分级 | 中 | P0/P2 |

---

## 4. 改进方向清单（D01–D14）

每条包含动机、目标设计、涉及文件与验收标准；阶段归属见第 6 节。

### D01 · SQLite 双库基础设施【P0 · 阶段一】
- **动机**：消除整份 JSON 覆盖、无事务、进程间并发覆盖。
- **设计**：`rusqlite = { version = "0.32", features = ["bundled"] }` 静态编译进单 exe，bundled SQLite 默认启用 FTS5，保持免运行时形态。`cache.db`（可删可重建）+ `state.db`（不可丢弃），`PRAGMA journal_mode=WAL`、`busy_timeout=5000`、`PRAGMA user_version` 迁移框架。
- **文件**：`Cargo.toml`、新增 `src/db.rs`、新增 `src/db/`（若拆分）。
- **验收**：冷启动自动建库；重复启动不破坏数据；损坏 `cache.db` 自动重建；单测覆盖 schema 版本与 KV 往返。

### D02 · 单写者串行与跨进程互斥【P0 · 阶段一】
- **动机**：主进程与 `--check-updates` 计划任务写同一目录。
- **设计**：Windows 命名互斥锁 `Local\AllStore-Writer` + 进程内 `Mutex`；所有写事务走统一入口；UI 线程只读，沿用 worker + `PostMessage`。
- **文件**：`src/db.rs`、`src/headless.rs`、`src/background.rs`、`src/app.rs`。
- **验收**：并发双进程写不报错、不丢数据；UI 点击在写事务期间仍即时响应。

### D03 · 纯 KV 缓存迁移【P0 · 阶段一】
- **动机**：低风险验证 SQLite 读写与迁移路径。
- **设计**：`urlcheck.json`、`mirrors.json`、`github.json`、`updates.json` 的 `ignored` 迁入 `cache.db` / `state.db` 的 `kv` 与 `url_checks` / `mirrors` / `ignored_updates` 表；启动时若库为空则从旧 JSON 一次性导入；导入成功不删旧文件（保留回退）。
- **文件**：新增 `src/db.rs`、`src/source.rs`、`src/update.rs`。
- **验收**：旧数据完整导入；断网下探测结果与忽略列表仍生效；单元测试与实机日志确认命中。

### D04 · `apps` / `classes` / `source_meta` 索引层【P0 · 阶段二】
- **动机**：把「整份目录覆盖 + 源码内魔法基线」换成「按源事务替换 + 元数据驱动」。
- **设计**：`apps(source, origin_id)` 主键，字段 `name / category / version / size / downloads / dl_a / dl_b / logo / hash / publisher / portable / extra_json`；索引 `(source, category)`、`(name)`；`classes` 存分类树；`source_meta(source, fetched_at, row_count, baseline_count, etag, last_modified, last_error)` 统一承载 TTL、90% 瘦源阈值与 75% 基线保护。
- **文件**：`src/db.rs`、`src/catcache.rs`、`src/source.rs`、`src/app.rs`。
- **验收**：单个源失败或行数低于 `baseline_count × 0.9` 时事务回滚，旧行完整保留；其余源正常提交；总数不再因弱网跳变。

### D05 · 条件刷新与负缓存【P0 · 阶段二】
- **动机**：减少弱网无效请求与反复撞死链。
- **设计**：`net.rs` 支持 `If-None-Match` / `If-Modified-Since`，304 直接复用旧行；探测失败写入 `url_checks(ok=0)` 并按 TTL 负缓存；`source_meta` 记录 `last_error` 供诊断。
- **文件**：`src/net.rs`、`src/source.rs`、`src/db.rs`。
- **验收**：同 ETag 二次刷新返回 304 且无目录重写；死链在 TTL 内不重复 HEAD 探测。

### D06 · 货架与更新快照迁移【P1 · 阶段二】
- **动机**：`store.json` / `scoop.json` / `choco.json` / `github.json` / `updates.json` 仍是整份覆盖。
- **设计**：`shelves(source, saved_at, payload_json)` 独立存储，`update_snapshot` 存合并快照；后台 shelf 到齐后单事务更新对应行，不再触发合并目录重写。
- **文件**：`src/store.rs`、`src/scoop.rs`、`src/choco.rs`、`src/update.rs`、`src/background.rs`。
- **验收**：后台 shelf 更新不影响主目录行数；更新检查在快照新鲜期纯本地完成。

### D07 · 源模块 trait 化【P1 · 阶段三】
- **动机**：`source.rs` 已 87 KB，继续加源/加字段会持续膨胀。
- **设计**：定义 `trait Source { fn id(); fn fetch(&self, ctx) -> Result<Vec<App>>; fn install(...); }`，把联想、腾讯、GitHub、Store、Scoop、Chocolatey 拆到 `src/sources/*.rs`；`source.rs` 退化为注册表与合并器。
- **文件**：`src/source.rs`、新增 `src/sources/`。
- **验收**：行为不变、测试全过；新增一个源只需实现一个 trait 并注册。

### D08 · 安装与下载操作队列【P1 · 阶段三】
- **动机**：并发安装/下载/更新可能竞争同一文件与安装器。
- **设计**：全局操作队列（单写者 + 可取消任务），对应 PackageKit 单事务约束；队列状态持久化到 `state.db.download_queue`，支持重启恢复（下载中恢复为暂停，沿用现有语义）。
- **文件**：`src/downloads.rs`、`src/persist.rs`、`src/app.rs`、`src/db.rs`。
- **验收**：同时触发多个安装不冲突；重启后队列与 `.part` 断点一致。

### D09 · 已安装软件与安装历史【P2 · 阶段三】
- **动机**：已装状态靠每次扫描注册表/目录；缺少可追溯的操作记录。
- **设计**：`state.db.installed_apps` 缓存扫描结果（带 `scanned_at`，可手动刷新）；`action_history` 记录安装/更新/卸载/失败，上限 1000 条（UniGetUI 经验）。
- **文件**：`src/installed.rs`、`src/library.rs`、`src/db.rs`。
- **验收**：二次启动已装列表秒出；历史页可查最近操作且数据库不无限增长。

### D10 · FTS5 全文搜索与分类缓存【P2 · 阶段四】
- **动机**：当前内存线性过滤随目录增长变慢；搜索无中文分词与相关性排序。
- **设计**：`apps_fts` 虚拟表（名称/发布者/分类），触发器或事务内同步；UI 搜索改为 SQL 查询 + 分页，保留本地即时过滤作降级。
- **文件**：`src/db.rs`、`src/app.rs`、`src/gfx.rs`。
- **验收**：2000+ 行下输入即出结果；关键词大小写不敏感；数据库不可用时回退内存过滤不崩溃。

### D11 · 设置页「存储与诊断」面板【P2 · 阶段四】
- **动机**：缓存不可观测，出问题时用户只能靠日志。
- **设计**：显示 `cache.db` / `state.db` / `files/` 占用与各源 `fetched_at / row_count / baseline_count / last_error`；提供「清理缓存」「重建索引」「从 JSON 迁移」按钮；导出诊断包（脱敏日志 + schema 版本 + 源状态）。
- **文件**：`src/settings_ui.rs`、`src/db.rs`。
- **验收**：清理后 `cache.db` 可重建且不影响设置/下载队列；重建索引后目录恢复。

### D12 · 安全校验策略与来源可信度标注【P2 · 阶段四】
- **动机**：哈希校验只证明一致性，不证明发布者可信。
- **设计**：在 UI 明确区分「哈希已校验」「数字签名已验证」「仅直链未校验」三级徽章；对无哈希/无签名的包给出提示；保留现有 `signature.rs` / `hash.rs` 能力，不引入运行时沙箱。
- **文件**：`src/downloads.rs`、`src/signature.rs`、`src/hash.rs`、`src/app.rs`。
- **验收**：三级徽章与实际校验结果一致；无校验包不会伪装成已验证。

### D13 · 文件目录分离【P2 · 阶段四】
- **动机**：二进制不进库，图标与安装包需要独立生命周期。
- **设计**：`%LOCALAPPDATA%\AllStore\files\icons\`（图标缓存，可清理）与 `files\downloads\`（`.part` 与完成包，用户可改路径）；`cache.db` 只存路径与哈希。
- **文件**：`src/iconcache.rs`、`src/downloads.rs`、`src/persist.rs`。
- **验收**：清缓存不删用户已下载安装包；图标目录可安全重建。

### D14 · 后台调度与日志分级【P3 · 阶段四】
- **动机**：后台 shelf、更新检查、自更新各自计时，缺少统一调度与可观测性。
- **设计**：单一后台调度器按 `source_meta.fetched_at` 与优先级排队；日志分级（INFO/WARN/ERROR）并按大小轮转；`--check-updates` 计划任务走同一调度入口与互斥锁。
- **文件**：`src/background.rs`、`src/headless.rs`、`src/net.rs`、`src/autostart.rs`。
- **验收**：启动无突发并发请求；日志单文件不超过上限；计划任务与 GUI 不互相覆盖。

---

## 5. 核心设计详述

### 5.1 双库 schema（阶段一建立骨架，阶段二/三补齐业务表）

**`state.db` — 不可丢弃的用户状态**
```sql
PRAGMA journal_mode = WAL;
PRAGMA busy_timeout = 5000;
PRAGMA user_version = 1;

CREATE TABLE IF NOT EXISTS kv_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS ignored_updates (origin_id TEXT PRIMARY KEY, version TEXT, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS download_queue (id INTEGER PRIMARY KEY AUTOINCREMENT, payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS action_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL, app_name TEXT NOT NULL, origin_id TEXT,
    result TEXT NOT NULL, detail TEXT, at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS installed_apps (origin_id TEXT PRIMARY KEY, name TEXT, version TEXT, location TEXT, scanned_at INTEGER NOT NULL);
```
`kv_state` 承载 `sources.json` / `view.json` / `window.json`；保留可读 JSON 作一次性导入来源与回退副本。

**`cache.db` — 可随时删除重建的派生数据**
```sql
PRAGMA journal_mode = WAL;
PRAGMA busy_timeout = 5000;
PRAGMA user_version = 1;

CREATE TABLE IF NOT EXISTS kv_cache (key TEXT PRIMARY KEY, value TEXT NOT NULL, saved_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS url_checks (url TEXT PRIMARY KEY, ok INTEGER NOT NULL, checked_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS mirrors (host TEXT PRIMARY KEY, ok INTEGER NOT NULL, latency_ms INTEGER, checked_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS source_meta (
    source TEXT PRIMARY KEY, fetched_at INTEGER NOT NULL, row_count INTEGER NOT NULL,
    baseline_count INTEGER NOT NULL, etag TEXT, last_modified TEXT, last_error TEXT
);
CREATE TABLE IF NOT EXISTS apps (
    source TEXT NOT NULL, origin_id TEXT NOT NULL,
    name TEXT NOT NULL, category TEXT, version TEXT, size INTEGER, downloads INTEGER,
    dl_a TEXT, dl_b TEXT, logo TEXT, hash TEXT, publisher TEXT, portable INTEGER,
    extra_json TEXT, PRIMARY KEY (source, origin_id)
);
CREATE INDEX IF NOT EXISTS idx_apps_source_cat ON apps (source, category);
CREATE INDEX IF NOT EXISTS idx_apps_name ON apps (name);
CREATE TABLE IF NOT EXISTS classes (code TEXT NOT NULL, id TEXT NOT NULL, name TEXT NOT NULL, PRIMARY KEY (code, id));
CREATE TABLE IF NOT EXISTS shelves (source TEXT PRIMARY KEY, saved_at INTEGER NOT NULL, payload TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS update_snapshot (id INTEGER PRIMARY KEY CHECK (id = 1), saved_at INTEGER NOT NULL, payload TEXT NOT NULL);
CREATE VIRTUAL TABLE IF NOT EXISTS apps_fts USING fts5(name, publisher, category, content='apps', content_rowid='rowid');
```

### 5.2 按源事务替换（取代 90% + 75% 策略补丁）

```
BEGIN IMMEDIATE;
  SELECT row_count, baseline_count FROM source_meta WHERE source = ?;
  -- 1) 行数低于 baseline_count * 0.9 或抓取出错 → ROLLBACK，保留旧行，仅记 last_error
  -- 2) 成功 → DELETE FROM apps WHERE source = ?; 批量 INSERT; 更新 baseline_count = max(old_baseline, new_count)
COMMIT;
```
- 每个源独立事务，弱网源失败不会回滚其他源，也不会污染共享基线。
- `baseline_count` 只升不降（除非用户显式「重建索引」），天然阻断逐次退化。
- 合并目录改为从 `apps` 表按既定顺序查询构建，不再靠整份 JSON 覆盖。

### 5.3 并发与回退策略

- **写**：进程内 `Mutex` + 跨进程命名互斥锁 `Local\AllStore-Writer`；所有写事务在 worker 线程执行，UI 线程只读或发消息。
- **读**：WAL 模式允许读写并发，UI 不会因写事务阻塞。
- **损坏恢复**：启动对 `cache.db` 做 `quick_check`，失败则备份为 `cache.db.corrupt-<ts>` 后重建；`state.db` 用 SQLite backup API 保留一份滚动备份 `state.db.bak`，损坏时从备份恢复。
- **迁移回退**：旧 JSON 不删除；设置页提供「从 JSON 重新导入」与「停用 SQLite 回退 JSON」（阶段一~二保留，阶段四评估移除）。旧 JSON 是**一次性导入快照**，不是实时镜像；DB 启用后以库为真源，回退时可能丢失导入后新增的探测结果，但这些缓存本身带 TTL 会自动重探。

### 5.4 目标目录结构

```
%LOCALAPPDATA%\AllStore\
├── state.db / state.db-wal / state.db-shm / state.db.bak
├── cache.db / cache.db-wal / cache.db-shm
├── files\
│   ├── icons\
│   └── downloads\        # .part 与完成包
├── *.json                # 迁移期保留的旧配置/缓存副本
└── allstore.exe
```

---

## 6. 分阶段实施路线图

### 阶段一：SQLite 基础设施 + 纯 KV 迁移（已完成 · 1.0.11）
- [x] 接入 `rusqlite`（bundled，默认含 FTS5），确认单 exe 静态 CRT 构建通过（实测 2.30 MB）
- [x] 新增 `src/db.rs`：双库打开、WAL、busy_timeout、user_version 迁移框架、quick_check 与隔离重建、`state.db.bak` 滚动备份
- [x] 单写者锁（进程内 Mutex + `Local\AllStore-Writer` 命名互斥锁）与统一写事务入口
- [x] 迁移 `urlcheck` / `mirrors` / `github` / `ignored_updates` 到 DB，保留 JSON 导入与回退
- [x] 补单测：schema+FTS5 触发器、JSON 一次性导入、损坏隔离重建、多线程并发写
- [x] `cargo fmt/clippy/test/build` + 实机验证 + 版本同步与安装
- **实测**：旧 `urlcheck.json` 505 / `mirrors.json` 220 / `github.json` 1 条完整导入，`DB ready cache.db + state.db WAL`，WAL 与 `state.db.bak` 均已生成；GUI 与 `--check-updates --force` 并发运行无 DB 错误；228 passed / 0 failed。
- **回退**：`Cargo.toml` 依赖与 `src/db.rs` 可整体移除，调用点切回 JSON 函数

### 阶段二：索引层与条件刷新
- [x] 建立 `apps` / `classes` / `source_meta` / `shelves` / `update_snapshot` 表与查询 API
- [x] 按源事务替换取代 `catcache` 的 90% / 75% 策略补丁（`db::commit_source_apps`，`CommitOutcome`）
- [x] `net.rs` 支持条件 GET（ETag / Last-Modified / 304）与负缓存
- [x] 迁移 4 个货架与更新快照；后台 shelf 单事务提交
- [x] 补单测与实机弱网模拟（限量返回、超时、并发计划任务）
- **实测**：`source_replace_keeps_old_rows_when_thin`、`shelves_and_snapshot_store_independent_transactions` 等单测通过；231 passed / 0 failed。
- **验收**：单源失败其他源完整；弱网下总数不跳；二次刷新无目录重写；`source_meta` 可见各源状态
- **回退**：保留 `catcache::load/save` 作为 DB 不可用时的降级路径

### 阶段三：源模块化与操作队列
- [x] 定义 `Source` trait，拆分 6 个源到 `src/sources/`（`lenovo.rs` / `tencent.rs` / `github.rs` / `custom.rs` / `shelves.rs`）
- [x] 全局下载/安装操作队列 + `download_queue` 持久化（`src/queue.rs`）
- [x] 已安装软件缓存与 `action_history`（上限 1000 条）
- **实测**：`src/sources/` 拆分完成、`source.rs` 退化为注册表与合并器；`queue` 单测覆盖单活跃事务与取消；`installed::scan_cached` 10 分钟 TTL；236 passed / 0 failed。
- **验收**：新增源不需改 `source.rs` 主逻辑；并发安装无冲突；历史不无限增长

### 阶段四：搜索、诊断与收尾
- [x] FTS5 全文搜索 + 分页查询 + 内存过滤降级（`db::search_apps` → `source::search_pool`）
- [x] 设置页「存储与诊断」面板：占用统计、各源状态、清理缓存、重建索引、从 JSON 迁移、导出诊断包
- [x] 校验等级徽章与无校验提示（`src/trust.rs`，详情页与下载行三档徽章）
- [x] `files/icons` 与 `files/downloads` 目录分离（旧图标读取时迁移）
- [x] 统一后台调度器（`src/scheduler.rs`，优先级 + 并发上限 2）与日志分级/轮转（`allstore.log.1`）
- **实测**：`trust` 4 项、`scheduler` 2 项、日志轮转 1 项、强制 JSON 重导入 1 项、清缓存后 FTS 一致性 1 项新增单测全过；245 passed / 0 failed。
- **验收**：2000+ 行即时搜索；清缓存不影响设置与下载；日志有上限

---

## 7. 明确不做的边界（取舍）

| 不做 | 理由 |
|---|---|
| MSIX / AppContainer 沙箱与中心化审核 | 需要改变分发形态与服务端，超出单 exe 客户端定位 |
| Nix / OSTree 内容寻址与原子系统回滚 | 对 1.19 MB 客户端性价比极低，且涉及驱动与系统权限 |
| 自研块级差分（MSIX 64KB / Steam chunk） | 厂商直链不提供差分清单，无服务端配合无法实现 |
| 常驻系统服务 / 内核驱动 / 自保护 | 与「纯粹、轻量」定位冲突，也是国内管家类软件臃肿的根源 |
| 云推荐 / 账号体系 / 遥测上报 | 无服务端且涉及隐私；本机数据不出本机是现有承诺 |
| 把安装包二进制写进 SQLite | 体积与备份成本失控，文件目录 + DB 存路径是正解 |

---

## 8. 风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| `rusqlite bundled` 增大 exe（实测 1.19 → 2.30 MB） | 安装包变大 | `opt-level=3` + `lto` + `strip` 已开启（1.1.0 起为帧时间由 `z` 改为 `3`，release exe 约 3.7 MB）；仍在轻量范围 |
| bundled 需要 MSVC C 编译器 | CI 与本机构建依赖 VS Build Tools | 本机 VS 18 Community 已具备；CI `windows-latest` 自带；实测 `cc` 可调用 `vswhere` 定位 `cl.exe` |
| WAL 伴生 `-wal/-shm` 被备份/杀软干扰 | 数据库损坏 | 启动 `quick_check`；`cache.db` 自动重建；`state.db` 滚动备份 |
| 迁移期新旧格式并存导致行为分叉 | 难排查 | 单一真源开关：导入成功读 DB，失败读旧 JSON；日志明确记录每次命中来源 |
| 双库与 `settings.json` 可读性下降 | 用户手改配置的便利消失 | `sources.json` 保留可读副本；设置页提供等价 UI |
| 阶段二改动触及 1.0.9/1.0.10 稳定性修复 | 回归「点不动 / 数量跳」 | 每阶段运行第 9 节回归清单；保留 `catcache` 基线保护直至新事务替换验证通过 |

---

## 9. 进度追踪与回归清单

### 9.1 改进项进度

| 编号 | 方向 | 阶段 | 优先级 | 状态 |
|---|---|---|---|---|
| D01 | SQLite 双库基础设施 | 一 | P0 | [x] |
| D02 | 单写者串行与跨进程互斥 | 一 | P0 | [x] |
| D03 | 纯 KV 缓存迁移 | 一 | P0 | [x] |
| D04 | apps / classes / source_meta 索引层 | 二 | P0 | [x] |
| D05 | 条件刷新与负缓存 | 二 | P0 | [x] |
| D06 | 货架与更新快照迁移 | 二 | P1 | [x] |
| D07 | 源模块 trait 化 | 三 | P1 | [x] |
| D08 | 安装与下载操作队列 | 三 | P1 | [x] |
| D09 | 已安装软件与安装历史 | 三 | P2 | [x] |
| D10 | FTS5 全文搜索与分类缓存 | 四 | P2 | [x] |
| D11 | 设置页存储与诊断面板 | 四 | P2 | [x] |
| D12 | 安全校验策略与可信度标注 | 四 | P2 | [x] |
| D13 | 文件目录分离 | 四 | P2 | [x] |
| D14 | 后台调度与日志分级 | 四 | P3 | [x] |

### 9.2 每阶段必过的回归项（1.0.9 / 1.0.10 基线）

- [x] 主目录新鲜期内启动不触发全量目录 GET / HEAD 探测（`CATALOG fresh reuse`）
- [x] 启动瞬间点击「推荐」或任意分类立即切换，无「仍在初始化」拦截
- [x] 状态栏不被「正在补充目录 x/y…」刷屏覆盖
- [x] 弱网/超时目录下总数不出现几百行的断崖；缓存基线不被缩水结果覆盖
- [x] `repair_links` 异步落地不重置滚动位置
- [x] `cargo fmt --check` + `cargo clippy --all-targets -- -D warnings` + `cargo test` + `cargo build --release` 全过


---

## 10. 架构债处理决策（1.0.15–1.0.16）

上一轮代码体检留下 5 项架构建议，按「对商店可信度与稳定性的收益 / 改动风险」逐项决策：1.0.15 完成前 3 项，1.0.16 补齐后 2 项，至此全部落地。

| 项目 | 决定 | 理由与落点 |
|---|---|---|
| 下载与校验错误彻底类型化 | **已做** | 商店最核心的路径是「下载 → 校验 → 安装」。新增 `src/failure.rs`，`FailureKind` 决定重试、换源、`.part` 保留、坏链标记；`net.rs` 的流式请求与 `updates_ui.rs` 的校验返回类型化错误；`downloads.rs` 不再匹配错误文案，删除 `hash::is_mismatch`。同时修正 4xx 白等重试、407 误换源两个行为问题。 |
| `Source` trait 能力声明化 | **已做** | 新增 `Source::is_shelf()`，`shelves.rs` 声明能力，`catalog_inner` 按能力判断冷货架并直接使用注册表中的对象；新增来源只需实现 trait，不再改合并器。 |
| 签名兜底放行加固 | **已做** | 只影响「摘要漂移后凭数字签名放行」的兜底路径：吊销检查改为整条链（`WTD_REVOKE_WHOLECHAIN`，仍仅用本地缓存，无法确认即拒绝）；扩充通用填充词（行业词 + 常见城市名），避免地点/行业词造成发布者误配；补充吊销/不受信任错误码说明。 |
| `app.rs` 拆分 | **已做（1.0.16）** | 拆为 `src/app/` 下的 `mod` / `input` / `render` / `catalog` / `nav` / `window` / `tests`：共享类型与状态留在 `mod.rs`，其余按输入编辑与命中、布局绘制、目录货架、导航滚动主题、窗口消息与维护归类；对外 `crate::app::*` 路径不变，子模块以 `pub(super)` 互访，纯搬移无行为改动。 |
| WinHTTP 会话复用 | **已做（1.0.16）** | 按代理路由（`Direct` / `Auto` / `Fixed{proxy,bypass}`）池化会话，上限 8、LRU 淘汰；WPAD 会话 120 秒重建、固定路由随配置键切换，规避代理变更风险；`Arc` 持有会话，淘汰只在在途请求结束后关闭句柄，代理字符串随会话存活；同一会话内复用连接与 TLS 票据。 |
