# 架构

## 仓库与分层

本仓库是根级 Cargo workspace：`pod-app-win/` 是 Windows 客户端 crate，`pod-core/` 是共享 Rust 内核源码快照，`pod-math/` 是 Markdown 公式排版/渲染 crate，`vendor/latex-rust/` 是公式引擎的本地补丁源。UI 不直接操作 SQLite 或 HTTP。

```text
pod-app-win（egui UI / 主题 / 输入动作 / 页面）
        ⇅  UiCommand / WorkerEvent（std::sync::mpsc，非阻塞）
pod-worker 线程（唯一持有 Core）
   ├─ pod-core：runtime::Core、本地 SQLite（schema v5）、sync/SSE、crypto、net 客户端
   ├─ 网络 runtime（Tokio）：HTTP API、附件上传任务、附件下载任务、共享 reqwest Client 连接池
   └─ SSE runtime（独立线程）：同步监督任务，独立 HTTP Client
        │  HTTPS JSON API + SSE（protocol v4）
        ▼
pod-server-go
```

- **UI 线程**（eframe/egui）：只绘制界面、读 UI 状态、发 `UiCommand`、每帧非阻塞排空 `WorkerEvent`。它不持有 `Core`，不执行网络请求，也不读 SQLite。
- **worker 线程**（`pod-worker`）：进程内唯一持有 `Core` 的线程，负责命令调度、事件泵、同步状态机、通知 gate 与本地快照。命令和事件都是值消息，不共享可变内核状态。
- **网络 runtime**（Tokio）：承载 API 请求与附件上传/下载任务；它们共用同一个 `reqwest::Client` 连接池。任务不持有 `Core` 锁，因此不会阻塞消息/事件处理。上传、下载均由 `pod-core` 的调度器决定并发与队列（见下）。
- **SSE runtime**（独立线程）：只承载 `Core` 的 SSE 监督任务；使用自己的 HTTP Client，不与 worker 的连接池跨 runtime 共享。
- 请求/事件带 `request_id`；会话切换带会话 epoch。旧请求、旧会话或过期代次的回执按标识丢弃，不能改写新状态。
- **共享内核契约**：`pod-core` 同时构建 `cdylib` 并通过 UniFFI 导出 **FFI interface v19** 给 Android 客户端；Windows 直接以 Rust API 链接 `core`，不经过 FFI。客户端本地 SQLite 由 core 管理，当前 **schema v5**（`schema_migrations` + `PRAGMA user_version`，只前进；版本高于客户端支持值时拒绝打开）。

## 命令、事件与界面状态

- `UiCommand` 覆盖登录/注册/找回、刷新同步、消息分页、发送/重试、已读、动态、附件上传/下载/清理、群聊操作、设置动作与退出；`WorkerEvent` 回传连接状态、认证结果、会话/消息快照、群聊操作结果、上传/下载进度与结算、发送结果与提示。
- 网络类工作可以在 worker 拥有的网络 runtime 上异步执行，完成后由 worker 主循环按 `request_id` 应用；慢网络不会冻结 UI 帧。
- worker 事件进入 UI 前先经过纯 reducer（`SessionViewState`），产出可测试的状态变化与 UI 效果；只有效果执行阶段才发命令、写偏好或做平台操作。
- 页面只读快照：会话、消息、联系人、动态、群聊成员/设置与信任设备都以 worker/内核快照为准，UI 不维护第二份业务数据库。群成员与群设置来自 `Conversation.members` / `Conversation.settings` 的只读投影。
- 输入动作集中到 `input` 的 `UiAction`/`KeyMap` 层：`Enter` 发送、`Shift+Enter` 换行、`Esc` 关闭浮层、`Alt+1..5` 切换一级页面；IME 组合态下不触发动作。

## 调度与共享规则（core 持有权威）

