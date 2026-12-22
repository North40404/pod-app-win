//! pod-app-win：Windows 桌面端入口（P2-A 外壳 + P2-C 真实内核异步接线 + P2-F 平台接线
//! + P2-G 诊断/体验修复）。
//!
//! 分层（`docs/pod-app/rust-rewrite/desktop/01-外壳与页面.md` §1.3）：
//! - `app`：eframe 应用、三段式外壳、页面路由、worker 命令/事件接线、平台事件接线；
//! - `attachments`：消息附件/图片（下载队列/磁盘缓存/PNG·JPEG 解码/纹理 LRU/查看器/保存）；
//! - `platform`：桌面平台集成（P2-E/F：单实例、托盘、窗口状态、原生通知、`pod://` 深链/注册）；
//! - `logging`：诊断日志落盘（P2-G：`%LOCALAPPDATA%\Pod\rust\app.log`，回退 `%TEMP%`，2 MiB 轮转）；
//! - `main.rs`：入口（只保留启动编排）：日志初始化、`windows_subsystem`、`--core-smoke`/
//!   `--notify-test`/`--tray-diag` 分派、深链、单实例、eframe 启动
//! - `cli`：命令行帮助（`HELP`）与 `--help`/`--version` 输出（打印 + 逐行抄日志）
//! - `worker`：后台 worker 线程（持有 `Core` + tokio runtime + SSE），UI 只发命令收事件；
//! - `input`：统一按键动作层（`UiAction` / `KeyMap` / 输入框焦点与 IME 组合态，1.1 第一批）；
//! - `keystore`：设备密钥持久化端口（Windows DPAPI）+ 运行时 `KeyStore` 桥；
//! - `session`：`settings.json` v2 会话记录与自动登录决策（纯函数）；
//! - `ui`：egui 页面与通用组件（不出现 HTTP / SQL / 密钥）；
//! - `net_runtime`：SSE 常驻 runtime（worker 线程上的单次请求由 worker 自持 runtime）；
//! - `view`：`pod-core` 本地行 → UI 视图模型的只读投射；
//! - `history`：聊天历史前插分页协调（`beforeSeq` 请求去重 / 页合并，纯逻辑）；
//! - `demo`：进程内演示数据（`--demo` 旧模式）兼 UI 视图类型；
//! - `smoke`：`--core-smoke` headless 联调（不启动窗口）；
//! - `theme`：设计 token 与 egui `Visuals`/`Style` 的展开。
//!
//! 启动序列（`desktop/01` §2.7 / `06-平台集成参考` §7.2）：
//! 1. **最早初始化日志**（Release 为 `windows_subsystem = "windows"`，无控制台，只能落盘诊断）；
//! 2. 解析 `--help/--version/--notify-test/--tray-diag/--core-smoke` 与启动 argv 深链；
//! 3. 取单实例命名互斥量（被占用 → 投递 argv 后退出；锁失败 → 降级不 panic）；
//! 4. 读窗口状态 → 建窗口（尺寸/位置的初始值；精确定位与最大化在首帧）；
//! 5. `PodApp::new` 内建托盘/通知/单实例 watcher（此时 eframe 事件循环已运行）；
//! 6. 分类应用：登录门禁 → 登录后消费 pending route（深链/通知点击）。
//!
//! 内核（协议/同步/存储/密钥）全部经 `pod-core`，UI 层只做展示与交互。
//!
//! 内存安全：本 crate 声明 `#![forbid(unsafe_code)]`，手写代码不得出现 `unsafe`；
//! 约束与例外登记见 `docs/pod-app/rust-rewrite/core/00-内存安全约束.md`（D15）。
//!
//! 诊断（P2-G）：
//! - 日志文件：`%LOCALAPPDATA%\Pod\rust\app.log`（失败回退 `%TEMP%\Pod\rust\app.log`；
//!   单文件 2 MiB 轮转 `.1`；行格式 `时间 [级别] 模块: 消息`，UTC）；
//! - `POD_LOG_STDERR=1` 同时写 stderr；`POD_STATE_DIR=<目录>` 把日志与平台状态一起重定向；
//! - `--notify-test` 弹一条测试通知（来源应为 Pod）后 4 秒有序退出；
//! - `--tray-diag` 启动后输出一行托盘/单实例/日志路径诊断后 4 秒有序退出。

