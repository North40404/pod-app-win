# 版本与发布

## 版本口径

| 项目 | 当前值 |
|---|---|
| 产品版本 | **1.0.0**（关于页与 `--version` 读取同一产品版本常量） |
| 文档/源码快照 | 2026-12-23 |
| 协议 | **v4**（`GET /info` 的 `protocol == 4`） |
| 平台 | Windows 10 / 11 x64 |
| 桌面形态 | 原生 egui 客户端（无 WebView），单进程单账号 |
| 共享内核 | 仓库根 `pod-core/` 快照；本地 SQLite schema **v5**；FFI interface **v19**（Android 客户端接入） |
| 其它源码快照 | `pod-math/`、`vendor/latex-rust/` |

`Cargo.toml` 中的 package 版本是开发包号；用户可见产品版本以源码常量为准（当前 1.0.0）。发布前需确认 `--version`、关于页、README/docs 与本文件一致；正式发布日期、产物名、大小与 SHA-256 以 `release/` 清单为准（文档不复制可变的发布哈希）。

## 当前快照交付内容（2026-12-23）

- 账号与设备信任：密码 + 设备签名登录、可选邀请码注册、恢复种子找回、DPAPI 设备密钥自动登录、新设备入网等待/批准、信任设备管理/重命名/吊销/删除、忘记本机密钥与清空本机数据；用户资料昵称/头像编辑。
- 会话、消息与同步：SSE、15 秒兜底同步、本地窗口/warm-start、缺口补拉与同步维护调度、分页历史、乐观发送/重试、已读/typing、隐藏会话、清空本机聊天记录、置顶/免打扰与排序、Pod 系统与新设备请求。
- 群聊一期：同一 owner 的本人账号 + 自有 agents；发起群聊、群聊信息、改名、邀请/移除自有 agent、agent 邀请开关、解散；群聊消息、引用、附件发送、通知与普通会话同一套语义。
- 附件：文件选择/拖拽/粘贴发送、上传调度与进度/取消/重试、下载调度与并发/取消/重试、图片查看/保存、文件卡下载、文本预览、下载目录与本地缓存、服务器附件清理。
- 引用、复制与消息操作：整消息历史引用、引用块/摘要/窗口外只读上下文与 jump；左键消息气泡打开「复制文本 | 引用」菜单（不再有右键气泡菜单）；复制原文写剪贴板并提示「已复制」；纯附件消息不画空正文气泡；群聊引用同语义（自己消息显示「我」）。
- 富内容：Markdown/GFM 表格/代码块/行内与块级 LaTeX 公式（`pod-math`）；代码块复制按钮；字号缩放、布局、文件与缓存、诊断、通知等设置。
- Windows 平台：托盘、单实例与深链、窗口状态持久化、原生通知、DPAPI、日志轮转与诊断参数；`--demo` / `--perf-demo` 离线演示与 `--core-smoke` 无头联调。
- 本地 schema 迁移至 v5（同步窗口、置顶排序、引用 seq 双字段等）；共享内核 FFI interface v19 与 Android 对齐。

## 发布产物

- 按 [build-and-run.md](build-and-run.md) 在仓库根执行 `cargo build --release -p pod-app-win --offline --locked`，产物为 `target/release/pod-app-win.exe`。
- 发布时把可执行文件另存为带版本号的文件名；产物名、日期、体积与 SHA-256 记录在 `release/` 的单文件发布清单中。**清单是发布事实来源**；`docs/` 与 README 不复制可能变化的哈希/大小。
- 源码仓库不提交构建产物、PDB、日志或包含本机构建路径的清单。
- PE 子系统为 Windows GUI（双击不弹控制台）；`--help`、`--version` 与诊断参数仍可在终端或日志中使用。
- **Windows 可执行文件未做 Authenticode 代码签名**；Windows SmartScreen 可能提示未知发布者。请通过发布渠道给出的 SHA-256 核对文件来源，不要用改哈希或加壳规避提示；代码签名列为后续事项。

## 发布前检查单

