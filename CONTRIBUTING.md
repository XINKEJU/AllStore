# 参与开发

## 环境

- Windows 10 / 11 x64
- Rust stable（edition 2024，需 1.85 或更高）与 MSVC 工具链
- Windows SDK
- 打包另需 WiX 5

## 构建与检查

```powershell
cargo build --release
# 产物：target\release\allstore.exe
```

提交前跑完整检查：

```powershell
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
$env:RUSTDOCFLAGS = "-D warnings"; cargo doc --no-deps --locked
cargo test
```

以上命令在 CI（`.github/workflows/build.yml`）中逐步执行，任一步产生警告即失败。

联网冒烟测试默认忽略（会访问真实接口、写入约 1 MB 临时文件）：

```powershell
cargo test -- --ignored --nocapture
```

## 打包

```powershell
dotnet tool install --global wix --version 5.0.2
wix extension add -g WixToolset.UI.wixext/5.0.2
wix extension add -g WixToolset.Util.wixext/5.0.2
powershell -File tools\build_msi.ps1
```

产物在 `dist\`：MSI、便携 zip、裸 exe。GitHub Actions 的 `build.yml` 在 `windows-latest` 上执行同一套检查，打 `v*` tag 时自动创建 Release 并附上三个文件。

## 目录

| 路径 | 内容 |
|---|---|
| `src/main.rs` | 窗口创建、单实例、DPI、消息循环；`--check-updates` 入口 |
| `src/app/` | `mod` 全局状态与共享类型；`input` 输入编辑与命中；`render` 布局绘制与卡片两阶段渲染；`catalog` 目录/来源/图标；`nav` 导航/滚动/主题/页面动作；`window` 窗口消息与后台载荷；`tests` |
| `src/gfx.rs` | Direct2D / DirectWrite 封装、主题与调色板、布局缓存、卡片离屏图集 |
| `src/settings_ui.rs` / `src/updates_ui.rs` / `src/library.rs` / `src/downloads.rs` | 设置页、更新中心、本机软件库、下载管理与下载任务状态机 |
| `src/source.rs` / `src/sources/` | 来源 trait 与注册表、多源合并去重、搜索、死链修复；联想/腾讯/GitHub/货架/自定义来源实现 |
| `src/net.rs` | WinHTTP 会话池、分档超时、代理、流式下载与断点续传 |
| `src/db.rs` / `src/persist.rs` / `src/catcache.rs` | SQLite 双库（WAL、单写者锁、FTS5、迁移与自愈）、旧 JSON 导入、缓存新鲜度 |
| `src/queue.rs` / `src/scheduler.rs` | 安装启动单写者队列、后台任务优先级调度 |
| `src/updates_ui.rs` / `src/failure.rs` / `src/trust.rs` | 下载校验与错误分类、SHA-256/签名/直链三级信任标注 |
| `src/installed.rs` / `src/update.rs` / `src/selfupdate.rs` | 已装扫描、版本比对与忽略列表、自更新检查 |
| `src/background.rs` / `src/headless.rs` / `src/autostart.rs` | 后台检查计划任务、无界面入口、开机启动项 |
| `src/hash.rs` / `src/signature.rs` | SHA-256、WinVerifyTrust 签名与发布者核验 |
| `src/scoop.rs` / `src/choco.rs` / `src/appx.rs` / `src/msstore.rs` / `src/zip.rs` / `src/inflate.rs` | 各包管理器与 MSIX 适配、归档解析 |
| 安装包配置 | `installer/allstore.wxs`、`tools/build_msi.ps1` |
| `assets/` | 图标、内置 GitHub 清单 |
| `tools/` | 打包、清单转换与验证脚本 |

架构分层、数据流与竞品对比见 [README.md](README.md)；改进项历史见 [IMPROVEMENT_ROADMAP.md](IMPROVEMENT_ROADMAP.md)。

## 提交约定

- 一个提交只做一件事，提交信息写清「改了什么、为什么」。
- UI 文案面向普通用户：不出现 HTTP 状态码、哈希、内部文件名等开发者术语；这些细节放本地日志。
- 涉及下载失败判定、版本比较、匹配规则的改动必须带回归测试。
- 版本号只改 `Cargo.toml`，`build.rs` 会写进 exe 资源；README 与 CHANGELOG 同步更新。
