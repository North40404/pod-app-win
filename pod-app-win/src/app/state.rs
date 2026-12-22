//! 应用状态层：启动选项、登录/找回表单、找回码/清空数据弹窗状态、浮层栈、
//! 通知 host 投影（H2 NotificationGate flags/activeId/CoreMeta 投影）与平台纯函数件（不依赖 eframe 帧，便于单测）。
//!
//! 本模块只放「状态 + 纯函数」；动作与绘制分别在 [`super::actions`] / [`super::shell`]。

use std::collections::HashMap;

use crate::demo::ConversationId;
use crate::ui::dialog;
use crate::ui_prefs::CloseBehavior;
use pod_core::runtime::{NotificationConversation, NotificationHost};

/// 窗口标题（`desktop/01` §2.2：固定 `Pod`，聊天页在顶栏附当前会话名）。
pub const APP_TITLE: &str = "Pod";

/// 默认服务器地址（本地联调走 `pod-server.exe` 默认监听）。
pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:8800";

/// 桌面端默认设备名（**仅展示兜底**：本地 `UiSettings.device_name == None` 时显示）。
///
/// 设备名权威在服务端；注册/登录/找回/入网不再上送设备名，改名为唯一修改渠道。
pub const DEFAULT_DEVICE_NAME: &str = "Pod桌面端";

/// 设备名最大长度（Unicode 码点；与服务端 `validHumanText` 的 1–32 码点/禁控制字符一致，
/// 仅用于当前设备「重命名」的本地前置校验）。
pub const DEVICE_NAME_MAX_CHARS: usize = 32;

/// 设备名展示值：本地缓存有值（含空串）原样显示；`None`（无缓存）才回退平台默认名。
#[must_use]
pub fn device_name_display(cache: Option<&str>) -> &str {
    cache.unwrap_or(DEFAULT_DEVICE_NAME)
}

/// 登录成功同步的纯决策：仅当 `pending`（登录成功后的一次性标志）且快照里有 `current`
/// 设备时，返回应写入显示缓存的服务端权威设备名。
///
/// 普通/手动 trust 刷新（`pending == false`）恒返回 `None` → 不覆盖本地值（用户手改的空串
/// 只在下次登录成功后的首次同步才会被服务端名字覆盖）；没有 current 设备也返回 `None`
/// （保留旧缓存，等后续快照）。
#[must_use]
pub fn device_name_sync_from_trust(
    pending: bool,
    devices: &[pod_core::net::DeviceInfo],
) -> Option<String> {
    if !pending {
        return None;
    }
    devices
        .iter()
        .find(|device| device.current)
        .map(|device| device.name.clone())
}

/// 当前设备重命名弹窗状态（`None` = 关闭；仅当前设备可重命名）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRenameDialog {
    /// 要重命名的设备 id（仅当前设备；提交前再次核对仍为 current 且未吊销）。
    pub device_id: String,
    /// 打开弹窗时的服务端名字（展示/对比用）。
    pub original_name: String,
    /// 输入框内容（预填当前名字）。
    pub name: String,
    /// 保存命令在途（按钮置灰，避免重复提交）。
    pub submitting: bool,
    /// 本地校验或服务端映射错误（保留弹窗与输入，便于重试）。
    pub error: Option<String>,
}

impl DeviceRenameDialog {
    /// 以当前设备名打开弹窗（预填服务端返回的当前名字）。
    #[must_use]
    pub fn for_current(device_id: &str, current_name: &str) -> Self {
        Self {
            device_id: device_id.to_owned(),
            original_name: current_name.to_owned(),
            name: current_name.to_owned(),
            submitting: false,
            error: None,
        }
    }
}

/// 当前设备重命名输入校验（**唯一**的本地设备名校验路径；其余入口不再校验/上送设备名）。
///
/// 规则与服务端一致：`trim` 后 1–32 个 Unicode 码点、非空、禁控制字符；允许重名。
/// 返回 trim 后要提交的名字；失败返回可直接展示的中文文案。
pub fn validate_device_name_input(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count == 0 {
        return Err("设备名不能为空".to_owned());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("设备名不能包含换行或控制字符".to_owned());
    }
    if count > DEVICE_NAME_MAX_CHARS {
        return Err(format!(
            "设备名最多 {DEVICE_NAME_MAX_CHARS} 个字符（当前 {count} 个）"
        ));
    }
    Ok(trimmed.to_owned())
}