- [ ] 源码快照与版本一致：根 `Cargo.toml` / `Cargo.lock`、`pod-core/`、`pod-math/`、`vendor/latex-rust/` 齐全，无未提交构建产物。
- [ ] `cargo fmt --all -- --check` 通过。
- [ ] `cargo clippy --workspace --all-targets --offline --locked -- -D warnings` 通过。
- [ ] `cargo test -p pod-app-win --offline --locked` 通过；**2026-12-23 本地快照：704 passed / 0 failed / 2 ignored**。
- [ ] `cargo test --workspace --offline --locked` 通过；**2026-12-23 本地快照：1376 passed / 0 failed / 2 ignored**（18 个测试目标；含 `pod-core` 555）。2 个 ignored 用例需真实服务端/外部环境。数字随源码快照变化，发布时以当日实际命令输出为准并在发布记录中写明。
- [ ] `cargo build --release -p pod-app-win --offline --locked` 通过；记录产物名、大小与 SHA-256 并对文件重算一致；发布清单已由发布流程生成。
- [ ] 真实协议 v4 服务端上 `--core-smoke` 退出码 0；按 [testing.md](testing.md) 的人工验收清单走完关键路径（群聊、附件发送、引用/消息菜单、置顶/免打扰、通知、资料编辑等）。
- [ ] 确认 `--version`、关于页、README、docs 版本号与协议口径一致；`protocol=4` 的兼容契约未变。
- [ ] 发布包不包含真实服务器地址/凭据、token、设备私钥、恢复种子、真实账号/设备标识、个人路径或内部临时路径；日志/测试记录同样去敏。
- [ ] 附带 `LICENSE` 与 `THIRD_PARTY_NOTICES.md`（第三方组件与字体许可按最终依赖清单核对）。

## 已知限制（当前快照）

- **未签名可执行文件**：无 Authenticode 证书；不能承诺 SmartScreen 不弹窗。
- **无端到端加密**：服务端保存并可以读取消息与附件内容；安全性依赖 HTTPS、设备签名与服务端部署。详见 [security.md](security.md)。
- 群聊一期仅同一 owner 的本人账号 + 自有 agents；好友与好友申请、跨 owner 群成员邀请、群主转让/管理员、公开群/加群申请不在当前范围。完整网盘仅入口壳；动态只在本机；不提供多账号、消息编辑/撤回。
- 主题只有深色 `pod-dark`；字号有 87.5–125% 四档；无自定义快捷键与亮色/跟随系统主题。
- 动态只存于本机；清空本机数据或换机会丢失。Pod 系统历史仅保存在本次进程内存，重启后从待批准请求重建；待发附件与上传/下载队列不跨登录保留。
- 退出程序后不保持 SSE 或系统通知；关闭到托盘时才会继续接收消息。Windows Toast 无撤回 API，已显示的提示不撤回。
- 本地库版本高于客户端支持值时会拒绝打开（`SchemaTooNew`），需用户确认后清空本机数据再登录；服务端账号与消息不受影响。升级前先退出客户端并备份 `profile.db`、`settings.json`、`window.json`。
- 当前只构建 Windows 10/11 x64；不提供安装器、自动更新或 Windows 代码签名。

## 回退与升级

- 升级：保留用户的 `%APPDATA%\Pod\rust\settings.json`、`window.json` 与 `%LOCALAPPDATA%\Pod\data`；新版本按 v3 设置与 v2 窗口状态兼容读取，并将本地 SQLite 前向迁移到 schema v5。
- 降级前先退出客户端并备份这些目录。旧客户端可能不认识更新版本的本地 schema 或新增字段；不要用旧客户端直接打开无法回退的数据。若旧版提示本地内核不可用/版本过新，可按提示备份并清空本机数据后重新登录（服务端数据不受影响）。
- 注意：当前快照的 `profile.db` 为 schema v5；旧版本若只支持更低 schema，可能不能直接读取。
- 发布后如果发现问题：撤回下载入口，保留问题版本与哈希记录，按发布清单核验上一版文件后回退，并在后续版本的发布说明中记录修复。

## 发布记录模板

```text
版本：1.0.0
日期：YYYY-MM-DD
协议：v4
共享内核：schema v5 / FFI interface v19
产物：pod-app-win.exe（未签名 / 已签名，如状态变化请注明）
大小：<字节数> B
SHA-256：<64 位十六进制>
工具链：rustc <版本>（stable, msvc）
验证：fmt / clippy / Windows test <n> passed <i> ignored / workspace test <n> passed <i> ignored / release build / manual smoke
已知限制：见上节（随版本更新）
```

发布记录不得包含真实服务器地址、个人路径、账号/设备标识或 token。
