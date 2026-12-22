//! 「Pod系统」本地只读会话的 egui 视图 + 全局「新设备请求」弹窗（M4 契约 §4.2）。
//!
//! - [`detail`]：整页只读视图（头像 + 蓝色「Pod系统」标题 + 通知卡片；**无输入框/不可发送**）；
//! - [`device_request_modal`]：不依赖当前页面的全局弹窗（设置页外也可见；Esc = 稍后处理）；
//! - [`device_request_dialog`]：纯绘制弹窗入口（无头单测：指纹不一致禁批准 / 批准 / 拒绝 / Esc）；
//! - 指纹核对与设置页同一口径：由 pending 公钥本地重算（`verify_pending_fingerprint`）。
//!
//! 分层：只做绘制 + 本地纯逻辑；业务动作在 `crate::app::pod_system_actions` 的
//! `approve_device_request` / `reject_device_request` / dismiss；本模块不出现 HTTP/SQL。

use std::time::Duration;

use eframe::egui::{self, Color32, RichText};

use crate::app::PodApp;
use crate::pod_system::{self, NoticeState, PodSystemNotice, verify_pending_fingerprint};
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};
use crate::ui::dialog::{ActionStyle, ModalFrame, error_label};

/// 「Pod系统」详情页本帧动作（绘制结束后由 [`detail`] 应用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PodSystemAction {
    /// 批准指定待批准请求。
    Approve(String),
    /// 拒绝指定待批准请求。
    Reject(String),
    /// 清空本机历史记录（已批准/已拒绝/已过期等；只保留待批准）。
    ClearHistory,
}

/// 全局「新设备请求」弹窗的本帧动作（纯绘制入口返回值）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceRequestDialogAction {
    /// 点「批准」（仅在指纹本地重算一致且非在途时可用）。
    Approve(String),
    /// 点「拒绝」（不需要指纹一致；拒绝是安全选择）。
    Reject(String),
    /// Esc / 点击遮罩 / 关闭：稍后处理（pending 仍保留在「Pod系统」与设置页）。
    Dismiss,
}

/// 全局「新设备请求」弹窗的只读模型（便于无头单测；不依赖 `PodApp`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRequestDialog {
    /// 请求 id（`dr{n}`；动作回传用）。
    pub request_id: String,
    /// 设备名（未同步时显示「设备名同步中…」）。
    pub device_name: String,
    /// 预分配设备 id。
    pub device_id: String,
    /// 平台展示串。
    pub platform: String,
    /// 角色展示串（`app+harness`）。
    pub roles: String,
    /// 本地重算后的完整 16 位十六进制指纹（展示用；不截断）。
    pub shown_fingerprint: String,
    /// 本地重算指纹是否与服务端声明一致（不一致 → 禁用批准）。
    pub fingerprint_matches: bool,
    /// 有效期文案（`有效期：…`）。
    pub expiry: String,
    /// 批准/拒绝在途（按钮置灰，避免重复提交）。
    pub busy: bool,
    /// 信任操作错误条（来自 `trust_error`；成功/刷新后清空）。
    pub error: Option<String>,
    /// 除当前请求外，另有多少个待批准请求（提示去「Pod系统」/设置页查看）。
    pub pending_others: usize,
}

/// 读取内嵌的「Pod系统」头像并上传 egui 纹理（启动时调用一次）。
///
/// 资源：`assets/pod_system_avatar.png`（512×512 RGBA，深色圆角方 + 透明四角；不要着色）。
/// 解码/上传失败返回 `None` → 调用方回退圆形文字头像。
#[must_use]
pub fn load_avatar_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let bytes: &'static [u8] = include_bytes!("../../assets/pod_system_avatar.png");
    let image = crate::attachments::decode_image(bytes).ok()?;
    let color = egui::ColorImage::from_rgba_unmultiplied(
        [image.width as usize, image.height as usize],
        &image.rgba,
    );
    Some(ctx.load_texture("pod-system-avatar", color, egui::TextureOptions::LINEAR))
}