/// 认证表单（登录/注册/找回）的**唯一**本地前置校验入口：只拦空值，格式/凭证/限流/长度
/// 均由 core/服务端权威判定（不复制认证规则，也不再校验/上送设备名）。
///
/// 返回第一条错误文案（保持既有「只显示第一条」语义）；`mode` 决定校验哪组字段。
pub fn validate_auth_form(form: &LoginForm, mode: LoginMode) -> Result<(), String> {
    if form.server.trim().is_empty() {
        return Err("服务器地址不能为空".to_owned());
    }
    match mode {
        LoginMode::Login => {
            if form.account_id.trim().is_empty() {
                return Err("账号 ID 不能为空".to_owned());
            }
            if form.password.is_empty() {
                return Err("登录密码不能为空".to_owned());
            }
        }
        LoginMode::Register => {
            if form.password.is_empty() {
                return Err("注册密码不能为空".to_owned());
            }
        }
        LoginMode::Recover => {
            if form.recover.recovery_seed.trim().is_empty() {
                return Err("恢复种子不能为空（26 位，可带 - 或空格）".to_owned());
            }
            if form.recover.new_password.is_empty() {
                return Err("新密码不能为空".to_owned());
            }
        }
    }
    Ok(())
}

/// 一次性提示（状态条）停留时长，秒；对应 `desktop/02` §8.2 的「6s 自动消失」的简化值。
pub(super) const NOTICE_SECONDS: f64 = 4.0;

/// 隐藏/最小化态的心跳间隔（毫秒）：托盘 handler 与单实例 watcher 都会主动 `request_repaint`，
/// 心跳只作「事件丢失/平台 handler 不可用」的保险（`06-平台集成参考` §2.6：降到 1s）。
pub(super) const PLATFORM_HEARTBEAT_MILLIS: u64 = 1_000;

/// GUI 冒烟自动退出的环境变量（诊断用，等价 `--help` 之外的隐藏开关；值 = 毫秒）。
pub(super) const SMOKE_EXIT_ENV: &str = "POD_SMOKE_EXIT_AFTER_MS";

/// `--notify-test` 自动退出时长（秒）：弹出测试通知后走有序退出（P2-G 诊断开关）。
pub(super) const NOTIFY_TEST_SECONDS: f64 = 4.0;

/// `--tray-diag` 自动退出时长（秒）：写一行托盘/单实例/日志路径诊断后有序退出。
pub(super) const TRAY_DIAG_SECONDS: f64 = 4.0;

/// 静默启动环境变量（等价 `--minimized`；自启动用）。
pub(super) const MINIMIZED_ENV: &str = "POD_MINIMIZED";

/// 本地数据目录覆盖（诊断/测试用；空值忽略）。宿主职责：core 不猜平台路径（core/01 §10）。
pub const DATA_DIR_ENV: &str = "POD_DATA_DIR";

/// 性能演示开关环境变量（等价命令行 `--perf-demo`；`desktop/02` §6.2 合成会话压测）。
pub const PERF_DEMO_ENV: &str = "POD_PERF_DEMO";

/// 旧演示模式环境变量（等价 `--demo`；P2-B 起默认走真实服务器）。
pub const DEMO_ENV: &str = "POD_DEMO";

/// 本地内核占位账号（登录前打开本地动态库用；登录成功后由 `Core` 换成服务端身份）。
///
/// 账号 v2（S4 §2.1）：必须是 13 字符 Crockford base32（去掉 `i l o u`）；
/// 这里用固定占位值，真实 accountId 由服务端下发。
pub const LOCAL_ACCOUNT_ID: &str = "acc0000000000";
/// 本地内核占位设备 id。
pub const LOCAL_DEVICE_ID: &str = "d1";
/// 桌面产品版本（对应用户向发布候选 v1.0.0；Cargo 包版本保留内部 0.1.0）。
pub const PRODUCT_VERSION: &str = "1.0.0";

/// 单次 HTTP 请求超时（秒；core 的 `HttpSettings.request_timeout`）。
///
/// P2-C 后 UI 线程不再等待网络；该值只约束单次请求，worker 另有 10s 总操作上限。
pub const HTTP_TIMEOUT_SECONDS: u64 = 8;

/// 结构兜底轮询间隔（秒）：SSE 在线时事件驱动，轮询只兜底 `state` 帧丢失/断线重连。
pub const REFRESH_INTERVAL_SECONDS: f64 = 15.0;

/// 联系人页自动刷新最小间隔（秒）：首次进页面/登录后自动拉一次 `GET /agents`，
/// 避免每帧重复请求（手动「刷新」按钮不受此限制）。
pub const AGENTS_AUTO_REFRESH_SECONDS: f64 = 3.0;

