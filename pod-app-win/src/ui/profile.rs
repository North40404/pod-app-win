//! 用户资料页与头像裁剪弹窗（设置页「用户资料」与联系人页「昵称（我）」共同入口）。
//!
//! - 本人：可编辑昵称（trim 后 1–32 码点、禁控制字符；空白回退服务端默认 `Pod 用户`）、
//!   选择本地 PNG/JPEG → 圆形预览拖动/缩放 → 128×128 JPEG data URL（≤65535 字节）；
//!   账号 ID 只读。保存经 [`UiCommand::UpdateProfile`]；失败保留草稿并显示错误。
//! - 自有 agent 的头像编辑复用同一裁剪弹窗（target = Agent(a{n})），由联系人编辑弹窗接入。
//! - 本模块的 `profile_view` 为无头可测的纯绘制入口（只操作页面状态，不访问 worker）。

use eframe::egui::{self, RichText, Sense};

use crate::app::PodApp;
use crate::attachments::DecodedImage;
use crate::theme::ThemeTokens;
use crate::ui::avatar;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};
use crate::ui::dialog::{ModalFrame, error_label};
use crate::worker::DEFAULT_NICKNAME;

/// 昵称最大 Unicode 码点数（服务端 `NormalizeNickname` 同口径）。
pub const PROFILE_NICKNAME_MAX_CHARS: usize = 32;

/// 用户资料页状态（`None` = 未打开）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfilePage {
    /// 账号 ID（只读展示）。
    pub account_id: String,
    /// 昵称输入框草稿（提交时 trim/规整）。
    pub nickname: String,
    /// 头像草稿（data URL；空串 = 无头像，等待保存）。
    pub avatar: String,
    /// 最近一次成功保存后的权威昵称。
    pub original_nickname: String,
    /// 最近一次成功保存后的权威头像。
    pub original_avatar: String,
    /// 保存请求在途。
    pub saving: bool,
    /// 页面内错误条（本地校验或 worker 返回值）。
    pub error: Option<String>,
}

impl ProfilePage {
    /// 由当前 AuthInfo 的字段创建（昵称空白回退默认值）。
    #[must_use]
    pub fn from_values(account_id: &str, nickname: &str, avatar: &str) -> Self {
        let nickname = normalize_profile_nickname_input(nickname)
            .unwrap_or_else(|_| DEFAULT_NICKNAME.to_owned());
        Self {
            account_id: account_id.to_owned(),
            nickname: nickname.clone(),
            avatar: avatar.to_owned(),
            original_nickname: nickname,
            original_avatar: avatar.to_owned(),
            saving: false,
            error: None,
        }
    }

    /// 当前草稿是否与最近一次保存的权威值不同（昵称按规整值比较）。
    #[must_use]
    pub fn has_changes(&self) -> bool {
        let normalized = normalize_profile_nickname_input(&self.nickname)
            .unwrap_or_else(|_| self.nickname.trim().to_owned());
        normalized != self.original_nickname || self.avatar != self.original_avatar
    }
}

