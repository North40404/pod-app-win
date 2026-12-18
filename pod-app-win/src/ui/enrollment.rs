//! 新设备入网「等待老设备批准」面板（M2；新设备侧）。
//!
//! 登录页在 `app.enrollment_wait.is_some()` 时用本面板**替换**登录表单绘制：
//! - 醒目展示**完整 16 位设备指纹**（等宽、大号、不截断），以及设备名、账号、预分配设备/服务器；
//! - 指引：在老设备（已登录的手机/电脑）打开「设置 → 账号与设备 → 待批准请求」（桌面端为
//!   「信任设备」），刷新后逐位核对指纹并批准；
//! - 轮询由 worker 自动进行（约 2 秒）；本面板只显示等待状态（已等待/有效期剩余）；
//! - 「取消等待」回传点击，由 `app.cancel_enrollment` 通知 worker 停止轮询并本地取消 pending。
//!
//! 分层：本模块只做绘制；不出现 HTTP/SQL/密钥，不直接改 `PodApp`（返回 `cancel_clicked`）。

use eframe::egui::{self, RichText};

use crate::app::EnrollmentWait;
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};

/// 「取消等待」按钮文案。
pub const CANCEL_LABEL: &str = "取消等待";
/// 已点取消、等待 worker 收尾时的按钮文案。
pub const CANCELLING_LABEL: &str = "取消中…";

