//! 设置页（最小可用五类 + 窗口/退出；`desktop/01` §3.2 五类分类 + `desktop/10` §7 设置项清单；
//! 账号 v2 · task-102）。
//!
//! 1.0.0 UI-A 交付范围（P2 必做的三类 + 文件与缓存 + 关于的最小可用）：
//! - **账号与设备**（账号 v2 / S4 §2.3/§3.4）：**本人唯一展示完整 accountId 的地方**（+ 复制，
//!   加好友用；不是登录凭证）、昵称、设备名 / 设备 ID（复制）/ 登出（`desktop/01` §2.7/§6.3）；
//!   **本页刻意不显示找回码**（只在注册/找回成功时一次性模态展示，不落盘）；
//!   **1.0.0 收尾（task-91）**：设备密钥经 Windows DPAPI 加密保存
//!   （`%LOCALAPPDATA%\Pod\rust\keys\<accountId>.bin`，13 字符 accountId 原样命名）、
//!   自动登录记录（settings.json v2 `session`）状态、危险操作「忘记本机密钥」
//!   （二次确认 → 删除 DPAPI 文件 + 清会话记录）；
//!   **1.0.0-rc2**：`settings.json` v3 `auto_login` 开关（关闭后启动到登录页，设备密钥保留）；
//!   **账号 v2（task-102）**：危险操作「清空本机数据」——6 位随机数字二次确认 → 停 worker →
//!   [`crate::platform::wipe`] 删除 dataDir + DPAPI 密钥 → 清 settings `session` → 回登录页
//!   （不可恢复；本机数据删除逻辑集中在平台/存储层，本页只收集动作 + 展示 [`clear_local_data_modal`]）；
//! - **外观**：字号四档（0.875 / 1.0 / 1.125 / 1.25，默认 1.0）+ 主题预设占位（仅 `pod-dark`）；
//! - **消息与通知**：桌内通知开关（持久化）；
//! - **文件与缓存**：数据目录/日志路径（一键打开）、缓存统计、清空本地缓存（二次确认）；
//! - **关于**：版本、protocol=4、构建信息、偏好文件状态；
//! - **窗口与退出**：关窗行为（隐藏到托盘 / 退出，默认隐藏到托盘）。
//!
//! 持久化：偏好 + 会话记录写 `%APPDATA%\Pod\rust\settings.json` v3（[`crate::ui_prefs`]；
//! v3 = v2 + `auto_login`，v1/v2 文件读取时自动迁移）。
//! 生效方式：字号/主题/通知/关窗行为**热生效**（首次变更即写盘）；启动自动登录开关只影响
//! 下次启动的尝试；窗口几何属 `window.json`，会话列表宽度存本文件，重启恢复。写盘失败只在本页提示（内存设置继续
//! 生效，重启丢变更，`desktop/10` §4.4）。
//!
//! 分层：本页只读 `PodApp` 状态 + 收集动作，动作在绘制结束后经 `PodApp::set_*` 应用
//! （不在 `ScrollArea` 闭包里改 app，避免借用冲突与「半帧状态」）。

use eframe::egui::{self, RichText};

use crate::app::{
    AttachmentCleanupDialog, AttachmentCleanupPhase, AttachmentCleanupScope, ClearLocalDataDialog,
    DeviceRenameDialog, PodApp, attachment_cleanup_usage_line, device_name_display,
};
use crate::attachment_send::format_bytes;
use crate::input;
use crate::layout::WindowSizePreset;
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};
use crate::ui::dialog::{ActionStyle, ModalFrame, error_label};
use crate::ui_prefs::{self, CloseBehavior, FONT_SCALES, UiSettings};

/// 设置页动作（绘制时收集，绘制结束后统一应用）。
#[derive(Clone, Debug, PartialEq)]
enum SettingsAction {
    /// 切字号档（量化在 `PodApp::set_font_scale` 内做）。
    FontScale(f32),
    /// 切主题预设。
    Preset(&'static str),
    /// 桌内通知开关。
    Notifications(bool),
    /// 聊天页性能诊断浮层开关（设置→诊断）。
    DiagnosticsHud(bool),
    /// 设置→诊断「启用手动刷新功能」开关（会话页/联系人页的「刷新」入口）。
    ManualRefreshEnabled(bool),
    /// 启动自动登录开关（settings.json v3 `auto_login`）。
    AutoLogin(bool),
    /// 关窗行为。
    CloseBehavior(CloseBehavior),
    /// 应用窗口内容区尺寸预设（下一帧居中 + 缩放 + 写 window.json）。
    ApplyWindowSizePreset(WindowSizePreset),
    /// 恢复默认布局（窗口 1100×720 居中 + 会话列表宽度 260）。
    ResetLayout,
    /// 打开用户资料页（头像 / 昵称 / 只读账号 ID）。
    OpenProfile,
    /// 登出。
    Logout,
    /// 复制设备 ID。
    CopyDeviceId,
    /// 复制账号 ID（accountId；加好友用，13 字符）。
    CopyAccountId,
    /// 请求「忘记本机密钥」（进入二次确认）。
    RequestForgetKey,
    /// 取消「忘记本机密钥」确认。
    CancelForgetKey,
    /// 确认「忘记本机密钥」（删除 DPAPI 文件 + 清会话）。
    ConfirmForgetKey,
    /// 请求「清空本机数据」（6 位数字二次确认模态）。
    RequestClearLocalData,
    /// 打开数据目录。
    OpenDataDir,
    /// 打开日志目录。
    OpenLogDir,
    /// 请求清空缓存（进入二次确认）。
    RequestClearCache,
    /// 取消清空缓存确认。
    CancelClearCache,
    /// 确认清空缓存。
    ConfirmClearCache,
    /// 更改附件下载/保存目录（系统文件夹选择器）。
    ChangeDownloadDir,
    /// 恢复默认下载目录（`Download\Pod`）。
    ResetDownloadDir,
    /// 打开「清理服务器附件」弹窗（先拉 server preview）。
    OpenAttachmentCleanup,
    /// 打开「清空所有聊天记录」二次确认（仅本机消息/预览/未读 + 上报全部已读）。
    RequestClearAllChats,
    /// 刷新信任设备/pending 列表。
    RefreshTrust,
    /// 批准 pending。
    ApproveDeviceRequest(String),
    /// 拒绝 pending。
    RejectDeviceRequest(String),
    /// 吊销非当前设备。
    RevokeDevice(String),
    /// 请求「删除已吊销设备」（进入普通二次确认；不直接删）。
    RequestPurgeDevice(String),
    /// 取消「删除已吊销设备」确认。
    CancelPurgeDevice,
    /// 确认「删除已吊销设备」（危险色确认；非数字确认）。
    ConfirmPurgeDevice(String),
    /// 打开当前设备「重命名」弹窗（仅当前设备行提供入口）。
    RenameDevice(String),
}

/// 设置页只读快照（避免在绘制闭包内可变借用 `PodApp`）。
struct SettingsSnapshot {
    settings: UiSettings,
    /// 当前键位表（1.1 只读展示默认绑定；`PodApp` 持有，后续 settings v4 自定义键位同源）。
    keymap: input::KeyMap,
    font_note: String,
    settings_status: String,
    /// 结构化写盘失败标记（来自 app.settings_error，UI 不用文案子串判断）。
    settings_write_failed: bool,
    cache_label: String,
    /// 当前生效的附件下载目录。
    download_dir: String,
    /// 是否使用了自定义下载目录（控制「恢复默认」是否可点）。
    download_dir_custom: bool,
    cache_clear_pending: bool,
    /// 设置→文件与缓存→服务器附件：`已用 X / 配额 Y`（usage 含 pending，未读到 quota 显示占位）。
    server_attachments_usage: String,
    /// 清理服务器附件入口是否可用（需已登录 + 内核就绪 + 非演示）。
    server_attachments_enabled: bool,
    demo_mode: bool,
    authenticated: bool,
    connection: String,
    core_ready: bool,
    protocol: Option<u32>,
    server_line: String,
    /// 完整 accountId（仅本人设置页展示；S4 §2.3）。
    account_id: Option<String>,
    /// 昵称（展示名）。
    nickname: String,
    device_line: String,
    /// 自动登录记录状态（settings.json v3 `session` + `auto_login`）。
    auto_login_line: String,
    /// 启动自动登录开关（settings.json v3 `auto_login`）。
    auto_login: bool,
    /// 设备密钥（DPAPI）状态行。
    key_line: String,
    /// 是否可执行「忘记本机密钥」。
    key_can_forget: bool,
    /// 是否处于「忘记本机密钥」二次确认。
    key_forget_pending: bool,
    /// 设备列表（账号与设备）。
    trust_devices: Vec<pod_core::net::DeviceInfo>,
    /// 待批准请求（`listDeviceRequests` 快照）。
    trust_requests: Vec<pod_core::net::DeviceRequestStatus>,
    /// 信任列表是否正在刷新。
    trust_loading: bool,
    /// 信任操作错误。
    trust_error: Option<String>,
    /// 「删除已吊销设备」普通二次确认中的 device_id（`None` = 未请求）。
    trust_purge_pending: Option<String>,
    data_dir: String,
    log_line: String,
}

impl SettingsSnapshot {
    fn capture(app: &PodApp) -> Self {
        let protocol = app.server_info.as_ref().map(|info| info.protocol);
        let server_line = if app.login.server.trim().is_empty() {
            "未设置".to_owned()
        } else {
            app.login.server.clone()
        };
        // 账号 v2（S4 §2.3）：本人设置页是唯一展示完整 accountId 的地方；昵称单独一行。
        let (account_id, nickname, device_line) = match &app.auth {
            Some(auth) => (
                Some(auth.account_id.clone()),
                if auth.nickname.trim().is_empty() {
                    "Pod 用户".to_owned()
                } else {
                    auth.nickname.clone()
                },
                format!(
                    "{} · 设备 {}",
                    device_name_display(app.ui_settings.device_name.as_deref()),
                    auth.device_id
                ),
            ),
            None => (
                None,
                "未登录（登录后显示）".to_owned(),
                format!(
                    "{} · 登录后由服务端分配设备 ID",
                    device_name_display(app.ui_settings.device_name.as_deref())
                ),
            ),
        };
        // 自动登录记录（settings.json v3 `session` + `auto_login`）：登出/忘记密钥后清除。
        let auto_login_line = match (&app.ui_settings.session, app.ui_settings.auto_login) {
            (Some(session), true) => format!(
                "已保存：{}（下次启动自动登录）· 服务器 {}",
                session.account_label(),
                session.server_url
            ),
            (Some(session), false) => format!(
                "已保存：{}（启动自动登录已关闭）· 服务器 {}",
                session.account_label(),
                session.server_url
            ),
            (None, _) => "未保存".to_owned(),
        };
        // 设备密钥状态：密码/私钥永不展示，只显示持久化位置与可用性。
        let key_line = if app.key_persistent == Some(false) {
            if app.key_detail.is_empty() {
                "未保存（本次登录不会跨重启保留）".to_owned()
            } else {
                app.key_detail.clone()
            }
        } else if app.key_file_path().is_some() {
            "已保存（Windows 加密保护）".to_owned()
        } else if app.key_detail.is_empty() {
            "尚未保存".to_owned()
        } else {
            app.key_detail.clone()
        };
        let key_can_forget = app.authenticated() || app.ui_settings.session.is_some();
        let log_line = crate::logging::log_path().map_or_else(
            || "（仅 stderr，无日志文件）".to_owned(),
            |path| path.display().to_string(),
        );
        Self {
            settings: app.ui_settings.clone(),
            keymap: app.keymap.clone(),
            font_note: "系统默认字体".to_owned(),
            settings_status: app.settings_status(),
            settings_write_failed: app.settings_error.is_some(),
            cache_label: app.cache_stats().label(),
            download_dir: app.effective_download_dir().display().to_string(),
            download_dir_custom: app.ui_settings.download_dir.is_some(),
            cache_clear_pending: app.cache_clear_pending,
            server_attachments_usage: attachment_cleanup_usage_line(&app.attachment_uploads.usage),
            server_attachments_enabled: app.authenticated() && app.core_ready() && !app.demo_mode,
            demo_mode: app.demo_mode,
            authenticated: app.authenticated(),
            connection: app.connection.clone(),
            core_ready: app.core_ready(),
            protocol,
            server_line,
            account_id,
            nickname,
            device_line,
            auto_login_line,
            auto_login: app.ui_settings.auto_login,
            key_line,
            key_can_forget,
            key_forget_pending: app.forget_key_pending,
            trust_devices: app.trust_devices.clone(),
            trust_requests: app.trust_requests.clone(),
            trust_loading: app.trust_loading,
            trust_error: app.trust_error.clone(),
            trust_purge_pending: app.trust_purge_pending.clone(),
            data_dir: app.data_dir.display().to_string(),
            log_line,
        }
    }
}

/// 设置页（整页型，隐藏列表面板；`desktop/01` §4.1）。
pub fn settings_page(ui: &mut egui::Ui, app: &mut PodApp) {
    let theme = app.theme.clone();
    let snapshot = SettingsSnapshot::capture(app);
    let mut action = None;

    egui::ScrollArea::vertical()
        .id_salt("pod_settings_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(theme.sizes.space_s);
            ui.label(
                RichText::new("设置")
                    .size(theme.font_heading())
                    .strong()
                    .color(theme.colors.text),
            );
            ui.label(
                RichText::new("账号、外观、通知与本地数据；更改会自动保存。")
                    .size(theme.font_small())
                    .color(theme.colors.muted),
            );
            ui.add_space(theme.sizes.space_l);

            action = settings_sections(ui, &theme, &snapshot);
            ui.add_space(theme.sizes.space_l);
        });