// Release/普通双击从资源管理器启动时**不弹控制台黑框**（P2-G 体验修复）。
// 注意：命令行输出（`--help`/`--core-smoke`）仍会走 stdout/stderr（父进程重定向/控制台可捕获）；
// `POD_CONSOLE=1` 的说明见 [`cli::HELP`]（本 crate 无 unsafe，不做 Win32 `AttachConsole`，日志留档）。
#![cfg_attr(windows, windows_subsystem = "windows")]
#![forbid(unsafe_code)]

mod a11y;
mod app;
mod attachment_send;
mod attachments;
mod cli;
mod demo;
mod history;
mod input;
mod keystore;
mod layout;
mod logging;
mod net_runtime;
mod platform;
mod pod_system;
mod quote;
mod route;
mod session;
mod smoke;
mod theme;
mod ui;
mod ui_prefs;
mod view;
mod worker;

use eframe::egui;

/// 窗口标题（`desktop/01` §2.2：固定 `Pod`；聊天页在顶栏附当前会话名）。
const WINDOW_TITLE: &str = "Pod";

fn main() -> std::process::ExitCode {
    // P2-G：日志必须最先初始化——Release 是 windows 子系统（无控制台），启动/崩溃只能靠落盘诊断。
    let log_init = logging::init();
    let argv: Vec<String> = std::env::args().collect();
    let args: Vec<String> = argv.iter().skip(1).cloned().collect();
    info!(
        "main",
        "启动 {}（pid={}）argv={:?}",
        cli::version_line(),
        std::process::id(),
        logging::redact_args(&argv)
    );
    match log_init.path.as_deref() {
        Some(path) => info!(
            "main",
            "日志文件：{}{}",
            path.display(),
            if log_init.fallback {
                "（首选目录不可写，已回退 %TEMP%）"
            } else {
                ""
            }
        ),
        None => warn!("main", "日志文件不可用（仅 stderr；可设 POD_LOG_STDERR=1）"),
    }
    if std::env::var_os(logging::CONSOLE_ENV).is_some_and(|value| !value.is_empty()) {
        // 无 unsafe 无法 AttachConsole：保留日志 + stderr 开关（见 HELP「诊断」）。
        info!(
            "main",
            "POD_CONSOLE=1：本 crate 不做 Win32 AttachConsole，输出保留在日志（POD_LOG_STDERR=1 可看 stderr）"
        );
    }

    if let Some(code) = cli::handle_help(&args) {
        return code;
    }

    if let Some(code) = cli::handle_version(&args) {
        return code;
    }

    // headless 联调：不启动窗口，也不取单实例锁（允许与桌面端同时联调），按断言退出码结束进程。
    if args.iter().any(|arg| arg.as_str() == "--core-smoke") {
        let started = std::time::Instant::now();
        match smoke::SmokeOptions::from_args(&args) {
            Ok(options) => {
                info!(
                    "smoke",
                    "--core-smoke 开始：server={} data_dir={}",
                    options.server,
                    options.data_dir.display()
                );
                match smoke::run(&options) {
                    Ok(()) => {
                        info!(
                            "smoke",
                            "--core-smoke 通过（{}ms）",
                            started.elapsed().as_millis()
                        );
                        std::process::exit(0);
                    }
                    Err(error) => {
                        eprintln!("[smoke] FAIL：{error}");
                        error!("smoke", "--core-smoke 失败：{error}");
                        std::process::exit(1);
                    }
                }
            }
            Err(error) => {
                eprintln!("[smoke] 参数错误：{error}");
                error!("smoke", "--core-smoke 参数错误：{error}");
                std::process::exit(2);
            }
        }
    }

    // P2-F `desktop/01` §2.7 启动序列第 2 步：先抢单实例命名互斥量。
    // 第二实例把完整命令行投递给首实例后 `exit(0)`（§2.5），不会出现双窗口。
    let primary = acquire_primary();

    // 协议注册：本进程命令行自带深链（`pod-app-win.exe "pod://chat/c1"`，§6.4）。
    // 与第二实例转交的 argv 一样交给首实例统一解析（§2.5），最终经 pending route 打开会话。
    let initial_route = platform::deep_link::from_argv(&argv);
    if let Some(route) = &initial_route {
        info!("main", "启动 argv 深链：{route:?}");
    }

    // 每次 GUI 启动 best-effort 校正 HKCU 协议注册（安装器缺失/换 exe 路径时自愈；失败只记日志）。
    if let Err(error) = platform::deep_link::ensure_registered() {
        warn!("platform", "pod:// 协议注册跳过（{error}）");
    }

    let options = app::AppOptions::from_args(&args);
    info!(
        "main",
        "GUI 模式：demo={} perf={} minimized={} notify_test={} tray_diag={}",
        options.demo_mode,
        options.perf_demo,
        options.minimized,
        options.notify_test,
        options.tray_diag
    );
    match run_gui(options, primary, initial_route) {
        Ok(()) => {
            info!("main", "GUI 正常退出（退出码 0）");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            error!("main", "GUI 异常退出：{error}");
            eprintln!("pod-app-win: GUI 异常退出：{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// 取首实例守卫；互斥量失败时按 `06-平台集成参考` §3.2 降级（不 panic、不静默崩）。
///
/// 降级路径：先尝试按第二实例投递 argv（可能已有看不见的首实例）→ 成功则退出；
/// 投递也失败才以「无锁首实例」继续启动（日志警示可能出现双实例）。
fn acquire_primary() -> platform::Primary {
    match platform::SingleInstance::acquire_or_exit(platform::APP_ID) {
        Ok(primary) => {
            info!(
                "platform",
                "单实例：首实例已持锁（app_id={}；唤醒目录 {}）",
                primary.app_id(),
                primary.wakeup_dir().display()
            );
            primary
        }
        Err(error) => {
            warn!("platform", "单实例锁不可用（{error}），进入降级路径");
            match platform::SingleInstance::acquire_degraded(platform::APP_ID) {
                Ok(platform::DegradedRole::PrimaryWithoutLock(primary)) => {
                    warn!(
                        "platform",
                        "单实例降级：以「无锁首实例」启动（可能出现双实例，唤醒目录 {}）",
                        primary.wakeup_dir().display()
                    );
                    primary
                }
                Ok(platform::DegradedRole::Forwarded) => {
                    info!("platform", "已按第二实例投递 argv，当前进程退出");
                    std::process::exit(0);
                }
                Err(error) => {
                    // 连降级投递都无法初始化：宁可报错退出，也不允许多实例并发写本地库。
                    error!("platform", "单实例降级失败（退出）：{error}");
                    std::process::exit(1);
                }
            }
        }
    }
}

/// 启动 eframe（glow 后端）。
///
/// 窗口状态（§2.3/§4.1）：`ViewportBuilder` 只给「创建时的初值」——内容尺寸按点、位置按
/// 物理像素 ÷ 保存 scale 换算成点；**最大化/全屏在首帧定位之后再应用**（最大化会重置位置）。
fn run_gui(
    options: app::AppOptions,
    primary: platform::Primary,
    initial_route: Option<platform::deep_link::DeepLink>,
) -> eframe::Result {
    let state = platform::WindowState::load_default();
    let (inner_w_pt, inner_h_pt) = state.inner_size_points();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_inner_size([inner_w_pt, inner_h_pt])
        .with_min_inner_size([platform::MIN_WIDTH, platform::MIN_HEIGHT])
        // 恢复顺序：先定位、后最大化/全屏（`06-平台集成参考` §4.1）。
        .with_maximized(false)
        .with_fullscreen(false)
        // 自启动 `--minimized`：先不抢前台，首帧再最小化/隐藏到托盘（§3.5）。
        .with_active(!options.minimized);
    if let Some((x, y)) = state.position_points(1.0) {
        viewport = viewport.with_position([x, y]);
    }
    // 窗口/任务栏图标与托盘共用内嵌 `assets/tray.png`（§2.2/§2.4）；失败降级系统默认图标。
    match platform::app_icon() {
        Ok(icon) => {
            viewport = viewport.with_icon(egui::IconData {
                rgba: icon.rgba,
                width: icon.width,
                height: icon.height,
            });
        }
        Err(error) => {
            warn!("platform", "窗口图标解码失败（使用系统默认图标）：{error}");
        }
    }

    let native = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        WINDOW_TITLE,
        native,
        Box::new(move |cc| {
            Ok(Box::new(app::PodApp::new(
                cc,
                options,
                primary,
                initial_route,
            )))
        }),
    )
}