/// 画一个圆角方形头像（图片缺失时回退到既有圆形文字头像）。
fn paint_avatar(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    texture: Option<&egui::TextureHandle>,
    size: f32,
) {
    let colors = theme.colors;
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    if let Some(texture) = texture {
        ui.painter().image(
            texture.id(),
            rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        return;
    }
    ui.painter()
        .circle_filled(rect.center(), size / 2.0, colors.avatar_bg);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "P",
        egui::FontId::proportional(if size > 24.0 {
            theme.font_body()
        } else {
            theme.font_small()
        }),
        colors.avatar_text,
    );
}

fn state_color(state: NoticeState, colors: &crate::theme::Colors) -> Color32 {
    match state {
        NoticeState::Pending => colors.warning,
        NoticeState::Approved => colors.success,
        NoticeState::Rejected => colors.danger,
        NoticeState::Expired | NoticeState::Invalidated | NoticeState::Ended => colors.muted,
    }
}

fn info_line(ui: &mut egui::Ui, theme: &ThemeTokens, label: &str, value: &str) {
    let colors = theme.colors;
    let sizes = theme.sizes;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = sizes.space_s;
        ui.label(
            RichText::new(label)
                .size(theme.font_small())
                .color(colors.muted),
        );
        ui.add(
            egui::Label::new(
                RichText::new(value)
                    .size(theme.font_small())
                    .color(colors.text),
            )
            .wrap(),
        );
    });
}

/// Pod系统详情 header frame（task-32）：与普通 chat 顶栏/消息区同底色，无独立灰底、无圆角。
/// 只保留原内边距（space_m, space_xs）；Panel::top 的 exact_size(bar_top_height) 不变，
/// 因而顶部线与会话列表头/chat header 对齐（同一 shell 几何）。
fn pod_system_header_frame(theme: &ThemeTokens) -> egui::Frame {
    let sizes = theme.sizes;
    egui::Frame::new()
        .fill(theme.colors.bg)
        .inner_margin(theme.margin(sizes.space_m, sizes.space_xs))
}

/// Pod系统只读 footer frame（task-32）：同 colors.bg、去掉大圆角；保留原内边距与只读文案。
fn pod_system_footer_frame(theme: &ThemeTokens) -> egui::Frame {
    let sizes = theme.sizes;
    egui::Frame::new()
        .fill(theme.colors.bg)
        .inner_margin(theme.margin(sizes.space_s, sizes.space_s))
}

/// 「Pod系统」只读会话详情：头像 + 蓝色标题 + 通知卡片（待批准可操作；无输入框）。
///
/// 调用方：`ui::chat::detail` 在选中会话 `kind == ConversationKind::PodSystem` 时调用；
/// 本函数自行绘制 top/bottom panel 与 CentralPanel（与普通聊天详情同壳）。
pub fn detail(ui: &mut egui::Ui, app: &mut PodApp) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    let now_ms = crate::app::wall_now_ms();
    if app.pod_system.expire_due(now_ms) {
        app.sync_pod_system_conversation();
    }
    let avatar = app.pod_system_avatar.clone();
    let clearable_count = app.pod_system.clearable_count();
    let mut action: Option<PodSystemAction> = None;

    egui::Panel::top("pod_system_header")
        .exact_size(sizes.bar_top_height)
        .frame(pod_system_header_frame(&theme))
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                paint_avatar(ui, &theme, avatar.as_ref(), 26.0);
                ui.add_space(sizes.space_s);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(
                        RichText::new(pod_system::POD_SYSTEM_TITLE)
                            .size(theme.font_title())
                            .strong()
                            .color(colors.link),
                    );
                    ui.label(
                        RichText::new("本地系统通知 · 只读")
                            .size(theme.font_small())
                            .color(colors.muted),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let _ = crate::ui::menu_button::more_button(ui, &theme, |ui| {
                        let item = ui
                            .add_enabled(
                                clearable_count > 0,
                                buttons::button(
                                    &theme,
                                    ButtonKind::Danger,
                                    ButtonSize::Compact,
                                    "清空记录",
                                ),
                            )
                            .on_hover_text("清除本机历史中的已处理/已过期记录；不影响待批准请求");
                        if item.clicked() {
                            action = Some(PodSystemAction::ClearHistory);
                            ui.close();
                        }
                    });
                });
            });
        });

    egui::Panel::bottom("pod_system_readonly_footer")
        .frame(pod_system_footer_frame(&theme))
        .show(ui, |ui| {
            ui.label(
                RichText::new("「Pod系统」为本地合成只读通知，不可回复")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        });

    let notices = app.pod_system.notices_newest_first();
    let busy = app.device_request_busy;
    let trust_error = app.trust_error.clone();

    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(colors.bg))
        .show(ui, |ui| {
            ui.add_space(sizes.space_s);
            if let Some(error) = &trust_error {
                error_label(ui, &theme, error);
                ui.add_space(sizes.space_s);
            }
            if notices.is_empty() {
                ui.add_space(sizes.space_xl);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("暂无系统通知")
                            .size(theme.font_body())
                            .color(colors.muted),
                    );
                    ui.add_space(sizes.space_xs);
                    ui.label(
                        RichText::new("新设备请求会显示在这里；待批准请求可直接批准或拒绝。")
                            .size(theme.font_small())
                            .color(colors.muted),
                    );
                });
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("pod_system_notices_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for notice in &notices {
                            if let Some(next) =
                                notice_card(ui, &theme, notice, busy, now_ms, avatar.as_ref())
                            {
                                action = Some(next);
                            }
                            ui.add_space(sizes.space_m);
                        }
                    });
            }
        });

    if let Some(action) = action {
        match action {
            PodSystemAction::Approve(request_id) => app.approve_device_request(request_id),
            PodSystemAction::Reject(request_id) => app.reject_device_request(request_id),
            PodSystemAction::ClearHistory => app.clear_pod_system_records(),
        }
    }
    // 待批准有过期时间：保持倒计时/过期状态大致即时（不依赖事件）。
    if !notices.is_empty() {
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }
}