/// 打开目录失败时的兜底提示（无资源管理器/受限环境）。
pub(super) const OPEN_DIR_FAILED: &str = "无法打开目录（可用设置页路径手动打开）";

/// 启动选项（P2-B：真实登录为默认；`--demo`/`--perf-demo` 保留旧演示模式）。
///
/// `notify_test`/`tray_diag` 是 P2-G 诊断开关：启动后做一次自检并 4 秒有序退出
/// （用户普通双击无控制台时，靠日志与 toast 现象定位托盘/通知问题）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppOptions {
    /// 旧演示模式：进程内 5 个演示会话，不登录、不联网（`--demo`）。
    pub demo_mode: bool,
    /// 性能演示：同一会话 10,000 条演示消息 + 顶部加载更早一页（隐含 `demo_mode`）。
    pub perf_demo: bool,
    /// 静默启动：首帧最小化、次帧隐藏到托盘（自启动用；`--minimized`，`06-平台集成参考` §3.5）。
    pub minimized: bool,
    /// 通知自检（`--notify-test`）：弹一条「标题 Pod」的测试通知后 4 秒有序退出。
    pub notify_test: bool,
    /// 托盘诊断（`--tray-diag`）：输出一行托盘/单实例/日志路径诊断后 4 秒有序退出。
    pub tray_diag: bool,
}

impl AppOptions {
    /// 从命令行参数与环境变量解析：`--demo` / `--perf-demo` / `--minimized` / `--notify-test` /
    /// `--tray-diag`，或 `POD_DEMO=1` / `POD_PERF_DEMO=1` / `POD_MINIMIZED=1`。
    ///
    /// `--perf-demo` 隐含演示模式（旧行为保留）；默认（无参数）为**真实服务器模式**。
    #[must_use]
    pub fn from_args<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut demo_flag = false;
        let mut perf_flag = false;
        let mut minimized_flag = false;
        let mut notify_test = false;
        let mut tray_diag = false;
        for arg in args {
            match arg.as_ref() {
                "--demo" => demo_flag = true,
                "--perf-demo" => perf_flag = true,
                "--minimized" | "--tray" => minimized_flag = true,
                "--notify-test" => notify_test = true,
                "--tray-diag" => tray_diag = true,
                _ => {}
            }
        }
        let env_flag = |name: &str| {
            std::env::var(name).is_ok_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
        };
        let demo_flag = demo_flag || env_flag(DEMO_ENV);
        let perf_flag = perf_flag || env_flag(PERF_DEMO_ENV);
        let minimized_flag = minimized_flag || env_flag(MINIMIZED_ENV);
        Self {
            demo_mode: demo_flag || perf_flag,
            perf_demo: perf_flag,
            minimized: minimized_flag,
            notify_test,
            tray_diag,
        }
    }
}

/// 登录页模式（账号 v2：登录 / 注册 / 找回）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoginMode {
    /// 设备密钥挑战登录（已有本机设备密钥）。
    #[default]
    Login,
    /// 注册新账号（昵称 + 密码 + 可选邀请码 + 服务器；无 username；设备名不上送，由服务端按平台分配）。
    Register,
    /// 找回账号（恢复种子 + 新密码；无账号 ID/设备名上送，由服务端按恢复公钥解析）。
    Recover,
}

/// 找回表单（登录页「找回账号」；提交后交给 worker → `Core::recover`）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoverForm {
    /// 恢复种子（用户输入的 26 字符；分隔符/大小写由 core 归一化）。
    pub recovery_seed: String,
    /// 新密码。
    pub new_password: String,
}

/// 登录/服务器配置表单（P2-C：提交后交给 worker，UI 只保留表单态与错误）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginForm {
    /// 服务器地址（默认 [`DEFAULT_SERVER_URL`]）。
    pub server: String,
    /// 账号 ID（登录时校验；注册/找回不使用）。
    pub account_id: String,
    /// 密码（注册 / 找回 / 手动登录时上送；不落盘）。
    pub password: String,
    /// 昵称（注册可选，留空 = 服务端默认 `Pod 用户`）。
    pub nickname: String,
    /// 邀请码（注册可选；服务器要求邀请码时填写，不落盘）。
    pub invite_code: String,
    /// 当前登录页模式（登录 / 注册 / 找回）。
    pub mode: LoginMode,
    /// 找回表单（`mode == Recover` 时使用）。
    pub recover: RecoverForm,
}

