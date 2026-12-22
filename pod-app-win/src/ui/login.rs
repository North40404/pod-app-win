//! 登录 / 注册 / 找回 / 服务器配置页（`desktop/01` §3.3；账号 v2 · task-102）。
//!
//! 流程（S4 §1/§3）：服务器地址（默认 `http://127.0.0.1:8800`）→ `GET /info` 校验
//! `protocol=4` →
//! - **登录**：密码 + 设备密钥签名（`Core::login_password`；自动登录仍可免密）；
//! - **注册**：昵称（可选，默认 `Pod 用户`）+ 密码 + 邀请码（可选，服务器要求时填写）；
//!   **无 username**、不再上送设备名；
//! - **找回账号**：恢复种子 + 新密码 → `Core::recover`；不再上送设备名；
//! - 三种认证页的「设备名」都是**只读显示**：本地缓存有值原样显示，无缓存才显示 `Pod桌面端`；
//!   设备名权威在服务端（登录成功时同步缓存；改名仅走 设置 → 信任设备 → 当前设备「重命名」）。
//!
//! 成功后 worker 回 `Authenticated`；注册/找回结果带一次性恢复种子 → 主界面之上弹
//! [`crate::ui::recovery`] 模态（必须确认）。失败回本页错误条：
//! - 注册被 core 本地绑定守卫拒绝（`NotReady`，不发网络）→ 引导
//!   「设置 → 账号与设备 → 清空本机数据」，本页同时给直接入口；
//! - 找回失败：`invalid_credentials` / 429 限流（含 retryAfterMs 折算的等待秒数）。
//!
//! 自动登录（task-91）：有 `settings.json` 会话记录时启动即自动登录，本页显示「正在自动登录…」
//! （可取消），失败/跳过则回本页并提示；DPAPI 不可用时提示「本次登录不会持久化」。
//! 整条链路在后台 worker 执行（UI 只入队 + loading，可取消/10s 超时）。
//!
//! 新设备入网（M2）：手工登录 + 密码非空 + 本机无可用设备密钥 → worker 自动
//! `begin_device_enrollment` → `app.enrollment_wait` 置位后本页用
//! [`crate::ui::enrollment::enrollment_waiting_view`] **替换**表单（展示完整 16 位指纹 +
//! 老设备批准指引 + 取消等待）；成功/终态/取消由 worker 事件清除等待态并回本页。

use eframe::egui::{self, RichText};

use crate::a11y;
use crate::app::{LoginMode, PodApp, device_name_display};
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};

