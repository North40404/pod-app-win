# pod-app-win

Pod App 的 **Windows 桌面客户端**：Rust + egui 原生界面（不使用 WebView），通过共享内核 `pod-core` 连接自托管 Pod 服务端；本地 SQLite 保存会话、消息与动态。

| 项目 | 当前值 |
|---|---|
| 文档快照 | 2026-12-23 |
| 产品版本 | 1.0.0（`--version` / 关于页；发布记录以 `release/` 清单为准） |
| 协议 | v4（`GET /info` 的 `protocol` 必须为 4） |
| 平台 | Windows 10 / 11 x64 |
| 工具链 | Rust stable 1.100+、edition 2024、MSVC |
| 形态 | 单进程：egui UI 线程 + 后台 worker（唯一 `Core`）+ Tokio 网络/SSE runtime |
| 共享内核 | `pod-core` 源码快照；本地 SQLite schema v5；FFI interface v19（Android 接入） |

## 三个仓库的关系

| 仓库 | 定位 |
|---|---|
| `pod-app-win`（本仓库） | Windows 桌面客户端：egui UI、后台 worker、Windows 平台集成 |
| `pod-app-android` | Android 移动端客户端：Compose UI、UniFFI 接入 |
| `pod-server-go` | Go 服务端：账号与设备信任、消息同步、群聊、附件和网盘 API |

`pod-core` **不单独发布**，以源码快照随两个客户端仓库提供。桌面快照位于仓库根 `pod-core/`，与 `pod-app-win/`、`pod-math/` 同为根 `Cargo.toml` 的 workspace 成员；`pod-math` 是 egui 公式布局与渲染引擎，`vendor/latex-rust/` 是它的本地补丁源。两个客户端使用同一内核契约，并通过协议 v4 与服务端通信。

## 能力速览

- **账号与设备信任**：密码 + 设备签名登录、可选邀请码注册、恢复种子找回、自动登录、新设备入网批准、设备管理与重命名；用户资料（昵称、头像）可编辑。
- **会话与消息**：会话列表、群聊与自有 agent 私聊、本地窗口与虚拟列表、乐观发送与失败重试、已读/typing、SSE 实时同步、缺口补拉与 warm-start、隐藏/清空、本地动态、Pod 系统。
- **群聊一期**：同一账号 + 自己的 agents；发起群聊、群聊信息、改名、邀请/移除自有 agent、agent 邀请开关、解散；群消息共用 seq/已读/同步与附件发送。
- **附件**：文件选择器、拖拽、粘贴发送；上传队列与进度/取消/重试；下载调度与并发、取消/重试；图片查看、文本预览、保存到下载目录、本地缓存、服务器附件清理。
- **引用与复制**：引用（含群聊）、引用块与跳转/窗口外只读上下文；左键点击消息气泡打开「复制文本 | 引用」消息操作菜单（无右键气泡菜单）；复制原文并提示「已复制」；纯附件消息不画空正文气泡。
- **通知与排序**：置顶、免打扰、通知规则（免打扰抑制、群聊发送者前缀、去重/节流、设备请求提醒）；置顶排序和未读由共享内核统一计算。
- **富内容与设置**：Markdown/GFM 表格/代码块/LaTeX 公式（`pod-math`）、字号缩放、布局、文件与缓存、诊断、账号与设备、通知等设置。
- **Windows 平台**：托盘与隐藏到托盘、单实例与第二实例唤醒、窗口状态持久化、原生 Toast、`pod://` 深链、DPAPI 设备密钥、日志轮转、`--minimized` 静默启动。

当前范围之外：好友与好友申请、跨 owner 的群成员邀请、完整网盘、多账号、消息编辑/撤回、应用级端到端加密。Windows 可执行文件尚未做 Authenticode 代码签名。

## 快速构建

前置：Windows 10/11 x64、Rust stable（≥ 1.100）、MSVC 构建工具。在仓库根（Cargo workspace 根）执行：

```powershell
cargo build -p pod-app-win --locked
.\target\debug\pod-app-win.exe

# 发布构建
cargo build --release -p pod-app-win --locked
.\target\release\pod-app-win.exe
```

首次启动进入登录页，在界面中填写服务端地址；客户端只接受 `protocol=4` 的 Pod 服务端。可复现构建可加 `--offline` 并使用预热缓存。更多参数、环境变量和数据目录见 [构建与运行](docs/build-and-run.md)。

本快照的本地验证：**Windows 704 passed / 2 ignored**，**workspace 1376 passed / 2 ignored**（2026-12-23；无头测试，见 [测试](docs/testing.md)）。

## 文档

- [docs/README.md](docs/README.md) — 文档索引与一分钟了解
- [docs/architecture.md](docs/architecture.md) — 分层、线程模型、数据归属、共享内核与平台集成
- [docs/features.md](docs/features.md) — 当前功能清单、操作语义与范围边界
- [docs/build-and-run.md](docs/build-and-run.md) — 工具链、构建、运行参数、运行时文件与日志
- [docs/testing.md](docs/testing.md) — 自动测试、无头模式与人工验收
- [docs/security.md](docs/security.md) — 密钥、本地数据、上传/复制与信任边界
- [docs/release.md](docs/release.md) — 发布记录口径、检查单与已知限制

许可证与第三方组件声明见仓库根 `LICENSE`、`THIRD_PARTY_NOTICES.md`（随发布快照提供）；发布产物与哈希以 `release/` 清单为准。
