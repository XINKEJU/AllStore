# AllStore

<img src="assets/icon.png" width="96" alt="AllStore 图标">

一个轻量、无广告的原生 Windows 软件商店：把联想、腾讯、GitHub、微软商店、Chocolatey 与 Scoop 六个来源放进同一个货架，搜索、下载、安装、更新都在一个窗口里完成。

- 单文件程序，不捆绑浏览器内核、运行库或服务
- 不显示开屏广告、运营横幅、捆绑推荐和热搜推广
- 不采集设备标识；更新检查只在本机比对，目录未覆盖的已装软件仅按名称补查
- 支持 Windows 浅色/深色主题、系统强调色与高对比度模式
- GitHub 开源软件库收录 200 款可直接安装的桌面程序
- 可选开机自动启动，登录后最小化运行、不抢焦点
- 全程可用键盘操作（Tab 焦点、Enter 激活、Esc 返回）

当前正式版本：**1.1.1**

## 安装

系统要求：Windows 10 / 11，64 位。

**安装包（推荐）**

下载 `AllStore-1.1.1-x64.msi` 双击运行。用户级安装，不需要管理员权限，默认装到：

```
%LOCALAPPDATA%\AllStore\allstore.exe
```

安装会创建开始菜单和桌面快捷方式，并在「添加或删除程序」里登记；升级时原地替换旧版本。

**便携版**

下载 `AllStore-1.1.1-windows-x64.zip`，解压后直接运行 `AllStore.exe`，不写注册表、不注册计划任务。包内的 `install.ps1` 可以补一个开始菜单入口。

> 程序暂未购买商业代码签名证书。首次运行时 Windows SmartScreen 可能提示「未知发布者」，点「更多信息 → 仍要运行」即可。

## 第一次使用

1. 打开后会自动加载各来源的应用目录，首屏可能需要几秒。
2. 左侧按分类浏览，顶部搜索框输入名称；搜索会同时匹配本地目录和在线结果。
3. 点卡片上的「获取」，安装包下载到系统「下载」文件夹。
4. 下载完成后点「安装」，由 Windows 启动安装程序；AllStore 本身不提权、不静默安装。
5. 「我的软件」列出本机已安装的软件；「软件更新」在本机比对版本，目录未覆盖的已装软件按名称补查联想公开搜索接口。

来源可以在「设置 → 软件来源」里单独关闭；也可以添加自己的应用目录地址（最多 8 个）。

## 隐私

- 更新检查读取本机卸载项与本机缓存并在本机比对；若有已安装软件在合并目录中找不到对应条目，只把**该软件的名称**（最多 24 个）发往联想公开搜索接口补查，不发送安装路径、卸载命令、版本号或完整清单。关闭联想来源后不发起这类补查。
- 不采集序列号、UUID、MAC、机型等设备标识，不接入遥测。
- 网络请求只发往所选来源的目录与搜索接口、应用图标地址和安装包下载地址。
- 配置和缓存保存在 `%LOCALAPPDATA%\AllStore`，删除该目录即可恢复初始状态。
- 本地诊断日志位于 `%TEMP%\allstore.log`，超过 1 MB 自动轮换，不记录搜索词和响应正文。

## 软件架构

AllStore 是单进程、单 exe 的原生 Windows 桌面程序：界面用 Win32 消息循环 + Direct2D / DirectWrite 自绘，网络走 WinHTTP，持久化用内嵌 SQLite（`rusqlite` bundled，无外部运行库）。整体分为「界面层 → 领域层 → 基础设施层 → 本机存储 / 外部来源」，界面线程只负责交互与绘制，抓取、下载、校验、后台刷新都在工作线程完成，结果通过 `PostMessage` 回到界面线程。