/// 登录门禁整屏页。
pub fn login_page(ui: &mut egui::Ui, app: &mut PodApp) {
    let theme = app.theme.clone();
    let colors = theme.colors;
    let sizes = theme.sizes;
    let now = ui.input(|input| input.time);

    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(colors.bg))
        .show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(theme.page_top_gap());
                ui.label(
                    RichText::new("Pod")
                        .size(theme.brand_size())
                        .strong()
                        .color(colors.text),
                );
                ui.add_space(sizes.space_xs);
                ui.label(
                    RichText::new("Windows 桌面端")
                        .size(theme.font_small())
                        .color(colors.muted),
                );
                ui.add_space(sizes.space_xl);

                egui::Frame::new()
                    .fill(colors.panel)
                    .corner_radius(sizes.radius_l as u8)
                    .inner_margin(theme.margin(sizes.space_xl, sizes.space_xl))
                    .show(ui, |ui| {
                        ui.set_width(theme.login_card_width());
                        // 新设备入网：begin 成功后用「等待老设备批准」面板替换登录表单。
                        // 面板只读快照；「取消等待」回传后由 app 通知 worker 停止轮询。
                        if let Some(wait) = app.enrollment_wait.clone() {
                            let cancel = crate::ui::enrollment::enrollment_waiting_view(
                                ui,
                                &theme,
                                &wait,
                                &app.login.server,
                                app.login_cancelling,
                                now,
                                crate::app::wall_now_ms(),
                            );
                            if cancel {
                                app.cancel_enrollment();
                            }
                            return;
                        }
                        ui.label(
                            RichText::new("服务器与设备")
                                .size(theme.font_title())
                                .strong()
                                .color(colors.text),
                        );
                        ui.add_space(sizes.space_l);

                        // 启动自动登录状态：有 settings.json 会话记录时 worker 正在用 DPAPI
                        // 设备密钥做挑战签名；可取消，失败/跳过会回到本页并提示原因。
                        if let Some(auto_login) = &app.auto_login {
                            egui::Frame::new()
                                .fill(colors.panel_alt)
                                .corner_radius(sizes.radius_m as u8)
                                .inner_margin(theme.margin(sizes.space_m, sizes.space_s))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "● 正在自动登录…（{} @ {}）",
                                            auto_login.label, auto_login.server
                                        ))
                                        .size(theme.font_small())
                                        .color(colors.warning),
                                    );
                                    ui.label(
                                        RichText::new("使用本机保存的设备密钥自动登录；可点下方「取消」回到登录页。")
                                        .size(theme.font_small())
                                        .color(colors.muted),
                                    );
                                });
                            ui.add_space(sizes.space_m);
                        }

                        labeled_field(ui, &theme, "服务器地址", &mut app.login.server);
                        // 服务器连接状态（`/info` 成功后才展示）。
                        if let Some(info) = &app.server_info {
                            ui.label(
                                RichText::new(format!(
                                    "● 已连接服务器：{} {}",
                                    info.name, info.version
                                ))
                                .size(theme.font_small())
                                .color(colors.success),
                            );
                            ui.add_space(sizes.space_m);
                        } else {
                            ui.label(
                                RichText::new("● 尚未连接服务器（提交时自动检测）")
                                    .size(theme.font_small())
                                    .color(colors.muted),
                            );
                            ui.add_space(sizes.space_m);
                        }

                        mode_tabs(ui, &theme, app);
                        ui.add_space(sizes.space_m);

                        match app.login.mode {
                            LoginMode::Login => login_fields(ui, &theme, app),
                            LoginMode::Register => register_fields(ui, &theme, app),
                            LoginMode::Recover => recover_fields(ui, &theme, app),
                        }

                        // 注册守卫（本机已绑定账号，core 不发网络）：引导清空本机数据再注册。
                        if let Some(reason) = app.register_blocked.clone() {
                            blocked_panel(ui, &theme, app, &reason);
                        }

                        // 设备密钥持久化提示：DPAPI 不可用（服务账户/受限环境）时明确告知
                        // 「本次登录不会持久化」，避免用户误以为重启后还能自动登录。
                        if app.key_persistent == Some(false) {
                            ui.add_space(sizes.space_s);
                            let detail = if app.key_detail.is_empty() {
                                "设备密钥不可用：本次登录不会保留（重启需重新登录）".to_owned()
                            } else {
                                app.key_detail.clone()
                            };
                            ui.label(
                                RichText::new(format!("● {detail}"))
                                    .size(theme.font_small())
                                    .color(colors.warning),
                            );
                        } else if app.key_persistent == Some(true) {
                            ui.add_space(sizes.space_s);
                            ui.label(
                                RichText::new("● 设备密钥已加密保存在本机")
                                .size(theme.font_small())
                                .color(colors.muted),
                            );
                        }

                        if let Some(error) = &app.login_error {
                            ui.add_space(sizes.space_s);
                            ui.label(
                                RichText::new(format!("● {error}"))
                                    .size(theme.font_small())
                                    .color(colors.danger),
                            );
                        }

                        ui.add_space(sizes.space_l);
                        let busy_label = if app.auto_login.is_some() {
                            "正在自动登录…"
                        } else if app.login_cancelling {
                            "取消中…"
                        } else {
                            "连接中…"
                        };
                        let (action, kind) = match app.login.mode {
                            LoginMode::Login => ("连接并登录", LoginMode::Login),
                            LoginMode::Register => ("注册并登录", LoginMode::Register),
                            LoginMode::Recover => ("找回并进入主界面", LoginMode::Recover),
                        };
                        ui.horizontal(|ui| {
                            let button = buttons::button(
                                &theme,
                                ButtonKind::Primary,
                                ButtonSize::Regular,
                                if app.busy { busy_label } else { action },
                            );
                            if ui.add_enabled(!app.busy, button).clicked() {
                                match kind {
                                    LoginMode::Recover => app.submit_recover(now),
                                    LoginMode::Login | LoginMode::Register => {
                                        app.submit_login(now)
                                    }
                                }
                            }
                            if app.busy {
                                ui.add_space(sizes.space_s);
                                let cancel = buttons::button(
                                    &theme,
                                    ButtonKind::Secondary,
                                    ButtonSize::Regular,
                                    "取消",
                                );
                                if ui.add_enabled(!app.login_cancelling, cancel).clicked() {
                                    app.cancel_login();
                                }
                            }
                        });
                    });

                if app.demo_mode {
                    ui.add_space(sizes.space_l);
                    let demo = buttons::button(
                        &theme,
                        ButtonKind::Primary,
                        ButtonSize::Regular,
                        "进入演示主界面（--demo：进程内数据、不联网）",
                    )
                    .min_size(egui::vec2(
                        theme.login_card_width(),
                        sizes.control_button_height,
                    ));
                    if ui.add(demo).clicked() {
                        app.enter_demo_shell(now);
                    }
                }

            });
        });
}