impl Default for LoginForm {
    fn default() -> Self {
        Self {
            server: DEFAULT_SERVER_URL.to_owned(),
            account_id: String::new(),
            password: String::new(),
            nickname: String::new(),
            invite_code: String::new(),
            mode: LoginMode::Login,
            recover: RecoverForm::default(),
        }
    }
}

impl LoginForm {
    /// 认证成功后的敏感字段清理：回登录模式，清密码 / 找回码 / 邀请码。
    pub fn clear_sensitive_fields_after_authentication(&mut self) {
        self.mode = LoginMode::Login;
        self.password.clear();
        self.invite_code.clear();
        self.recover = RecoverForm::default();
    }
}

/// 一次性找回码模态（S4 §3.4；注册/找回成功后弹出，必须确认）。
///
/// **机密、一次性**：`recovery_code` 只在内存里存在到用户点「我已保存」；不落盘、不写日志、
/// 不进 `Debug`（本结构刻意不 `derive(Debug)`）。accountId 也一并展示（可复制，供加好友）。
///
/// 关闭前还有一道**本地 6 位随机数字确认**（[`dialog::NumericConfirm`]，task-105）：恢复码
/// 输错/不输入时确认按钮不可用，防误触/强制用户确认已保存（与「清空本机数据」同一范式）。
pub struct RecoveryCodeModal {
    /// 一次性找回码（`XXXXX-XXXXX-XXXXX-XXXXX` 原始字符串；仅内存）。
    pub recovery_code: String,
    /// 账号 id（13 字符，可复制）。
    pub account_id: String,
    /// 来源（注册/找回；文案用）。
    pub source: RecoveryCodeSource,
    /// 是否点过「复制找回码」（只影响按钮文案，不落盘）。
    pub copied: bool,
    /// 本地 6 位数字确认（输入与展示码严格匹配后才允许「我已保存」）。
    pub confirm: dialog::NumericConfirm,
}

impl RecoveryCodeModal {
    /// 本地数字确认是否已通过（`true` 才允许点「我已保存」）。
    #[must_use]
    pub fn can_confirm(&self) -> bool {
        self.confirm.matches()
    }
}

/// 一次性找回码的来源（决定模态标题/正文）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryCodeSource {
    /// 注册成功。
    Register,
    /// 找回成功（展示的是**新**找回码，旧码已作废）。
    Recover,
}

/// 清空本机数据确认（6 位随机数字二次确认；不可恢复）。
///
/// `confirm` 是随机 6 位数字（内存展示），用户必须原样输入才执行删除；
/// 生成/匹配纯函数在 [`crate::ui::dialog`]（`NumericConfirm` / `code_matches`）。
pub struct ClearLocalDataDialog {
    /// 本地 6 位数字确认（展示码 + 用户输入）。
    pub confirm: dialog::NumericConfirm,
    /// 输入错误提示。
    pub error: Option<String>,
}

/// 附件清理范围（契约 `attachment-cleanup-contract-v0` §2/§3 的严格 token）。
/// 客户端只透传 token；不做任何日期/资格/字节分桶计算。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AttachmentCleanupScope {
    /// 7 天外：`older_than_7d`。
    #[default]
    OlderThan7d,
    /// 7 天内：`within_7d`。
    Within7d,
    /// 全部：`all`。
    All,
}

impl AttachmentCleanupScope {
    /// 下拉选项固定顺序（与 server buckets 顺序一致）。
    pub const ALL: [Self; 3] = [Self::OlderThan7d, Self::Within7d, Self::All];

    /// 下发给 core / server 的严格 token。
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::OlderThan7d => "older_than_7d",
            Self::Within7d => "within_7d",
            Self::All => "all",
        }
    }

    /// 用户可见文案（UI 不做日期计算，仅按 server bucket 的 scope 展示）。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::OlderThan7d => "7 天外",
            Self::Within7d => "7 天内",
            Self::All => "全部",
        }
    }
}

/// 当前 scope 的 server 权威 bucket 数值（只读 preview；缺失按 0，绝不本地推算）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttachmentCleanupBucketAmount {
    /// server 给出的可清理文件数。
    pub file_count: u64,
    /// server 给出的可清理字节数。
    pub bytes: u64,
}

#[must_use]
pub fn attachment_cleanup_bucket_amount(
    preview: &pod_core::net::AttachmentCleanupPreview,
    scope: AttachmentCleanupScope,
) -> AttachmentCleanupBucketAmount {
    preview
        .buckets
        .iter()
        .find(|bucket| bucket.scope == scope.token())
        .map_or_else(AttachmentCleanupBucketAmount::default, |bucket| {
            AttachmentCleanupBucketAmount {
                file_count: bucket.file_count,
                bytes: bucket.bytes,
            }
        })
}