```mermaid
flowchart TB
    subgraph UI["界面层 · UI 线程（Win32 消息循环 + DWM 帧节拍）"]
        MAIN["main.rs<br/>窗口 · 单实例 · DPI · 消息循环"]
        APP["app/*<br/>AppState · 输入 · 导航 · 渲染调度"]
        PAGES["页面模块<br/>settings_ui · updates_ui · library · downloads"]
        GFX["gfx.rs<br/>Direct2D / DirectWrite · 主题 · 布局缓存 · 卡片离屏图集"]
        MAIN --> APP
        APP --> PAGES
        APP --> GFX
        PAGES --> GFX
    end

    subgraph DOMAIN["领域层"]
        SRC["source.rs + sources/*<br/>来源注册表 · 合并去重 · 搜索 · 死链修复"]
        LIB["installed.rs · update.rs · library.rs<br/>已装扫描 · 版本比对 · 更新快照"]
        DL["downloads.rs · updates_ui.rs<br/>下载任务 · 断点续传 · 校验 · 安装启动"]
        RUN["queue.rs · scheduler.rs<br/>安装单写者队列 · 后台任务限流"]
        SYS["background.rs · headless.rs · selfupdate.rs · autostart.rs<br/>后台检查 · 计划任务 · 自更新 · 开机启动"]
    end

    subgraph INFRA["基础设施层"]
        NET["net.rs<br/>WinHTTP 会话池 · 超时/代理 · 流式下载 · 失败分类"]
        DB["db.rs<br/>cache.db / state.db · WAL · 跨进程单写者锁 · FTS5"]
        PERSIST["persist.rs · catcache.rs<br/>窗口/视图状态 · 缓存新鲜度与旧 JSON 导入"]
        SEC["hash.rs · signature.rs · trust.rs<br/>SHA-256 · WinVerifyTrust 签名校验 · 信任分级"]
        ADAPT["zip.rs · inflate.rs · scoop.rs · choco.rs · appx.rs · msstore.rs<br/>归档解析与各来源适配"]
    end

    subgraph LOCAL["本机存储 · %LOCALAPPDATA%/AllStore"]
        STATE[("state.db<br/>下载队列 · 忽略更新 · 操作历史 · 视图状态")]
        CACHE[("cache.db<br/>目录索引 · apps_fts5 · source_meta · 货架 · 更新快照")]
        FILES["files/icons · files/downloads<br/>图标缓存 · .part 与已下载安装包"]
    end

    subgraph REMOTE["外部来源"]
        R1["联想应用商店 · 腾讯软件中心"]
        R2["GitHub Releases"]
        R3["Microsoft Store · Scoop · Chocolatey · 自定义目录"]
    end

    APP --> SRC
    APP --> LIB
    PAGES --> DL
    DL --> RUN
    SRC --> NET
    DL --> NET
    DL --> SEC
    DL --> DB
    SRC --> DB
    LIB --> DB
    DB --> STATE
    DB --> CACHE
    DL --> FILES
    SYS --> NET
    SYS --> DB
    NET --> REMOTE
    ADAPT --> SRC
    ADAPT --> DL
    PERSIST --> DB
```

### 分层与模块