- **同步维护（缺口补拉 + warm-start）**：core 的同步维护调度器决定单 lane 的触发合并、轮次/尝试/退避、在线门控、唤醒时刻、warm-start 候选与前台会话提示。Windows worker 只做触发映射、调用既有 Core API、报告结果；不在 host 另写队列/退避常量。
- **附件下载**：core 的下载调度器按用途分类（图片解码/文本预览、文件下载/保存等），管理等待队列、单飞（同一文件 key 共享传输）、取消与显式重试。全局最多 3 个传输在途，各类在途上限 1；类别各有等待队列上限，不能跨类借位/抢占；自动解码预取有独立水位，满时静默延后。进度、取消、失败/重试与缓存提交都由 worker 适配器接回 core 状态机。
- **附件上传**：core 的上传调度器按类别管理全局并发（2）、聊天附件保底/类内上限与等待队列（当前聊天类 20），另有 DriveUpload 预留类。429 进入全局暂停；可重试的 5xx/传输失败按类尾插并复用同一上传 key；重试预算和分类只在 core 内计算。
- **置顶排序与未读**：`pod-core` 的会话列表是唯一排序 owner（隐藏 → 置顶优先 → 置顶时间 → 最后消息时间 → conversation_id）；所有普通会话（含群聊）的 pinned/muted 由 core 存储与快照更新。UI 严格按快照顺序重建，不自行重排；Pod 系统按 pinned-aware 单行插入、永不越过置顶会话。
- **通知规则**：core 的通知 gate 是纯状态机：统一判断消息资格、免打扰抑制、当前可见会话抑制、去重（有界 seen 集合）、同会话 1 秒与全局每秒 3 条节流，并生成标题/正文（群聊带发送者前缀，正文最多 120 scalar）；设备请求通知共用同一 gate。Windows 传 host 标志（认证、通知开关、系统可用、窗口可见与当前会话）并执行 Show 结果；gate 状态不落盘。

## 页面与视觉规则

- 外壳：顶栏 → 左侧一级导航（会话 / 联系人 / 动态 / 网盘 / 设置）→ 会话列表面板与详情区 → 状态条。联系人、动态、网盘、设置是整页型，不显示会话列表面板。
- 设计 token 在 `theme.rs` 与 `layout.rs`：默认窗口内容区 1100×720、最小 900×600；一级导航固定 72；会话列表面板默认 260、可拖 180–360（宽度写入 `settings.json`，重启恢复）。
- 按钮规范集中在 `ui/buttons.rs`：Primary / Secondary / Danger / DangerConfirm / TextLink 层级；Regular 与 Compact 两档；确认按钮组同宽右对齐。
- 字号缩放（87.5%–125%）只缩放字体与行高，不改变固定布局 token。
- 聊天列表是虚拟列表：按 `seq` 做稳定行键，靠行高索引与布局 epoch 只绘制可见范围；上滑加载更早历史时按消息 key 恢复视口锚点。Markdown 富内容有独立布局缓存，附件图片/文件卡片占固定位置。
- 富内容由 `ui/rich` 在本地解析并渲染：标题/段落/强调/列表/引用/GFM 表格/代码块/行内与块级公式（`pod-math`）。HTML 作为纯文本处理，链接只展示，不执行脚本、不使用 WebView 打开内容。
- 纯附件消息没有正文/引用时不画空正文气泡，只显示附件块；附件图片/文件卡片在气泡下方贴边对齐（mine 右缘、them 左缘）。
- 消息气泡是「消息操作菜单」的左键入口：左键点气泡内容区弹出「复制文本 | 引用」；不再提供右键气泡菜单。左键点 quote block 仍跳转，不弹菜单；附件预览/下载等子控件点击优先，不弹菜单。菜单/引用缓存均为 host 内存状态，不进协议与数据库。

## 本地数据与归属

