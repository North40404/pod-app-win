# 架构

## 仓库与分层

本仓库是根级 Cargo workspace：`pod-app-win/` 是 Windows 客户端 crate，`pod-core/` 是共享 Rust 内核源码快照，`pod-math/` 是 Markdown 公式排版/渲染 crate，`vendor/latex-rust/` 是公式引擎的本地补丁源。三者按依赖方向分层，UI 不直接操作 SQLite 或 HTTP。

```text
pod-app-win（egui UI / 主题 / 输入动作 / 页面）
        ⇅  UiCommand / WorkerEvent（std::sync::mpsc，非阻塞）
pod-worker 线程（唯一持有 Core）
   ├─ pod-core：runtime::Core、本地 SQLite、sync/SSE、crypto、net 客户端
   ├─ 网络 runtime（Tokio）：HTTP API、附件下载任务、共享 reqwest Client 连接池
   └─ SSE runtime（独立线程）：同步监督任务，独立 HTTP Client
        │  HTTPS JSON API + SSE（protocol v4）
        ▼
pod-server-go
```

- **UI 线程**（eframe/egui）：只绘制界面、读 UI 状态、发 `UiCommand`、每帧非阻塞排空 `WorkerEvent`。它不持有 `Core`，不执行网络请求，也不读 SQLite。
- **worker 线程**（`pod-worker`）：进程内唯一持有 `Core` 的线程，负责命令调度、事件泵、同步状态机与本地快照。命令和事件都是值消息，不共享可变内核状态。
- **网络 runtime**（Tokio multi-thread，1 个 worker 线程，线程名 `pod-net`）：承载 API 请求与附件下载任务；它们共用同一个 `reqwest::Client` 的连接池。下载任务不持有 `Core` 锁，因此不会阻塞消息/事件处理。1.0 的下载按单队列串行处理。
- **SSE runtime**（Tokio current-thread，独立线程 `pod-sse`）：只承载 `Core` 的 SSE 监督任务；它使用自己的 HTTP Client，不与 worker 的连接池跨 runtime 共享。
- 请求/事件带 `request_id`；会话切换还带会话 epoch。旧请求、旧会话或过期代次的回执按标识丢弃，不能改写新状态。

## 命令、事件与界面状态

- `UiCommand` 覆盖登录/注册/找回、刷新同步、消息分页、发送/重试、已读、动态、附件、设置动作与退出；`WorkerEvent` 回传连接状态、认证结果、会话/消息快照、发送或下载结算与提示。
- 网络类工作可以在 worker 拥有的网络 runtime 上异步执行，完成后由 worker 主循环按 `request_id` 应用；慢网络不会冻结 UI 帧。
- worker 事件进入 UI 前先经过纯 reducer（`SessionViewState`），产出可测试的状态变化与 UI 效果；只有效果执行阶段才发命令、写偏好或做平台操作。
- 页面只读快照：会话、消息、联系人、动态与信任设备都以 worker/内核快照为准，UI 不维护第二份业务数据库。
- 输入动作集中到 `input` 的 `UiAction`/`KeyMap` 层：`Enter` 发送、`Shift+Enter` 换行、`Esc` 关闭浮层、`Alt+1..5` 切换一级页面；IME 组合态下不触发动作。

## 页面与视觉规则

- 外壳：顶栏 → 左侧一级导航（会话 / 联系人 / 动态 / 网盘 / 设置）→ 会话列表面板与详情区 → 状态条。联系人、动态、网盘、设置是整页型，不显示会话列表面板。
- 设计 token 在 `theme.rs` 与 `layout.rs`：默认窗口内容区 1100×720、最小 900×600；一级导航固定 72；会话列表面板默认 260、可拖 180–360（宽度写入 `settings.json`，重启恢复）。
- 按钮规范集中在 `ui/buttons.rs`：Primary / Secondary / Danger / DangerConfirm / TextLink 层级；Regular（32 高、最小宽 84）与 Compact（28 高、最小宽 56）两档；确认按钮组同宽右对齐，图标与文字使用固定间距。
- 字号缩放（87.5%–125%）只缩放字体与行高，不改变固定布局 token。
- 聊天列表是虚拟列表：按 `seq` 做稳定行键，靠行高索引与布局 epoch 只绘制可见范围；上滑加载更早历史时按消息 key 恢复视口锚点。Markdown 富内容有独立布局缓存，附件图片/文件卡片占固定位置。
- 富内容由 `ui/rich` 在本地解析并渲染：标题/段落/强调/列表/引用/GFM 表格/代码块/行内与块级公式（`pod-math`）。HTML 作为纯文本处理，链接只展示，不执行脚本、不使用 WebView 打开内容。