| 层 | 模块 | 职责 |
|---|---|---|
| 入口 | `main.rs` | 创建窗口、单实例、DPI 感知、消息循环；`--check-updates` 走 `headless.rs` |
| 界面 | `app/{mod,input,render,nav,catalog,window}` | 全局状态、输入与命中、布局与绘制、导航与滚动、目录装载、窗口消息；卡片采用「离屏图集瓦片 + 实时叠层」两阶段渲染 |
| 界面 | `settings_ui.rs` `updates_ui.rs` `library.rs` `downloads.rs` | 设置页、更新中心、本机软件库、下载管理；也承载各自页面的状态与动作 |
| 绘图 | `gfx.rs` | Direct2D / DirectWrite 封装、主题调色板、布局缓存 LRU、卡片图集（4096×2048 持久离屏目标） |
| 领域 | `source.rs` `sources/*` | 来源 trait 与注册表、按源聚合去重、搜索、失效链接修复；联想/腾讯/GitHub/货架/自定义来源 |
| 领域 | `downloads.rs` `updates_ui.rs` `failure.rs` | 下载任务状态机、断点续传、扩展名与魔数识别、SHA-256/签名校验、错误分类（瞬态/死链/本地/完整性/无效包/取消） |
| 领域 | `queue.rs` `scheduler.rs` | 安装启动单写者队列（重启可恢复）；后台任务优先级队列，并发上限 2 |
| 领域 | `installed.rs` `update.rs` `selfupdate.rs` | 卸载项与商店包扫描、本机版本比对、忽略列表、自更新检查 |
| 系统 | `background.rs` `headless.rs` `autostart.rs` `badge.rs` `toast.rs` | 后台检查计划任务、无界面入口、开机启动项、任务栏角标、Toast 通知 |
| 基础设施 | `net.rs` | WinHTTP 会话池（按代理路由分桶、LRU）、分档超时、WPAD/固定代理回退、流式下载与续传 |
| 基础设施 | `db.rs` `persist.rs` `catcache.rs` | SQLite 双库、迁移与 `quick_check` 自愈、跨进程命名互斥锁、FTS5 搜索、旧 JSON 一次性导入 |
| 基础设施 | `hash.rs` `signature.rs` `trust.rs` | SHA-256 计算、WinVerifyTrust 签名与发布者核验、三级信任徽章（签名/哈希/仅直链） |
| 适配 | `scoop.rs` `choco.rs` `appx.rs` `msstore.rs` `zip.rs` `inflate.rs` | Scoop/Chocolatey 清单与安装源解析、MSIX/AppX 检测与启动、ZIP/Deflate 解包 |

### 关键数据流

1. **启动**：`main.rs` 建窗 → `AppState::new` 打开 `state.db` / `cache.db` → 先用本地快照渲染首屏 → 后台线程按来源并发拉取目录，结果经 `WM_APP_*` 消息回到界面线程。
2. **目录**：`sources/*` 经 `net.rs` 请求（条件 GET / 304 复用）→ `source.rs` 合并去重 → `db::commit_source_apps` 按源单事务替换 `apps` 表（瘦源回滚保留旧行）→ 刷新内存视图与卡片文本/安装态缓存。
3. **浏览与搜索**：展示走内存 `Vec<App>` + 预计算卡片标签与安装态；搜索优先 SQLite FTS5（`db::search_apps`），数据库不可用时退回内存过滤。渲染每帧先贴已缓存的卡片瓦片，再实时绘制悬浮、入场动画与下载中的卡片。
4. **下载**：卡片/详情页触发任务 → `updates_ui.rs` 流式写盘（`.part` 断点续传、时间与空间限额）→ `finalize` 按 `filename` 参数与文件魔数确定真实类型 → SHA-256 及数字签名校验（GitHub 资产附带 API `digest`）→ 移入下载目录并记录信任级别。
5. **安装**：校验通过后经 `queue::with_writer` 取得全局写者槽，工作线程用 `ShellExecuteEx` 启动系统安装器（不静默、不提权）；安装器退出后重扫已装列表并刷新更新状态。
6. **后台**：`scheduler.rs` 限流刷新货架与死链探测；`--check-updates` 计划任务与 GUI 通过命名互斥锁共享 `state.db` / `cache.db`，检查完成后写角标与 Toast。

### 本机数据

```
%LOCALAPPDATA%\AllStore\
├── state.db        用户状态：忽略更新、下载队列、操作历史、视图与窗口状态（WAL）
├── cache.db        派生缓存：目录索引、FTS5、来源元数据、货架、更新快照，可随时重建
├── files\icons\    图标缓存
├── files\downloads\  .part 临时文件与已下载安装包（可在设置中改目录）
└── *.json          旧版持久化文件，仅在一次导入时读取，保留作回退副本
```

