# 版本与发布

## 版本口径

| 项目 | 1.0.0 |
|---|---|
| 产品版本 | **1.0.0**（关于页与 `--version` 读取同一产品版本） |
| 发布候选日期 | 2026-12-19 |
| 协议 | **v4**（`GET /info` 的 `protocol == 4`） |
| 平台 | Windows 10 / 11 x64 |
| 桌面形态 | 原生 egui 客户端（无 WebView），单进程单账号 |
| 共享内核 | 仓库根 `pod-core/` 快照；同为客户端快照的还有 `pod-math/` |

`Cargo.toml` 中的 package 版本（0.1.0）是开发包号；用户可见产品版本固定为 1.0.0。发布前需确认 `--version`、关于页、README/docs 与本文件一致。

## 1.0.0 交付内容

- 完整的账号与设备信任链路：密码 + 设备签名登录、可选邀请码注册、恢复种子找回、DPAPI 设备密钥自动登录、新设备入网等待/批准、设备重命名/吊销/删除、忘记本机密钥与清空本机数据。
- 会话、消息与同步：SSE、15 秒兜底同步、缺口补拉（Backfill）、分页历史、乐观发送/重试、已读/typing、隐藏会话、清空本机聊天记录。
- 联系人（agent 新建/编辑/删除）、本地动态、附件与文本预览、Markdown/GFM/代码块/LaTeX 公式、Pod 系统与新设备请求弹窗。
- 设置：账号与设备、外观/字号、只读快捷键表、通知、窗口与退出、布局（窗口预设、会话列表宽度持久化、恢复默认布局）、文件与缓存、诊断、关于。
- Windows 平台：托盘、单实例与深链、窗口状态持久化、原生通知、DPAPI、日志轮转与诊断参数；`--demo` / `--perf-demo` 离线演示与 `--core-smoke` 无头联调。
- 1.0 前的稳定性修复包括：按请求号/会话代次隔离异步回执，取消与下载竞态、worker 网络 runtime 与连接池统一，以及附件进度、已读、分页的边界回归。

## 发布产物

- 按 [build-and-run.md](build-and-run.md) 在仓库根执行 `cargo build --release -p pod-app-win --offline --locked`，产物为 `target/release/pod-app-win.exe`。
- 发布时把可执行文件另存为带版本号的文件名，并在发布附件/清单中记录**体积与 SHA-256**；源码仓库不提交构建产物、PDB、日志或发布清单中的本机构建路径。
- PE 子系统为 Windows GUI（双击不弹控制台）；`--help`、`--version` 与诊断参数仍可在终端或日志中使用。
- **1.0.0 的 Windows 可执行文件未做 Authenticode 代码签名**；Windows SmartScreen 可能提示未知发布者。请通过发布渠道给出的 SHA-256 核对文件来源，不要用改哈希或加壳规避提示；代码签名列为后续事项。

## 发布前检查单

- [ ] 源码快照与版本一致：根 `Cargo.toml` / `Cargo.lock`、`pod-core/`、`pod-math/`、`vendor/latex-rust/` 齐全，无未提交构建产物。
- [ ] `cargo fmt --all -- --check` 通过。
- [ ] `cargo clippy --workspace --all-targets --offline --locked -- -D warnings` 通过。
- [ ] `cargo test -p pod-app-win --offline --locked` 通过（2026-12-19 本快照：506 passed / 0 failed / 2 ignored）；在 fixtures 可用环境中补跑 workspace 全量。
- [ ] `cargo build --release -p pod-app-win --offline --locked` 通过；记录大小与 SHA-256 并对文件重算一致。
- [ ] 真实协议 v4 服务端上 `--core-smoke` 退出码 0；按 [testing.md](testing.md) 的人工验收清单走完关键路径。
- [ ] 确认 `--version`、关于页、README、docs 版本号一致；`protocol=4` 的兼容契约未变。
- [ ] 发布包不包含真实服务器地址/凭据、token、设备私钥、恢复种子、真实账号/设备标识、个人路径或内部临时路径；日志/测试记录同样去敏。
- [ ] 附带 `LICENSE` 与 `THIRD_PARTY_NOTICES.md`（第三方组件与字体许可按最终依赖清单核对）。

## 已知限制（1.0.0）

- **未签名可执行文件**：无 Authenticode 证书；不能承诺 SmartScreen 不弹窗。
- **无端到端加密**：服务端保存并可以读取消息内容；安全性依赖 HTTPS、设备签名与服务端部署。详见 [security.md](security.md)。
- 1.0 只支持与自有 agent 的私聊和本地只读 Pod 系统；群聊/好友、附件上传、完整网盘（当前仅入口壳）、动态服务端同步、多账号、消息撤回/编辑均不包含。
- 主题只有深色 `pod-dark`；字号有 87.5–125% 四档；无自定义快捷键与亮色/跟随系统主题。
- 动态只存于本机；清空本机数据或换机会丢失。Pod 系统历史仅保存在本次进程内存，重启后从待批准请求重建。
- 退出程序后不保持 SSE 或系统通知；关闭到托盘时才会继续接收消息。
- 不承诺从旧本地数据自动迁移；若本地库 schema 不兼容，需要按提示清空本机数据后重新登录（服务端账号与消息不受影响）。
- 1.0 只构建 Windows 10/11 x64；不提供安装器、自动更新或 Windows 代码签名。

## 回退与升级

- 升级：保留用户的 `%APPDATA%\Pod\rust\settings.json`、`window.json` 与 `%LOCALAPPDATA%\Pod\data`；新版本仍按 v2/v3 兼容读取并保持现有数据。降级前先退出客户端并备份这些目录。
- 旧客户端可能不认识更新版本的本地 schema 或新增的设置字段；不要用旧客户端直接打开无法回退的数据。若旧版提示本地内核不可用，可按提示清空本机数据后重新登录（服务端数据不受影响）。
- 发布后如果发现问题：撤回下载入口，保留问题版本与哈希记录，按发布清单核验上一版文件后回退，并在后续版本的发布说明中记录修复。

## 发布记录模板

```text
版本：1.0.0
日期：YYYY-MM-DD
协议：v4
产物：pod-app-win.exe（未签名 / 已签名，如状态变化请注明）
大小：<字节数> B
SHA-256：<64 位十六进制>
工具链：rustc <版本>（stable, msvc）
验证：fmt / clippy / test / release build / manual smoke
已知限制：见上节（随版本更新）
```

发布记录不得包含真实服务器地址、个人路径、账号/设备标识或 token。