/// 附件清理弹窗阶段（纯内存；无持久缓存；关闭即丢）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachmentCleanupPhase {
    /// 已发 preview 命令，等待 worker 回包。
    LoadingPreview,
    /// preview 失败：弹窗内显示错误 + 重试/取消。
    PreviewError(String),
    /// preview 就绪：下拉选 scope + 数量/字节 + 「清理…」。
    Selecting,
    /// 点「清理…」后的普通二次确认。
    Confirming,
    /// 已确认，cleanup 命令在途（loading，防双击）。
    Submitting,
    /// cleanup 失败：弹窗内显示错误 + 重试/取消。
    SubmitError(String),
}

/// 「清理服务器附件」弹窗状态（一次打开一份；不落盘、不缓存 preview）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentCleanupDialog {
    /// server preview（仅内存；成功/取消/关闭后丢弃）。
    pub preview: Option<pod_core::net::AttachmentCleanupPreview>,
    /// 当前选中的范围（默认 older_than_7d）；仅影响展示的 bucket。
    pub scope: AttachmentCleanupScope,
    /// 当前弹窗阶段。
    pub phase: AttachmentCleanupPhase,
    /// 发起 preview 的 worker command request id（过期回包忽略）。
    pub preview_request: Option<u64>,
    /// 发起 cleanup 的 worker command request id（过期回包忽略）。
    pub submit_request: Option<u64>,
}

impl AttachmentCleanupDialog {
    /// 新弹窗：已发 preview 请求（`request_id` 由 `command_with_id` 返回）。
    #[must_use]
    pub fn loading_preview(request_id: Option<u64>) -> Self {
        Self {
            preview: None,
            scope: AttachmentCleanupScope::default(),
            phase: AttachmentCleanupPhase::LoadingPreview,
            preview_request: request_id,
            submit_request: None,
        }
    }

    /// preview 加载失败（入队失败/worker 错误）：弹窗内错误 + 重试。
    #[must_use]
    pub fn preview_error(message: impl Into<String>) -> Self {
        Self {
            preview: None,
            scope: AttachmentCleanupScope::default(),
            phase: AttachmentCleanupPhase::PreviewError(message.into()),
            preview_request: None,
            submit_request: None,
        }
    }

    /// preview 成功 → 默认 `7 天外`、进入 Selecting（不自动清理）。
    #[must_use]
    pub fn from_preview(preview: pod_core::net::AttachmentCleanupPreview) -> Self {
        Self {
            preview: Some(preview),
            scope: AttachmentCleanupScope::default(),
            phase: AttachmentCleanupPhase::Selecting,
            preview_request: None,
            submit_request: None,
        }
    }

    /// 当前 scope 的 server bucket 数量/字节（只读 server preview）。
    #[must_use]
    pub fn selected_bucket(&self) -> AttachmentCleanupBucketAmount {
        self.preview
            .as_ref()
            .map_or_else(Default::default, |preview| {
                attachment_cleanup_bucket_amount(preview, self.scope)
            })
    }
}

/// 设置「服务器附件」用量行（`已用 X / 配额 Y`；`quota_bytes<=0` 视为未读到 → 占位）。
/// 字节口径完全复用现有 [`crate::attachment_send::format_bytes`]；usage 含 pending，
/// 不能与 preview 的 attached buckets 求和比较。
#[must_use]
pub fn attachment_cleanup_usage_line(usage: &pod_core::net::AttachmentUsage) -> String {
    let used = u64::try_from(usage.used_bytes.max(0)).unwrap_or(0);
    if usage.quota_bytes > 0 {
        let quota = u64::try_from(usage.quota_bytes).unwrap_or(0);
        format!(
            "已用 {} / 配额 {}",
            crate::attachment_send::format_bytes(used),
            crate::attachment_send::format_bytes(quota)
        )
    } else {
        format!(
            "已用 {} / 配额 —（读取中或暂不可用）",
            crate::attachment_send::format_bytes(used)
        )
    }
}

/// 启动自动登录的 UI 状态（登录页显示「正在自动登录…」；事件到达即结束）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoLoginStatus {
    /// 账号显示名（昵称优先；无昵称用 accountId 脱敏）。
    pub label: String,
    /// 服务端地址（展示用）。
    pub server: String,
}