/// 已保存账号提示：session 只保存账号，不等于启动自动登录/免密；手动登录仍必须填写密码。
const SAVED_ACCOUNT_LOGIN_HINT: &str = "已保存账号：填写密码后点击「连接并登录」";

/// 三模式切换（登录 / 注册 / 找回账号；账号 v2 无 username 入口）。
fn mode_tabs(ui: &mut egui::Ui, theme: &ThemeTokens, app: &mut PodApp) {
    ui.horizontal(|ui| {
        for (mode, label) in [
            (LoginMode::Login, "登录"),
            (LoginMode::Register, "注册"),
            (LoginMode::Recover, "找回账号"),
        ] {
            let selected = app.login.mode == mode;
            let response = ui.add_enabled(
                !app.busy,
                egui::Button::selectable(selected, RichText::new(label).size(theme.font_body())),
            );
            if response.clicked() && !selected {
                app.login.mode = mode;
                app.login_error = None;
                app.register_blocked = None;
                app.busy = false;
            }
        }
    });
}

/// 登录模式表单：密码 + 设备签名（自动登录仍可在启动时免密）。
fn login_fields(ui: &mut egui::Ui, theme: &ThemeTokens, app: &mut PodApp) {
    let colors = theme.colors;
    let device_name = device_name_display(app.ui_settings.device_name.as_deref()).to_owned();
    labeled_field(ui, theme, "账号 ID", &mut app.login.account_id);
    labeled_password_field(ui, theme, "密码", &mut app.login.password);
    readonly_device_name_field(ui, theme, &device_name);
    if app.ui_settings.session.is_some() {
        ui.label(
            RichText::new(SAVED_ACCOUNT_LOGIN_HINT)
                .size(theme.font_small())
                .color(colors.muted),
        );
    }
}

/// 注册模式表单：昵称（可选）+ 密码 + 邀请码（可选；账号 v2 无 username；设备名只读显示本地缓存）。
fn register_fields(ui: &mut egui::Ui, theme: &ThemeTokens, app: &mut PodApp) {
    let colors = theme.colors;
    let device_name = device_name_display(app.ui_settings.device_name.as_deref()).to_owned();
    labeled_field(ui, theme, "昵称", &mut app.login.nickname);
    labeled_password_field(ui, theme, "密码", &mut app.login.password);
    labeled_field(ui, theme, "邀请码（可选）", &mut app.login.invite_code);
    ui.label(
        RichText::new("服务器要求邀请码时填写；不需要时可留空。")
            .size(theme.font_small())
            .color(colors.muted),
    );
    ui.add_space(theme.sizes.space_m);
    readonly_device_name_field(ui, theme, &device_name);
    ui.label(
        RichText::new("注册成功后会显示账号 ID 和恢复种子，请务必保存。")
            .size(theme.font_small())
            .color(colors.muted),
    );
    // 已有本机会话记录时明确提示：core 的 register 守卫会拒绝覆盖注册（需先清空本机数据）。
    if let Some(session) = &app.ui_settings.session {
        ui.add_space(theme.sizes.space_s);
        ui.label(
            RichText::new(format!(
                "本机已保存账号 {}。如需注册新账号，请先到 设置 → 账号与设备 → 清空本机数据。",
                session.account_label()
            ))
            .size(theme.font_small())
            .color(colors.warning),
        );
    }
}

