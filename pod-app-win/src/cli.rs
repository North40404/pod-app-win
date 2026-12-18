//! 命令行帮助与版本输出（`main.rs` 只保留入口，帮助/版本文本集中在本模块）。
//!
//! 行为与拆分前一致：`-h/--help` 打印帮助并逐行抄进日志（无控制台时帮助仍可查）；
//! `-V/--version` 打印版本（含 `pod-core` 版本）并写一条日志。两者都在日志初始化之后、
//! `--core-smoke`/单实例/eframe 启动之前处理，命中即返回退出码。

use crate::info;

/// 命令行帮助。
pub(crate) const HELP: &str = "\
pod-app-win —— Pod 桌面端（P2-C 后台 worker + P2-F 平台接线：托盘/单实例/窗口状态/通知/深链）

用法：
  pod-app-win                    启动图形界面（登录门禁 → 主界面；默认真实服务器）
  pod-app-win pod://chat/c1      通过深链启动：进入单聊会话（未登录则登录后打开）
  pod-app-win --minimized        静默启动：最小化/隐藏到托盘（自启动用；需托盘可用）
  pod-app-win --demo             旧演示模式：进程内 5 个演示会话，不登录、不联网
  pod-app-win --perf-demo        性能演示：同一会话生成 10,000 条消息（隐含 --demo）
  pod-app-win --notify-test      诊断：弹一条测试通知（标题 Pod；来源应显示 Pod）后 4 秒有序退出
  pod-app-win --tray-diag        诊断：输出一行托盘/单实例/日志路径诊断后 4 秒有序退出
  pod-app-win --core-smoke [...] headless 联调（不启动窗口）：注册→登录→建 agent→
                                 app 批准独立 harness pending→harness 登录/attach→
                                 建 dm_agent→发消息→/stream 收消息→刷新→seed-only 找回→登出
        --server <URL>           服务端地址（默认 http://127.0.0.1:8800）
        --data-dir <目录>        临时数据目录（默认 %TEMP%/pod-core-smoke-<pid>，结束后清理）
        --password <密码>        注册密码（默认仅本地联调值；启动日志里已脱敏）
        --timeout-secs <秒>      等待服务端/SSE/消息的超时（默认 20）
        --keep-data              保留临时数据目录（调试）
  pod-app-win --help             打印本帮助并退出（同时抄一份到日志）
  pod-app-win --version          打印版本并退出（同时写日志）

深链（desktop/01 §6.4）：
  pod://chat/<conversationId>          打开单聊会话（<conversationId> 形如 c1，即 c{n}）
  pod://conversation/<conversationId>  同上（别名，方便外部注册）
  说明：启动时自动注册 HKCU\\Software\\Classes\\pod（reg.exe，无需管理员；已指向当前 exe 则跳过）。
        单实例——第二实例不另起窗口，而是把完整命令行经唤醒队列交给首实例后退出；首实例
        由 watcher 线程唤醒、还原/置前窗口并统一解析深链（desktop/01 §2.5）；非法深链参数
        忽略并记 [platform] 日志（§6.4）。

环境变量：
  POD_DATA_DIR=<目录>            覆盖本地数据目录（动态库 + 账号库）
  POD_STATE_DIR=<目录>           诊断/测试：覆盖 %APPDATA%/%LOCALAPPDATA% 的平台状态根目录
  POD_MINIMIZED=1                等价 --minimized（默认关闭）
  POD_DEMO=1                     等价 --demo（默认关闭）
  POD_PERF_DEMO=1                等价 --perf-demo（默认关闭）
  POD_SMOKE_SERVER / POD_SMOKE_DATA_DIR   --core-smoke 的服务端/数据目录默认值
  POD_SMOKE_EXIT_AFTER_MS=<毫秒>  诊断用：GUI 启动后到点走「有序退出」并退出进程