/// 绘制等待老设备批准面板；返回是否点击了「取消等待」。
///
/// 纯绘制入口（参数即全部输入，便于无头单测）：`now` 为帧时间（秒），`now_ms` 为墙钟毫秒。
#[allow(clippy::too_many_arguments)]
pub fn enrollment_waiting_view(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    wait: &EnrollmentWait,
    server: &str,
    cancelling: bool,
    now: f64,
    now_ms: i64,
) -> bool {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut cancel_clicked = false;

    ui.label(
        RichText::new("新设备入网 · 等待老设备批准")
            .size(theme.font_title())
            .strong()
            .color(colors.text),
    );
    ui.add_space(sizes.space_s);
    ui.label(
        RichText::new(
            "这台设备没有可用的设备密钥，已向账号发起新设备入网请求。\
             请拿一台已登录该账号的老设备（手机或电脑）批准后，本机将自动完成入网并登录。",
        )
        .size(theme.font_small())
        .color(colors.muted),
    );
    ui.add_space(sizes.space_m);

    // 指纹卡片：完整 16 位、等宽、大号、不截断（老设备逐位核对的唯一依据）。
    egui::Frame::new()
        .fill(colors.panel_alt)
        .corner_radius(sizes.radius_m as u8)
        .inner_margin(theme.margin(sizes.space_m, sizes.space_s))
        .show(ui, |ui| {
            ui.label(
                RichText::new("设备指纹（完整 16 位，请逐位核对）")
                    .size(theme.font_small())
                    .color(colors.muted),
            );
            ui.add_space(sizes.space_xs);
            ui.add(
                egui::Label::new(
                    RichText::new(&wait.fingerprint)
                        .size(theme.font_heading())
                        .monospace()
                        .strong()
                        .color(colors.warning),
                )
                .extend(),
            );
            ui.add_space(sizes.space_xs);
            ui.label(
                RichText::new(format!("设备名：{}", wait.device_name))
                    .size(theme.font_body())
                    .color(colors.text),
            );
            ui.label(
                RichText::new(format!("账号：{}", wait.account_id))
                    .size(theme.font_body())
                    .color(colors.text),
            );
            ui.label(
                RichText::new(format!("预分配设备：{} · 服务器：{server}", wait.device_id))
                    .size(theme.font_small())
                    .color(colors.muted),
            );
        });
    ui.add_space(sizes.space_m);

    ui.label(
        RichText::new(
            "在老设备上打开：设置 → 账号与设备 →「信任设备」→「待批准请求」→ \
             点「刷新信任设备与待批准请求」→ 核对上面的完整指纹逐位一致后点「批准」。",
        )
        .size(theme.font_body())
        .color(colors.text),
    );
    ui.add_space(sizes.space_xs);
    ui.label(
        RichText::new(
            "安全提示：必须逐位核对指纹完全一致才批准；不一致请点「拒绝」。\
             不要把指纹告诉陌生人。",
        )
        .size(theme.font_small())
        .color(colors.danger),
    );
    ui.add_space(sizes.space_s);

    ui.label(
        RichText::new(wait.status_line(now, now_ms))
            .size(theme.font_small())
            .color(colors.accent),
    );
    ui.add_space(sizes.space_m);

    ui.horizontal(|ui| {
        let label = if cancelling {
            CANCELLING_LABEL
        } else {
            CANCEL_LABEL
        };
        let button = buttons::button(theme, ButtonKind::Secondary, ButtonSize::Regular, label);
        if ui.add_enabled(!cancelling, button).clicked() {
            cancel_clicked = true;
        }
    });
    ui.add_space(sizes.space_s);
    ui.label(
        RichText::new(
            "取消等待只在本机放弃本次入网请求；老设备上的待批准记录可能仍会保留，\
             可让对方点「拒绝」或等待其自动过期（约 10 分钟）。",
        )
        .size(theme.font_small())
        .color(colors.muted),
    );

    cancel_clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::dialog::test_support;

    fn wait() -> EnrollmentWait {
        EnrollmentWait {
            request_id: "dr1".to_owned(),
            device_id: "d2".to_owned(),
            device_name: "Windows 桌面".to_owned(),
            fingerprint: "a1b2c3d4e5f67890".to_owned(),
            account_id: "acc0000000001".to_owned(),
            expires_at: 1_766_580_600_000,
            started_at: 10.0,
        }
    }

    /// 汇总一帧全部文本（用于断言「完整指纹/指引文案确实被绘制」）。
    fn all_text(output: &egui::FullOutput) -> String {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 面板必须原样展示完整 16 位指纹（不截断）、设备名、账号与老设备操作指引。
    #[test]
    fn waiting_view_shows_full_fingerprint_guidance_and_status() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        let wait = wait();
        let (cancel_clicked, output) = test_support::run(&ctx, Vec::new(), |ui| {
            enrollment_waiting_view(ui, &theme, &wait, "http://127.0.0.1:8800", false, 12.0, 1)
        });
        assert!(!cancel_clicked, "未点击时不回传取消");
        let text = all_text(&output);
        output.drop_without_applying_deltas();
        assert!(
            text.contains("a1b2c3d4e5f67890"),
            "必须原样展示完整 16 位指纹（不截断）：{text}"
        );
        assert_eq!(wait.fingerprint.len(), 16);
        assert!(text.contains("设备名：Windows 桌面"), "{text}");
        assert!(text.contains("账号：acc0000000001"), "{text}");
        assert!(text.contains("新设备入网 · 等待老设备批准"), "{text}");
        assert!(
            text.contains("待批准请求") && text.contains("信任设备"),
            "应指引老设备打开待批准请求/信任设备：{text}"
        );
        assert!(
            !text.contains("验证码"),
            "入网等待面板不得再提验证码：{text}"
        );
        assert!(
            text.contains("已等待 2 秒"),
            "状态行应显示已等待时长：{text}"
        );
        assert!(text.contains("正在等待老设备批准"), "{text}");
        assert!(text.contains("取消等待"), "{text}");
        assert!(
            text.contains("仅在本机放弃") || text.contains("只在本机放弃"),
            "应说明取消仅本地生效：{text}"
        );
    }

    /// 点击「取消等待」→ 回传 true（由登录页转给 app.cancel_enrollment）。
    #[test]
    fn clicking_cancel_reports_cancel_request() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        let wait = wait();
        // 首帧定位按钮位置。
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            enrollment_waiting_view(ui, &theme, &wait, "http://127.0.0.1:8800", false, 12.0, 1)
        });
        let button =
            test_support::text_center(&output, CANCEL_LABEL).expect("取消等待按钮必须存在");
        output.drop_without_applying_deltas();
        let (cancel_clicked, clicked_output) = test_support::click(&ctx, button, |ui| {
            enrollment_waiting_view(ui, &theme, &wait, "http://127.0.0.1:8800", false, 12.0, 1)
        });
        clicked_output.drop_without_applying_deltas();
        assert!(cancel_clicked, "点击「取消等待」应回传取消");
    }

    /// 取消中：按钮文案变「取消中…」且禁用（不会重复回传取消）。
    #[test]
    fn cancelling_disables_cancel_button() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        let wait = wait();
        let (_, output) = test_support::run(&ctx, Vec::new(), |ui| {
            enrollment_waiting_view(ui, &theme, &wait, "http://127.0.0.1:8800", true, 12.0, 1)
        });
        let text = all_text(&output);
        let button = test_support::text_center(&output, CANCELLING_LABEL);
        output.drop_without_applying_deltas();
        assert!(text.contains(CANCELLING_LABEL), "{text}");
        let button = button.expect("取消中按钮仍绘制");
        let (cancel_clicked, clicked_output) = test_support::click(&ctx, button, |ui| {
            enrollment_waiting_view(ui, &theme, &wait, "http://127.0.0.1:8800", true, 12.0, 1)
        });
        clicked_output.drop_without_applying_deltas();
        assert!(!cancel_clicked, "取消中再次点击不应重复回传");
    }
}