    if let Some(action) = action {
        apply_action(app, action);
    }
}

/// 绘制全部设置分节，返回本帧第一个动作。
fn settings_sections(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    snapshot: &SettingsSnapshot,
) -> Option<SettingsAction> {
    let mut action = None;

    // ---------------------------------------------------------------- 账号与设备
    section_title(ui, theme, "账号与设备");
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        if ui
            .add_enabled(
                snapshot.authenticated,
                buttons::button(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Regular,
                    "用户资料",
                ),
            )
            .on_hover_text("查看账号 ID，修改头像与昵称")
            .clicked()
        {
            clicked = Some(SettingsAction::OpenProfile);
        }
        ui.label(
            RichText::new("编辑头像与昵称；账号 ID 只读。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        clicked
    }));
    info_row(ui, theme, "服务器", &snapshot.server_line);
    // 账号 v2（S4 §2.3）：本人设置页是唯一展示完整 accountId 的地方（可复制、用于加好友）。
    info_row(
        ui,
        theme,
        "账号 ID",
        &snapshot
            .account_id
            .clone()
            .unwrap_or_else(|| "未登录（登录后显示完整 accountId）".to_owned()),
    );
    info_row(ui, theme, "昵称", &snapshot.nickname);
    info_row(ui, theme, "设备", &snapshot.device_line);
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        let group_size =
            buttons::group_size(theme, ButtonSize::Compact, &["复制账号 ID", "复制设备 ID"]);
        if ui
            .add_enabled(
                snapshot.authenticated,
                buttons::button(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Compact,
                    "复制账号 ID",
                )
                .min_size(group_size),
            )
            .on_hover_text("复制账号 ID，用于好友添加；它不是登录凭证。")
            .clicked()
        {
            clicked = Some(SettingsAction::CopyAccountId);
        }
        if ui
            .add_enabled(
                snapshot.authenticated,
                buttons::button(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Compact,
                    "复制设备 ID",
                )
                .min_size(group_size),
            )
            .on_hover_text("复制当前设备 ID")
            .clicked()
        {
            clicked = Some(SettingsAction::CopyDeviceId);
        }
        clicked
    }));
    // 账号 v2 安全提示：本页不重复显示 recoveryCode（S4 §3.4/§12-4）。
    action = action.or(action_row(ui, theme, |ui| {
        ui.label(
            RichText::new("账号 ID 可用于好友添加；找回码只显示一次，请勿截图或外传。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        None
    }));
    // 启动自动登录开关（1.0.0-rc2：自动登录改为可选；只影响下次启动）。
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        let mut enabled = snapshot.auto_login;
        if ui
            .checkbox(
                &mut enabled,
                RichText::new("启动时自动登录（无需输入密码）").size(theme.font_body()),
            )
            .on_hover_text(
                "开启：下次启动自动使用本机设备密钥登录；\
                 关闭：下次启动进入登录页（设备密钥与账号记录保留）",
            )
            .changed()
        {
            clicked = Some(SettingsAction::AutoLogin(enabled));
        }
        ui.label(
            RichText::new("关闭后下次启动会进入登录页；设备密钥保留，可手动登录。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        clicked
    }));
    info_row(ui, theme, "自动登录记录", &snapshot.auto_login_line);
    info_row(ui, theme, "设备密钥", &snapshot.key_line);
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        let account_group = buttons::group_size(
            theme,
            ButtonSize::Compact,
            &["复制设备 ID", "登出", "忘记本机密钥"],
        );
        let confirm_group =
            buttons::group_size(theme, ButtonSize::Regular, &["取消", "确认忘记密钥"]);
        if ui
            .add_enabled(
                snapshot.authenticated,
                buttons::button(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Compact,
                    "复制设备 ID",
                )
                .min_size(account_group),
            )
            .on_hover_text("复制当前设备 ID")
            .clicked()
        {
            clicked = Some(SettingsAction::CopyDeviceId);
        }
        if ui
            .add_enabled(
                snapshot.authenticated,
                buttons::button(theme, ButtonKind::Secondary, ButtonSize::Compact, "登出")
                    .min_size(account_group),
            )
            .on_hover_text("退出当前账号并返回登录页；本机设备密钥保留")
            .clicked()
        {
            clicked = Some(SettingsAction::Logout);
        }
        // 「忘记本机密钥」：危险操作，二次确认（与清空缓存同模式）；确认后删除 DPAPI
        // 设备密钥文件并清会话记录，下次登录必须重新注册设备。
        if snapshot.key_forget_pending {
            ui.label(
                RichText::new("确认删除本机设备密钥并清除自动登录记录？删除后需重新注册设备登录。")
                    .size(theme.font_small())
                    .color(theme.colors.warning),
            );
            if ui
                .add(
                    buttons::button(theme, ButtonKind::Secondary, ButtonSize::Regular, "取消")
                        .min_size(confirm_group),
                )
                .clicked()
            {
                clicked = Some(SettingsAction::CancelForgetKey);
            }
            if ui
                .add(
                    buttons::button(
                        theme,
                        ButtonKind::DangerConfirm,
                        ButtonSize::Regular,
                        "确认忘记密钥",
                    )
                    .min_size(confirm_group),
                )
                .clicked()
            {
                clicked = Some(SettingsAction::ConfirmForgetKey);
            }
        } else if ui
            .add_enabled(
                snapshot.key_can_forget,
                buttons::button(
                    theme,
                    ButtonKind::Danger,
                    ButtonSize::Compact,
                    "忘记本机密钥",
                )
                .min_size(account_group),
            )
            .on_hover_text(
                "删除本机设备密钥并清除自动登录记录；\
                 下次登录需重新注册设备（不影响服务器端账号与已有消息）",
            )
            .clicked()
        {
            clicked = Some(SettingsAction::RequestForgetKey);
        }
        clicked
    }));

    // 信任设备（v0.4 §6/§7；M4 §3.1/§6）：待批准请求单列 + 已吊销设备普通二次确认。
    action = action.or(action_row(ui, theme, |ui| {
        trust_section(
            ui,
            theme,
            snapshot.authenticated,
            snapshot.trust_loading,
            snapshot.trust_error.as_deref(),
            &snapshot.trust_requests,
            &snapshot.trust_devices,
            snapshot.trust_purge_pending.as_deref(),
        )
    }));

    // 账号 v2（S4 §3.1/§7.3）：本机已绑定账号时 core 会拒绝再次注册（不发网络）。
    // 唯一解锁方式是「清空本机数据」——删除 dataDir + DPAPI 密钥 + 自动登录记录，回到全新状态。
    // 危险操作：6 位随机数字二次确认（模态见 [`clear_local_data_modal`]），不可恢复。
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        ui.label(
            RichText::new("清空本机数据（不可恢复）")
                .size(theme.font_body())
                .color(theme.colors.text),
        );
        ui.label(
            RichText::new(
                "删除本机的消息、动态、缓存、设备密钥与自动登录记录，回到全新安装状态。\
                 服务器端账号与消息不受影响，仍可用账号 ID 和找回码找回。删除后本机数据无法恢复。",
            )
            .size(theme.font_small())
            .color(theme.colors.muted),
        );
        ui.add_space(theme.sizes.space_xs);
        let danger = buttons::button(
            theme,
            ButtonKind::Danger,
            ButtonSize::Regular,
            "清空本机数据…",
        );
        if ui
            .add_enabled(!snapshot.demo_mode, danger)
            .on_hover_text("需要输入 6 位随机数字确认；不可恢复")
            .clicked()
        {
            clicked = Some(SettingsAction::RequestClearLocalData);
        }
        clicked
    }));

    // ---------------------------------------------------------------- 外观
    section_title(ui, theme, "外观");
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        ui.label(
            RichText::new("字号缩放")
                .size(theme.font_body())
                .color(theme.colors.text),
        );
        ui.add_space(theme.sizes.space_xs);
        ui.horizontal(|ui| {
            let current = snapshot.settings.font_scale_index();
            for (index, scale) in FONT_SCALES.into_iter().enumerate() {
                let selected = current == Some(index);
                let label = ui_prefs::font_scale_label(scale);
                let response = ui.add(egui::Button::selectable(
                    selected,
                    RichText::new(label.clone()).size(theme.font_small()),
                ));
                if response.clicked() && !selected {
                    clicked = Some(SettingsAction::FontScale(scale));
                }
            }
        });
        ui.label(
            RichText::new("切换字号后，聊天列表会保持当前位置。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        ui.add_space(theme.sizes.space_s);

        ui.label(
            RichText::new("主题预设")
                .size(theme.font_body())
                .color(theme.colors.text),
        );
        ui.add_space(theme.sizes.space_xs);
        ui.horizontal(|ui| {
            let selected = snapshot.settings.theme_preset == ui_prefs::DEFAULT_THEME_PRESET;
            if ui
                .add(egui::Button::selectable(
                    selected,
                    RichText::new("深色").size(theme.font_small()),
                ))
                .clicked()
                && !selected
            {
                clicked = Some(SettingsAction::Preset(ui_prefs::DEFAULT_THEME_PRESET));
            }
        });
        ui.label(
            RichText::new("更多主题将在后续版本提供。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        info_row(ui, theme, "中文字体", &snapshot.font_note);
        clicked
    }));

    // ---------------------------------------------------------------- 快捷键
    section_title(ui, theme, "快捷键");
    action = action.or(action_row(ui, theme, |ui| {
        for (context, binding) in snapshot.keymap.display_bindings() {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(binding.label())
                        .size(theme.font_body())
                        .color(theme.colors.text),
                );
                ui.label(
                    RichText::new(format!("{} · {}", context.label(), binding.action.label()))
                        .size(theme.font_small())
                        .color(theme.colors.muted),
                );
            });
        }
        ui.add_space(theme.sizes.space_xs);
        ui.label(
            RichText::new("自定义快捷键将在后续版本提供。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        None
    }));

    // ---------------------------------------------------------------- 消息与通知
    section_title(ui, theme, "消息与通知");
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        let mut enabled = snapshot.settings.notifications;
        if ui
            .checkbox(
                &mut enabled,
                RichText::new("桌面通知（窗口不可见或不在当前会话时提醒）").size(theme.font_body()),
            )
            .changed()
        {
            clicked = Some(SettingsAction::Notifications(enabled));
        }
        ui.label(
            RichText::new("关闭后不再弹出系统通知；未读角标与托盘提示仍会更新。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        clicked
    }));

    // ---------------------------------------------------------------- 窗口与退出
    section_title(ui, theme, "窗口与退出");
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        ui.label(
            RichText::new("关窗按钮行为")
                .size(theme.font_body())
                .color(theme.colors.text),
        );
        ui.add_space(theme.sizes.space_xs);
        ui.horizontal(|ui| {
            for behavior in [CloseBehavior::HideToTray, CloseBehavior::Quit] {
                let selected = snapshot.settings.close_behavior == behavior;
                if ui
                    .add(egui::Button::selectable(
                        selected,
                        RichText::new(behavior.label()).size(theme.font_small()),
                    ))
                    .clicked()
                    && !selected
                {
                    clicked = Some(SettingsAction::CloseBehavior(behavior));
                }
            }
        });
        ui.label(
            RichText::new("默认隐藏到托盘，仍会接收消息；选择「退出程序」则关闭窗口即退出。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        clicked
    }));

    // ---------------------------------------------------------------- 布局
    section_title(ui, theme, "布局");
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        ui.label(
            RichText::new("窗口大小")
                .size(theme.font_body())
                .color(theme.colors.text),
        );
        ui.add_space(theme.sizes.space_xs);
        let preset_labels: Vec<String> = WindowSizePreset::ALL
            .iter()
            .map(|preset| preset.label())
            .collect();
        let preset_label_refs: Vec<&str> = preset_labels.iter().map(String::as_str).collect();
        let preset_group = buttons::group_size(theme, ButtonSize::Regular, &preset_label_refs);
        ui.horizontal(|ui| {
            for preset in WindowSizePreset::ALL {
                if ui
                    .add(
                        buttons::button(
                            theme,
                            ButtonKind::Secondary,
                            ButtonSize::Regular,
                            preset.label(),
                        )
                        .min_size(preset_group),
                    )
                    .clicked()
                {
                    clicked = Some(SettingsAction::ApplyWindowSizePreset(preset));
                }
            }
        });
        ui.label(
            RichText::new("选择后窗口会按预设调整内容区大小并居中（取消最大化/全屏）。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        clicked
    }));
    info_row(
        ui,
        theme,
        "会话列表宽度",
        &format!(
            "{:.0} · 可拖动会话列表右缘调整（180–360）",
            snapshot.settings.conversation_list_width
        ),
    );
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        if ui
            .add(buttons::button(
                theme,
                ButtonKind::Secondary,
                ButtonSize::Regular,
                "恢复默认布局",
            ))
            .on_hover_text(
                "窗口恢复 1100×720 并居中（取消最大化/全屏），会话列表宽度恢复 260；不影响其它设置",
            )
            .clicked()
        {
            clicked = Some(SettingsAction::ResetLayout);
        }
        ui.label(
            RichText::new("恢复窗口默认大小/位置，并将会话列表宽度恢复为 260。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        clicked
    }));

    // ---------------------------------------------------------------- 文件与缓存
    section_title(ui, theme, "文件与缓存");
    info_row(ui, theme, "下载位置", &snapshot.download_dir);
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        let download_group =
            buttons::group_size(theme, ButtonSize::Regular, &["更改下载位置…", "恢复默认"]);
        ui.horizontal_wrapped(|ui| {
            if ui
                .add(
                    buttons::button(
                        theme,
                        ButtonKind::Secondary,
                        ButtonSize::Regular,
                        "更改下载位置…",
                    )
                    .min_size(download_group),
                )
                .on_hover_text("选择附件下载/保存目录（默认为 下载\\Pod）")
                .clicked()
            {
                clicked = Some(SettingsAction::ChangeDownloadDir);
            }
            if ui
                .add_enabled(
                    snapshot.download_dir_custom,
                    buttons::button(
                        theme,
                        ButtonKind::Secondary,
                        ButtonSize::Regular,
                        "恢复默认",
                    )
                    .min_size(download_group),
                )
                .on_hover_text("恢复为 下载\\Pod")
                .clicked()
            {
                clicked = Some(SettingsAction::ResetDownloadDir);
            }
            ui.label(
                RichText::new("文件卡片下载与图片查看器「保存」都写入此目录；默认 下载\\Pod")
                    .size(theme.font_small())
                    .color(theme.colors.muted),
            );
        });
        clicked
    }));
    info_row(ui, theme, "本地缓存", &snapshot.cache_label);
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        if snapshot.cache_clear_pending {
            // 危险操作：二次确认（确认按钮红色，默认聚焦取消；desktop/01 §4.4）。
            ui.label(
                RichText::new("确认清空本地缓存（不影响会话与消息）？")
                    .size(theme.font_small())
                    .color(theme.colors.warning),
            );
            let confirm_group =
                buttons::group_size(theme, ButtonSize::Regular, &["取消", "确认清空"]);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        buttons::button(theme, ButtonKind::Secondary, ButtonSize::Regular, "取消")
                            .min_size(confirm_group),
                    )
                    .clicked()
                {
                    clicked = Some(SettingsAction::CancelClearCache);
                }
                if ui
                    .add(
                        buttons::button(
                            theme,
                            ButtonKind::DangerConfirm,
                            ButtonSize::Regular,
                            "确认清空",
                        )
                        .min_size(confirm_group),
                    )
                    .clicked()
                {
                    clicked = Some(SettingsAction::ConfirmClearCache);
                }
            });
            return clicked;
        }
        let file_group = buttons::group_size(
            theme,
            ButtonSize::Regular,
            &["打开数据目录", "打开日志目录", "清空本地缓存"],
        );
        ui.horizontal_wrapped(|ui| {
            for (label, next_action) in [
                ("打开数据目录", SettingsAction::OpenDataDir),
                ("打开日志目录", SettingsAction::OpenLogDir),
                ("清空本地缓存", SettingsAction::RequestClearCache),
            ] {
                let response = ui.add(
                    buttons::button(theme, ButtonKind::Secondary, ButtonSize::Regular, label)
                        .min_size(file_group),
                );
                let response = if label == "清空本地缓存" {
                    response.on_hover_text("仅清除本地缓存与临时文件，不影响会话与消息")
                } else {
                    response
                };
                if response.clicked() {
                    clicked = Some(next_action);
                }
            }
        });
        clicked
    }));
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        let enabled = snapshot.authenticated && snapshot.core_ready && !snapshot.demo_mode;
        if ui
            .add_enabled(
                enabled,
                buttons::button(
                    theme,
                    ButtonKind::Danger,
                    ButtonSize::Regular,
                    "清空所有聊天记录…",
                ),
            )
            .on_hover_text(
                "仅清除本机所有会话的聊天记录、预览与未读；同时上报全部已读，服务端消息保留",
            )
            .clicked()
        {
            clicked = Some(SettingsAction::RequestClearAllChats);
        }
        ui.label(
            RichText::new(
                "仅清除本机所有会话的消息、列表预览与未读；服务端消息保留。Pod系统通知不在范围内。",
            )
            .size(theme.font_small())
            .color(theme.colors.muted),
        );
        clicked
    }));

    // ---------------------------------------------------------------- 服务器附件
    section_title(ui, theme, "服务器附件");
    info_row(
        ui,
        theme,
        "服务器附件用量",
        &snapshot.server_attachments_usage,
    );
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        if ui
            .add_enabled(
                snapshot.server_attachments_enabled,
                buttons::button(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Regular,
                    "清理服务器附件…",
                ),
            )
            .on_hover_text("查看可清理范围并清理已发送的服务器附件（不含上传中/待发）")
            .clicked()
        {
            clicked = Some(SettingsAction::OpenAttachmentCleanup);
        }
        ui.label(
            RichText::new(
                "只清理已发送附件（不含上传中/待发）。清理不可恢复且所有设备生效；本地已下载缓存不受影响。",
            )
            .size(theme.font_small())
            .color(theme.colors.muted),
        );
        clicked
    }));

    // ---------------------------------------------------------------- 诊断
    section_title(ui, theme, "诊断");
    action = action.or(action_row(ui, theme, |ui| {
        let mut clicked = None;
        let mut enabled = snapshot.settings.diagnostics_hud;
        if ui
            .checkbox(
                &mut enabled,
                RichText::new("显示性能诊断浮层").size(theme.font_body()),
            )
            .on_hover_text("在聊天页左下显示虚拟列表与富内容缓存的实时指标；仅排障时使用")
            .changed()
        {
            clicked = Some(SettingsAction::DiagnosticsHud(enabled));
        }
        ui.label(
            RichText::new("仅在排查滚动、性能或显示异常时开启。")
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        clicked
    }));
    action = action.or(action_row(ui, theme, |ui| {
        manual_refresh_toggle(ui, theme, snapshot.settings.manual_refresh_enabled)
    }));
    let protocol_line = match snapshot.protocol {
        Some(4) => "协议版本 4（兼容）".to_owned(),
        Some(protocol) => format!("协议版本 {protocol}（不兼容）"),
        None => "未连接".to_owned(),
    };
    info_row(ui, theme, "协议版本", &protocol_line);
    info_row(
        ui,
        theme,
        "本地内核",
        if snapshot.core_ready {
            "就绪"
        } else {
            "不可用（见动态页错误提示）"
        },
    );
    info_row(ui, theme, "偏好文件", &snapshot.settings_status);
    info_row(ui, theme, "数据目录", &snapshot.data_dir);
    info_row(ui, theme, "日志文件", &snapshot.log_line);
    if snapshot.demo_mode {
        info_row(ui, theme, "运行模式", "演示模式（不联网）");
    }
    if snapshot.settings_write_failed {
        ui.label(
            RichText::new("偏好无法保存（只读目录/磁盘满）：本次运行仍生效，重启后会丢失更改。")
                .size(theme.font_small())
                .color(theme.colors.danger),
        );
    }

    // ---------------------------------------------------------------- 关于
    section_title(ui, theme, "关于");
    info_row(
        ui,
        theme,
        "版本",
        &format!("Pod {} · Windows 桌面端", crate::app::PRODUCT_VERSION),
    );
    info_row(
        ui,
        theme,
        "构建",
        if cfg!(debug_assertions) {
            "调试版 · Windows"
        } else {
            "正式版 · Windows"
        },
    );
    info_row(ui, theme, "状态", &snapshot.connection);

    action
}

