# 测试与验证

## 自动测试命令

在仓库根（Cargo workspace 根）执行：

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --offline --locked -- -D warnings
cargo test -p pod-app-win --offline --locked
cargo test --workspace --offline --locked
cargo build --release -p pod-app-win --offline --locked
```

**当前本地快照（2026-12-23）**：Windows 客户端 **704 passed / 2 ignored / 0 failed**；workspace **1376 passed / 2 ignored / 0 failed**（18 个测试目标，含 `pod-core` 与 `pod-math`；其中 `pod-core` 555 passed）。2 个 ignored 用例需要真实服务端/外部环境，默认不运行；普通单元测试与无头 UI 测试不需要 GUI、显示器或网络，网络/密钥/存储使用测试驱动、临时目录或内存实现，不读取真实账号、设备密钥或服务器数据。测试数字是当前源码快照的本地验证值；实际发布以对应构建日期重新执行的命令输出为准。

`cargo test --workspace --offline --locked` 覆盖 `pod-core` 与 `pod-math`。若环境提供 protocol v4 的 fixtures，可设置 `POD_FIXTURES_DIR` 补跑协议夹具相关覆盖（可选）；未设置时以当前快照的 workspace 全量作为门禁。不要通过删测试或跳过测试来「修绿」。

单个模块/用例可在命令后追加过滤词，例如：`cargo test -p pod-app-win --offline --locked ui::settings::tests`。

## 覆盖范围（当前快照）

- **纯规则/状态机**：登录/找回输入校验、设备名校验、`ConnState` 迁移、会话 epoch/`request_id` 过滤、纯 worker 事件 reducer、已读回执与发送/重试结算、附件请求身份、同步/缺口补拉、通知 gate（资格/免打扰/去重/节流/群前缀/设备请求）、置顶排序的 core 排序规则、引用解析（窗口内 / 缓存 / 未命中 / 系统目标）。
- **持久化**：`settings.json` v3 的读写/迁移/坏文件回退、合法字段校验、`conversation_list_width` 缺省与夹取；`window.json` v2 的往返与多显示器 clamp；`profile.db` schema v5 迁移与版本闸门；DPAPI 密钥路径与存储行为（测试替身）。
- **UI（无头 egui）**：控件存在性/可点击、弹窗与确认流程、布局/字号 token、按钮层级与尺寸规则、会话列表标题/预览左缘与图标避让、纯文本气泡 fit-content 与混合附件气泡 align、引用块 sender/time/摘要、左键消息操作菜单（复制文本/引用、关闭语义、附件子控件不抢）、无文字无菜单、群聊引用与置顶/免打扰图标等。
- **worker 与网络边界**：登录/注册/找回/入网事件、同步和分页、乐观发送/失败重试、群聊建群/改名/成员/设置/解散、群内引用回复的 replyTo 双字段、隐藏/清空会话、附件上传调度与失败重试、附件下载调度/进度/取消/代次校验、旧 session/旧 request 回执丢弃、SSE 事件泵与错误映射。
- **附件与富内容**：文件选择器/拖拽/粘贴的路径筛选与发送门、待发区状态、`UploadScheduler`/`DownloadScheduler` 并发/队列/取消/单飞/延后策略、文本预览阈值、图片解码/缓存预算、Markdown/GFM/代码块/LaTeX 布局与富内容命中。
- **平台纯函数**：单实例唤醒文件、深链解析与校验、托盘/通知事件映射、窗口位置 clamp、日志轮转与时间格式等。

## 无头与自检模式

```powershell
# 无服务端演示（不登录、不联网）
.\target\debug\pod-app-win.exe --demo
.\target\debug\pod-app-win.exe --perf-demo

# 需要已启动的 protocol v4 服务端的端到端联调（参数以 --help 为准）
.\target\debug\pod-app-win.exe --core-smoke --server <protocol-v4-server> --data-dir <temp-dir>

# 平台自检；4 秒后自动退出
.\target\debug\pod-app-win.exe --notify-test
.\target\debug\pod-app-win.exe --tray-diag
```

- `--core-smoke` 是不启动窗口的独立联调路径：对接运行中的 protocol v4 服务端，验证注册/设备批准/登录、消息收发、SSE、分页、已读与找回等闭环；退出码 0 表示通过。以实际命令输出为准。
- `--demo` / `--perf-demo` 是进程内演示数据，不经过真实网络；可用于离线看界面或测 10,000 条消息的虚拟列表性能。演示模式不支持附件发送与群聊管理。
- `--notify-test` 检查原生通知（来源应显示 Pod）；`--tray-diag` 输出托盘、单实例与日志路径诊断。日志同时写到 `app.log`。
- `POD_SMOKE_EXIT_AFTER_MS` 可让 GUI 启动后定时走有序退出，便于自动化冒烟（不要把测试环境变量写进发布快捷方式）。

## 发布前人工验收（Windows 桌面）

自动测试不能替代真实窗口、托盘和 DPI 的行为检查。发布前建议在一台 Windows 10/11 x64 机器上逐项确认：

- [ ] 首次启动、输入服务端地址、登录/注册（邀请码可选）/恢复种子找回与自动登录开关；用户资料头像/昵称编辑与保存；
- [ ] 新设备入网等待页 → 老设备核对完整指纹并批准 → 自动进入主界面；信任设备列表/重命名/吊销/删除；
- [ ] 登录、发送、重试、已读、typing、SSE 断线重连与历史分页；隐藏/清空会话和清空所有聊天记录；
- [ ] 发起群聊（自己 + 自己的 agents）、群聊信息/改名/邀请与移除自有 agent/agent 邀请开关/解散；群聊中发送文本、引用回复、发送附件；隐藏群从联系人页恢复；
- [ ] 左键点消息气泡出现「复制文本 | 引用」菜单；复制原文后剪贴板内容准确且显示「已复制」；引用块可点击跳转/窗口外上下文；左键点 quote block 不弹菜单；附件预览/下载不弹菜单；右键气泡无菜单；空白/ESC/动作后关闭；failed/只读/transient 可复制；
- [ ] 新建/编辑/删除联系人：头像裁剪、昵称、可见性；动态发布/编辑/删除，网盘入口壳文案；
- [ ] 附件发送：文件选择（多选）、拖拽、粘贴图片/文件；待发区进度、取消、重试、移除；混合文本+附件、引用回复+附件、群聊附件；发送门与过期/失败提示；
- [ ] 图片查看/保存、文件下载进度/取消/失败重试、文本预览阈值、下载目录修改与恢复默认、清缓存、服务器附件用量与清理；
- [ ] 置顶/免打扰菜单、列表图标与排序、免打扰后的通知抑制、通知开关与群聊通知前缀、设备请求提醒；窗口可见/当前会话时不通知；
- [ ] 设置各分节；字号切换；设置→布局窗口预设/恢复默认/会话列表宽度拖动后重启恢复；
- [ ] 托盘显示/隐藏与退出、关窗行为、窗口位置/尺寸/最大化重启恢复、多显示器/DPI 变化；
- [ ] `pod://chat/<conversationId>` 深链启动与第二实例唤醒、`--minimized` 静默启动、`--notify-test` / `--tray-diag` / `--help` / `--version`；
- [ ] 退出程序后无残留 `pod-app-win.exe` 进程，日志中无敏感信息。

人工验收记录只保留结论与版本/日期/构建标识即可，不要把个人路径、真实账号、设备 ID、token 或服务器私有地址写进仓库。