诊断（P2-G）：
  日志文件      %LOCALAPPDATA%\\Pod\\rust\\app.log；目录不可写时回退 %TEMP%\\Pod\\rust\\app.log
                （单文件 2 MiB 轮转 app.log.1；行格式 时间 [级别] 模块: 消息，时间为 UTC）
  POD_LOG_STDERR=1               日志同时写 stderr（开发/自动化冒烟用）
  POD_CONSOLE=1                  请求控制台输出：本 crate 遵守 #![forbid(unsafe_code)]，
                                 不做 Win32 AttachConsole；输出保留在日志，配合 POD_LOG_STDERR=1 看 stderr
  --notify-test                  toast 自检：标题 Pod、正文说明来源应为 Pod；4 秒后有序退出
                                 （来源显示 PowerShell = AUMID 注册失败，详见日志）
  --tray-diag                    托盘/单实例/日志路径诊断；4 秒后有序退出

说明：
  - 默认模式：服务器地址 → /info 校验 protocol=4 → 登录 / 注册 / 找回账号 → 主界面。
    账号系统 v2（协议 v4）：只有 accountId（13 字符 Crockford base32，随机生成、加好友用）
    + nickname（显示名）；**没有 username**。登录用设备密钥挑战签名（密码只在注册/找回时上送）；
    注册/找回成功会弹出「一次性找回码」窗口（只显示一次、必须确认、不落盘）。
    网络/同步/本地库操作全部在后台 worker 线程执行（UI 线程只发命令、收事件，
    不再同步等待）；登录/注册/找回按钮 loading（可取消，10s 超时），发送为乐观行 + 后台结算，
    失败可重试。SSE /stream 事件把 MessageAppended/MessageUpdated/ConversationsChanged/
    SessionStateChanged/Closed 映射到 UI。设备密钥经 Windows DPAPI 加密保存
    （%LOCALAPPDATA%\\Pod\\rust\\keys\\<accountId>.bin），重启可免密自动登录；
    settings.json v2 记录会话元数据（不含 token/私钥/username），设置页可「忘记本机密钥」
    或「清空本机数据」（登录后 设置 → 账号与设备；6 位数字二次确认、不可恢复）。
    本机已绑定账号时 core 会拒绝再次注册（不发网络）：需先登录并在设置页清空本机数据。
  - 平台（P2-F）：启动先取单实例锁；托盘「显示/隐藏主窗口」「退出 Pod」（左键单击切换、
    双击不吞窗口）；关窗默认隐藏到托盘（托盘不可用时关窗即退出）；窗口状态（物理像素位置 +
    scale_factor + 点尺寸 + 最大化/全屏，多显示器 clamp）存
    %APPDATA%\\Pod\\rust\\window.json（受限环境回退 %TEMP%\\Pod\\rust）；窗口不可见或非当前
    会话收到新消息时弹原生通知（AUMID=Pod.Desktop；点击进会话；失败降级页内提示/任务栏闪烁）。
  - 动态页仍为 1.0.0「本地动态」：只写本机 SQLite，不联网。";

/// `--version` 输出（含 `pod-core` 版本）。
pub(crate) fn version_line() -> String {
    format!(
        "pod-app-win {}（pod-core {}，egui 0.38）",
        crate::app::PRODUCT_VERSION,
        pod_core::VERSION
    )
}

/// `-h/--help`：命中则打印帮助、逐行抄进日志并返回退出码；否则 `None`。
pub(crate) fn handle_help(args: &[String]) -> Option<std::process::ExitCode> {
    if !args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        return None;
    }
    print!("{HELP}");
    // 无控制台时帮助仍要可查：逐行抄进日志（保持「时间 [级别] 模块: 消息」行格式）。
    for line in HELP.lines() {
        info!("help", "{line}");
    }
    Some(std::process::ExitCode::SUCCESS)
}

/// `-V/--version`：命中则打印版本并写日志后返回退出码；否则 `None`。
pub(crate) fn handle_version(args: &[String]) -> Option<std::process::ExitCode> {
    if !args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-V" | "--version"))
    {
        return None;
    }
    let version = version_line();
    println!("{version}");
    info!("main", "--version：{version}");
    Some(std::process::ExitCode::SUCCESS)
}