/// 「信任设备」分节（M4：待批准请求单列、已吊销设备可删除、普通二次确认）。
///
/// 单独抽出便于无头单测（`tests::trust_section_purge_flow`）；动作仍由 `settings_page`
/// 在绘制结束后经 `apply_action` 应用到 `PodApp`。
#[allow(clippy::too_many_arguments)]
fn trust_section(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    authenticated: bool,
    trust_loading: bool,
    trust_error: Option<&str>,
    trust_requests: &[pod_core::net::DeviceRequestStatus],
    trust_devices: &[pod_core::net::DeviceInfo],
    trust_purge_pending: Option<&str>,
) -> Option<SettingsAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut clicked = None;

    ui.label(
        RichText::new("信任设备")
            .size(theme.font_body())
            .color(colors.text),
    );
    ui.label(
        RichText::new(
            "新设备需要在本机批准；批准前请核对设备名、角色与完整指纹。\
             指纹是 SHA-256(设备公钥) 前 16 位，必须与另一台设备显示的一致。",
        )
        .size(theme.font_small())
        .color(colors.muted),
    );
    if ui
        .add_enabled(
            authenticated && !trust_loading,
            buttons::button(
                theme,
                ButtonKind::Secondary,
                ButtonSize::Compact,
                "刷新信任设备与待批准请求",
            ),
        )
        .clicked()
    {
        clicked = Some(SettingsAction::RefreshTrust);
    }
    if let Some(error) = trust_error {
        error_label(ui, theme, error);
    }

    // ---- 待批准请求（单列）
    ui.add_space(sizes.space_xs);
    ui.label(
        RichText::new("待批准请求")
            .size(theme.font_small())
            .strong()
            .color(colors.text),
    );
    if trust_requests.is_empty() {
        ui.label(
            RichText::new("没有待批准请求。")
                .size(theme.font_small())
                .color(colors.muted),
        );
    } else {
        for request in trust_requests {
            let roles = request
                .roles
                .iter()
                .map(|role| role.as_str())
                .collect::<Vec<_>>()
                .join("+");
            // 安全核对：指纹必须由客户端从 pending 公钥本地重算，不能只信
            // 服务端返回的 fingerprint（v0.4 §6.4：中继被控时指纹是唯一边界）。
            // 与「Pod系统」卡片/全局弹窗共用同一 helper（同口径）。
            let (shown_fingerprint, fingerprint_matches) =
                crate::pod_system::verify_pending_fingerprint(
                    &request.new_device_pubkey,
                    &request.fingerprint,
                );
            ui.label(
                RichText::new(format!(
                    "待批准请求：{} · {} · {} · {} · 指纹 {}",
                    request.device_id,
                    request.device_name,
                    request.platform.as_deref().unwrap_or("未知平台"),
                    roles,
                    shown_fingerprint
                ))
                .size(theme.font_small())
                .color(colors.warning),
            );
            if !fingerprint_matches {
                ui.label(
                    RichText::new(
                        "本地重算的设备指纹与 pending 不一致，已禁止批准；请刷新或拒绝该请求。",
                    )
                    .size(theme.font_small())
                    .color(colors.danger),
                );
            }
            let request_context = format!(
                "{} · {} · {} · 指纹 {}",
                request.device_id, request.device_name, roles, shown_fingerprint
            );
            let request_group = buttons::group_size(theme, ButtonSize::Regular, &["拒绝", "批准"]);
            ui.horizontal(|ui| {
                let reject = ui
                    .add(
                        buttons::button(theme, ButtonKind::Secondary, ButtonSize::Regular, "拒绝")
                            .min_size(request_group),
                    )
                    .accessible_name(format!("拒绝「{request_context}」"));
                if reject.clicked() {
                    clicked = Some(SettingsAction::RejectDeviceRequest(
                        request.request_id.clone(),
                    ));
                }
                let approve = ui
                    .add_enabled(
                        fingerprint_matches,
                        buttons::button(theme, ButtonKind::Primary, ButtonSize::Regular, "批准")
                            .min_size(request_group),
                    )
                    .accessible_name(format!("批准「{request_context}」"));
                if approve.clicked() {
                    clicked = Some(SettingsAction::ApproveDeviceRequest(
                        request.request_id.clone(),
                    ));
                }
            });
        }
    }

    // ---- 信任设备（已批准设备；已吊销设备可永久删除）
    ui.add_space(sizes.space_xs);
    ui.label(
        RichText::new("已信任设备")
            .size(theme.font_small())
            .strong()
            .color(colors.text),
    );
    if trust_devices.is_empty() {
        ui.label(
            RichText::new("信任设备未加载；点上方「刷新信任设备与待批准请求」。")
                .size(theme.font_small())
                .color(colors.muted),
        );
    } else {
        let device_group = buttons::group_size(
            theme,
            ButtonSize::Compact,
            &["吊销", "重命名", "删除已吊销设备"],
        );
        for device in trust_devices {
            let roles = device
                .roles
                .iter()
                .map(|role| role.as_str())
                .collect::<Vec<_>>()
                .join("+");
            let current = if device.current { "（本机）" } else { "" };
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} {} · {} · {} · {}",
                        device.device_id, device.name, current, roles, device.fingerprint
                    ))
                    .size(theme.font_small())
                    .color(if device.revoked_at.is_some() {
                        colors.muted
                    } else {
                        colors.text
                    }),
                );
                if !device.current
                    && device.revoked_at.is_none()
                    && ui
                        .add(
                            buttons::button(theme, ButtonKind::Danger, ButtonSize::Compact, "吊销")
                                .min_size(device_group),
                        )
                        .clicked()
                {
                    clicked = Some(SettingsAction::RevokeDevice(device.device_id.clone()));
                }
                // 设备名唯一修改渠道：仅当前且未吊销设备行 → 「重命名」弹窗（可重名）。
                if device.current
                    && device.revoked_at.is_none()
                    && ui
                        .add(
                            buttons::button(
                                theme,
                                ButtonKind::Secondary,
                                ButtonSize::Compact,
                                "重命名",
                            )
                            .min_size(device_group),
                        )
                        .on_hover_text("重命名当前设备（1–32 个字符；可重名）")
                        .clicked()
                {
                    clicked = Some(SettingsAction::RenameDevice(device.device_id.clone()));
                }
                // M4 §3.1：已吊销的非当前设备 → 危险色「删除已吊销设备」→ 普通二次确认
                //（危险色确认按钮，非数字确认；不默认聚焦；服务端 409/404 有最终校验）。
                if !device.current
                    && device.revoked_at.is_some()
                    && ui
                        .add(
                            buttons::button(
                                theme,
                                ButtonKind::Danger,
                                ButtonSize::Compact,
                                "删除已吊销设备",
                            )
                            .min_size(device_group),
                        )
                        .on_hover_text(
                            "从账号永久删除该已吊销设备及其令牌/角色/桥接关系（不可恢复）",
                        )
                        .clicked()
                {
                    clicked = Some(SettingsAction::RequestPurgeDevice(device.device_id.clone()));
                }
            });
            if trust_purge_pending == Some(device.device_id.as_str()) {
                ui.label(
                    RichText::new(format!(
                        "确认永久删除已吊销设备 {}？将清除该设备的令牌/角色/桥接关系；\
                         历史消息保留，不可恢复。",
                        device.device_id
                    ))
                    .size(theme.font_small())
                    .color(colors.warning),
                );
                let confirm_group =
                    buttons::group_size(theme, ButtonSize::Regular, &["取消", "确认删除"]);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            buttons::button(
                                theme,
                                ButtonKind::Secondary,
                                ButtonSize::Regular,
                                "取消",
                            )
                            .min_size(confirm_group),
                        )
                        .clicked()
                    {
                        clicked = Some(SettingsAction::CancelPurgeDevice);
                    }
                    if ui
                        .add(
                            buttons::button(
                                theme,
                                ButtonKind::DangerConfirm,
                                ButtonSize::Regular,
                                "确认删除",
                            )
                            .min_size(confirm_group),
                        )
                        .clicked()
                    {
                        clicked =
                            Some(SettingsAction::ConfirmPurgeDevice(device.device_id.clone()));
                    }
                });
            }
        }
    }
    clicked
}