## 本地数据与归属

| 数据 | 位置（默认） | 说明 |
|---|---|---|
| 会话/消息/动态/联系人/设备元数据 | `%LOCALAPPDATA%\Pod\data\profile.db`（SQLite） | `pod-core` 本地库；单账号；`POD_DATA_DIR` 可覆盖数据根目录 |
| 附件缓存 | `<数据目录>\cache\attachments\<fileId>` | 缓存预算 64 MiB / 256 文件，按最旧修改时间淘汰 |
| 附件保存 | `%USERPROFILE%\Downloads\Pod` | 可在 设置→文件与缓存→下载位置 修改（`UiSettings.download_dir`） |
| UI 偏好 | `%APPDATA%\Pod\rust\settings.json`（schema v3） | 字号、通知、关窗行为、主题、自动登录、会话记录、设备名缓存、诊断开关、手动刷新、下载目录、会话列表宽度 |
| 窗口状态 | `%APPDATA%\Pod\rust\window.json`（schema v2） | 普通几何的物理像素位置 + 保存 scale + 内容区点尺寸 + 最大化/全屏；恢复时做多显示器 clamp |
| 设备密钥 | `%LOCALAPPDATA%\Pod\rust\keys\<accountId>.bin` | 经 Windows DPAPI（用户级）加密的 Ed25519 设备私钥 |
| 应用日志 | `%LOCALAPPDATA%\Pod\rust\app.log` | 单文件上限 2 MiB，轮转 `.1`；同时保留 panic/backtrace |

- 状态根可用 `POD_STATE_DIR` 覆盖（日志、settings、window、密钥回退同根）；首选目录不可写时回退 `%TEMP%\Pod\rust`。
- `settings.json` 原子写（临时文件 + rename）；缺失字段取默认，坏文件/未知版本回退默认并备份为 `.bad-<时间戳>`；旧 v1/v2 设置读取时迁移到 v3。
- `window.json` 同样原子写；未知版本/损坏不影响启动（回退默认窗口）。
- 两个客户端使用同一套 `pod-core` 数据语义；桌面端不提供多账号数据库隔离，1.0 固定单账号。

## Windows 平台集成

- **单实例**：命名互斥量保证首个进程继续运行；第二实例把命令行（包含深链）交给首实例后退出。首实例由 watcher 线程唤醒并置前。
- **托盘与关窗**：左键切换显示/隐藏，托盘菜单可显示/隐藏或退出；关窗默认隐藏到托盘（设置可改为退出），关闭窗口默认不停止 SSE/同步。
- **窗口**：首帧恢复上次普通几何并 clamp 到当前显示器；设置→布局提供「默认（1100×720）」「紧凑（900×600）」预设与「恢复默认布局」（重置窗口并居中、取消最大化/全屏、恢复会话列表宽度 260）。
- **通知**：窗口不可见或不在当前会话时显示原生 Toast（AUMID 注册）；失败时降级页内/任务栏提示并记日志。
- **深链**：`pod://chat/<conversationId>` 与 `pod://conversation/<conversationId>`（例如 `c1`）在启动或第二实例唤醒时打开对应单聊；未登录时挂起，登录后消费。协议注册在 HKCU 下，无需管理员权限。
- **静默启动**：`--minimized` 先最小化并隐藏到托盘，供用户自行配置的开机启动入口使用。
- **诊断**：`--notify-test`、`--tray-diag` 自检后自动退出；`POD_LOG_STDERR=1` 同时输出 stderr；`--help`/`--version` 退出码 0 并把帮助写入日志。

## 线程与生命周期边界

- 启动：读 UI 偏好与窗口状态 → 单实例锁 → 初始化本地数据目录/worker → 读取设备密钥并探测自动登录 → 登录门禁或恢复主界面。
- 退出：停止 worker 的同步与网络任务 → 保存窗口状态与 UI 偏好 → 释放托盘、单实例 watcher 与互斥量。
- worker 的 `ConnState` 是集中状态机；重连、退避、认证与登录取消都经它迁移。SSE 重连由 core 监督器负责。
- 1.0 只支持单账号与一个 `Core` 实例；不做多账号切换或单 Core 多账号。