/// 单条通知卡片（待批准：完整指纹 + 拒绝/批准；其余：状态与时间，不可操作）。
fn notice_card(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    notice: &PodSystemNotice,
    busy: bool,
    now_ms: i64,
    avatar: Option<&egui::TextureHandle>,
) -> Option<PodSystemAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let pending = notice.state.is_pending();
    let (shown_fingerprint, fingerprint_matches) = if pending {
        verify_pending_fingerprint(&notice.new_device_pubkey, &notice.fingerprint)
    } else {
        (notice.fingerprint.clone(), true)
    };
    let mut action: Option<PodSystemAction> = None;

    egui::Frame::new()
        .fill(colors.panel)
        .stroke(egui::Stroke::new(sizes.line_width, colors.line))
        .corner_radius(sizes.radius_m as u8)
        .inner_margin(theme.margin(sizes.space_m, sizes.space_m))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                paint_avatar(ui, theme, avatar, sizes.avatar_size * 0.75);
                ui.add_space(sizes.space_s);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    // 发送者标签：「Pod系统」（system 身份；绝不是「服务器」）。
                    ui.label(
                        RichText::new(pod_system::POD_SYSTEM_TITLE)
                            .size(theme.font_small())
                            .strong()
                            .color(colors.link),
                    );
                    ui.label(
                        RichText::new("新设备请求")
                            .size(theme.font_body())
                            .strong()
                            .color(colors.text),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(notice.state.label())
                            .size(theme.font_small())
                            .color(state_color(notice.state, &colors)),
                    );
                });
            });
            ui.add_space(sizes.space_s);
            info_line(
                ui,
                theme,
                "设备",
                &format!(
                    "{} · {} · {}",
                    notice.device_label(),
                    notice.platform_label(),
                    notice.device_id
                ),
            );
            info_line(
                ui,
                theme,
                "角色",
                &if notice.roles.is_empty() {
                    "—".to_owned()
                } else {
                    notice.roles_label()
                },
            );
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = sizes.space_s;
                ui.label(
                    RichText::new("指纹")
                        .size(theme.font_small())
                        .color(colors.muted),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(&shown_fingerprint)
                            .monospace()
                            .size(theme.font_body())
                            .color(if fingerprint_matches {
                                colors.text
                            } else {
                                colors.danger
                            }),
                    )
                    .wrap(),
                );
            });
            ui.label(
                RichText::new(notice.expiry_label(now_ms))
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            if pending {
                if !fingerprint_matches {
                    error_label(
                        ui,
                        theme,
                        "本地重算的设备指纹与 pending 不一致，已禁止批准；请刷新或拒绝该请求。",
                    );
                }
                ui.add_space(sizes.space_s);
                let request_context = format!(
                    "{} · {} · {} · 指纹 {}",
                    notice.device_id,
                    notice.device_label(),
                    notice.roles_label(),
                    shown_fingerprint
                );
                let request_group =
                    buttons::group_size(theme, ButtonSize::Regular, &["拒绝", "批准"]);
                ui.horizontal(|ui| {
                    let reject = ui
                        .add_enabled(
                            !busy,
                            buttons::button(
                                theme,
                                ButtonKind::Secondary,
                                ButtonSize::Regular,
                                "拒绝",
                            )
                            .min_size(request_group),
                        )
                        .accessible_name(format!("拒绝「{request_context}」"));
                    if reject.clicked() {
                        action = Some(PodSystemAction::Reject(notice.request_id.clone()));
                    }
                    let approve_label = if busy { "处理中…" } else { "批准" };
                    let approve = ui
                        .add_enabled(
                            !busy && fingerprint_matches,
                            buttons::button(
                                theme,
                                ButtonKind::Primary,
                                ButtonSize::Regular,
                                approve_label,
                            )
                            .min_size(request_group),
                        )
                        .accessible_name(format!("批准「{request_context}」"));
                    if approve.clicked() {
                        action = Some(PodSystemAction::Approve(notice.request_id.clone()));
                    }
                });
            }
        });
    action
}

