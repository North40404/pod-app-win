# pod-app-win 文档

本目录是 Windows 桌面客户端对外说明（文档快照 2026-12-23）。根目录 [README.md](../README.md) 提供仓库定位与快速入口；本页是阅读索引与一分钟了解。

| 文档 | 内容 |
|---|---|
| [architecture.md](architecture.md) | 分层与线程、命令/事件流、共享内核、本地数据、平台集成 |
| [features.md](features.md) | 当前功能清单、操作语义与范围边界 |
| [build-and-run.md](build-and-run.md) | 工具链、构建命令、启动参数、运行时文件与日志 |
| [testing.md](testing.md) | 自动测试命令、覆盖范围、无头联调与人工验收 |
| [security.md](security.md) | 设备密钥、DPAPI、本地存储、上传与信任边界 |
| [release.md](release.md) | 当前快照口径、发布构建、检查单与已知限制 |

## 先读什么

1. 想了解程序怎么组成：读 [architecture.md](architecture.md)。
2. 想看客户端能做什么、当前不做什么：读 [features.md](features.md)。
3. 要构建、启动或排查本地文件：读 [build-and-run.md](build-and-run.md)。
4. 要评估安全边界：先读 [security.md](security.md)，尤其是「不提供端到端加密」的说明。
5. 要发版或核对当前快照验证：按 [release.md](release.md) 的检查单执行。

## 一分钟了解

- **客户端**：Rust + egui/eframe 0.38 原生 UI（glow 渲染，无 WebView），界面中文，五个一级入口：会话、联系人、动态、网盘、设置。
- **共享内核**：`pod-core`（源码位于仓库根 `pod-core/`）提供账号、同步、消息、群聊、附件上传/下载调度、通知 gate 与本地 SQLite；`pod-math` 提供公式布局/渲染。
- **协议**：Pod 协议 v4；`/info` 的 `protocol` 必须等于 4。
- **当前快照（2026-12-23）**：群聊一期、附件发送（选择器/拖拽/粘贴）、下载调度/并发与取消/重试、通知 gate、置顶/免打扰、引用、左键消息操作菜单（复制文本/引用）、纯附件气泡；共享内核本地 SQLite schema v5、FFI interface v19。
- **版本**：产品版本 1.0.0（`--version` / 关于页）；默认窗口 1100×720，最小 900×600。
- **构建**：仓库根是自包含 Cargo 工作区，成员 `pod-app-win`、`pod-core`、`pod-math`；`cargo build --release -p pod-app-win --locked`。
- **测试**：`cargo test -p pod-app-win --offline --locked`；当前本地快照 704 passed / 2 ignored，workspace 1376 passed / 2 ignored。详细门禁与无头联调见 [testing.md](testing.md)。

## 仓库关系

`pod-app-win` 是 Windows 桌面端，`pod-app-android` 是 Android 移动端，`pod-server-go` 是 Go 服务端。`pod-core` 不单独发布：它以源码快照放入两个客户端仓库，本仓库对应仓库根的 `pod-core/`。桌面与 Android 使用同一套协议、内核语义与数据模型；Windows 直接链接 Rust `pod-core`，Android 通过 FFI interface v19 接入。

## 相关入口

- 根文档：[README.md](../README.md)
- 工作区：根 `Cargo.toml` / `Cargo.lock`，`pod-app-win/`、`pod-core/`、`pod-math/`、`vendor/latex-rust/`
- 桌面源码入口：`pod-app-win/src/main.rs`、`pod-app-win/src/app.rs`、`pod-app-win/src/worker.rs`
- 发布清单：`release/`（由发布流程维护，文档不复制可变哈希/体积）