/// 新设备入网「等待老设备批准」UI 状态（M2；`None` = 未在等待）。
///
/// 由 worker `EnrollmentPending` 事件建立；UI 在登录页用等待面板**替换**登录表单：
/// 醒目展示完整 16 位指纹（等宽/大号，不截断）、设备名、账号与指引文案，并自动轮询。
/// 终态/取消/失败由 `EnrollmentEnded` 清除；成功由 `Authenticated` 清除并进主界面。
///
/// 不含 `requestToken`（只在 core 内存）；不落盘、不写日志（`Debug` 仅有展示字段）。
#[derive(Clone, Debug, PartialEq)]
pub struct EnrollmentWait {
    /// 服务端请求 id（`dr{n}`；仅用于轮询/取消，不展示给用户）。
    pub request_id: String,
    /// 服务端预分配的设备 id（`d{n}`；小字展示）。
    pub device_id: String,
    /// 设备名（展示）。
    pub device_name: String,
    /// 完整 16 位十六进制设备指纹（原样、不截断展示）。
    pub fingerprint: String,
    /// 发起入网的账号 id（展示用）。
    pub account_id: String,
    /// 请求过期时间（服务端毫秒；0 = 未知）。
    pub expires_at: i64,
    /// 首次进入等待态的帧时间（秒；`EnrollmentPending` 重发时保留，用于显示已等待时长）。
    pub started_at: f64,
}

impl EnrollmentWait {
    /// 由 worker 等待快照构造；`now` 为当前帧时间（秒）。
    ///
    /// `previous` 是当前已有等待态：同一 `request_id` 的刷新保留原 `started_at`
    /// （服务器回填设备名/过期时间时 worker 会重发 `EnrollmentPending`）。
    #[must_use]
    pub fn from_pending(
        pending: &crate::worker::EnrollmentPending,
        now: f64,
        previous: Option<&Self>,
    ) -> Self {
        let started_at = previous
            .filter(|wait| wait.request_id == pending.request_id)
            .map_or(now, |wait| wait.started_at);
        Self {
            request_id: pending.request_id.clone(),
            device_id: pending.device_id.clone(),
            device_name: pending.device_name.clone(),
            fingerprint: pending.fingerprint.clone(),
            account_id: pending.account_id.clone(),
            expires_at: pending.expires_at,
            started_at,
        }
    }

    /// 已等待秒数（`started_at` 帧时间 → `now`；负值/异常按 0）。
    #[must_use]
    pub fn elapsed_seconds(&self, now: f64) -> u32 {
        let elapsed = (now - self.started_at).max(0.0);
        if elapsed >= f64::from(u32::MAX) {
            u32::MAX
        } else {
            elapsed.floor() as u32
        }
    }

    /// 距过期剩余秒数（`None` = 服务端未给有效期；已过期回 `Some(0)`）。
    #[must_use]
    pub fn remaining_seconds(&self, now_ms: i64) -> Option<i64> {
        (self.expires_at > 0).then(|| ((self.expires_at - now_ms) / 1000).max(0))
    }

    /// 等待状态行（纯函数便于单测）：等待中 + 自动轮询节奏 + 已等待时长 + 有效期剩余。
    #[must_use]
    pub fn status_line(&self, now: f64, now_ms: i64) -> String {
        let mut line = format!(
            "● 正在等待老设备批准…（每 {} 秒自动查询一次；已等待 {} 秒）",
            crate::worker::ENROLLMENT_POLL_INTERVAL.as_secs(),
            self.elapsed_seconds(now)
        );
        if let Some(remaining) = self.remaining_seconds(now_ms) {
            if remaining > 0 {
                line.push_str(&format!(
                    " · 请求有效期剩余约 {} 分 {} 秒",
                    remaining / 60,
                    remaining % 60
                ));
            } else {
                line.push_str(" · 请求已到有效期，等待服务端确认结果…");
            }
        }
        line
    }
}