/// 全局「新设备请求」弹窗（由 `PodApp::ui` 最后一律绘制；不依赖当前导航/设置页）。
///
/// 申请数据每次从 `PodSystemState` 实时读取（`TrustState` 补全设备名/平台后自动刷新）；
/// 指纹不一致 → 禁用批准（仍可拒绝）；Esc/点遮罩 = 稍后处理（pending 卡片保留）。
pub fn device_request_modal(ctx: &egui::Context, app: &mut PodApp) {
    let Some(popup) = app.device_request_popup.as_ref() else {
        return;
    };
    let request_id = popup.request_id.clone();
    let now_ms = crate::app::wall_now_ms();
    if app.pod_system.expire_due(now_ms) {
        app.sync_pod_system_conversation();
    }
    let Some(notice) = app.pod_system.get(&request_id).cloned() else {
        app.device_request_popup = None;
        return;
    };
    if !notice.state.is_pending() {
        app.device_request_popup = None;
        return;
    }
    let theme = app.theme.clone();
    let (shown_fingerprint, fingerprint_matches) =
        verify_pending_fingerprint(&notice.new_device_pubkey, &notice.fingerprint);
    let dialog = DeviceRequestDialog {
        request_id: notice.request_id.clone(),
        device_name: notice
            .device_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("设备名同步中…")
            .to_owned(),
        device_id: notice.device_id.clone(),
        platform: notice.platform_label(),
        roles: if notice.roles.is_empty() {
            "—".to_owned()
        } else {
            notice.roles_label()
        },
        shown_fingerprint,
        fingerprint_matches,
        expiry: notice.expiry_label(now_ms),
        busy: app.device_request_busy,
        error: app.trust_error.clone(),
        pending_others: app.pod_system.pending_count().saturating_sub(1),
    };
    match device_request_dialog(ctx, &theme, &dialog) {
        Some(DeviceRequestDialogAction::Approve(request_id)) => {
            app.approve_device_request(request_id);
        }
        Some(DeviceRequestDialogAction::Reject(request_id)) => {
            app.reject_device_request(request_id);
        }
        Some(DeviceRequestDialogAction::Dismiss) => app.dismiss_device_request_popup(),
        None => {}
    }
}