## 架构现状评估

**已经稳固的部分**

- **分层与边界清楚**：界面、领域、基础设施、存储四层单向依赖；界面线程不做阻塞 I/O，数据库读写隔离（WAL，读不阻塞写），安装启动有跨进程单写者队列。
- **数据一致性有兜底**：目录按源事务替换取代整份 JSON 覆盖，瘦源自动回滚；`cache.db` 损坏可隔离重建，`state.db` 保留滚动备份；旧 JSON 只作一次性导入来源。
- **错误处理类型化**：下载与校验用 `FailureKind` 决定重试、换源、保留或丢弃 `.part`、记录坏链，不再靠匹配中文文案；界面只负责展示。
- **安全链路可解释**：哈希、签名、仅直链三级信任标注与下载结果一致；签名兜底放行有吊销链检查与发布者核验。
- **性能不再依赖单帧蛮力**：卡片瓦片缓存 + 时间预算预热使 240Hz 满屏滚动保持 240 fps（`content` 阶段 0.1–0.2 ms 量级）。
- **可回归**：268 项单元测试覆盖持久化、来源替换、错误分类、校验、布局几何、输入与状态机；CI 强制 `fmt`、`clippy -D warnings`、`cargo doc` 零警告、测试、打包与发布。

**仍需注意的结构性问题**

| 风险 | 现状 | 影响 | 建议方向 |
|---|---|---|---|
| `AppState` 偏大、页面模块职责混合 | 页面模块各 1,800–2,400 行，布局、绘制与业务动作在同一文件 | 新功能容易继续堆字段，改动面偏宽 | 后续按页面把「动作/状态」再抽成独立 service，页面模块只保留布局与绘制 |
| 工作线程缺少统一监督 | 抓取/下载/自更新多为 `thread::spawn` + `PostMessage`，靠 epoch 丢弃过期结果 | 线程异常或消息风暴缺少集中观测 | 引入轻量的任务注册表/取消令牌，统一超时与日志 |
| 安装器与版本匹配依赖启发式 | 名称归一化 + 版本号比较匹配已装软件；外部安装器行为不可控 | 个别应用无法识别或无法提示更新 | 扩展 WinGet 式产品码/注册表键匹配，补充可配置的匹配规则 |
| 外部依赖单点 | 目录依赖各来源接口；GitHub 源匿名 API 有配额限制 | 来源限流或改版时目录会变瘦或缺失 | 增加本地镜像清单与 ETag 持久化、限流退避提示 |
| 分发与安全边界 | 无商业代码签名证书；不做静默安装与沙箱隔离 | 首次运行 SmartScreen 提示；不能替用户完成无人值守安装 | 定位取舍；若上架需购买签名证书，沙箱需改变分发形态 |

**结论**：作为「单 exe、轻量、本地优先」的聚合型商店，当前架构已经稳固——数据层有事务与自愈、下载校验链路完整、后台任务有调度与限流、性能与回归有量化保障。它仍是有明确边界的单体桌面应用：适合个人与小团队持续迭代，不对标系统级商店的沙箱、事务回滚与常驻服务。

## 与同类软件对比