| 数据 | 位置（默认） | 说明 |
|---|---|---|
| 会话/消息/动态/群成员/游标/同步窗口/出站队列 | `%LOCALAPPDATA%\Pod\data\profile.db`（SQLite） | `pod-core` 本地库；当前 schema **v5**；单账号；`POD_DATA_DIR` 可覆盖数据根目录 |
| 附件缓存 | `<数据目录>\cache\attachments\<fileId>` | 缓存预算 64 MiB / 256 文件，按最旧修改时间淘汰 |
| 附件保存 | `%USERPROFILE%\Downloads\Pod` | 可在 设置→文件与缓存→下载位置 修改（`UiSettings.download_dir`） |
| UI 偏好 | `%APPDATA%\Pod\rust\settings.json`（schema v3） | 字号、通知、关窗行为、主题、自动登录、会话记录、设备名缓存、诊断开关、手动刷新、下载目录、会话列表宽度 |
| 窗口状态 | `%APPDATA%\Pod\rust\window.json`（schema v2） | 普通几何的物理像素位置 + 保存 scale + 内容区点尺寸 + 最大化/全屏；恢复时做多显示器 clamp |
| 设备密钥 | `%LOCALAPPDATA%\Pod\rust\keys\<accountId>.bin` | 经 Windows DPAPI（用户级）加密的 Ed25519 设备私钥 |
| 应用日志 | `%LOCALAPPDATA%\Pod\rust\app.log` | 单文件上限 2 MiB，轮转 `.1`；同时保留 panic/backtrace |

- 状态根可用 `POD_STATE_DIR` 覆盖（日志、settings、window、密钥回退同根）；首选目录不可写时回退 `%TEMP%\Pod\rust`。
- `settings.json` / `window.json` 均为原子写（临时文件 + rename）；损坏/未知版本回退默认并保留坏文件备份；旧设置版本按 v3 读取迁移。
- 本地 SQLite 迁移按版本前向执行（当前 v5）；若库版本高于客户端支持值，会拒绝打开并提示清空本机数据（需要用户确认；服务端账号与消息不受影响）。
- 待发附件、上传进度、引用/菜单缓存、quote 上下文窗口与通知 gate 状态只保存在本次进程/本次登录内存；登出、换服或认证失效会清理，不跨账号保留。
- `profile.db` 中保存的消息引用 pointer 为 `reply_to_id`/`reply_to_seq`；引用预览、摘要与窗口外只读上下文均为 host 内存派生，不进入协议消息或通知。

## Windows 平台集成

- **单实例**：命名互斥量保证首个进程继续运行；第二实例把命令行（包含深链）交给首实例后退出。首实例由 watcher 线程唤醒并置前。
- **托盘与关窗**：左键切换显示/隐藏，托盘菜单可显示/隐藏或退出；关窗默认隐藏到托盘（设置可改为退出），关闭窗口默认不停止 SSE/同步。
- **窗口**：首帧恢复上次普通几何并 clamp 到当前显示器；设置→布局提供「默认（1100×720）」「紧凑（900×600）」预设与「恢复默认布局」。
- **通知**：窗口不可见或不在当前会话时显示原生 Toast（AUMID 注册）；失败时降级页内/任务栏提示并记日志。免打扰会话不显示消息通知（设备请求通知走同一 gate）。
- **深链**：`pod://chat/<conversationId>` 与 `pod://conversation/<conversationId>` 在启动或第二实例唤醒时打开对应普通会话（含群聊）；未登录时挂起，登录后消费。协议注册在 HKCU 下，无需管理员权限。
- **静默启动**：`--minimized` 先最小化并隐藏到托盘，供用户自行配置的开机启动入口使用。
- **诊断**：`--notify-test`、`--tray-diag` 自检后自动退出；`POD_LOG_STDERR=1` 同时输出 stderr；`--help`/`--version` 退出码 0 并把帮助写入日志。

## 线程与生命周期边界

- 启动：读 UI 偏好与窗口状态 → 单实例锁 → 初始化本地数据目录/worker → 读取设备密钥并探测自动登录 → 登录门禁或恢复主界面。
- 退出：停止 worker 的同步与网络任务 → 保存窗口状态与 UI 偏好 → 释放托盘、单实例 watcher 与互斥量。
- worker 的 `ConnState` 是集中状态机；重连、退避、认证与登录取消都经它迁移。SSE 重连由 core 监督器负责。
- 当前只支持单账号与一个 `Core` 实例；不做多账号切换或单 Core 多账号。