/// 昵称输入规则（与 server `NormalizeNickname` 一致）：trim；全空白回退默认昵称；
/// 1–32 个 Unicode 码点；禁控制字符。返回可上送的规范值或本地可读错误。
pub fn normalize_profile_nickname_input(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_NICKNAME.to_owned());
    }
    let count = trimmed.chars().count();
    if count > PROFILE_NICKNAME_MAX_CHARS {
        return Err(format!(
            "昵称最多 {PROFILE_NICKNAME_MAX_CHARS} 个字符（当前 {count}）"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("昵称不能包含换行或控制字符".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// 资料更新的部分载荷形状：`(nickname, avatar)`，未改的字段为 `None`。
pub type ProfileUpdatePayload = Option<(Option<String>, Option<String>)>;

/// 由资料页草稿构造 `(nickname, avatar)` 的部分更新载荷；未改的字段为 `None`。
/// `Ok(None)` = 没有需要提交的变更。
pub fn profile_update_payload(page: &ProfilePage) -> Result<ProfileUpdatePayload, String> {
    let nickname = normalize_profile_nickname_input(&page.nickname)?;
    let nickname_change = (nickname != page.original_nickname).then_some(nickname);
    let avatar_change = (page.avatar != page.original_avatar).then(|| page.avatar.clone());
    if nickname_change.is_none() && avatar_change.is_none() {
        Ok(None)
    } else {
        Ok(Some((nickname_change, avatar_change)))
    }
}

/// 资料页本帧动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileAction {
    Back,
    /// 打开系统图片选择框（由 app 调平台层）。
    PickAvatar,
    /// 仅把草稿头像清空（点保存才生效）。
    ClearAvatar,
    /// 提交昵称/头像（校验通过后由 app 入队）。
    Save,
}

/// 资料页绘制入口：不访问 `PodApp`/worker，只读写页面状态并返回本帧动作。
pub fn profile_view(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    page: &mut ProfilePage,
) -> Option<ProfileAction> {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut action = None;

    ui.add_space(sizes.space_s);
    if ui
        .add(buttons::button(
            theme,
            ButtonKind::Secondary,
            ButtonSize::Compact,
            "← 返回",
        ))
        .clicked()
    {
        action = Some(ProfileAction::Back);
    }
    ui.add_space(sizes.space_s);
    ui.label(
        RichText::new("用户资料")
            .size(theme.font_heading())
            .strong()
            .color(colors.text),
    );
    ui.label(
        RichText::new("设置头像与昵称；账号 ID 只读。")
            .size(theme.font_small())
            .color(colors.muted),
    );
    ui.add_space(sizes.space_l);

    // 头像 + 操作。
    ui.horizontal(|ui| {
        let side = sizes.avatar_size * 3.0;
        let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(side), Sense::hover());
        let fallback = avatar::initial(&page.nickname);
        avatar::paint_avatar(ui, theme, rect, &fallback, &page.avatar);
        ui.add_space(sizes.space_m);
        ui.vertical(|ui| {
            ui.label(
                RichText::new("头像")
                    .size(theme.font_body())
                    .color(colors.text),
            );
            ui.add_space(sizes.space_xs);
            let pick = ui.add_enabled(
                !page.saving,
                buttons::button(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Compact,
                    "选择图片…",
                ),
            );
            if pick.clicked() {
                action = Some(ProfileAction::PickAvatar);
            }
            let clear = ui.add_enabled(
                !page.saving && !page.avatar.is_empty(),
                buttons::button(
                    theme,
                    ButtonKind::Secondary,
                    ButtonSize::Compact,
                    "清除头像",
                ),
            );
            if clear.clicked() {
                action = Some(ProfileAction::ClearAvatar);
            }
            ui.label(
                RichText::new(
                    "PNG/JPEG；拖动与缩放选择圆形区域，保存为 128×128 JPEG（≤65535 字节）。",
                )
                .size(theme.font_small())
                .color(colors.muted),
            );
        });
    });
    ui.add_space(sizes.space_l);

    ui.label(
        RichText::new("昵称")
            .size(theme.font_body())
            .color(colors.text),
    );
    ui.add_space(sizes.space_xs);
    let edit = ui.add_enabled(
        !page.saving,
        egui::TextEdit::singleline(&mut page.nickname)
            .hint_text("输入昵称（1–32 个字符）")
            .char_limit(PROFILE_NICKNAME_MAX_CHARS)
            .desired_width(f32::INFINITY),
    );
    let edit = crate::a11y::name_text_input(edit, "昵称");
    if edit.changed() {
        page.error = None;
    }
    let count = page.nickname.trim().chars().count();
    ui.label(
        RichText::new(format!(
            "{count}/{PROFILE_NICKNAME_MAX_CHARS} 个字符（1–{PROFILE_NICKNAME_MAX_CHARS}；留空将使用默认昵称 {DEFAULT_NICKNAME}）"
        ))
        .size(theme.font_small())
        .color(colors.muted),
    );
    let normalized = normalize_profile_nickname_input(&page.nickname);
    if let Err(error) = &normalized {
        error_label(ui, theme, error);
    } else if let Some(error) = &page.error {
        error_label(ui, theme, error);
    }
    ui.add_space(sizes.space_m);

    ui.label(
        RichText::new("账号 ID")
            .size(theme.font_body())
            .color(colors.text),
    );
    ui.label(
        RichText::new(page.account_id.as_str())
            .monospace()
            .size(theme.font_body())
            .color(colors.text),
    );
    ui.label(
        RichText::new("账号 ID 不可修改，用于好友添加，不是登录凭证。")
            .size(theme.font_small())
            .color(colors.muted),
    );
    ui.add_space(sizes.space_l);

    let save_enabled = !page.saving && normalized.is_ok() && page.has_changes();
    let save_label = if page.saving {
        "保存中…"
    } else {
        "保存资料"
    };
    if ui
        .add_enabled(
            save_enabled,
            buttons::button(theme, ButtonKind::Primary, ButtonSize::Regular, save_label),
        )
        .clicked()
    {
        action = Some(ProfileAction::Save);
    }
    if page.saving {
        ui.spinner();
    }
    if !page.has_changes() && !page.saving {
        ui.label(
            RichText::new("资料尚未修改。")
                .size(theme.font_small())
                .color(colors.muted),
        );
    }
    action
}

/// 资料页的 PodApp 包装：从 app 取出页面状态绘制，本帧动作执行后写回。
pub fn profile_page(ui: &mut egui::Ui, app: &mut PodApp) {
    let theme = app.theme.clone();
    let Some(mut page) = app.profile_page.take() else {
        return;
    };
    let action = profile_view(ui, &theme, &mut page);
    match action {
        Some(ProfileAction::Back) => {
            app.close_profile_page();
            return;
        }
        Some(ProfileAction::PickAvatar) => {
            app.profile_page = Some(page);
            app.pick_profile_avatar();
            return;
        }
        Some(ProfileAction::ClearAvatar) => {
            page.avatar.clear();
            page.error = None;
        }
        Some(ProfileAction::Save) => {
            app.profile_page = Some(page);
            app.submit_profile_update();
            return;
        }
        None => {}
    }
    app.profile_page = Some(page);
}

/// 全局头像裁剪弹窗：绘制并处理确认/取消；确认后在 app 内完成 JPEG 编码与写回。
pub fn avatar_crop_modal(ctx: &egui::Context, app: &mut PodApp) {
    let theme = app.theme.clone();
    let Some(mut crop) = app.avatar_crop.take() else {
        return;
    };
    match avatar_crop_dialog(ctx, &theme, &mut crop) {
        Some(AvatarCropAction::Confirm) => {
            app.avatar_crop = Some(crop);
            app.confirm_avatar_crop();
        }
        Some(AvatarCropAction::Cancel) => app.avatar_crop = None,
        None => app.avatar_crop = Some(crop),
    }
}

/// 头像裁剪弹窗的目标：本人资料页，或某个自有 agent 的编辑弹窗。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AvatarCropTarget {
    Profile,
    Agent(String),
}

/// 头像裁剪弹窗状态（源图 + 拖动/缩放参数 + 128×128 预览纹理）。
pub struct AvatarCropDialog {
    /// 确认后写回的目标。
    pub target: AvatarCropTarget,
    /// 解码后的源图（RGBA8，原始分辨率用于最终裁剪）。
    pub source: DecodedImage,
    /// 源文件名（只用于提示，不落盘）。
    pub file_name: String,
    /// 缩放：1.0 = 源图最短边的正方形（cover），上限见 avatar 模块。
    pub zoom: f32,
    /// 裁剪中心（源图像素边界坐标）。
    pub center: [f32; 2],
    /// 弹窗内错误条（编码超限等）。
    pub error: Option<String>,
    preview: Option<egui::TextureHandle>,
    preview_key: Option<(u32, u32, u32)>,
}

impl AvatarCropDialog {
    /// 新建裁剪弹窗：默认中心在图中心，zoom=1（cover）。
    #[must_use]
    pub fn new(target: AvatarCropTarget, source: DecodedImage, file_name: String) -> Self {
        let (center, zoom) = avatar::initial_avatar_crop(&source);
        Self {
            target,
            source,
            file_name,
            zoom,
            center,
            error: None,
            preview: None,
            preview_key: None,
        }
    }

    fn key(&self) -> (u32, u32, u32) {
        (
            self.zoom.to_bits(),
            self.center[0].to_bits(),
            self.center[1].to_bits(),
        )
    }

    /// 把当前 zoom/center 重新渲染为 128×128 预览纹理（只在参数改变时重建）。
    fn refresh_preview(&mut self, ctx: &egui::Context, background: [u8; 3]) {
        let key = self.key();
        if self.preview_key == Some(key) && self.preview.is_some() {
            return;
        }
        match avatar::render_avatar_crop(&self.source, self.zoom, self.center, background) {
            Ok(rgba) => {
                let pixels = egui::ColorImage::from_rgba_unmultiplied(
                    [
                        avatar::AVATAR_PIXELS as usize,
                        avatar::AVATAR_PIXELS as usize,
                    ],
                    &rgba,
                );
                self.preview = Some(ctx.load_texture(
                    "pod-avatar-crop-preview",
                    pixels,
                    egui::TextureOptions::LINEAR,
                ));
                self.preview_key = Some(key);
            }
            Err(error) => self.error = Some(error),
        }
    }
}

/// 裁剪弹窗本帧动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvatarCropAction {
    Confirm,
    Cancel,
}