fn apply_action(app: &mut PodApp, action: SettingsAction) {
    match action {
        SettingsAction::FontScale(scale) => app.set_font_scale(scale),
        SettingsAction::Preset(preset) => app.set_theme_preset(preset),
        SettingsAction::Notifications(enabled) => app.set_notifications(enabled),
        SettingsAction::DiagnosticsHud(enabled) => app.set_diagnostics_hud(enabled),
        SettingsAction::ManualRefreshEnabled(enabled) => {
            app.set_manual_refresh_enabled(enabled);
        }
        SettingsAction::AutoLogin(enabled) => app.set_auto_login(enabled),
        SettingsAction::CloseBehavior(behavior) => app.set_close_behavior(behavior),
        SettingsAction::ApplyWindowSizePreset(preset) => app.request_window_size_preset(preset),
        SettingsAction::ResetLayout => app.reset_layout_defaults(),
        SettingsAction::OpenProfile => app.open_profile_page(),
        SettingsAction::Logout => {
            let now = app.frame_time;
            app.logout(now);
        }
        SettingsAction::CopyDeviceId => app.copy_device_id(),
        SettingsAction::CopyAccountId => app.copy_account_id(),
        SettingsAction::RequestForgetKey => app.request_forget_key(),
        SettingsAction::CancelForgetKey => app.cancel_forget_key(),
        SettingsAction::ConfirmForgetKey => app.confirm_forget_key(),
        SettingsAction::RequestClearLocalData => app.request_clear_local_data(),
        SettingsAction::OpenDataDir => app.open_data_dir(),
        SettingsAction::OpenLogDir => app.open_log_dir(),
        SettingsAction::RequestClearCache => app.request_clear_cache(),
        SettingsAction::CancelClearCache => app.cancel_clear_cache(),
        SettingsAction::ConfirmClearCache => app.confirm_clear_cache(),
        SettingsAction::ChangeDownloadDir => app.change_download_dir(),
        SettingsAction::ResetDownloadDir => app.reset_download_dir(),
        SettingsAction::OpenAttachmentCleanup => app.start_attachment_cleanup_preview(),
        SettingsAction::RequestClearAllChats => app.request_clear_all_chats(),
        SettingsAction::RefreshTrust => app.refresh_trust(),
        SettingsAction::ApproveDeviceRequest(request_id) => {
            app.approve_device_request(request_id);
        }
        SettingsAction::RejectDeviceRequest(request_id) => {
            app.reject_device_request(request_id);
        }
        SettingsAction::RevokeDevice(device_id) => app.revoke_device(device_id),
        SettingsAction::RequestPurgeDevice(device_id) => app.request_purge_device(device_id),
        SettingsAction::CancelPurgeDevice => app.cancel_purge_device(),
        SettingsAction::ConfirmPurgeDevice(device_id) => {
            // 只认当前待确认的 device_id（避免陈旧/错配动作直接发命令）。
            if app.trust_purge_pending.as_deref() == Some(device_id.as_str()) {
                app.confirm_purge_device();
            }
        }
        SettingsAction::RenameDevice(device_id) => app.request_rename_device(device_id),
    }
}

/// 重命名弹窗的本帧动作（绘制结束后应用到 `PodApp`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeviceRenameAction {
    Save,
    Cancel,
}

/// 当前设备「重命名」弹窗（仅当前设备；预填服务端当前名字；保存时本地校验后入队 worker）。
///
/// 关闭/取消（Esc/遮罩/取消按钮）只在非在途时生效；失败保留弹窗与输入（错误条显示映射文案）。
pub fn rename_device_modal(ctx: &egui::Context, app: &mut PodApp) {
    let Some(mut dialog) = app.device_rename.take() else {
        return;
    };
    let theme = app.theme.clone();
    match device_rename_dialog(ctx, &theme, &mut dialog) {
        Some(DeviceRenameAction::Save) => {
            app.device_rename = Some(dialog);
            app.submit_device_rename();
        }
        Some(DeviceRenameAction::Cancel) => app.device_rename = None,
        // 无动作（继续编辑 / 在途时 Esc/遮罩被忽略）：把弹窗状态放回。
        None => app.device_rename = Some(dialog),
    }
}

/// 纯绘制入口（无头单测）：「重命名当前设备」弹窗（`ModalFrame` 普通确认，非危险确认）。
fn device_rename_dialog(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    dialog: &mut DeviceRenameDialog,
) -> Option<DeviceRenameAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut enter_submit = false;
    let outcome = ModalFrame::new("pod_device_rename_modal", "重命名当前设备")
        .confirm_label(if dialog.submitting {
            "保存中…"
        } else {
            "保存"
        })
        .confirm_style(ActionStyle::Accent)
        .confirm_enabled(!dialog.submitting)
        .cancel_enabled(!dialog.submitting)
        .show(ctx, theme, |ui, _controls| {
            ui.label(
                RichText::new("设备名")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            let response = ui.add(
                egui::TextEdit::singleline(&mut dialog.name)
                    .desired_width(f32::INFINITY)
                    .hint_text("1–32 个字符")
                    .margin(theme.margin(sizes.space_s, sizes.space_xs)),
            );
            let response = crate::a11y::name_text_input(response, "设备名");
            if response.changed() {
                dialog.error = None;
            }
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                enter_submit = true;
            }
            ui.label(
                RichText::new(format!(
                    "{}/{}",
                    dialog.name.trim().chars().count(),
                    crate::app::DEVICE_NAME_MAX_CHARS
                ))
                .size(theme.font_small())
                .color(colors.muted),
            );
            if let Some(error) = &dialog.error {
                error_label(ui, theme, error);
            }
            // 仅当前设备可重命名（服务端会再次强制）；这里展示 service 返回的当前设备 id。
            ui.label(
                RichText::new(format!("仅当前设备 {} 可重命名", dialog.device_id))
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        });
    if outcome.buttons.cancel_clicked() {
        return Some(DeviceRenameAction::Cancel);
    }
    if outcome.closed {
        // 在途时忽略 Esc/遮罩（按钮也禁用），保留弹窗等待回包。
        return (!dialog.submitting).then_some(DeviceRenameAction::Cancel);
    }
    if outcome.buttons.confirm_clicked() || enter_submit {
        return Some(DeviceRenameAction::Save);
    }
    None
}