/// 绘制「新设备请求」弹窗（纯绘制入口，便于无头单测）。
///
/// 指纹不一致 → 确认按钮「批准」禁用（仍可点「拒绝」）；在途（`busy`）两个按钮都禁用；
/// Esc / 点击遮罩 / 关闭 → [`DeviceRequestDialogAction::Dismiss`]（**不是拒绝**）。
pub fn device_request_dialog(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    dialog: &DeviceRequestDialog,
) -> Option<DeviceRequestDialogAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let outcome = ModalFrame::new("pod_device_request_modal", "新设备请求")
        .heading()
        .confirm_label(if dialog.busy {
            "处理中…"
        } else {
            "批准"
        })
        .confirm_style(ActionStyle::Accent)
        .confirm_enabled(dialog.fingerprint_matches && !dialog.busy)
        .cancel_label("拒绝")
        .cancel_enabled(!dialog.busy)
        .footer_note("批准前请逐位核对指纹；不一致请拒绝。")
        .show(ctx, theme, |ui, _controls| {
            info_line(ui, theme, "设备名", &dialog.device_name);
            info_line(
                ui,
                theme,
                "设备",
                &format!("{} · {}", dialog.device_id, dialog.platform),
            );
            info_line(ui, theme, "角色", &dialog.roles);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = sizes.space_s;
                ui.label(
                    RichText::new("本地重算指纹")
                        .size(theme.font_small())
                        .color(colors.muted),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(&dialog.shown_fingerprint)
                            .monospace()
                            .size(theme.font_body())
                            .color(if dialog.fingerprint_matches {
                                colors.text
                            } else {
                                colors.danger
                            }),
                    )
                    .wrap(),
                );
            });
            ui.label(
                RichText::new(&dialog.expiry)
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            if !dialog.fingerprint_matches {
                error_label(
                    ui,
                    theme,
                    "本地重算的设备指纹与 pending 不一致，已禁止批准；请刷新或拒绝该请求。",
                );
            }
            if dialog.pending_others > 0 {
                ui.label(
                    RichText::new(format!(
                        "另有 {} 个待批准请求在「Pod系统」会话中。",
                        dialog.pending_others
                    ))
                    .size(theme.font_small())
                    .color(colors.muted),
                );
            }
            if let Some(error) = &dialog.error {
                error_label(ui, theme, error);
            }
        });
    if outcome.buttons.confirm_clicked() {
        return Some(DeviceRequestDialogAction::Approve(
            dialog.request_id.clone(),
        ));
    }
    if outcome.buttons.cancel_clicked() {
        return Some(DeviceRequestDialogAction::Reject(dialog.request_id.clone()));
    }
    if outcome.closed {
        return Some(DeviceRequestDialogAction::Dismiss);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(fingerprint_matches: bool, busy: bool) -> DeviceRequestDialog {
        DeviceRequestDialog {
            request_id: "dr1".to_owned(),
            device_name: "Windows 桌面".to_owned(),
            device_id: "d2".to_owned(),
            platform: "windows".to_owned(),
            roles: "app+harness".to_owned(),
            shown_fingerprint: "0123456789abcdef".to_owned(),
            fingerprint_matches,
            expiry: "有效期：约 9 分钟".to_owned(),
            busy,
            error: None,
            pending_others: 0,
        }
    }

    fn pending_notice(valid_fingerprint: bool) -> PodSystemNotice {
        use pod_core::protocol::frames::DeviceRequestEvent;
        use pod_core::protocol::types::Role;

        let key = pod_core::crypto::DeviceKey::from_seed([7_u8; 32]);
        let fingerprint = if valid_fingerprint {
            pod_core::crypto::recovery_fingerprint(key.public_key())
        } else {
            "0000000000000000".to_owned()
        };
        let mut state = pod_system::PodSystemState::default();
        state.apply_event(
            pod_system::DeviceRequestEventFields {
                event: DeviceRequestEvent::Created,
                request_id: "dr1".to_owned(),
                state: "pending".to_owned(),
                device_id: "d2".to_owned(),
                new_device_pubkey: key.public_key_base64url(),
                fingerprint,
                roles: vec![Role::App],
                expires_at: 10_000,
                server_time: 1_000,
            },
            2_000,
        );
        state.notices_newest_first().remove(0)
    }

    /// 「Pod系统」待批准卡片：完整指纹 + [拒绝][批准]；指纹不一致时批准禁用。
    #[test]
    fn pod_system_pending_card_approve_reject_and_mismatch() {
        use crate::ui::dialog::test_support;

        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let notice = pending_notice(true);
        let now_ms = 2_000_i64;
        for _ in 0..2 {
            let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
                notice_card(ui, &theme, &notice, false, now_ms, None)
            });
            output.drop_without_applying_deltas();
        }
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            notice_card(ui, &theme, &notice, false, now_ms, None)
        });
        let texts = all_text(&output);
        let joined = texts.join("\n");
        assert!(
            joined.contains("Pod系统"),
            "发送者标签必须是「Pod系统」：{joined}"
        );
        assert!(
            joined.contains(&notice.fingerprint),
            "卡片必须展示完整 16 位指纹：{joined}"
        );
        assert!(!joined.contains("服务器"), "不得显示「服务器」：{joined}");
        assert!(
            !joined.contains("验证码"),
            "待批准卡片不得再显示/提验证码：{joined}"
        );
        let approve_pos = test_support::text_center(&output, "批准").expect("批准按钮");
        let reject_pos = test_support::text_center(&output, "拒绝").expect("拒绝按钮");
        output.drop_without_applying_deltas();
        let (action, output) = test_support::click(&ctx, approve_pos, |ui| {
            notice_card(ui, &theme, &notice, false, now_ms, None)
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(PodSystemAction::Approve("dr1".to_owned())),
            "指纹一致时点「批准」→ Approve"
        );
        let (action, output) = test_support::click(&ctx, reject_pos, |ui| {
            notice_card(ui, &theme, &notice, false, now_ms, None)
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(PodSystemAction::Reject("dr1".to_owned())),
            "点「拒绝」→ Reject"
        );

        // 指纹不一致：批准禁用；拒绝仍可用。
        let bad = pending_notice(false);
        for _ in 0..2 {
            let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
                notice_card(ui, &theme, &bad, false, now_ms, None)
            });
            output.drop_without_applying_deltas();
        }
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            notice_card(ui, &theme, &bad, false, now_ms, None)
        });
        let approve_pos = test_support::text_center(&output, "批准").expect("批准按钮");
        let reject_pos = test_support::text_center(&output, "拒绝").expect("拒绝按钮");
        output.drop_without_applying_deltas();
        let (action, output) = test_support::click(&ctx, approve_pos, |ui| {
            notice_card(ui, &theme, &bad, false, now_ms, None)
        });
        output.drop_without_applying_deltas();
        assert_eq!(action, None, "指纹不一致时卡片「批准」必须禁用");
        let (action, output) = test_support::click(&ctx, reject_pos, |ui| {
            notice_card(ui, &theme, &bad, false, now_ms, None)
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(PodSystemAction::Reject("dr1".to_owned())),
            "指纹不一致仍可拒绝"
        );
    }

    fn all_text(output: &egui::FullOutput) -> Vec<String> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    fn run_frame(
        ctx: &egui::Context,
        theme: &ThemeTokens,
        events: Vec<egui::Event>,
        dialog: &DeviceRequestDialog,
    ) -> (Option<DeviceRequestDialogAction>, egui::FullOutput) {
        let (action, output) = crate::ui::dialog::test_support::run(ctx, events, |ui| {
            device_request_dialog(ui.ctx(), theme, dialog)
        });
        (action, output)
    }

    /// 新设备请求弹窗：指纹不一致 → 「批准」禁用（点击无动作）；「拒绝」仍可用。
    #[test]
    fn popup_mismatched_fingerprint_disables_approve() {
        use crate::ui::dialog::test_support;

        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let dialog = sample(false, false);
        let (_, output) = run_frame(&ctx, &theme, Vec::new(), &dialog);
        output.drop_without_applying_deltas();
        let (_, output) = run_frame(&ctx, &theme, Vec::new(), &dialog);
        let approve_pos = test_support::text_center(&output, "批准");
        let reject_pos = test_support::text_center(&output, "拒绝");
        output.drop_without_applying_deltas();
        let approve_pos = approve_pos.expect("「批准」按钮必须绘制");
        let reject_pos = reject_pos.expect("「拒绝」按钮必须绘制");

        let (action, output) = test_support::click(&ctx, approve_pos, |ui| {
            device_request_dialog(ui.ctx(), &theme, &dialog)
        });
        output.drop_without_applying_deltas();
        assert_eq!(action, None, "指纹不一致时「批准」必须禁用（点击无动作）");

        let (action, output) = test_support::click(&ctx, reject_pos, |ui| {
            device_request_dialog(ui.ctx(), &theme, &dialog)
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(DeviceRequestDialogAction::Reject("dr1".to_owned())),
            "指纹不一致仍可「拒绝」"
        );
    }

    /// 新设备请求弹窗：指纹一致 → 点「批准」返回 Approve；点「拒绝」返回 Reject。
    #[test]
    fn popup_matching_fingerprint_approves_or_rejects() {
        use crate::ui::dialog::test_support;

        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let dialog = sample(true, false);
        let (_, output) = run_frame(&ctx, &theme, Vec::new(), &dialog);
        output.drop_without_applying_deltas();
        let (_, output) = run_frame(&ctx, &theme, Vec::new(), &dialog);
        let texts = all_text(&output);
        let joined = texts.join("\n");
        assert!(
            joined.contains(&dialog.shown_fingerprint),
            "弹窗必须展示完整本地重算指纹：{joined}"
        );
        assert!(
            !joined.contains("验证码"),
            "新设备请求弹窗不得再显示/提验证码：{joined}"
        );
        let approve_pos = test_support::text_center(&output, "批准").expect("批准按钮");
        let reject_pos = test_support::text_center(&output, "拒绝").expect("拒绝按钮");
        output.drop_without_applying_deltas();

        let (action, output) = test_support::click(&ctx, approve_pos, |ui| {
            device_request_dialog(ui.ctx(), &theme, &dialog)
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(DeviceRequestDialogAction::Approve("dr1".to_owned())),
            "指纹一致时点「批准」→ Approve"
        );

        let (action, output) = test_support::click(&ctx, reject_pos, |ui| {
            device_request_dialog(ui.ctx(), &theme, &dialog)
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(DeviceRequestDialogAction::Reject("dr1".to_owned())),
            "点「拒绝」→ Reject"
        );
    }

    /// 新设备请求弹窗：Esc = 稍后处理（Dismiss），不是拒绝；在途时两个按钮都禁用。
    #[test]
    fn popup_escape_dismisses_and_busy_disables_actions() {
        use crate::ui::dialog::test_support;

        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let dialog = sample(true, false);
        let (_, output) = run_frame(&ctx, &theme, Vec::new(), &dialog);
        output.drop_without_applying_deltas();
        let escape = vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        let (action, output) = run_frame(&ctx, &theme, escape, &dialog);
        output.drop_without_applying_deltas();
        assert_eq!(
            action,
            Some(DeviceRequestDialogAction::Dismiss),
            "Esc 只关闭弹窗（稍后处理），不得当作拒绝"
        );

        // 在途：按钮文案「处理中…」，Approval 禁用；拒绝也禁用。
        let busy = sample(true, true);
        let (_, output) = run_frame(&ctx, &theme, Vec::new(), &busy);
        output.drop_without_applying_deltas();
        let (_, output) = run_frame(&ctx, &theme, Vec::new(), &busy);
        assert!(
            test_support::text_center(&output, "处理中…").is_some(),
            "在途时按钮显示「处理中…」"
        );
        let approve_pos = test_support::text_center(&output, "处理中…").expect("处理中");
        output.drop_without_applying_deltas();
        let (action, output) = test_support::click(&ctx, approve_pos, |ui| {
            device_request_dialog(ui.ctx(), &theme, &busy)
        });
        output.drop_without_applying_deltas();
        assert_eq!(action, None, "在途时不能重复提交");
    }

    /// 头像资源：内嵌 `assets/pod_system_avatar.png` 可解码为 512×512 RGBA。
    #[test]
    fn embedded_pod_system_avatar_decodes() {
        let bytes: &[u8] = include_bytes!("../../assets/pod_system_avatar.png");
        let image = crate::attachments::decode_image(bytes).expect("内嵌头像必须可解码");
        assert_eq!((image.width, image.height), (512, 512));
        assert_eq!(image.rgba.len(), 512 * 512 * 4);
        assert!(
            image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] > 0),
            "头像必须有可见像素"
        );
        // 四角透明（asset 已做圆角；绘制为不透明图，不需要额外裁剪/着色）。
        assert_eq!(image.rgba[3], 0, "左上角应透明");
    }
    /// task-32：Pod系统 detail header/footer 用与 chat 消息区相同的 colors.bg，footer 无圆角。
    #[test]
    fn pod_system_detail_frames_match_chat_surface_without_grey_rounded_block() {
        let theme = ThemeTokens::dark();
        let header = pod_system_header_frame(&theme);
        let footer = pod_system_footer_frame(&theme);
        for frame in [&header, &footer] {
            assert_eq!(frame.fill, theme.colors.bg, "与 message list 同底 bg");
            assert_ne!(frame.fill, theme.colors.panel, "不得保留独立灰底 panel");
            assert_eq!(
                frame.corner_radius,
                egui::CornerRadius::ZERO,
                "header/footer 均不得有灰底块圆角"
            );
        }
        // 必要内边距保持原 token（原来 header/ footer 的 inner_margin）。
        assert_eq!(
            header.inner_margin,
            theme.margin(theme.sizes.space_m, theme.sizes.space_xs)
        );
        assert_eq!(
            footer.inner_margin,
            theme.margin(theme.sizes.space_s, theme.sizes.space_s)
        );
        // 顶栏与普通 chat header 已收敛为同一 surface 口径（chat 的 header 对齐已有测试）。
        let chat_header = crate::ui::chat::chat_header_frame(&theme);
        assert_eq!(header.fill, chat_header.fill);
        assert_eq!(header.corner_radius, chat_header.corner_radius);
        assert_eq!(header.inner_margin, chat_header.inner_margin);
    }

    fn central_probe_header_line_y(theme: &ThemeTokens, pod_system_header: bool) -> f32 {
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1024.0, 768.0),
                )),
                ..egui::RawInput::default()
            },
            |ui| {
                // 与 app/shell 同款 topbar + CentralPanel inner margin(space_l) + 顶栏 exact_size。
                egui::Panel::top("task32_probe_topbar")
                    .exact_size(theme.sizes.bar_top_height)
                    .frame(
                        egui::Frame::new()
                            .fill(theme.colors.panel)
                            .inner_margin(egui::Margin::symmetric(theme.sizes.space_m as i8, 0)),
                    )
                    .show(ui, |ui| {
                        ui.label("top bar probe");
                    });
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme.colors.bg)
                            .inner_margin(egui::Margin::same(theme.sizes.space_l as i8)),
                    )
                    .show(ui, |ui| {
                        let frame = if pod_system_header {
                            pod_system_header_frame(theme)
                        } else {
                            crate::ui::chat::chat_header_frame(theme)
                        };
                        let _ = egui::Panel::top("task32_probe_chat_header")
                            .exact_size(theme.sizes.bar_top_height)
                            .frame(frame)
                            .show(ui, |ui| {
                                ui.label("header probe");
                            });
                    });
            },
        );
        let ys: Vec<f32> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::LineSegment { points, .. }
                    if (points[0].y - points[1].y).abs() < 0.01 =>
                {
                    Some(points[0].y)
                }
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        ys.into_iter()
            .max_by(f32::total_cmp)
            .expect("中央顶栏底部分隔线 hline")
    }

    /// task-32：Pod系统顶部线必须仍与普通 chat header（从而与会话列表头，既有对齐测试）同 y。
    #[test]
    fn pod_system_header_line_aligns_with_chat_header_line() {
        let theme = ThemeTokens::dark();
        let chat_y = central_probe_header_line_y(&theme, false);
        let pod_y = central_probe_header_line_y(&theme, true);
        assert!(
            (pod_y - chat_y).abs() < 0.01,
            "Pod系统 header 底线 y 必须与 chat header 相同：pod={pod_y} chat={chat_y}"
        );
    }
}