/// 绘制头像裁剪弹窗；返回确认/取消动作（确认后的编码与应用由 app 完成）。
pub fn avatar_crop_dialog(
    ctx: &egui::Context,
    theme: &ThemeTokens,
    crop: &mut AvatarCropDialog,
) -> Option<AvatarCropAction> {
    let [r, g, b, _] = theme.colors.avatar_bg.to_array();
    crop.refresh_preview(ctx, [r, g, b]);
    let side = theme.sizes.avatar_size * 7.0;
    let outcome = ModalFrame::new("pod_avatar_crop_modal", "裁剪头像")
        .confirm_label("使用此头像")
        .footer_note(
            "拖动图片调整位置；缩放滑杆或滚轮放大/缩小。头像保存为 128×128 JPEG（≤65535 字节）。",
        )
        .show(ctx, theme, |ui, _controls| {
            ui.vertical_centered(|ui| {
                let (rect, response) =
                    ui.allocate_exact_size(egui::Vec2::splat(side), Sense::click_and_drag());
                if let Some(texture) = &crop.preview {
                    let _ = ui.place(
                        rect,
                        egui::Image::new(texture)
                            .fit_to_exact_size(egui::Vec2::splat(side))
                            .corner_radius((side * 0.5).round() as u8),
                    );
                }
                ui.painter().circle_stroke(
                    rect.center(),
                    side * 0.5,
                    egui::Stroke::new(1.0, theme.colors.line),
                );
                if response.dragged() {
                    let delta = response.drag_delta();
                    let source_per_pixel = avatar::avatar_crop_side(&crop.source, crop.zoom) / side;
                    crop.center[0] -= delta.x * source_per_pixel;
                    crop.center[1] -= delta.y * source_per_pixel;
                    crop.center = avatar::clamp_avatar_center(&crop.source, crop.zoom, crop.center);
                    crop.error = None;
                }
                if response.hovered() {
                    let delta = ui.input(|input| input.smooth_scroll_delta.y);
                    if delta.abs() > 0.0 {
                        crop.zoom = avatar::clamp_avatar_zoom(crop.zoom + delta * 0.003);
                        crop.center =
                            avatar::clamp_avatar_center(&crop.source, crop.zoom, crop.center);
                        crop.error = None;
                    }
                }
                let mut zoom = crop.zoom;
                let slider =
                    egui::Slider::new(&mut zoom, avatar::AVATAR_ZOOM_MIN..=avatar::AVATAR_ZOOM_MAX)
                        .text("缩放");
                if ui.add(slider).changed() {
                    crop.zoom = avatar::clamp_avatar_zoom(zoom);
                    crop.center = avatar::clamp_avatar_center(&crop.source, crop.zoom, crop.center);
                    crop.error = None;
                }
                ui.label(
                    RichText::new(format!(
                        "拖动图片选择圆形区域 · 缩放 {:.1}× · {}",
                        crop.zoom, crop.file_name
                    ))
                    .size(theme.font_small())
                    .color(theme.colors.muted),
                );
                if let Some(error) = &crop.error {
                    error_label(ui, theme, error);
                }
            });
        });
    if outcome.buttons.confirm_clicked() {
        return Some(AvatarCropAction::Confirm);
    }
    if outcome.buttons.cancel_clicked() || outcome.closed {
        return Some(AvatarCropAction::Cancel);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatar_crop_dialog_renders_preview_and_confirms_headless() {
        use crate::ui::dialog::test_support;

        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        theme.apply(&ctx);
        let source = DecodedImage {
            width: 4,
            height: 4,
            rgba: vec![180; 4 * 4 * 4],
        };
        let mut crop =
            AvatarCropDialog::new(AvatarCropTarget::Profile, source, "avatar.png".to_owned());
        // 第一帧预热字体与 modal layer；第二帧才取按钮位置。
        let (action, output) = test_support::run(&ctx, Vec::new(), |_ui| {
            avatar_crop_dialog(&ctx, &theme, &mut crop)
        });
        output.drop_without_applying_deltas();
        assert_eq!(action, None);
        assert!(crop.preview.is_some(), "首帧应生成 128×128 预览纹理");
        let (_, output) = test_support::run(&ctx, Vec::new(), |_ui| {
            avatar_crop_dialog(&ctx, &theme, &mut crop)
        });
        let pos = test_support::text_center(&output, "使用此头像");
        output.drop_without_applying_deltas();
        let pos = pos.expect("裁剪弹窗确认按钮必须绘制");
        let (action, output) =
            test_support::click(&ctx, pos, |_ui| avatar_crop_dialog(&ctx, &theme, &mut crop));
        output.drop_without_applying_deltas();
        assert_eq!(action, Some(AvatarCropAction::Confirm));
    }

    #[test]
    fn nickname_rule_trims_defaults_and_rejects_overlong_or_control() {
        assert_eq!(
            normalize_profile_nickname_input("  小明  ").unwrap(),
            "小明"
        );
        assert_eq!(
            normalize_profile_nickname_input("   ").unwrap(),
            DEFAULT_NICKNAME
        );
        let thirty_two = "字".repeat(32);
        assert_eq!(
            normalize_profile_nickname_input(&thirty_two).unwrap(),
            thirty_two
        );
        assert!(normalize_profile_nickname_input(&"字".repeat(33)).is_err());
        assert!(normalize_profile_nickname_input("a\nb").is_err());
        assert!(normalize_profile_nickname_input("a\u{7}b").is_err());
    }

    #[test]
    fn profile_payload_only_sends_changed_fields_and_trims_nickname() {
        let mut page =
            ProfilePage::from_values("acc0000000000", "旧名", "data:image/jpeg;base64,OLD");
        assert_eq!(profile_update_payload(&page).unwrap(), None);
        page.nickname = "  新名  ".to_owned();
        assert_eq!(
            profile_update_payload(&page).unwrap(),
            Some((Some("新名".to_owned()), None))
        );
        page.nickname = "旧名".to_owned();
        page.avatar.clear();
        assert_eq!(
            profile_update_payload(&page).unwrap(),
            Some((None, Some(String::new())))
        );
    }

    #[test]
    fn profile_view_renders_readonly_account_id_and_crop_controls_headless() {
        let ctx = egui::Context::default();
        let theme = ThemeTokens::dark();
        let mut page = ProfilePage::from_values("acc0000000000", "测试用户", "");
        let mut action = None;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            action = profile_view(ui, &theme, &mut page);
        });
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        assert_eq!(action, None);
        assert!(texts.iter().any(|text| text == "用户资料"));
        assert!(texts.iter().any(|text| text == "账号 ID"));
        assert!(texts.iter().any(|text| text == "acc0000000000"));
    }
}
