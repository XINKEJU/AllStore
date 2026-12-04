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
cargo clippy --all-targets -- -D warnings
cargo test
```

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
| `src/main.rs` | 窗口创建、单实例、消息循环 |
| `src/app.rs` | 页面状态、渲染、命中测试、键鼠交互 |
| `src/gfx.rs` | Direct2D / DirectWrite 封装、主题与调色板 |
| `src/source.rs` | 多来源目录拉取、合并去重、死链探测 |
| `src/downloads.rs` | 下载队列、断点续传、安装包校验 |
| `src/updates_ui.rs` / `src/library.rs` | 更新中心与我的软件 |
| 安装包配置 | `installer/allstore.wxs`、`tools/build_msi.ps1` |
| `assets/` | 图标、内置 GitHub 清单 |
| `tools/` | 打包、清单转换与验证脚本 |

## 提交约定

- 一个提交只做一件事，提交信息写清「改了什么、为什么」。
- UI 文案面向普通用户：不出现 HTTP 状态码、哈希、内部文件名等开发者术语；这些细节放本地日志。
- 涉及下载失败判定、版本比较、匹配规则的改动必须带回归测试。
- 版本号只改 `Cargo.toml`，`build.rs` 会写进 exe 资源；README 与 CHANGELOG 同步更新。