/// 清空本机数据确认模态（6 位随机数字二次确认；设置页/登录页注册守卫共用）。
///
/// 危险操作：显示本次随机 6 位数字（[`crate::ui::dialog::NumericConfirm`]），用户必须原样输入；
/// Esc/点遮罩视为取消（不执行删除）。通过后调 [`PodApp::confirm_clear_local_data`]
/// （停 worker → 平台层删除 → 回登录页）。组件：[`ModalFrame`] + [`NumericConfirm`]。
pub fn clear_local_data_modal(ctx: &egui::Context, app: &mut PodApp) {
    let Some(mut dialog) = app.clear_local_data.take() else {
        return;
    };
    let theme = app.theme.clone();
    match clear_local_data_dialog(ctx, &theme, &mut dialog) {
        Some(ClearLocalDataAction::Cancel) => app.cancel_clear_local_data(),
        Some(ClearLocalDataAction::Confirm) => {
            // 先放回状态再交给 app 校验：确认码不一致时 app 在弹窗内显示错误并保留弹窗。
            app.clear_local_data = Some(dialog);
            app.confirm_clear_local_data();
        }
        None => app.clear_local_data = Some(dialog),
    }
}

/// 清空本机数据弹窗本帧动作（绘制结束后由 [`clear_local_data_modal`] 应用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClearLocalDataAction {
    /// 点「确认清空本机数据」（或确认码输入框回车）：交给 app 校验，不一致则弹窗内显示错误。
    Confirm,
    /// 取消/关闭（Esc/点遮罩/「取消」按钮）：不执行删除。
    Cancel,
}

/// 绘制清空本机数据弹窗（纯绘制入口，便于无头单测；行为与抽取前一致）。
///
/// 视觉/语义不变：危险标题、不可恢复说明、本地 6 位数字确认、确认码不一致错误条、
/// 确认（danger）/取消按钮；Esc/点遮罩 = 取消。行为（校验/删除顺序）仍在 `app`。
pub fn clear_local_data_dialog(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    dialog: &mut ClearLocalDataDialog,
) -> Option<ClearLocalDataAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut enter_submitted = false;
    let outcome = ModalFrame::new("pod_clear_local_data_modal", "清空本机数据？（不可恢复）")
        .heading()
        .danger_title()
        .confirm_label("确认清空本机数据")
        .confirm_style(ActionStyle::Danger)
        .show(ctx, theme, |ui, _controls| {
            ui.add_space(sizes.space_s);
            ui.label(
                RichText::new(
                    "将删除本机的消息、动态、缓存、设备密钥与自动登录记录。\
                     服务器端账号与消息保留；本机删除后无法恢复（只能凭账号 ID 和找回码找回，\
                     或重新注册）。",
                )
                .size(theme.font_small())
                .color(colors.text),
            );
            ui.add_space(sizes.space_m);
            let confirm = dialog.confirm.show(ui, theme);
            enter_submitted = confirm.submitted;
            if let Some(error) = &dialog.error {
                error_label(ui, theme, error);
            }
        });
    // Esc/点击遮罩 = 取消（危险操作默认不执行）；取消优先于同帧确认。
    if outcome.buttons.cancel_clicked() || outcome.closed {
        return Some(ClearLocalDataAction::Cancel);
    }
    if enter_submitted || outcome.buttons.confirm_clicked() {
        return Some(ClearLocalDataAction::Confirm);
    }
    None
}

fn section_title(ui: &mut egui::Ui, theme: &ThemeTokens, title: &str) {
    ui.add_space(theme.sizes.space_m);
    ui.label(
        RichText::new(title)
            .size(theme.font_title())
            .strong()
            .color(theme.colors.text),
    );
    ui.add_space(theme.sizes.space_xs);
    ui.separator();
    ui.add_space(theme.sizes.space_xs);
}

/// 面板卡片：内容区（动作按钮/开关放这里，保持与信息行同视觉）。
fn action_row(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    contents: impl FnOnce(&mut egui::Ui) -> Option<SettingsAction>,
) -> Option<SettingsAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut action = None;
    egui::Frame::new()
        .fill(colors.panel)
        .corner_radius(sizes.radius_m as u8)
        .inner_margin(theme.margin(sizes.space_m, sizes.space_s))
        .outer_margin(theme.margin(0.0, sizes.space_xs))
        .show(ui, |ui| {
            action = contents(ui);
        });
    action
}

/// 信息行（只读 label + value；与 `desktop/01` §3.2 设置分类一致的分节容器）。
fn info_row(ui: &mut egui::Ui, theme: &ThemeTokens, label: &str, value: &str) {
    action_row(ui, theme, |ui| {
        ui.label(
            RichText::new(label)
                .size(theme.font_body())
                .color(theme.colors.text),
        );
        ui.label(
            RichText::new(value)
                .size(theme.font_small())
                .color(theme.colors.muted),
        );
        None
    });
}

/// 设置→诊断「启用手动刷新功能」勾选框（纯绘制，返回开关动作由 settings_page 应用）。
fn manual_refresh_toggle(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    enabled: bool,
) -> Option<SettingsAction> {
    let mut enabled = enabled;
    let mut clicked = None;
    if ui
        .checkbox(
            &mut enabled,
            RichText::new("启用手动刷新功能").size(theme.font_body()),
        )
        .on_hover_text("在会话页与联系人页显示「刷新」按钮；仅在排查同步异常时使用")
        .changed()
    {
        clicked = Some(SettingsAction::ManualRefreshEnabled(enabled));
    }
    ui.label(
        RichText::new("关闭时隐藏会话页与联系人页的「刷新」入口。")
            .size(theme.font_small())
            .color(theme.colors.muted),
    );
    clicked
}

/// 「清理服务器附件」弹窗本帧动作（绘制结束后由 [`attachment_cleanup_modal`] 应用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttachmentCleanupDialogAction {
    /// 取消/Esc：关闭弹窗，丢弃内存 preview（无副作用）。
    Close,
    /// 二次确认的取消/Esc：回到范围选择（无副作用）。
    BackToSelection,
    /// preview 失败后重试：重新拉 server preview。
    RetryPreview,
    /// 「清理…」→ 进入普通二次确认（仅 count>0 时可达）。
    RequestConfirmation,
    /// 「确认清理」→ 入队 cleanup（置 Submitting，防双击）。
    SubmitCleanup,
    /// cleanup 失败后的「重试」→ 按同 scope 再提交。
    RetryCleanup,
}

/// 清理服务器附件弹窗（逻辑与绘制分离：无头单测直接调本函数；副作用由 app 包装执行）。
///
/// 流程：LoadingPreview → Selecting（默认 7 天外）→ Confirming（普通二次确认）→ Submitting；
/// preview/cleanup 失败进入内显错误（重试/取消）；改 scope 只读 server preview bucket，
/// 不在客户端做任何日期/字节分桶。
fn attachment_cleanup_dialog(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    dialog: &mut AttachmentCleanupDialog,
) -> Option<AttachmentCleanupDialogAction> {
    let phase = dialog.phase.clone();
    match phase {
        AttachmentCleanupPhase::LoadingPreview => {
            let outcome = ModalFrame::new("pod_attachment_cleanup_modal", "清理服务器附件")
                .confirm_label("取消")
                .no_cancel()
                .show(ctx, theme, |ui, _controls| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new("正在获取可清理附件…")
                                .size(theme.font_body())
                                .color(theme.colors.text),
                        );
                    });
                });
            if outcome.closed || outcome.buttons.confirm_clicked() {
                Some(AttachmentCleanupDialogAction::Close)
            } else {
                None
            }
        }
        AttachmentCleanupPhase::PreviewError(message) => {
            let outcome = ModalFrame::new("pod_attachment_cleanup_modal", "清理服务器附件")
                .confirm_label("重试")
                .confirm_style(ActionStyle::Accent)
                .show(ctx, theme, |ui, _controls| {
                    ui.label(
                        RichText::new("获取清理预览失败。")
                            .size(theme.font_body())
                            .color(theme.colors.text),
                    );
                    error_label(ui, theme, &message);
                });
            if outcome.closed || outcome.buttons.cancel_clicked() {
                Some(AttachmentCleanupDialogAction::Close)
            } else if outcome.buttons.confirm_clicked() {
                Some(AttachmentCleanupDialogAction::RetryPreview)
            } else {
                None
            }
        }
        AttachmentCleanupPhase::Selecting => {
            let initial_amount = dialog.selected_bucket();
            let outcome = ModalFrame::new("pod_attachment_cleanup_modal", "清理服务器附件")
                .confirm_label("清理…")
                .confirm_style(ActionStyle::Accent)
                .confirm_enabled(initial_amount.file_count > 0)
                .show(ctx, theme, |ui, controls| {
                    ui.label(
                        RichText::new("只清理已发送附件（不含上传中/待发）")
                            .size(theme.font_small())
                            .color(theme.colors.muted),
                    );
                    ui.add_space(theme.sizes.space_s);
                    let scope_combo = egui::ComboBox::from_label("清理范围")
                        .selected_text(dialog.scope.label())
                        .show_ui(ui, |ui| {
                            for scope in AttachmentCleanupScope::ALL {
                                ui.selectable_value(&mut dialog.scope, scope, scope.label());
                            }
                        });
                    scope_combo.response.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "清理范围")
                    });
                    let amount = dialog.selected_bucket();
                    ui.add_space(theme.sizes.space_s);
                    ui.label(
                        RichText::new(format!(
                            "将清理 {} 个附件，释放 {}",
                            amount.file_count,
                            format_bytes(amount.bytes)
                        ))
                        .size(theme.font_body())
                        .color(theme.colors.text),
                    );
                    if amount.file_count == 0 {
                        ui.label(
                            RichText::new("该范围没有可清理的附件。")
                                .size(theme.font_small())
                                .color(theme.colors.muted),
                        );
                    }
                    controls.confirm_enabled = amount.file_count > 0;
                    ui.add_space(theme.sizes.space_xs);
                    ui.label(
                        RichText::new("清理不可恢复，且所有设备生效；旧消息仍保留原附件卡。")
                            .size(theme.font_small())
                            .color(theme.colors.muted),
                    );
                });
            if outcome.closed || outcome.buttons.cancel_clicked() {
                Some(AttachmentCleanupDialogAction::Close)
            } else if outcome.buttons.confirm_clicked() && dialog.selected_bucket().file_count > 0 {
                Some(AttachmentCleanupDialogAction::RequestConfirmation)
            } else {
                None
            }
        }
        AttachmentCleanupPhase::Confirming => {
            let amount = dialog.selected_bucket();
            let outcome = ModalFrame::new("pod_attachment_cleanup_modal", "确认清理服务器附件")
                .confirm_label("确认清理")
                .confirm_style(ActionStyle::Danger)
                .show(ctx, theme, |ui, _controls| {
                    ui.label(
                        RichText::new(format!(
                            "将删除 {} 个附件（{}），不可恢复，且所有设备生效",
                            amount.file_count,
                            format_bytes(amount.bytes)
                        ))
                        .size(theme.font_body())
                        .color(theme.colors.text),
                    );
                    ui.label(
                        RichText::new("只清理已发送附件（不含上传中/待发）")
                            .size(theme.font_small())
                            .color(theme.colors.muted),
                    );
                });
            if outcome.closed || outcome.buttons.cancel_clicked() {
                Some(AttachmentCleanupDialogAction::BackToSelection)
            } else if outcome.buttons.confirm_clicked() {
                Some(AttachmentCleanupDialogAction::SubmitCleanup)
            } else {
                None
            }
        }
        AttachmentCleanupPhase::Submitting => {
            let _outcome = ModalFrame::new("pod_attachment_cleanup_modal", "清理服务器附件")
                .not_closable()
                .confirm_label("清理中…")
                .confirm_style(ActionStyle::Accent)
                .confirm_enabled(false)
                .cancel_enabled(false)
                .show(ctx, theme, |ui, _controls| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new("正在清理服务器附件，请稍候…")
                                .size(theme.font_body())
                                .color(theme.colors.text),
                        );
                    });
                });
            None
        }
        AttachmentCleanupPhase::SubmitError(message) => {
            let outcome = ModalFrame::new("pod_attachment_cleanup_modal", "清理服务器附件")
                .confirm_label("重试")
                .confirm_style(ActionStyle::Accent)
                .show(ctx, theme, |ui, _controls| {
                    ui.label(
                        RichText::new("清理未完成。")
                            .size(theme.font_body())
                            .color(theme.colors.text),
                    );
                    error_label(ui, theme, &message);
                    ui.label(
                        RichText::new("可重试，或取消关闭弹窗。")
                            .size(theme.font_small())
                            .color(theme.colors.muted),
                    );
                });
            if outcome.closed || outcome.buttons.cancel_clicked() {
                Some(AttachmentCleanupDialogAction::Close)
            } else if outcome.buttons.confirm_clicked() {
                Some(AttachmentCleanupDialogAction::RetryCleanup)
            } else {
                None
            }
        }
    }
}

