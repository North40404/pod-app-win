# 测试与验证

## 自动测试命令

在仓库根（Cargo workspace 根）执行：

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --offline --locked -- -D warnings
cargo test -p pod-app-win --offline --locked
cargo build --release -p pod-app-win --offline --locked
```

本次 1.0.0 源码快照（2026-12-19）的客户端单测结果：**506 passed / 0 failed / 2 ignored**。2 个 ignored 用例是需要真实 protocol v4 服务端环境的端到端测试，默认不运行；普通单元测试不需要 GUI、显示器或网络。测试里的网络/密钥/存储使用测试用驱动、临时目录或内存实现，不读取真实账号、设备密钥或服务器数据。

`cargo test --workspace --offline --locked` 还可覆盖 `pod-core` 与 `pod-math`；其中 protocol fixtures 用例需要 `POD_FIXTURES_DIR` 指向 protocol v4 fixtures（快照通常不携带服务端测试夹具）。没有 fixtures 时，以 `cargo test -p pod-app-win` 作为客户端门禁，并在包含 fixtures 的环境中补跑 workspace 全量。不要通过删测试或跳过测试来「修绿」。

单个模块/用例可在命令后追加过滤词，例如：`cargo test -p pod-app-win --offline --locked ui::settings::tests`。

## 覆盖范围

- **纯规则/状态机**：登录/找回输入校验、设备名校验、`ConnState` 迁移、会话 epoch/`request_id` 过滤、纯 worker 事件 reducer、已读回执与发送/重试结算、附件请求身份、同步/缺口补拉等。
- **持久化**：`settings.json` v3 的读写/迁移/坏文件回退、合法字段校验、`conversation_list_width` 缺省与夹取；`window.json` v2 的位置/尺寸/最大化往返与多显示器 clamp；DPAPI 密钥路径与存储行为（测试替身）。
- **UI（无头 egui）**：控件存在性/可点击、弹窗与确认流程、明暗/字号 token、按钮层级与尺寸规则、对话框确认/取消同宽、单页/分栏的恢复默认状态。测试通过 egui 无头帧驱动，不需要实际窗口。
- **worker 与网络边界**：登录/注册/找回/入网事件、同步和分页、乐观发送/失败重试、隐藏/清空会话、附件下载进度/取消与代次校验、旧 session/旧 request 回执丢弃、SSE 事件泵与错误映射。
- **平台纯函数**：单实例唤醒文件、深链解析与校验、托盘/通知事件映射、窗口位置 clamp、日志轮转与时间格式等。

## 无头与自检模式

```powershell
# 无服务端演示（不登录、不联网）
.\target\debug\pod-app-win.exe --demo
.\target\debug\pod-app-win.exe --perf-demo

# 需要已启动的 protocol v4 服务端的端到端联调（详细参数见 --help）
.\target\debug\pod-app-win.exe --core-smoke --server <protocol-v4-server> --data-dir <temp-dir>

# 平台自检；4 秒后自动退出
.\target\debug\pod-app-win.exe --notify-test
.\target\debug\pod-app-win.exe --tray-diag
```

- `--core-smoke` 是不启动窗口的独立联调路径：对接一个运行中的 protocol v4 服务端，验证注册/设备批准/登录、消息收发、SSE、分页、已读与找回等闭环；退出码 0 表示通过。结果与参数以实际命令输出为准。
- `--demo` / `--perf-demo` 是进程内演示数据，不经过真实网络；可用于离线看界面或测 10,000 条消息的虚拟列表性能。
- `--notify-test` 检查原生通知（来源应显示 Pod）；`--tray-diag` 输出托盘、单实例与日志路径诊断。日志同时写到 `app.log`。
- `POD_SMOKE_EXIT_AFTER_MS` 可让 GUI 启动后定时走有序退出，便于自动化冒烟（不要把测试环境变量写进发布快捷方式）。

## 发布前人工验收（Windows 桌面）

自动测试不能替代真实窗口、托盘和 DPI 的行为检查。发布前建议在一台 Windows 10/11 x64 机器上逐项确认：

- [ ] 首次启动、输入服务端地址、登录/注册（邀请码可选）/恢复种子找回与自动登录开关；
- [ ] 新设备入网等待页 → 老设备核对完整指纹并批准 → 自动进入主界面；信任设备列表/重命名/吊销/删除；
- [ ] 登录、发送、重试、已读、typing、SSE 断线重连与历史分页；隐藏会话/清空记录/清空所有聊天记录；
- [ ] 新建/编辑/删除联系人，动态发布/编辑/删除，网盘入口壳文案；
- [ ] 图片查看/保存、文件下载进度/取消/失败重试、文本预览、下载目录修改与恢复默认、清缓存；
- [ ] 设置各分节；字号切换；**设置→布局：窗口预设 1100×720 / 900×600、恢复默认布局、会话列表宽度拖动 180–360 后重启仍恢复**；
- [ ] 确认/取消按钮组同宽、文件与缓存三按钮同宽横排、图标+文字间距；
- [ ] 托盘显示/隐藏与退出、关窗行为、窗口位置/尺寸/最大化重启恢复、多显示器/DPI 变化；
- [ ] `pod://chat/c1` 深链启动与第二实例唤醒、`--minimized` 静默启动、`--notify-test` / `--tray-diag` / `--help` / `--version`；
- [ ] 退出程序后无残留 `pod-app-win.exe` 进程，日志中无敏感信息。

人工验收记录只保留结论与版本/日期/构建标识即可，不要把个人路径、真实账号、设备 ID、token 或服务器私有地址写进仓库。