/// 找回模式表单：恢复种子 + 新密码（S4 §3.3；设备名只读显示本地缓存，不上送）。
fn recover_fields(ui: &mut egui::Ui, theme: &ThemeTokens, app: &mut PodApp) {
    let colors = theme.colors;
    let device_name = device_name_display(app.ui_settings.device_name.as_deref()).to_owned();
    labeled_field(ui, theme, "恢复种子", &mut app.login.recover.recovery_seed);
    labeled_password_field(ui, theme, "新密码", &mut app.login.recover.new_password);
    readonly_device_name_field(ui, theme, &device_name);
    ui.label(
        RichText::new(
            "输入恢复种子和新密码。成功后旧设备与旧会话会失效，并生成新的恢复种子\
             （旧种子立即失效）。",
        )
        .size(theme.font_small())
        .color(colors.muted),
    );
}

/// 注册守卫引导面板：展示 reason + 「清空本机数据…」入口（不可恢复，6 位数字二次确认）。
fn blocked_panel(ui: &mut egui::Ui, theme: &ThemeTokens, app: &mut PodApp, reason: &str) {
    let colors = theme.colors;
    let sizes = theme.sizes;
    ui.add_space(sizes.space_m);
    egui::Frame::new()
        .fill(colors.panel_alt)
        .corner_radius(sizes.radius_m as u8)
        .inner_margin(theme.margin(sizes.space_m, sizes.space_s))
        .show(ui, |ui| {
            ui.label(
                RichText::new("注册被拒绝：本机已绑定账号")
                    .size(theme.font_body())
                    .strong()
                    .color(colors.warning),
            );
            ui.label(
                RichText::new(reason)
                    .size(theme.font_small())
                    .color(colors.text),
            );
            ui.add_space(sizes.space_s);
            ui.label(
                RichText::new(
                    "可先用已有账号登录；如需注册新账号，请先到 设置 → 账号与设备 → 清空本机数据。",
                )
                .size(theme.font_small())
                .color(colors.muted),
            );
            ui.add_space(sizes.space_xs);
            let danger = buttons::button(
                theme,
                ButtonKind::Danger,
                ButtonSize::Regular,
                "清空本机数据…（不可恢复）",
            );
            if ui
                .add_enabled(!app.busy, danger)
                .on_hover_text("删除本机数据、设备密钥与自动登录记录；需要输入 6 位随机数字确认")
                .clicked()
            {
                app.request_clear_local_data();
            }
            ui.label(
                RichText::new("清空后回到本页「注册」即可创建新账号。")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        });
}

/// 只读设备名展示（登录/注册/找回共用）：居中、灰色、不可编辑；不加说明/提示文案。
///
/// 值来自本地显示缓存（`UiSettings.device_name`；`None` 时回退 `Pod桌面端`，`Some("")` 显示空）；
/// 认证页不再提供设备名输入，也不再上送设备名（服务端按平台分配默认名）。
fn readonly_device_name_field(ui: &mut egui::Ui, theme: &ThemeTokens, value: &str) {
    ui.label(
        RichText::new("设备名")
            .size(theme.font_small())
            .color(theme.colors.muted),
    );
    let mut shown = value.to_owned();
    let frame = egui::Frame::new()
        .fill(theme.colors.panel_alt)
        .corner_radius(theme.sizes.radius_m as u8)
        .inner_margin(theme.margin(theme.sizes.space_s, theme.sizes.space_xs));
    let response = ui.add(
        egui::TextEdit::singleline(&mut shown)
            .desired_width(f32::INFINITY)
            .align(egui::Align2::CENTER_CENTER)
            .text_color(theme.colors.muted)
            .interactive(false)
            .frame(frame),
    );
    a11y::name_text_input(response, "设备名（只读）");
    ui.add_space(theme.sizes.space_m);
}

/// 一行带标签的单行输入框（登录表单复用）。
fn labeled_field(ui: &mut egui::Ui, theme: &ThemeTokens, label: &str, value: &mut String) {
    ui.label(
        RichText::new(label)
            .size(theme.font_small())
            .color(theme.colors.muted),
    );
    let response = ui.add(
        egui::TextEdit::singleline(value)
            .desired_width(f32::INFINITY)
            .margin(theme.margin(theme.sizes.space_s, theme.sizes.space_xs)),
    );
    a11y::name_text_input(response, label);
    ui.add_space(theme.sizes.space_m);
}

/// 密码行（掩码显示；不写日志、不落盘）。
fn labeled_password_field(ui: &mut egui::Ui, theme: &ThemeTokens, label: &str, value: &mut String) {
    ui.label(
        RichText::new(label)
            .size(theme.font_small())
            .color(theme.colors.muted),
    );
    let response = ui.add(
        egui::TextEdit::singleline(value)
            .password(true)
            .desired_width(f32::INFINITY)
            .margin(theme.margin(theme.sizes.space_s, theme.sizes.space_xs)),
    );
    a11y::name_text_input(response, label);
    ui.add_space(theme.sizes.space_m);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::dialog::test_support;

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

    /// 认证页只读设备名框：缓存 `None` 显示 `Pod桌面端`、`Some("")` 显示空、有值原样；无 hint/说明。
    #[test]
    fn readonly_device_name_field_shows_cache_verbatim_or_default_only() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        for (cache, expect_value) in [
            (None, Some("Pod桌面端")),
            (Some(""), None),
            (Some("我的工作站"), Some("我的工作站")),
            (Some("  前后空白  "), Some("  前后空白  ")),
        ] {
            let value = device_name_display(cache).to_owned();
            for _ in 0..2 {
                let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
                    readonly_device_name_field(ui, &theme, &value)
                });
                output.drop_without_applying_deltas();
            }
            let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
                readonly_device_name_field(ui, &theme, &value)
            });
            let texts = all_text(&output);
            output.drop_without_applying_deltas();
            assert!(texts.iter().any(|text| text == "设备名"), "{texts:?}");
            if let Some(expect) = expect_value {
                assert!(
                    texts.iter().any(|text| text == expect),
                    "缓存 {cache:?} 应显示 {expect:?}：{texts:?}"
                );
            } else {
                // 空串：只保留「设备名」标签（TextEdit 的空文本形状允许为空串），不出现默认名/占位符。
                let non_empty: Vec<&String> =
                    texts.iter().filter(|text| !text.is_empty()).collect();
                assert_eq!(
                    non_empty
                        .iter()
                        .map(|text| text.as_str())
                        .collect::<Vec<_>>(),
                    vec!["设备名"],
                    "空串原样显示空：{texts:?}"
                );
                assert!(
                    !texts.iter().any(|text| text == "Pod桌面端"),
                    "Some(\"\") 不得回退默认名：{texts:?}"
                );
            }
            let joined = texts.join("\n");
            assert!(
                !joined.contains("1–32"),
                "认证页不加设备名长度提示：{joined}"
            );
            assert!(!joined.contains("默认"), "认证页不加默认名提示：{joined}");
            assert!(!joined.contains("服务端"), "认证页不加设备名说明：{joined}");
        }
    }

    /// U-13：已保存账号提示必须与手动登录校验（空密码报错）一致，不得声称直接点击即可。
    #[test]
    fn saved_account_hint_does_not_promise_passwordless_login() {
        assert!(SAVED_ACCOUNT_LOGIN_HINT.contains("填写密码"));
        assert!(SAVED_ACCOUNT_LOGIN_HINT.contains("连接并登录"));
        assert!(!SAVED_ACCOUNT_LOGIN_HINT.contains("直接点击"));
        assert!(!SAVED_ACCOUNT_LOGIN_HINT.contains("即可"));
        assert!(
            include_str!("login.rs").contains("SAVED_ACCOUNT_LOGIN_HINT"),
            "登录字段必须引用这条提示常量"
        );
    }

    /// 旧可编辑设备名表单已消失：三个认证页都只调用只读渲染，且不读写 `login.device_name`。
    #[test]
    fn auth_pages_only_render_readonly_device_name() {
        let source = include_str!("login.rs");
        let forbidden = ["app.login.", "device_name"].concat();
        assert!(
            !source.contains(&forbidden),
            "LoginForm 不再有 device_name 输入/上传字段"
        );
        let readonly_call = ["readonly_device_name_field(ui, ", "theme, &device_name)"].concat();
        assert_eq!(
            source.matches(&readonly_call).count(),
            3,
            "登录/注册/找回三处都必须使用只读设备名框"
        );
        let editable_call = ["labeled_field(ui, theme, \"", "设备名\""].concat();
        assert_eq!(
            source.matches(&editable_call).count(),
            0,
            "不再有可编辑的「设备名」labeled_field"
        );
    }
}