/// 「清理服务器附件」弹窗入口（app 每帧最后统一绘制；设置页入口先走 preview loading）。
pub fn attachment_cleanup_modal(ctx: &egui::Context, app: &mut PodApp) {
    let Some(mut dialog) = app.attachment_cleanup.take() else {
        return;
    };
    let theme = app.theme.clone();
    match attachment_cleanup_dialog(ctx, &theme, &mut dialog) {
        Some(AttachmentCleanupDialogAction::Close) => app.cancel_attachment_cleanup(),
        Some(AttachmentCleanupDialogAction::BackToSelection) => {
            app.attachment_cleanup = Some(dialog);
            app.back_to_attachment_cleanup_selection();
        }
        Some(AttachmentCleanupDialogAction::RetryPreview) => {
            app.cancel_attachment_cleanup();
            app.start_attachment_cleanup_preview();
        }
        Some(AttachmentCleanupDialogAction::RequestConfirmation) => {
            app.attachment_cleanup = Some(dialog);
            app.confirm_attachment_cleanup_selection();
        }
        Some(AttachmentCleanupDialogAction::SubmitCleanup) => {
            let scope = dialog.scope;
            app.attachment_cleanup = Some(dialog);
            app.submit_attachment_cleanup(scope);
        }
        Some(AttachmentCleanupDialogAction::RetryCleanup) => {
            app.attachment_cleanup = Some(dialog);
            app.retry_attachment_cleanup_submit();
        }
        None => app.attachment_cleanup = Some(dialog),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::dialog::{NumericConfirm, test_support};

    /// 清空本机数据弹窗状态（已迁移到 `ui::dialog` 组件；行为与抽取前一致）。
    fn dialog() -> ClearLocalDataDialog {
        ClearLocalDataDialog {
            confirm: NumericConfirm::new("012345"),
            error: None,
        }
    }

    /// 无头跑一帧：返回本帧动作 + 确认按钮中心。
    fn frame(
        ctx: &egui::Context,
        theme: &ThemeTokens,
        events: Vec<egui::Event>,
        dialog: &mut ClearLocalDataDialog,
    ) -> (Option<ClearLocalDataAction>, Option<egui::Pos2>) {
        let (action, output) = test_support::run(ctx, events, |ui| {
            clear_local_data_dialog(ui.ctx(), theme, dialog)
        });
        let button = test_support::text_center(&output, "确认清空本机数据");
        output.drop_without_applying_deltas();
        (action, button)
    }

    /// 在确认按钮上点击两帧，返回本帧动作。
    fn click_confirm(
        ctx: &egui::Context,
        theme: &ThemeTokens,
        pos: egui::Pos2,
        dialog: &mut ClearLocalDataDialog,
    ) -> Option<ClearLocalDataAction> {
        let (action, output) = test_support::click(ctx, pos, |ui| {
            clear_local_data_dialog(ui.ctx(), theme, dialog)
        });
        output.drop_without_applying_deltas();
        action
    }

    /// 清空数据弹窗：渲染不 panic；Esc/点遮罩 = 取消（不执行删除）。
    ///
    /// 注：egui `ModalResponse::should_close()` 的 Esc 判定依赖「上一帧是最上层 modal」，
    /// 所以先跑一帧建立 modal layer，再在下一帧按 Esc。
    #[test]
    fn clear_local_data_dialog_escape_cancels() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let mut dialog = dialog();
        let (first, _) = frame(&ctx, &theme, Vec::new(), &mut dialog);
        assert_eq!(first, None, "无输入/无点击不产生动作");
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (action, _) = frame(&ctx, &theme, vec![escape], &mut dialog);
        assert_eq!(
            action,
            Some(ClearLocalDataAction::Cancel),
            "Esc 必须视为取消"
        );
        // 错误条存在时同样可绘制（错误由 app 在确认后写入）。
        dialog.error = Some("确认码不一致：请输入界面上显示的 6 位数字（012345）".to_owned());
        let (action, _) = frame(&ctx, &theme, Vec::new(), &mut dialog);
        assert_eq!(action, None, "无输入/无点击不产生动作");
    }

    /// 清空数据弹窗：点「确认清空本机数据」产生 Confirm（校验/删除仍在 app，保持一致）。
    #[test]
    fn clear_local_data_dialog_confirm_click_reports_confirm() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let mut dialog = dialog();
        // 首帧预热：egui `Area`（模态）首帧只产生占位形状，第二帧才有文字/真实布局。
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            let _ = clear_local_data_dialog(ui.ctx(), &theme, &mut dialog);
        });
        output.drop_without_applying_deltas();
        // 输入不一致也照样把动作交给 app（app 负责显示错误并保留弹窗，行为不变）。
        dialog.confirm.input = "654321".to_owned();
        let (_, button) = frame(&ctx, &theme, Vec::new(), &mut dialog);
        let button = button.expect("确认按钮必须绘制");
        assert_eq!(
            click_confirm(&ctx, &theme, button, &mut dialog),
            Some(ClearLocalDataAction::Confirm)
        );
        // 输入一致：同样产生 Confirm。
        dialog.confirm.input = "012345".to_owned();
        let (_, button) = frame(&ctx, &theme, Vec::new(), &mut dialog);
        let button = button.expect("确认按钮必须绘制");
        assert_eq!(
            click_confirm(&ctx, &theme, button, &mut dialog),
            Some(ClearLocalDataAction::Confirm)
        );
        assert!(dialog.confirm.matches());
    }

    // -----------------------------------------------------------------
    // M4 §3.1/§6：信任设备命名 + 删除已吊销设备（普通二次确认）
    // -----------------------------------------------------------------

    fn trust_device(
        device_id: &str,
        name: &str,
        current: bool,
        revoked: bool,
    ) -> pod_core::net::DeviceInfo {
        pod_core::net::DeviceInfo {
            device_id: device_id.to_owned(),
            name: name.to_owned(),
            platform: Some("windows".to_owned()),
            created_at: 0,
            last_seen_at: None,
            current,
            revoked_at: revoked.then_some(1_766_580_000_000),
            roles: vec![pod_core::protocol::types::Role::App],
            fingerprint: "0123456789abcdef".to_owned(),
        }
    }

    fn trust_texts(output: &egui::FullOutput) -> Vec<String> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    fn run_trust(
        ctx: &egui::Context,
        theme: &ThemeTokens,
        devices: &[pod_core::net::DeviceInfo],
        pending: Option<&str>,
        events: Vec<egui::Event>,
    ) -> (Option<SettingsAction>, egui::FullOutput) {
        test_support::run(ctx, events, |ui| {
            trust_section(ui, theme, true, false, None, &[], devices, pending)
        })
    }

    /// 信任设备分节：待批准请求单列；非当前已吊销设备才有「删除已吊销设备」；
    /// 点击 → RequestPurgeDevice；确认步 → 确认删除 → ConfirmPurgeDevice；取消 → Cancel。
    #[test]
    fn trust_section_purge_confirm_flow() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let devices = vec![
            trust_device("d1", "Windows 桌面", true, false),
            trust_device("d2", "旧手机", false, true),
            trust_device("d3", "备用机", false, false),
        ];

        // 首帧预热（主题应用后首帧不产生文字绘制）。
        let (_, output) = run_trust(&ctx, &theme, &devices, None, Vec::new());
        output.drop_without_applying_deltas();
        let (_, output) = run_trust(&ctx, &theme, &devices, None, Vec::new());
        let texts = trust_texts(&output);
        let joined = texts.join("\n");
        assert!(joined.contains("待批准请求"), "待批准请求需单列：{joined}");
        assert!(joined.contains("没有待批准请求。"), "空态文案：{joined}");
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.as_str() == "删除已吊销设备")
                .count(),
            1,
            "只有已吊销的非当前设备 d2 才显示「删除已吊销设备」：{texts:?}"
        );
        assert_eq!(
            texts.iter().filter(|text| text.as_str() == "吊销").count(),
            1,
            "只有未吊销的非当前设备 d3 显示「吊销」：{texts:?}"
        );
        let delete_pos = test_support::text_center(&output, "删除已吊销设备").expect("删除按钮");
        output.drop_without_applying_deltas();

        let (action, output) = test_support::click(&ctx, delete_pos, |ui| {
            trust_section(ui, &theme, true, false, None, &[], &devices, None)
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(SettingsAction::RequestPurgeDevice("d2".to_owned())),
            "点「删除已吊销设备」只进入普通二次确认（不直接发命令）"
        );

        // 确认步：显示二次确认文案 + 取消 / 确认删除（无数字确认）。
        let (_, output) = run_trust(&ctx, &theme, &devices, Some("d2"), Vec::new());
        output.drop_without_applying_deltas();
        let (_, output) = run_trust(&ctx, &theme, &devices, Some("d2"), Vec::new());
        let texts = trust_texts(&output);
        let joined = texts.join("\n");
        assert!(
            joined.contains("确认永久删除已吊销设备 d2？"),
            "必须显示普通二次确认文案：{joined}"
        );
        assert!(
            joined.contains("历史消息保留，不可恢复"),
            "确认文案应说明保留历史/不可恢复：{joined}"
        );
        assert!(
            !joined.contains("6 位数字"),
            "删除已吊销设备是普通确认，不要求数字确认：{joined}"
        );
        let confirm_pos = test_support::text_center(&output, "确认删除").expect("确认删除按钮");
        let cancel_pos = test_support::text_center(&output, "取消").expect("取消按钮");
        output.drop_without_applying_deltas();

        let (action, output) = test_support::click(&ctx, confirm_pos, |ui| {
            trust_section(ui, &theme, true, false, None, &[], &devices, Some("d2"))
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(SettingsAction::ConfirmPurgeDevice("d2".to_owned())),
            "点「确认删除」→ ConfirmPurgeDevice（app 入队 UiCommand::PurgeDevice）"
        );
        let (action, output) = test_support::click(&ctx, cancel_pos, |ui| {
            trust_section(ui, &theme, true, false, None, &[], &devices, Some("d2"))
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(SettingsAction::CancelPurgeDevice),
            "点「取消」→ CancelPurgeDevice（不删除）"
        );
    }

    /// 待批准摘要只展示指纹（本地重算值），不再带 6 位入网验证码。
    #[test]
    fn trust_section_pending_summary_shows_fingerprint_not_code() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let key = pod_core::crypto::DeviceKey::from_seed([7_u8; 32]);
        let request = pod_core::net::DeviceRequestStatus {
            request_id: "dr1".to_owned(),
            state: "pending".to_owned(),
            device_id: "d2".to_owned(),
            new_device_pubkey: key.public_key_base64url(),
            device_name: "Windows 桌面".to_owned(),
            platform: Some("windows".to_owned()),
            fingerprint: pod_core::crypto::recovery_fingerprint(key.public_key()),
            roles: vec![pod_core::protocol::types::Role::App],
            expires_at: 10_000,
            created_at: 1_000,
        };
        let run = |events: Vec<egui::Event>| {
            test_support::run(&ctx, events, |ui| {
                trust_section(
                    ui,
                    &theme,
                    true,
                    false,
                    None,
                    std::slice::from_ref(&request),
                    &[],
                    None,
                )
            })
        };
        let (_, output) = run(Vec::new());
        output.drop_without_applying_deltas();
        let (_, output) = run(Vec::new());
        let joined = trust_texts(&output).join("\n");
        output.drop_without_applying_deltas();
        assert!(
            joined.contains("待批准请求：d2 · Windows 桌面 · windows · app · 指纹 "),
            "待批准摘要应保留设备/角色/指纹：{joined}"
        );
        assert!(
            joined.contains(&request.fingerprint),
            "待批准摘要必须展示完整指纹：{joined}"
        );
        assert!(
            !joined.contains("验证码"),
            "待批准摘要不得再显示/提验证码：{joined}"
        );
    }

    /// 仅 `current && 未吊销` 的设备行显示「重命名」；点击只产生 RenameDevice（不直接发命令）。
    #[test]
    fn trust_section_rename_only_on_current_unrevoked_device() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let devices = vec![
            trust_device("d1", "我的桌面", true, false),
            trust_device("d2", "备用机", false, false),
            trust_device("d3", "旧手机", false, true),
            trust_device("d4", "已吊销的当前设备", true, true),
        ];
        let (_, output) = run_trust(&ctx, &theme, &devices, None, Vec::new());
        output.drop_without_applying_deltas();
        let (_, output) = run_trust(&ctx, &theme, &devices, None, Vec::new());
        let texts = trust_texts(&output);
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.as_str() == "重命名")
                .count(),
            1,
            "只有当前且未吊销的 d1 显示「重命名」：{texts:?}"
        );
        let rename_pos = test_support::text_center(&output, "重命名").expect("重命名按钮");
        output.drop_without_applying_deltas();
        let (action, output) = test_support::click(&ctx, rename_pos, |ui| {
            trust_section(ui, &theme, true, false, None, &[], &devices, None)
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(SettingsAction::RenameDevice("d1".to_owned())),
            "点击当前设备「重命名」→ 打开弹窗（只传当前设备 id）"
        );
    }

    fn run_rename(
        ctx: &egui::Context,
        theme: &ThemeTokens,
        dialog: &mut DeviceRenameDialog,
        events: Vec<egui::Event>,
    ) -> (Option<DeviceRenameAction>, egui::FullOutput) {
        test_support::run(ctx, events, |ui| {
            device_rename_dialog(ui.ctx(), theme, dialog)
        })
    }

    /// 「重命名当前设备」弹窗：预填当前名字；保存/取消/Esc；在途禁用且 Esc 忽略；错误条保留输入。
    #[test]
    fn rename_dialog_prefill_submit_cancel_busy_and_error() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let mut dialog = DeviceRenameDialog::for_current("d1", "旧设备名");
        for _ in 0..2 {
            let (action, output) = run_rename(&ctx, &theme, &mut dialog, Vec::new());
            output.drop_without_applying_deltas();
            assert_eq!(action, None);
        }
        let (_, output) = run_rename(&ctx, &theme, &mut dialog, Vec::new());
        let texts = trust_texts(&output);
        let joined = texts.join("\n");
        assert!(joined.contains("重命名当前设备"), "{joined}");
        assert!(
            joined.contains("旧设备名"),
            "弹窗必须预填当前设备名：{joined}"
        );
        assert!(joined.contains("仅当前设备 d1 可重命名"), "{joined}");
        assert!(!joined.contains("吊销"), "重命名弹窗不是吊销确认：{joined}");
        let save_pos = test_support::text_center(&output, "保存").expect("保存按钮");
        let cancel_pos = test_support::text_center(&output, "取消").expect("取消按钮");
        output.drop_without_applying_deltas();

        let (action, output) = test_support::click(&ctx, save_pos, |ui| {
            device_rename_dialog(ui.ctx(), &theme, &mut dialog)
        });
        output.drop_without_applying_deltas();
        assert_eq!(action, Some(DeviceRenameAction::Save), "点「保存」→ Save");
        let (action, output) = test_support::click(&ctx, cancel_pos, |ui| {
            device_rename_dialog(ui.ctx(), &theme, &mut dialog)
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(DeviceRenameAction::Cancel),
            "点「取消」→ Cancel"
        );

        let escape = vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        let (action, output) = run_rename(&ctx, &theme, &mut dialog, escape.clone());
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(DeviceRenameAction::Cancel),
            "Esc → Cancel（不保存）"
        );

        // 在途：按钮「保存中…」禁用，Esc/遮罩忽略（保留弹窗等待回包）。
        dialog.submitting = true;
        for _ in 0..2 {
            let (action, output) = run_rename(&ctx, &theme, &mut dialog, Vec::new());
            output.drop_without_applying_deltas();
            assert_eq!(action, None);
        }
        let (_, output) = run_rename(&ctx, &theme, &mut dialog, Vec::new());
        let busy_pos = test_support::text_center(&output, "保存中…").expect("保存中…按钮");
        assert!(test_support::text_center(&output, "保存").is_none());
        output.drop_without_applying_deltas();
        let (action, output) = test_support::click(&ctx, busy_pos, |ui| {
            device_rename_dialog(ui.ctx(), &theme, &mut dialog)
        });
        output.drop_without_applying_deltas();
        assert_eq!(action, None, "在途时保存按钮禁用");
        let (action, output) = run_rename(&ctx, &theme, &mut dialog, escape);
        output.drop_without_applying_deltas();
        assert_eq!(action, None, "在途时 Esc 不关闭弹窗");

        // 服务端失败回包：保留弹窗与输入、显示错误条。
        dialog.submitting = false;
        dialog.name = "新名字".to_owned();
        dialog.error = Some("重命名失败（invalid_device_name）：设备名需为 1–32 个字符".to_owned());
        let (_, output) = run_rename(&ctx, &theme, &mut dialog, Vec::new());
        let joined = trust_texts(&output).join("\n");
        output.drop_without_applying_deltas();
        assert!(
            joined.contains("invalid_device_name"),
            "错误条保留错误码：{joined}"
        );
        assert!(joined.contains("新名字"), "失败后保留用户输入：{joined}");
    }

    /// 设置→诊断「启用手动刷新功能」：标签绘制，点击按当前状态产生相反值动作。
    #[test]
    fn diagnostics_manual_refresh_toggle_emits_new_value() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        for _ in 0..2 {
            let (action, output) = test_support::run(&ctx, Vec::new(), |ui| {
                manual_refresh_toggle(ui, &theme, false)
            });
            output.drop_without_applying_deltas();
            assert_eq!(action, None, "无输入时不应产生开关动作");
        }
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            manual_refresh_toggle(ui, &theme, false)
        });
        let joined = trust_texts(&output).join("\n");
        assert!(
            joined.contains("启用手动刷新功能"),
            "缺少开关标签：{joined}"
        );
        let pos = test_support::text_center(&output, "启用手动刷新功能").expect("开关文字");
        output.drop_without_applying_deltas();

        let (action, output) =
            test_support::click(&ctx, pos, |ui| manual_refresh_toggle(ui, &theme, false));
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(SettingsAction::ManualRefreshEnabled(true)),
            "关闭时点击 → 请求开启"
        );
        let (action, output) =
            test_support::click(&ctx, pos, |ui| manual_refresh_toggle(ui, &theme, true));
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(SettingsAction::ManualRefreshEnabled(false)),
            "开启时点击 → 请求关闭"
        );
    }
    /// task-24 回归：设置页两个 ghost 组按钮在 disabled 时不得丢组宽。
    #[test]
    fn settings_disabled_ghost_group_buttons_keep_their_group_width() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        ctx.enable_accesskit();
        let snapshot = SettingsSnapshot {
            settings: crate::ui_prefs::UiSettings::default(),
            keymap: crate::input::KeyMap::default(),
            font_note: "系统默认字体".to_owned(),
            settings_status: "已保存".to_owned(),
            settings_write_failed: false,
            cache_label: "0 B".to_owned(),
            download_dir: "下载\\Pod".to_owned(),
            download_dir_custom: false,
            cache_clear_pending: false,
            server_attachments_usage: "已用 0 B / 配额 —（读取中或暂不可用）".to_owned(),
            server_attachments_enabled: true,
            demo_mode: false,
            authenticated: true,
            connection: "已连接".to_owned(),
            core_ready: true,
            protocol: Some(4),
            server_line: "https://pod.invalid".to_owned(),
            account_id: None,
            nickname: "测试用户".to_owned(),
            device_line: "Windows · 设备 d1".to_owned(),
            auto_login_line: "未保存".to_owned(),
            auto_login: false,
            key_line: "未保存".to_owned(),
            key_can_forget: false,
            key_forget_pending: false,
            trust_devices: Vec::new(),
            trust_requests: Vec::new(),
            trust_loading: false,
            trust_error: None,
            trust_purge_pending: None,
            data_dir: "data".to_owned(),
            log_line: "stderr".to_owned(),
        };
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1024.0, 5000.0),
                )),
                ..egui::RawInput::default()
            },
            |ui| {
                let _ = settings_sections(ui, &theme, &snapshot);
            },
        );
        let update = output
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("accesskit update");
        let width = |label: &str| -> f64 {
            let node = update
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some(label))
                .map(|(_, node)| node)
                .unwrap_or_else(|| panic!("accesskit node {label:?}"));
            let bounds = node.bounds().unwrap_or_else(|| panic!("bounds {label:?}"));
            bounds.x1 - bounds.x0
        };
        let download_rect = width("更改下载位置…");
        let reset_default_rect = width("恢复默认");
        let copy_id = width("复制设备 ID");
        let logout = width("登出");
        let forget_key = width("忘记本机密钥");
        let cleanup_button = width("清理服务器附件…");
        let cleanup_pos =
            test_support::text_center(&output, "清理服务器附件…").expect("cleanup entry");
        let texts = cleanup_texts(&output);
        assert!(texts.iter().any(|text| text == "服务器附件"));
        assert!(texts.iter().any(|text| text == "服务器附件用量"));
        assert!(
            texts
                .iter()
                .any(|text| text == &snapshot.server_attachments_usage),
            "服务器附件用量行应显示 usage 字符串：{texts:?}"
        );
        assert!(texts.iter().any(|text| text == "清理服务器附件…"));
        assert!(
            texts.iter().any(|text| text == "只清理已发送附件（不含上传中/待发）。清理不可恢复且所有设备生效；本地已下载缓存不受影响。"),
            "入口需说明只清已发送附件：{texts:?}"
        );
        output.drop_without_applying_deltas();
        assert_eq!(
            reset_default_rect, download_rect,
            "disabled 恢复默认保持组宽"
        );
        assert_eq!(forget_key, copy_id, "disabled 忘记本机密钥保持组宽");
        assert_eq!(logout, copy_id, "登出（enabled）同组宽");
        assert!(reset_default_rect > f64::from(theme.dialog_button_size().x));
        assert!(forget_key > f64::from(ButtonSize::Compact.min_width(&theme)));
        assert!(cleanup_button > f64::from(theme.dialog_button_size().x));

        // task-63：点「清理服务器附件…」只返回打开 preview 的动作（app 再入队 preview 命令）。
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 5000.0));
        let press = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(cleanup_pos),
                    egui::Event::PointerButton {
                        pos: cleanup_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..egui::RawInput::default()
            },
            |ui| {
                let _ = settings_sections(ui, &theme, &snapshot);
            },
        );
        press.drop_without_applying_deltas();
        let mut action = None;
        let release = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerButton {
                    pos: cleanup_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..egui::RawInput::default()
            },
            |ui| {
                action = settings_sections(ui, &theme, &snapshot);
            },
        );
        release.drop_without_applying_deltas();
        assert_eq!(action, Some(SettingsAction::OpenAttachmentCleanup));
    }

    // -----------------------------------------------------------------
    // task-63：设置→文件与缓存→服务器附件；清理预览/二次确认弹窗无头流程
    // -----------------------------------------------------------------

    fn cleanup_preview_fixture() -> pod_core::net::AttachmentCleanupPreview {
        pod_core::net::AttachmentCleanupPreview {
            cutoff_at: 1_797_000_000_000,
            buckets: vec![
                pod_core::net::AttachmentCleanupBucket {
                    scope: "older_than_7d".to_owned(),
                    file_count: 2,
                    bytes: 12_345,
                },
                pod_core::net::AttachmentCleanupBucket {
                    scope: "within_7d".to_owned(),
                    file_count: 1,
                    bytes: 678,
                },
                pod_core::net::AttachmentCleanupBucket {
                    scope: "all".to_owned(),
                    file_count: 3,
                    bytes: 13_023,
                },
            ],
            // usage 含 pending，故意 != all bucket（契约 §7）。
            usage: pod_core::net::AttachmentUsage {
                used_bytes: 14_000,
                quota_bytes: 1_073_741_824,
                file_count: 4,
            },
        }
    }

    fn cleanup_dialog() -> AttachmentCleanupDialog {
        AttachmentCleanupDialog::from_preview(cleanup_preview_fixture())
    }

    fn cleanup_frame(
        ctx: &egui::Context,
        theme: &ThemeTokens,
        dialog: &mut AttachmentCleanupDialog,
        events: Vec<egui::Event>,
    ) -> (Option<AttachmentCleanupDialogAction>, egui::FullOutput) {
        test_support::run(ctx, events, |ui| {
            attachment_cleanup_dialog(ui.ctx(), theme, dialog)
        })
    }

    fn cleanup_warm(
        ctx: &egui::Context,
        theme: &ThemeTokens,
        dialog: &mut AttachmentCleanupDialog,
    ) {
        for _ in 0..2 {
            let (_, output) = cleanup_frame(ctx, theme, dialog, Vec::new());
            output.drop_without_applying_deltas();
        }
    }

    fn cleanup_texts(output: &egui::FullOutput) -> Vec<String> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    fn escape_event() -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn attachment_cleanup_selecting_defaults_and_scope_switch_uses_server_bucket() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        ctx.enable_accesskit();
        let mut dialog = cleanup_dialog();
        // AccessKit 的 update 是增量的：跨几帧 union labels（模态首帧仅布局，不含全部节点）。
        let mut labels: Vec<String> = Vec::new();
        let mut roles: Vec<egui::Role> = Vec::new();
        for _ in 0..4 {
            let (_, frame) = cleanup_frame(&ctx, &theme, &mut dialog, Vec::new());
            if let Some(update) = frame.platform_output.accesskit_update.as_ref() {
                roles.extend(update.nodes.iter().map(|(_, node)| node.role()));
                labels.extend(
                    update
                        .nodes
                        .iter()
                        .filter_map(|(_, node)| node.label().map(str::to_owned)),
                );
            }
            frame.drop_without_applying_deltas();
        }
        let (action, output) = cleanup_frame(&ctx, &theme, &mut dialog, Vec::new());
        let texts = cleanup_texts(&output);
        assert_eq!(action, None);
        assert!(
            labels.iter().any(|label| label == "清理服务器附件"),
            "modal title a11y: {labels:?}"
        );
        assert!(
            labels.iter().any(|label| label == "清理范围"),
            "combo a11y label: {labels:?}"
        );
        assert!(
            roles.contains(&egui::Role::Dialog),
            "modal root role=Dialog：{roles:?}"
        );
        assert!(
            roles.contains(&egui::Role::ComboBox),
            "scope role=ComboBox：{roles:?}"
        );
        assert!(
            texts.iter().any(|text| text == "清理服务器附件"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "清理范围"),
            "选择框应有可读标签：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "7 天外"),
            "默认选中 7 天外：{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text == "只清理已发送附件（不含上传中/待发）"),
            "必须说明只清已发送附件：{texts:?}"
        );
        let older_line = format!("将清理 2 个附件，释放 {}", format_bytes(12_345));
        assert!(
            texts.iter().any(|text| text == &older_line),
            "{older_line:?} missing: {texts:?}"
        );
        let scope_pos = test_support::text_center(&output, "7 天外").expect("7 天外 selected_text");
        output.drop_without_applying_deltas();

        // 打开单选下拉：必须出现另两个范围选项（非 checkbox 状态）。
        let (_, opened) = test_support::click(&ctx, scope_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut dialog)
        });
        opened.drop_without_applying_deltas();
        let (_, popup) = cleanup_frame(&ctx, &theme, &mut dialog, Vec::new());
        let popup_texts = cleanup_texts(&popup);
        assert!(
            popup_texts.iter().any(|text| text == "7 天内"),
            "{popup_texts:?}"
        );
        assert!(
            popup_texts.iter().any(|text| text == "全部"),
            "{popup_texts:?}"
        );
        let within_pos = test_support::text_center(&popup, "7 天内").expect("7 天内 option");
        popup.drop_without_applying_deltas();
        let (_, chosen) = test_support::click(&ctx, within_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut dialog)
        });
        chosen.drop_without_applying_deltas();
        assert_eq!(
            dialog.scope,
            AttachmentCleanupScope::Within7d,
            "下拉应单选切换 scope"
        );
        let (_, switched) = cleanup_frame(&ctx, &theme, &mut dialog, Vec::new());
        let switched_texts = cleanup_texts(&switched);
        let within_line = format!("将清理 1 个附件，释放 {}", format_bytes(678));
        assert!(
            switched_texts.iter().any(|text| text == &within_line),
            "{within_line:?}: {switched_texts:?}"
        );
        switched.drop_without_applying_deltas();
    }

    #[test]
    fn attachment_cleanup_zero_bucket_disables_primary_button() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let mut preview = cleanup_preview_fixture();
        preview.buckets[0].file_count = 0;
        preview.buckets[0].bytes = 0;
        let mut dialog = AttachmentCleanupDialog::from_preview(preview);
        cleanup_warm(&ctx, &theme, &mut dialog);
        let (_, output) = cleanup_frame(&ctx, &theme, &mut dialog, Vec::new());
        let texts = cleanup_texts(&output);
        assert!(
            texts.iter().any(|text| text == "将清理 0 个附件，释放 0 B"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "该范围没有可清理的附件。"),
            "{texts:?}"
        );
        let mut primary_pos = test_support::text_center(&output, "清理…");
        output.drop_without_applying_deltas();
        if primary_pos.is_none() {
            // disabled 按钮文字可能被 egui 省略；用默认 bucket 场景的按钮位置兜底不可取，直接报错。
            panic!("disabled 清理… 按钮应仍绘制（灰字），以便确认禁用态");
        }
        let pos = primary_pos.take().unwrap();
        let (action, clicked) = test_support::click(&ctx, pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut dialog)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, None, "count==0 时主按钮禁用，点击不能进入确认");
        assert_eq!(dialog.phase, AttachmentCleanupPhase::Selecting);
    }

    #[test]
    fn attachment_cleanup_confirm_flow_and_cancel_escape_have_no_side_effect() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let mut dialog = cleanup_dialog();
        cleanup_warm(&ctx, &theme, &mut dialog);
        let (_, output) = cleanup_frame(&ctx, &theme, &mut dialog, Vec::new());
        let main_pos = test_support::text_center(&output, "清理…").expect("清理… primary");
        let cancel_pos = test_support::text_center(&output, "取消").expect("取消 primary");
        output.drop_without_applying_deltas();
        let (action, clicked) = test_support::click(&ctx, cancel_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut dialog)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(AttachmentCleanupDialogAction::Close),
            "Selecting 取消只关闭弹窗（无副作用）"
        );
        let (action, clicked) = test_support::click(&ctx, main_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut dialog)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(AttachmentCleanupDialogAction::RequestConfirmation)
        );

        dialog.phase = AttachmentCleanupPhase::Confirming;
        cleanup_warm(&ctx, &theme, &mut dialog);
        let (_, confirm) = cleanup_frame(&ctx, &theme, &mut dialog, Vec::new());
        let confirm_texts = cleanup_texts(&confirm);
        let warning = format!(
            "将删除 2 个附件（{}），不可恢复，且所有设备生效",
            format_bytes(12_345)
        );
        assert!(
            confirm_texts.iter().any(|text| text == &warning),
            "{warning:?}: {confirm_texts:?}"
        );
        assert!(
            confirm_texts.iter().any(|text| text == "确认清理"),
            "{confirm_texts:?}"
        );
        let confirm_pos = test_support::text_center(&confirm, "确认清理").expect("确认清理");
        let cancel_pos = test_support::text_center(&confirm, "取消").expect("取消");
        confirm.drop_without_applying_deltas();

        let (action, clicked) = test_support::click(&ctx, confirm_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut dialog)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, Some(AttachmentCleanupDialogAction::SubmitCleanup));

        let (action, clicked) = test_support::click(&ctx, cancel_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut dialog)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, Some(AttachmentCleanupDialogAction::BackToSelection));

        dialog.phase = AttachmentCleanupPhase::Confirming;
        cleanup_warm(&ctx, &theme, &mut dialog);
        let (action, escaped) = cleanup_frame(&ctx, &theme, &mut dialog, vec![escape_event()]);
        escaped.drop_without_applying_deltas();
        assert_eq!(action, Some(AttachmentCleanupDialogAction::BackToSelection));
    }

    #[test]
    fn attachment_cleanup_submitting_locks_buttons_and_escape() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let mut dialog = cleanup_dialog();
        dialog.phase = AttachmentCleanupPhase::Submitting;
        dialog.submit_request = Some(77);
        cleanup_warm(&ctx, &theme, &mut dialog);
        for _ in 0..2 {
            let (action, output) = cleanup_frame(&ctx, &theme, &mut dialog, Vec::new());
            let texts = cleanup_texts(&output);
            assert_eq!(action, None);
            assert!(
                texts
                    .iter()
                    .any(|text| text == "正在清理服务器附件，请稍候…"),
                "{texts:?}"
            );
            assert!(
                texts.iter().any(|text| text == "清理中…"),
                "loading 文案：{texts:?}"
            );
            let busy_pos = test_support::text_center(&output, "清理中…").expect("清理中… button");
            output.drop_without_applying_deltas();
            let (action, clicked) = test_support::click(&ctx, busy_pos, |ui| {
                attachment_cleanup_dialog(ui.ctx(), &theme, &mut dialog)
            });
            clicked.drop_without_applying_deltas();
            assert_eq!(action, None, "Submitting 点击主按钮不得重复提交");
        }
        let (action, escaped) = cleanup_frame(&ctx, &theme, &mut dialog, vec![escape_event()]);
        escaped.drop_without_applying_deltas();
        assert_eq!(action, None, "Submitting 不可 Esc 关闭（not_closable）");
    }

    #[test]
    fn attachment_cleanup_loading_and_errors_offer_retry_or_cancel() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);

        let mut loading = AttachmentCleanupDialog::loading_preview(Some(5));
        cleanup_warm(&ctx, &theme, &mut loading);
        let (_, output) = cleanup_frame(&ctx, &theme, &mut loading, Vec::new());
        let texts = cleanup_texts(&output);
        assert!(
            texts.iter().any(|text| text == "正在获取可清理附件…"),
            "{texts:?}"
        );
        let cancel_pos = test_support::text_center(&output, "取消").expect("loading 取消");
        output.drop_without_applying_deltas();
        let (action, clicked) = test_support::click(&ctx, cancel_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut loading)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(AttachmentCleanupDialogAction::Close),
            "loading 取消无副作用"
        );

        let mut preview_error =
            AttachmentCleanupDialog::preview_error("获取清理预览失败：network down");
        cleanup_warm(&ctx, &theme, &mut preview_error);
        let (_, output) = cleanup_frame(&ctx, &theme, &mut preview_error, Vec::new());
        let texts = cleanup_texts(&output);
        assert!(
            texts.iter().any(|text| text.contains("获取清理预览失败")),
            "{texts:?}"
        );
        let retry_pos = test_support::text_center(&output, "重试").expect("preview 重试");
        let cancel_pos = test_support::text_center(&output, "取消").expect("preview 取消");
        output.drop_without_applying_deltas();
        let (action, clicked) = test_support::click(&ctx, retry_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut preview_error)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, Some(AttachmentCleanupDialogAction::RetryPreview));
        let (action, clicked) = test_support::click(&ctx, cancel_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut preview_error)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, Some(AttachmentCleanupDialogAction::Close));

        let mut submit_error = cleanup_dialog();
        submit_error.phase =
            AttachmentCleanupPhase::SubmitError("清理服务器附件失败：network down".to_owned());
        cleanup_warm(&ctx, &theme, &mut submit_error);
        let (_, output) = cleanup_frame(&ctx, &theme, &mut submit_error, Vec::new());
        let texts = cleanup_texts(&output);
        assert!(
            texts.iter().any(|text| text.contains("清理服务器附件失败")),
            "{texts:?}"
        );
        let retry_pos = test_support::text_center(&output, "重试").expect("submit 重试");
        let cancel_pos = test_support::text_center(&output, "取消").expect("submit 取消");
        output.drop_without_applying_deltas();
        let (action, clicked) = test_support::click(&ctx, retry_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut submit_error)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, Some(AttachmentCleanupDialogAction::RetryCleanup));
        let (action, clicked) = test_support::click(&ctx, cancel_pos, |ui| {
            attachment_cleanup_dialog(ui.ctx(), &theme, &mut submit_error)
        });
        clicked.drop_without_applying_deltas();
        assert_eq!(action, Some(AttachmentCleanupDialogAction::Close));
    }
}
