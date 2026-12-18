# 构建与运行

## 前置环境

| 组件 | 要求 |
|---|---|
| 系统 | Windows 10 / 11 x64 |
| Rust | stable ≥ 1.100，edition 2024；`rust-toolchain.toml` 使用 stable 与 rustfmt/clippy |
| 链接器 | MSVC 构建工具（Visual C++ Build Tools，x64） |
| 依赖 | crates.io 依赖已可由 Cargo 解析；离线构建需要预热的 Cargo 缓存 |

桌面端不需要 Node.js、Android SDK 或 WebView2。UI 使用 eframe/egui 0.38 的 glow（OpenGL）渲染与内置默认字体，公式引擎来自仓库内 `vendor/latex-rust/`（通过根 `Cargo.toml` 的 `[patch.crates-io]` 接入）。

## 仓库布局

仓库根是自包含 Cargo workspace：

```text
Cargo.toml / Cargo.lock      # workspace：pod-app-win、pod-core、pod-math
pod-app-win/                 # Windows 客户端（src、assets、Cargo.toml、README 引用）
pod-core/                    # 共享 Rust 内核源码快照（不单独发布）
pod-math/                    # Markdown 公式布局/渲染
vendor/latex-rust/           # 公式引擎本地补丁源
docs/                        # 本目录
README.md                    # 仓库入口
```

在**仓库根**执行 Cargo 命令；不要单独进入 `pod-app-win/` 当作独立包构建（其 path 依赖指向 `../pod-core`、`../pod-math`）。

## 构建

```powershell
# 调试构建
cargo build -p pod-app-win --locked
.\target\debug\pod-app-win.exe

# 发布构建（PE GUI 子系统，双击不弹控制台）
cargo build --release -p pod-app-win --locked
.\target\release\pod-app-win.exe
```

- 产物分别位于 `target/debug/pod-app-win.exe` 与 `target/release/pod-app-win.exe`；构建产物不随源码仓库提交。
- 需要离线构建时，使用已预热的 Cargo 缓存并给命令加 `--offline`。`Cargo.lock` 锁定依赖版本。
- 版本与协议检查：`cargo run -p pod-app-win -- --version`（用户可见产品版本为 **1.0.0**）；登录页会先检查服务端 `/info` 的协议是否为 v4。

## 启动参数

`pod-app-win --help` 列出当前可用参数；常用的有：

| 参数 | 作用 |
|---|---|
| 无参数 | 图形界面：登录门禁 → 主界面 |
| `pod://chat/c1`（或 `pod://conversation/c1`） | 通过深链启动并打开对应单聊；未登录时登录后打开 |
| `--minimized` | 静默启动：最小化/隐藏到托盘（需要托盘可用；供自启动入口使用） |
| `--demo` | 进程内演示数据：5 个演示会话，不登录、不联网 |
| `--perf-demo` | 性能演示：同一会话 10,000 条消息（隐含 `--demo`） |
| `--notify-test` | 发送一条测试系统通知，4 秒后有序退出 |
| `--tray-diag` | 输出一行托盘/单实例/日志路径诊断，4 秒后有序退出 |
| `--core-smoke` | 无窗口端到端联调（需 protocol 4 服务端）；子参数用 `--help` 查看 |
| `--help` / `--version` | 打印帮助或版本并退出（同时写入日志） |

首次启动为登录页：在页面中填写服务端地址（例如部署者提供的 HTTPS URL），再登录、注册或找回账号。客户端不内置真实服务地址；默认值只用于本地开发便利。登录页提交前先请求 `/info`，`protocol` 不等于 4 时拒绝继续。

## 环境变量

| 变量 | 作用 |
|---|---|
| `POD_DATA_DIR` | 覆盖本地数据根目录（SQLite、动态、附件缓存） |
| `POD_STATE_DIR` | 诊断/测试：覆盖平台状态根目录（settings/window/日志/密钥根与单实例目录） |
| `POD_MINIMIZED=1` / `POD_DEMO=1` / `POD_PERF_DEMO=1` | 等价于同名启动参数 |
| `POD_LOG_STDERR=1` | 每条日志同时写 stderr（开发/自动化排查用） |
| `POD_SMOKE_SERVER` / `POD_SMOKE_DATA_DIR` | `--core-smoke` 的默认服务端地址/数据目录 |
| `POD_SMOKE_EXIT_AFTER_MS` | 诊断：GUI 启动后到点走有序退出路径 |
| `POD_FIXTURES_DIR` | 仅测试：protocol v4 fixtures 目录（见 [testing.md](testing.md)） |

## 运行时文件（默认位置）

这些路径由环境变量和系统 Known Folder 解析；写权限受限时自动回退到 `%TEMP%\Pod\rust`。

| 文件/目录 | 默认位置 | 内容 |
|---|---|---|
| 本地数据 | `%LOCALAPPDATA%\Pod\data` | `profile.db`（SQLite：会话、消息、游标、动态、联系人缓存等）与 `cache\attachments\` |
| 附件保存 | `%USERPROFILE%\Downloads\Pod` | 文件下载与查看器「保存」的目标；可在设置修改 |
| UI 偏好 | `%APPDATA%\Pod\rust\settings.json` | schema v3；字号、通知、关窗行为、auto_login、会话元数据、device_name、下载目录、会话列表宽度等 |
| 窗口状态 | `%APPDATA%\Pod\rust\window.json` | schema v2；普通几何、保存 scale、最大化/全屏 |
| 设备密钥 | `%LOCALAPPDATA%\Pod\rust\keys\<accountId>.bin` | 经 DPAPI 加密的 Ed25519 私钥（按账号一个文件） |
| 日志 | `%LOCALAPPDATA%\Pod\rust\app.log` | 单文件 2 MiB，轮转 `app.log.1`；UTC、ISO 时间；同时含 panic/backtrace |

- 附件缓存硬上限 64 MiB / 256 个文件，按最旧修改时间淘汰；「清空本地缓存」不影响聊天记录。
- `settings.json` / `window.json` 均为原子写（临时文件 + rename），损坏/未知版本回退默认并保留坏文件备份；设置 `v1/v2` 会按 v3 读取迁移。
- 日志可能含本地路径与错误详情；对外反馈前请先自行检查。任何日志都不应包含密码、设备私钥或 token。

## 常见运行检查

| 现象 | 排查方向 |
|---|---|
| 登录提示协议不兼容 | 服务端 `/info` 的 `protocol` 必须为 4 |
| 双击后没有任何窗口 | 可能已在托盘/单实例运行；结束旧 `pod-app-win.exe` 后重试；查看 `app.log` |
| 窗口消失但进程仍在 | 关窗行为默认「隐藏到托盘」，从托盘菜单退出或显示 |
| 托盘/通知不生效 | 系统通知/托盘设置；用 `--tray-diag`、`--notify-test` 与日志排查 |
| 无法写日志、偏好或密钥 | 目录权限/只读环境；路径会回退 `%TEMP%\Pod\rust`，日志会记录降级 |
| 附件预览空白或超时 | 检查缓存与网络；超过 2 MiB 的文本不支持预览，>256 KiB 用纯文本显示 |

更多测试与发布检查见 [testing.md](testing.md) 与 [release.md](release.md)。