/// 找回码分组展示（S4 §3.5：每 5 位一组 `XXXXX-XXXXX-XXXXX-XXXXX`；仅展示，不落盘）。
#[must_use]
pub fn format_recovery_code(code: &str) -> String {
    let cleaned: String = code
        .chars()
        .filter(|character| *character != '-' && !character.is_whitespace())
        .map(|character| character.to_ascii_uppercase())
        .collect();
    if cleaned.chars().count() == 26 {
        return [
            &cleaned[0..5],
            &cleaned[5..10],
            &cleaned[10..15],
            &cleaned[15..20],
            &cleaned[20..26],
        ]
        .join("-");
    }
    let mut groups = Vec::new();
    let mut current = String::new();
    for character in code.chars() {
        if character == '-' || character.is_whitespace() {
            continue;
        }
        current.push(character.to_ascii_uppercase());
        if current.chars().count() == 5 {
            groups.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups.join("-")
}

/// 会话视图之外的宿主元数据（协议 id/高水位；不放进 UI 视图模型）。
#[derive(Clone, Debug)]
pub struct CoreMeta {
    /// 协议 v4 会话 id（`c{n}` / `g{n}`）。
    pub protocol_id: String,
    /// 本地/服务端高水位 `seq`（已读上报用）。
    pub last_seq: i64,
    /// 数据库原始标题（空串保留；H2 通知 gate raw_title，不用 view 的空标题回退）。
    pub raw_title: String,
    /// 会话静音标记（H2 通知 gate：muted 抑制新消息通知）。
    pub muted: bool,
    /// 是否群聊（H2 通知 gate 群前缀；ConversationKind::Group）。
    pub is_group: bool,
}

/// 动态内联编辑态（同一时刻只编辑一条）。
#[derive(Clone, Debug)]
pub struct MomentEdit {
    /// 被编辑动态 `mo{n}`。
    pub moment_id: String,
    /// 编辑中的正文草稿。
    pub text: String,
}

/// 事件应用后收集的待办动作（避免在事件循环里直接重入命令）。
#[derive(Default)]
pub(super) struct PumpFlags {
    /// 需要重查本地动态列表（动态事件）。
    pub(super) moments_refresh: bool,
    /// 需要上报已读（选中会话收到对端消息）。
    pub(super) mark_read: bool,
}

// ======================================================================
// P2-F 平台接线的纯函数件（不依赖 eframe，便于单测）
// ======================================================================
//
// 注：多显示器 clamp / 位置换算 / 物理像素↔点换算在 `platform::window_state`
//（`WindowState` v2 + `clamp_position_to_monitors`），那里有自己的表驱动单测。

/// H2：组装 NotificationGate 的 host flags；通知开关 / 首次同步 ready / 可见性由 core gate 统一判定。
/// （demo/quitting/tray 等非核心 host 前置仍在调用前拦截；不把 notifications_ready 变化当 reset。）
#[must_use]
pub(super) fn notification_host(
    authenticated: bool,
    notifications_enabled: bool,
    notifications_ready: bool,
    app_visible: bool,
    active_conversation_id: Option<String>,
) -> NotificationHost {
    NotificationHost {
        authenticated,
        notifications_enabled,
        system_enabled: notifications_ready,
        app_visible,
        active_conversation_id,
    }
}

/// A2 硬约束：active conversation id 仅在 **Shell + 会话 Tab** 时传当前选中的协议 id；
/// Settings/联系人/动态/网盘等 Tab 一律 None（即使 selected 仍保留旧值，也不得抑制通知）。
/// Pod系统选中统一成 core 哨兵 `pod_system`（route id `pod-system` 仍只用于 toast 点击）。
#[must_use]
pub(super) fn notification_active_conversation_id(
    screen: crate::route::Screen,
    nav: crate::route::NavSection,
    selected: Option<ConversationId>,
    core_meta: &HashMap<ConversationId, CoreMeta>,
) -> Option<String> {
    if screen != crate::route::Screen::Shell || nav != crate::route::NavSection::Conversations {
        return None;
    }
    let selected = selected?;
    if selected == crate::pod_system::POD_SYSTEM_VIEW_ID {
        return Some(pod_core::runtime::POD_SYSTEM_CONVERSATION_ID.to_owned());
    }
    core_meta
        .get(&selected)
        .map(|meta| meta.protocol_id.clone())
}

/// H2：由 CoreMeta（raw_title/muted/is_group）+ 视图 unread 构造 NotificationConversation；
/// core meta 缺失时按设计用 Default（不拿 view.title 的 conversationId 回退当标题）。
#[must_use]
pub(super) fn notification_conversation_for(
    meta: Option<&CoreMeta>,
    unread: u32,
) -> NotificationConversation {
    match meta {
        Some(meta) => NotificationConversation {
            is_group: meta.is_group,
            title: meta.raw_title.clone(),
            unread_count: i64::from(unread),
            muted: meta.muted,
        },
        None => NotificationConversation::default(),
    }
}

/// H2：core NotificationContent.conversation_id → Windows toast 点击路由。
/// Pod系统统一 `pod_system`；Windows 内部 route id `pod-system` 只在展示/点击映射保留。
#[must_use]
pub(super) fn notification_toast_route(conversation_id: &str) -> &str {
    if conversation_id == pod_core::runtime::POD_SYSTEM_CONVERSATION_ID {
        crate::pod_system::POD_SYSTEM_ROUTE_ID
    } else {
        conversation_id
    }
}

/// H2：host 单调毫秒（来自 egui `frame_time` 秒）。负值/非有限值按 0。
#[must_use]
pub(super) fn notification_now_ms(frame_time: f64) -> u64 {
    if frame_time.is_finite() && frame_time > 0.0 {
        (frame_time * 1000.0).floor() as u64
    } else {
        0
    }
}

/// 关窗动作（`desktop/01` §2.8；由设置项 [`CloseBehavior`] + 托盘能力共同决定）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    /// 隐藏到托盘（保留 SSE；托盘「退出 Pod」才真正退出）。
    HideToTray,
    /// 关窗即退出。
    Quit,
}

/// 关窗分支（纯函数，便于单测）：无托盘能力 → 一律退出；否则按设置项。
#[must_use]
pub fn close_action(tray_available: bool, behavior: CloseBehavior) -> CloseAction {
    match (tray_available, behavior) {
        (false, _) => CloseAction::Quit,
        (true, CloseBehavior::Quit) => CloseAction::Quit,
        (true, CloseBehavior::HideToTray) => CloseAction::HideToTray,
    }
}

/// 浮层种类（Esc 关闭策略与绘制顺序共用；账号 v2 起含一次性找回码/清空数据）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayLayer {
    /// 全局「新设备请求」弹窗（M4 §4.2；不依赖当前页面；Esc = 稍后处理/关闭）。
    DeviceRequestPopup,
    /// 全屏图片查看器。
    Viewer,
    /// 文本附件预览阅读器（`.txt/.md/.markdown`）。
    Reader,
    /// 「＋ 新建 Agent」弹窗。
    AgentCreate,
    /// 「编辑 Agent」弹窗。
    AgentEdit,
    /// 「清空本机数据」6 位数字确认。
    ClearLocalData,
    /// 「清空聊天记录 / 清空所有聊天记录」普通二次确认。
    ClearChat,
    /// 当前设备「重命名」弹窗（仅当前设备；Esc/遮罩 = 取消）。
    DeviceRename,
    /// 一次性找回码模态（**必须确认**，Esc/遮罩无效）。
    RecoveryCode,
}