| 产品 | 目录来源 | 安装方式 | 校验与安全 | 形态与依赖 | 广告 / 推广 | 适合场景 |
|---|---|---|---|---|---|---|
| **Microsoft Store** | 微软审核的商店目录 | 系统商店服务安装 MSIX/Win32 打包应用，支持自动更新 | 微软签名 + 商店审核 + 系统沙箱/包模型 | 系统组件，依赖商店服务与账号 | 系统推荐位 | 已上架商店的应用、需要系统级更新 |
| **WinGet（CLI）** | WinGet 社区清单仓库 + msstore 源 | 清单驱动，可静默安装、支持升级 | 清单内 `InstallerSha256` 校验 | 命令行工具（Windows 自带 App Installer） | 无 | 开发/运维批量部署，无浏览界面 |
| **UniGetUI** | 聚合 WinGet / Scoop / Chocolatey / pip 等包管理器 | 调用各包管理器安装 | 由各后端决定，界面不统一校验 | 第三方开源 GUI，依赖已安装的包管理器 | 无 | 习惯多包管理器的进阶用户 |
| **Chocolatey GUI / Scoop** | 社区维护清单/脚本，Scoop 为 git bucket | PowerShell 脚本安装 / 便携解压 shim | 清单哈希为主，脚本行为由包维护者决定 | CLI 为主；Choco 常需管理员，Scoop 无需管理员 | 无 | 开发者、运维、便携软件 |
| **国内管家类**（腾讯软件管理、联想应用商店、360 软件管家） | 自营大目录，本地化软件覆盖全 | 一键静默安装/升级，部分带捆绑勾选 | 云端查杀 + 人工审核 | 客户端体积大，常驻托盘/服务 | 推广位、捆绑推荐、账号/云推荐 | 普通用户一键装机，接受常驻与推荐 |
| **Ninite** | 人工精选的小型目录 | 网页生成商用的静默安装包 | 官方直链下载 | 一次性工具 / 付费版管理 | 无 | 新机快速装常用软件 |
| **AllStore** | 6 个来源实时聚合：联想、腾讯、GitHub、微软商店、Chocolatey、Scoop | 下载后由用户确认，交系统安装器执行；不静默、不提权 | SHA-256 + WinVerifyTrust 签名 + 三级信任徽章；GitHub 资产附带官方 `digest` | 单 exe（约 3.7 MB），无运行时、无服务、无账号 | 无广告、无捆绑推荐、无遥测 | 想要干净、轻量、可浏览的统一货架，且希望自己确认每一步安装 |

**定位差异**：管家类赢在本地化目录覆盖与一键静默安装，代价是常驻进程与推广位；WinGet/Chocolatey/Scoop 胜在可脚本化，但缺少面向普通用户的浏览、下载管理与校验提示；Microsoft Store 有系统级信任，却受限于商店分发形态。AllStore 的取舍是「轻量原生 + 多源聚合 + 校验透明 + 用户确认」，不追求无人值守批量部署。

## 常见问题

**为什么下载完还要再点一次「安装」？**

程序不静默运行安装包。下载完成后由你确认，再交给 Windows 和软件自带的安装程序，UAC 与安装向导保持系统原有行为。

**为什么有的软件显示「已安装」却不能更新？**

更新匹配依据软件名称和版本号，属于启发式判断。名称差异较大、或来源目录没有收录该版本时，可能匹配不到。

**为什么安装包会被 SmartScreen 拦截？**

当前安装包没有商业代码签名。校验安装包来源（本仓库 Releases）后，选择「仍要运行」；不放心的用户可以先解压便携版对比文件。

**会开机自动启动吗？**

不会默认启动。需要的话在「设置 → 下载与外观 → 开机自动启动」打开；程序只写入当前用户的启动项，登录 Windows 后最小化运行，不抢焦点，随时可以关掉。

**卸载会删除下载的文件吗？**

不会。卸载只移除程序与快捷方式，`%LOCALAPPDATA%\AllStore` 下的配置、下载记录和已下载的安装包都会保留。

## 参与开发

源码构建、测试与打包步骤见 [CONTRIBUTING.md](CONTRIBUTING.md)；各版本改动见 [CHANGELOG.md](CHANGELOG.md)；架构改进项与完成情况见 [IMPROVEMENT_ROADMAP.md](IMPROVEMENT_ROADMAP.md)。

## 作者

由 **XINKEJU** 设计与开发。问题反馈与功能建议请到 [Issues](https://github.com/XINKEJU/AllStore/issues)。

## 许可

MIT License。应用内容与商标归各自权利人所有，请遵守数据来源的服务条款。
