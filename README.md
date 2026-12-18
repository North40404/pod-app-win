# pod-app-win

Pod App 的 **Windows 桌面客户端（1.0.0）**：Rust + egui 原生 UI（不使用 WebView），通过共享内核 `pod-core` 访问自托管 Pod 服务端；本地会话、消息与动态由 SQLite 保存。

| 项目 | 值 |
|---|---|
| 产品版本 | 1.0.0 |
| 协议 | v4（`GET /info` 的 `protocol` 必须为 4） |
| 平台 | Windows 10 / 11 x64 |
| 工具链 | Rust stable 1.100+、edition 2024、MSVC |
| 形态 | 单进程：egui UI 线程 + 后台 worker + Tokio 网络 runtime |

## 三个仓库的关系

| 仓库 | 定位 |
|---|---|
| `pod-app-win`（本仓库） | Windows 桌面客户端：egui UI、后台 worker、Windows 平台集成 |
| `pod-app-android` | Android 移动端客户端：Compose UI、UniFFI 接入 |
| `pod-server-go` | Go 服务端：账号与设备信任、消息同步、附件和网盘 API |

`pod-core` **不单独发布**，以源码快照随两个客户端仓库提供。桌面快照中它位于仓库根 `pod-core/`，与 `pod-app-win/`、`pod-math/` 同为根 `Cargo.toml` 的 workspace 成员；`pod-math` 是 egui 公式布局与渲染引擎，`vendor/latex-rust/` 是它的本地补丁源。两个客户端使用同一内核契约，并通过协议 v4 与服务端通信。

## 1.0 功能概览

- **账号与设备信任**：密码 + 设备签名登录、可选邀请码注册、恢复种子找回、自动登录、新设备入网等待/批准、当前设备重命名、设备列表/吊销/删除、忘记本机密钥、清空本机数据。单机单账号。
- **会话与聊天**：会话列表、本地分页历史、乐观发送与失败重试、已读上报、输入状态、SSE 实时同步、缺口补拉、虚拟消息列表、隐藏会话、清空聊天记录（单会话/全部本机聊天）。
- **联系人**：自有 agent 列表，新建/编辑/删除（软删）agent，点击打开 `dm_agent` 私聊。
- **动态**：仅本机的发布、编辑、删除与分页浏览，不上传服务器。
- **附件与富内容**：图片缩略图/全屏查看、文件下载进度与取消、`.txt/.md` 文本预览、保存到可配置下载目录、附件缓存；Markdown/表格/代码块/LaTeX 公式原生渲染。1.0 只收不发。
- **设置**：账号与设备、信任设备、外观/字号、只读快捷键表、通知、窗口与退出、布局（窗口预设、会话列表宽度、恢复默认布局）、文件与缓存、诊断、关于。
- **Windows 平台**：托盘与隐藏到托盘、单实例与第二实例唤醒、窗口位置/尺寸/最大化持久化、原生 Toast、`pod://` 深链、DPAPI 设备密钥、日志轮转、`--minimized` 静默启动。

1.0 的边界：群聊/好友、附件上传、完整网盘（只有入口壳）、多账号、消息编辑/撤回和端到端加密不在本版范围。桌面可执行文件尚未做 Authenticode 代码签名。

## 快速构建

前置：Windows 10/11 x64、Rust stable（≥ 1.100）、MSVC 构建工具。在仓库根（Cargo workspace 根）执行：

```powershell
cargo build -p pod-app-win --locked
.\target\debug\pod-app-win.exe

# 发布构建
cargo build --release -p pod-app-win --locked
.\target\release\pod-app-win.exe
```

首次启动进入登录页，在界面中填写服务端地址；客户端只接受 `protocol=4` 的 Pod 服务端。更多参数、环境变量和数据目录见 [构建与运行](docs/build-and-run.md)。

## 文档

- [docs/README.md](docs/README.md) — 文档索引与一分钟了解
- [docs/architecture.md](docs/architecture.md) — 分层、线程模型、数据归属与平台集成
- [docs/features.md](docs/features.md) — 1.0 功能与范围边界
- [docs/build-and-run.md](docs/build-and-run.md) — 工具链、构建、运行参数与本地路径
- [docs/testing.md](docs/testing.md) — 自动测试、无头模式与发布验证
- [docs/security.md](docs/security.md) — 密钥、本地数据与信任边界
- [docs/release.md](docs/release.md) — 发布检查、已知限制与版本说明

许可证与第三方组件声明见仓库根 `LICENSE`、`THIRD_PARTY_NOTICES.md`（随发布快照提供）。