/// 浮层层级（先处理栈顶：新设备请求 → 查看器 → Agent 弹窗 → 重命名 → 清空数据 → 找回码）。
///
/// 一次性找回码放最后：它覆盖主界面且阻塞其它输入，只允许「我已保存」按钮关闭。
pub const OVERLAY_STACK: [OverlayLayer; 9] = [
    OverlayLayer::DeviceRequestPopup,
    OverlayLayer::Viewer,
    OverlayLayer::Reader,
    OverlayLayer::AgentCreate,
    OverlayLayer::AgentEdit,
    OverlayLayer::DeviceRename,
    OverlayLayer::ClearLocalData,
    OverlayLayer::ClearChat,
    OverlayLayer::RecoveryCode,
];

/// 「清空聊天记录」普通二次确认的作用域。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClearChatConfirm {
    /// 当前会话（仅本机该会话消息/预览；不动游标、服务端）。
    Conversation {
        /// 视图 id。
        view_id: ConversationId,
        /// 协议会话 id。
        protocol_id: String,
    },
    /// 所有普通会话（仅本机消息/预览/未读；同时上报全部已读）。
    All,
}

/// Esc/关闭按钮是否能关闭该浮层（S4 §3.4：一次性找回码**不能**，必须点「我已保存」）。
#[must_use]
pub const fn overlay_escape_closes(layer: OverlayLayer) -> bool {
    !matches!(layer, OverlayLayer::RecoveryCode)
}

/// 键盘发送（`UiAction::SendMessage`）的纯前置条件（与 1.0.0-rc3 一致）：
/// 草稿去空白后非空、没有在途发送。
///
/// 输入框焦点 / IME 组合态 / 弹窗遮挡由动作层上下文保证；演示模式、鉴权、幂等键等分支
/// 仍由 [`PodApp::send_draft`] 处理（键盘与点击「发送」共用同一个出口）。
#[cfg(test)]
#[must_use]
pub(super) fn can_send_draft(draft: &str, send_in_flight: u32) -> bool {
    !draft.trim().is_empty() && send_in_flight == 0
}

/// 读取诊断用自动退出阈值（毫秒 → 秒）；非法/非正值忽略。
pub(super) fn smoke_exit_after_env() -> Option<f64> {
    std::env::var(SMOKE_EXIT_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(|millis| millis as f64 / 1000.0)
}
