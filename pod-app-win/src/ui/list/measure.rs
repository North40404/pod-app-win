//! 行测量（U2 内部实现；U3 富内容版本在 `ui/rich`，本文件做行外壳/分派）。
//!
//! 依据：`desktop/02` §3.2（行高缓存/估算规则）、§3.5.1 S1（`ContentHeight` 只含内容区高）、
//! `P2-冻结清单` D-01（行高 = 内容高 + 2 × `row.shell.padding_y`，**U2 加**）、D-07（正文行高 token 21px）。
//!
//! 分派（`desktop/03` §2.2 + U3 任务口径）：
//! - **agent 消息**：`rich_text` 开启时走 `ui::rich`（Markdown/表格/代码/公式），measure 与 render
//!   共用 `RichLayout` 缓存（S1→S2 不变量）；关闭时退化纯文本；
//! - **user/system 消息**：始终纯文本（对齐旧行为；富内容只服务 agent 输出）；
//! - **图片/文件附件**（task-89）：`crate::attachments::block_layout` 给出气泡下方附件块的条目
//!   尺寸（图片加载中固定 220×160 占位、就绪后按实际宽高等比；文件卡片固定高），measure 与
//!   render 共用同一份 `BlockLayout`；就绪尺寸变化经附件内容戳使 `content_sig` 变化 → 单行重测
//!   （S3）；演示数据的 `media` 占位继续保留（`desktop/02` §5.3）。
//!
//! 不变量：`layout_row(...).content_height` 与 [`estimate_row`] 都**只含内容区**，
//! 行高由调用方（[`super::ChatListState`]）加 2 × `row_shell_padding_y`（D-01）。

use std::sync::Arc;

use eframe::egui::{self, Align2, FontId, Stroke, StrokeKind, Vec2};

use crate::attachments;
use crate::demo::{MediaPlaceholder, Message, Role};
use crate::theme::ThemeTokens;
use crate::ui::rich;

use super::{ContentHeight, LayoutParams};

/// 内容签名：表达「影响内容高度的内容」（D-09 口径）。
///
/// P2-1 为纯文本 + 占位，使用 FNV-1a 64（**不新增依赖**）；正式 `ContentSig = blake3(...)`
/// 随 U3 的 `ui/rich/contract.rs` 在 P2-2 落地（本文件只依赖 `Eq` 语义，签名实现可替换）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ContentSig(pub u64);

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 行布局结果：measure 只取 `content_height`，render 用其中的 galley/尺寸绘制。
///
/// `body`/`meta` 是 `Arc<Galley>`（廉价 Clone，egui 内部有 galley 缓存），
/// 测量与绘制共用同一构造，避免两套排版漂移（S1 语义第 3 条）。
pub struct RowLayout {
    /// 正文 galley（富内容行**不绘制**它，仅保持字段形状/兜底）。
    pub body: Arc<egui::Galley>,
    /// 元信息（作者 · 时间）galley；system 消息为 `None`。
    pub meta: Option<Arc<egui::Galley>>,
    /// 气泡尺寸（system = 居中弱化气泡）。
    pub bubble_size: Vec2,
    /// 图片/文件占位高度（0 = 无）。
    pub media_height: f32,
    /// 内容区高度（**不含**行外壳 padding，D-01）。
    pub content_height: f32,
    /// 是否 system 消息（居中、单行弱化样式）。
    pub system: bool,
    /// 富内容布局（`Some` = agent + `rich_text` 开启，走 U3 块渲染）。
    pub rich: Option<Arc<rich::layout::RichLayout>>,
    /// 富内容绘制内容宽（= `LayoutParams.avail_width`）。
    pub rich_width: f32,
    /// 气泡下方附件块（图片缩略图/文件卡片；空 = 无附件，`desktop/03` §6/§8）。
    pub attachment_block: attachments::BlockLayout,
}

/// 内容签名（D-09：text + 附件/占位种类 + 角色；作者/时间不影响高度，不进签名）。
///
/// 附件额外计入 `attachments::content_stamp`（id + 加载状态 + 就绪尺寸）：图片解码完成、
/// 行高由占位变为实际比例后签名变化，触发 U2 单行重测（S3 `on_height_changed` 语义）。
#[must_use]
pub fn content_sig(message: &Message) -> ContentSig {
    let mut hash = FNV_OFFSET_BASIS;
    hash = fnv_byte(hash, role_tag(message.role));
    if let Some(media) = message.media {
        hash = fnv_byte(hash, media.tag());
    }
    for byte in message.text.as_bytes() {
        hash = fnv_byte(hash, *byte);
    }
    if !message.attachments.is_empty() {
        hash = fnv_byte(hash, 0x2A);
        for byte in attachments::content_stamp(&message.attachments).to_le_bytes() {
            hash = fnv_byte(hash, byte);
        }
    }
    ContentSig(hash)
}

/// S1 形状的测量：返回**内容区**高度（不含行外壳 padding）。
#[must_use]
pub fn measure_row(
    painter: &egui::Painter,
    theme: &ThemeTokens,
    message: &Message,
    params: &LayoutParams,
) -> ContentHeight {
    ContentHeight {
        height: layout_row(painter, theme, message, params).content_height,
        // 纯文本首版不需要基线（U3 §15 #5 首版垂直居中）；保留字段供 U3 阅读器/行内公式。
        baseline: None,
    }
}

/// 未测量行的估算**内容区**高度（§3.2；只参与总高与滚动条）。
///
/// 字号缩放（S5 `LayoutParams::font_scale`，`desktop/10` §5.2）：估算与实测必须用同一倍率，
/// 否则字号档变化后「已测行按新字号、未测行按旧字号」，大面积行高跳变（§5.5 风险表）。
#[must_use]
pub fn estimate_row(theme: &ThemeTokens, message: &Message, params: &LayoutParams) -> f32 {
    let sizes = &theme.sizes;
    let width = params.avail_width as f32;
    let scale = params.font_scale.as_ratio();
    match message.role {
        Role::System => {
            // 换行宽比例/最小宽/小字行高均为 token（`desktop/10` §5.1 魔法倍率收敛点）。
            let wrap = theme.system_wrap_width(width);
            let lines = estimated_line_count(&message.text, sizes.font_size_small * scale, wrap);
            lines * sizes.line_height_small * scale + 2.0 * sizes.space_xs
        }
        Role::Agent | Role::User => {
            let body_height =
                estimated_line_count(&message.text, sizes.font_size_body * scale, width)
                    * sizes.line_height_body
                    * scale
                    + 2.0 * sizes.bubble_padding_y;
            let (media_height, media_gap) = media_estimate(message, sizes.space_s);
            let attachment_block = attachments::block_layout(&message.attachments, width, theme);
            let attachment_gap = if attachment_block.is_empty() {
                0.0
            } else {
                sizes.space_s
            };
            body_height
                + media_gap
                + media_height
                + attachment_gap
                + attachment_block.height
                + sizes.space_xs
                + sizes.line_height_small * scale
        }
    }
}

/// 行高（内容 + 2 × `row.shell.padding_y`，D-01 由 U2 加）。
#[must_use]
pub fn row_height(theme: &ThemeTokens, content_height: f32) -> f32 {
    content_height.max(0.0) + 2.0 * theme.sizes.row_shell_padding_y
}

/// 估算行高（内容估算 + 行外壳 padding）。
#[must_use]
pub fn estimate_row_height(theme: &ThemeTokens, message: &Message, params: &LayoutParams) -> f32 {
    row_height(theme, estimate_row(theme, message, params))
}

/// 行布局（measure 与 render 共用）：agent 富内容优先，其余纯文本 + 图片/文件占位。
pub fn layout_row(
    painter: &egui::Painter,
    theme: &ThemeTokens,
    message: &Message,
    params: &LayoutParams,
) -> RowLayout {
    let sizes = theme.sizes;
    let colors = theme.colors;
    let width = params.avail_width as f32;
    // 字号缩放（S5）：字体像素 = token 基准 × `font_scale`；S5 冻结的 6 个布局 token 不缩放。
    let scale = params.font_scale.as_ratio();

    if message.role == Role::System {
        let wrap = theme.system_wrap_width(width);
        let body = painter.layout(
            message.text.clone(),
            FontId::proportional(sizes.font_size_small * scale),
            colors.muted,
            wrap,
        );
        let bubble_size = egui::vec2(
            body.size().x + sizes.space_m * 2.0,
            body.size().y + sizes.space_xs * 2.0,
        );
        return RowLayout {
            content_height: bubble_size.y,
            bubble_size,
            body,
            meta: None,
            media_height: 0.0,
            system: true,
            rich: None,
            rich_width: 0.0,
            attachment_block: attachments::BlockLayout::default(),
        };
    }

    let mine = message.role == Role::User;
    let text_color = if mine {
        colors.bubble_me_text
    } else {
        colors.bubble_them_text
    };
    // 元信息行：`作者 · 时间`；有 @mention 时追加 `· @名字`（账号 v2 / S4 §5：
    // 显示 name 快照解析后的名字，不显示 id 类型；最多 3 个、每个截断到 12 字符防溢出）。
    let mut meta_text = format!("{} · {}", message.author, message.at);
    if !message.mentions.is_empty() {
        let names: Vec<String> = message
            .mentions
            .iter()
            .take(3)
            .map(|name| {
                let trimmed = name.trim();
                let short: String = trimmed.chars().take(12).collect();
                if trimmed.chars().count() > 12 {
                    format!("{short}…")
                } else {
                    short
                }
            })
            .collect();
        meta_text.push_str(&format!(" · @{}", names.join(" @")));
    }
    let meta = painter.layout_no_wrap(
        meta_text,
        FontId::proportional(sizes.font_size_small * scale),
        colors.muted,
    );
    let media_height = message.media.map_or(0.0, MediaPlaceholder::reserved_height);
    let media_gap = if media_height > 0.0 {
        sizes.space_s
    } else {
        0.0
    };
    // 附件块（图片/文件卡片）：先按可用宽布局；气泡内容宽可能因附件变宽，再按最终宽重算一遍。
    let mut attachment_block = attachments::block_layout(&message.attachments, width, theme);
    let attachment_gap = if attachment_block.is_empty() {
        0.0
    } else {
        sizes.space_s
    };
    // 只对可见 ±overscan 行（measure/paint 调用方）排队下载：UI 非阻塞、不一次拉整窗口。
    for attachment in &message.attachments {
        attachments::ensure_loaded(attachment);
    }

    // U3：agent 消息走富内容（Markdown/表格/代码/公式）；user/system 保持纯文本。
    if !mine && let Some(rich) = rich::layout_message(painter, theme, message, params) {
        // measure 与 render 共用同一份 RichLayout 缓存；body 仅保持字段形状（不绘制）。
        let body = painter.layout_no_wrap(
            " ".to_owned(),
            FontId::proportional(sizes.font_size_body * scale),
            text_color,
        );
        // 含块级元素（表格/代码/公式）的气泡取满可用宽；纯文本块按最长行 fit-content。
        let rich_width = if rich.has_block_level {
            width
        } else {
            rich.content_width
        };
        let content_width = rich_width.max(attachment_block.width);
        if attachment_block.width < content_width {
            attachment_block =
                attachments::block_layout(&message.attachments, content_width, theme);
        }
        let bubble_size = egui::vec2(
            content_width + sizes.bubble_padding_x * 2.0,
            rich.height + sizes.bubble_padding_y * 2.0,
        );
        let content_height = bubble_size.y
            + media_gap
            + media_height
            + attachment_gap
            + attachment_block.height
            + sizes.space_xs
            + meta.size().y;
        return RowLayout {
            content_height,
            bubble_size,
            body,
            meta: Some(meta),
            media_height,
            system: false,
            rich: Some(rich),
            rich_width,
            attachment_block,
        };
    }

    let body = painter.layout(
        message.text.clone(),
        FontId::proportional(sizes.font_size_body * scale),
        text_color,
        width,
    );
    let content_width = body.size().x.max(attachment_block.width);
    if attachment_block.width < content_width {
        attachment_block = attachments::block_layout(&message.attachments, content_width, theme);
    }
    let bubble_size = egui::vec2(
        content_width + sizes.bubble_padding_x * 2.0,
        body.size().y + sizes.bubble_padding_y * 2.0,
    );
    let content_height = bubble_size.y
        + media_gap
        + media_height
        + attachment_gap
        + attachment_block.height
        + sizes.space_xs
        + meta.size().y;
    RowLayout {
        content_height,
        bubble_size,
        body,
        meta: Some(meta),
        media_height,
        system: false,
        rich: None,
        rich_width: 0.0,
        attachment_block,
    }
}

/// 绘制一行（**不画行外壳**之外的交互；命中区域/折叠展开属后续 U3 阶段）。
///
/// `row_rect` 是整行矩形（含 `row.shell.padding_y`）；内容在内部纵向居中带 padding，
/// 与 [`layout_row`] 的高度独立——即使该行仍是估算高度，也按真实布局绘制并被 `row_rect` 裁剪。
/// 富内容行把 `ui` 交给 [`rich::render`]（代码复制/表格横滚需要交互与子 `Ui`）。
pub fn paint_row(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    message: &Message,
    row_rect: egui::Rect,
    params: &LayoutParams,
) {
    let sizes = theme.sizes;
    let colors = theme.colors;
    // CUA/AccessKit：只为已绘制（可见 ± overscan）的消息气泡建一个只读 Label 节点。
    // Id 用消息身份做 stamp；不遍历未加载/不可见消息，不维护第二份文本状态。
    let row_id = ui.scope_id().with((
        "pod-message-row",
        message.seq,
        message.message_id.as_deref(),
        message.client_msg_id.as_deref(),
    ));
    let row_response = ui.interact(row_rect, row_id, egui::Sense::hover());
    let accessible_label = if message.text.is_empty() {
        "附件"
    } else {
        message.text.as_str()
    };
    let message_info =
        egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), accessible_label);
    row_response.widget_info(|| message_info.clone());
    let painter = ui.painter().clone();
    let layout = layout_row(&painter, theme, message, params);
    let clipped = painter.with_clip_rect(row_rect.intersect(painter.clip_rect()));
    let content_top = row_rect.top() + sizes.row_shell_padding_y;

    if layout.system {
        let center = egui::pos2(
            row_rect.center().x,
            content_top + layout.bubble_size.y * 0.5,
        );
        let bubble = egui::Rect::from_center_size(center, layout.bubble_size);
        clipped.rect_filled(bubble, sizes.bubble_radius_system as u8, colors.panel_alt);
        clipped.galley(
            bubble.min + egui::vec2(sizes.space_m, sizes.space_xs),
            layout.body.clone(),
            colors.muted,
        );
        return;
    }

    let mine = message.role == Role::User;
    let (fill, text_color, bubble_radius) = if mine {
        (
            colors.bubble_me,
            colors.bubble_me_text,
            sizes.bubble_radius_me,
        )
    } else {
        (
            colors.bubble_them,
            colors.bubble_them_text,
            sizes.bubble_radius_them,
        )
    };
    let bubble_left = if mine {
        row_rect.right() - sizes.row_shell_padding_x - layout.bubble_size.x
    } else {
        row_rect.left() + sizes.row_shell_padding_x + sizes.avatar_size + sizes.row_shell_gap_x
    };
    let bubble =
        egui::Rect::from_min_size(egui::pos2(bubble_left, content_top), layout.bubble_size);
    clipped.rect_filled(bubble, bubble_radius as u8, fill);
    if let Some(rich) = &layout.rich {
        // U3 富内容：从气泡内边距左上角开始逐块回放（不画纯文本 galley）。
        let content_origin =
            bubble.min + egui::vec2(sizes.bubble_padding_x, sizes.bubble_padding_y);
        rich::render::paint_blocks(
            ui,
            theme,
            content_origin,
            layout.rich_width,
            rich,
            rich::content_hash(&message.text),
        );
    } else {
        clipped.galley(
            bubble.min + egui::vec2(sizes.bubble_padding_x, sizes.bubble_padding_y),
            layout.body.clone(),
            text_color,
        );
    }

    let mut below = bubble.bottom();
    if layout.media_height > 0.0 {
        below += sizes.space_s;
        let media_rect = egui::Rect::from_min_size(
            egui::pos2(bubble.left(), below),
            egui::vec2(bubble.width(), layout.media_height),
        );
        clipped.rect_filled(media_rect, sizes.radius_s as u8, colors.panel_alt);
        clipped.rect_stroke(
            media_rect,
            sizes.radius_s as u8,
            Stroke::new(sizes.line_width, colors.line),
            StrokeKind::Inside,
        );
        let label = message.media.map_or("占位", MediaPlaceholder::label);
        clipped.text(
            media_rect.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(sizes.font_size_small * params.font_scale.as_ratio()),
            colors.muted,
        );
        below = media_rect.bottom();
    }

    // 附件块（图片缩略图 / 文件卡片）：气泡下方、元信息上方；交互（查看/保存/重试）由
    // `attachments::paint_block` 内部 `ui.interact`/按钮表达（命中区域不越出 content_rect）。
    if !layout.attachment_block.is_empty() {
        below += sizes.space_s;
        attachments::paint_block(
            ui,
            theme,
            &layout.attachment_block,
            egui::pos2(bubble.left(), below),
            row_rect.intersect(painter.clip_rect()),
        );
        below += layout.attachment_block.height;
    }

    if let Some(meta) = &layout.meta {
        let meta_pos = if mine {
            egui::pos2(
                row_rect.right() - sizes.row_shell_padding_x - meta.size().x,
                below + sizes.space_xs,
            )
        } else {
            egui::pos2(bubble.left(), below + sizes.space_xs)
        };
        clipped.galley(meta_pos, meta.clone(), colors.muted);
    }

    if !mine {
        let avatar_center = egui::pos2(
            row_rect.left() + sizes.row_shell_padding_x + sizes.avatar_size * 0.5,
            content_top + sizes.avatar_size * 0.5,
        );
        clipped.circle_filled(avatar_center, sizes.avatar_size * 0.5, colors.avatar_bg);
        let initial = message
            .author
            .chars()
            .next()
            .map_or_else(String::new, |value| value.to_string());
        clipped.text(
            avatar_center,
            Align2::CENTER_CENTER,
            initial,
            FontId::proportional(sizes.font_size_small * params.font_scale.as_ratio()),
            colors.avatar_text,
        );
    }
}

fn media_estimate(message: &Message, gap: f32) -> (f32, f32) {
    let height = message.media.map_or(0.0, MediaPlaceholder::reserved_height);
    if height > 0.0 {
        (height, gap)
    } else {
        (0.0, 0.0)
    }
}

/// 估算行数：按「全角 = 1 × 字号、半角 = 0.55 × 字号」折算宽度（§3.2 文本按字符数/平均字宽）。
fn estimated_line_count(text: &str, font_size: f32, wrap_width: f32) -> f32 {
    let wrap = wrap_width.max(1.0);
    let mut total = 0.0f32;
    for line in text.split('\n') {
        let units: f32 = line
            .chars()
            .map(|value| if value.is_ascii() { 0.55 } else { 1.0 })
            .sum();
        total += (units * font_size / wrap).ceil().max(1.0);
    }
    total.max(1.0)
}

const fn role_tag(role: Role) -> u8 {
    match role {
        Role::User => 1,
        Role::Agent => 2,
        Role::System => 3,
    }
}

fn fnv_byte(hash: u64, byte: u8) -> u64 {
    (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
}

#[cfg(test)]
mod tests {
    use eframe::egui;

    use super::*;
    use crate::attachments;
    use crate::demo::AttachmentView;
    use crate::ui::list::{DprBucket, FontScale};

    /// 附件测试用固定 id（32 位小写 hex）。
    const IMAGE_FILE_ID: &str = "0123456789abcdef0123456789abcdef";
    const PDF_FILE_ID: &str = "fedcba9876543210fedcba9876543210";

    fn theme() -> ThemeTokens {
        ThemeTokens::dark()
    }

    fn params(avail_width: u32) -> LayoutParams {
        LayoutParams {
            avail_width,
            font_scale: FontScale::IDENTITY,
            dpr: DprBucket::D100,
            rich_text: false,
        }
    }

    fn message(role: Role, text: &str) -> Message {
        Message {
            role,
            author: "我".to_owned(),
            at: "10:00".to_owned(),
            text: text.to_owned(),
            divider: None,
            media: None,
            attachments: Vec::new(),
            mentions: Vec::new(),
            seq: 0,
            delivery: crate::demo::DeliveryState::Synced,
            client_msg_id: None,
            message_id: None,
        }
    }

    #[test]
    fn estimate_is_monotonic_in_text_length() {
        let theme = theme();
        let params = params(320);
        let short = estimate_row(&theme, &message(Role::Agent, "你好"), &params);
        let long = estimate_row(
            &theme,
            &message(Role::Agent, &"这是一条比较长的中文演示消息".repeat(8)),
            &params,
        );
        assert!(short > 0.0);
        assert!(long > short * 2.0, "短 {short} 长 {long}");
        // 换行必须计入行数。
        let wrapped = estimate_row(
            &theme,
            &message(Role::Agent, "第一行\n第二行\n第三行"),
            &params,
        );
        assert!(wrapped > short);
        // 内容区高度不含行外壳 padding（D-01）。
        let estimated_row = estimate_row_height(&theme, &message(Role::Agent, "你好"), &params);
        approx(estimated_row, short + 2.0 * theme.sizes.row_shell_padding_y);
    }

    #[test]
    fn estimate_media_reserves_fixed_height() {
        let theme = theme();
        let params = params(320);
        let text_only = estimate_row(&theme, &message(Role::Agent, "一张图片"), &params);
        let mut with_image = message(Role::Agent, "一张图片");
        with_image.media = Some(MediaPlaceholder::Image);
        let image = estimate_row(&theme, &with_image, &params);
        let mut with_file = message(Role::Agent, "一个文件");
        with_file.media = Some(MediaPlaceholder::File);
        let file = estimate_row(&theme, &with_file, &params);
        assert!(image > text_only + MediaPlaceholder::Image.reserved_height());
        assert!(file > estimate_row(&theme, &message(Role::Agent, "一个文件"), &params));
        assert!(image > file, "图片占位应高于文件卡");
        approx(
            image - text_only,
            MediaPlaceholder::Image.reserved_height() + theme.sizes.space_s,
        );
    }

    #[test]
    fn content_sig_tracks_height_relevant_content_only() {
        let base = message(Role::Agent, "同一条消息");
        let same = message(Role::Agent, "同一条消息");
        assert_eq!(content_sig(&base), content_sig(&same));

        let changed_text = message(Role::Agent, "改过的消息");
        assert_ne!(content_sig(&base), content_sig(&changed_text));

        let mut changed_media = message(Role::Agent, "同一条消息");
        changed_media.media = Some(MediaPlaceholder::Image);
        assert_ne!(content_sig(&base), content_sig(&changed_media));

        assert_ne!(
            content_sig(&base),
            content_sig(&message(Role::System, "同一条消息"))
        );
    }

    /// 用无头 egui 上下文验证「同一份布局」的高度：长文本/窄宽度 → 更高。
    #[test]
    fn layout_row_measures_text_height_headless() {
        let ctx = egui::Context::default();
        let theme = theme();
        let mut heights = Vec::new();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            for (text, avail) in [
                ("你好", 320u32),
                ("短消息", 320u32),
                (
                    "这是一条会换行的比较长的演示消息，用来验证排版高度随内容增长。",
                    200u32,
                ),
            ] {
                let content =
                    measure_row(painter, &theme, &message(Role::Agent, text), &params(avail));
                heights.push(content.height);
            }
        });
        output.drop_without_applying_deltas();
        assert_eq!(heights.len(), 3);
        assert!(heights.iter().all(|height| *height > 0.0));
        assert!(heights[2] > heights[1], "窄宽度长文本应更高：{heights:?}");
        // 行高 = 内容高 + 2 × shell padding（D-01）。
        approx(
            heights[0] + 2.0 * theme.sizes.row_shell_padding_y,
            row_height(&theme, heights[0]),
        );
    }

    fn approx(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() <= 1e-3,
            "实际 {actual}，期望 {expected}"
        );
    }

    /// 字号缩放（S5）：估算与实测都乘 `LayoutParams::font_scale`，且两者同向增长。
    #[test]
    fn font_scale_scales_estimated_and_measured_heights() {
        let theme = theme();
        let text = "你好";
        let estimate = |scale: f32| {
            let params = LayoutParams {
                font_scale: FontScale::from_ratio(scale),
                ..params(320)
            };
            estimate_row(&theme, &message(Role::User, text), &params)
        };
        let (small, normal, large) = (estimate(0.875), estimate(1.0), estimate(1.25));
        assert!(
            small < normal && normal < large,
            "{small} < {normal} < {large}"
        );
        // 单行正文高度 = `line_height_body × scale` + 两侧 padding/元信息小字行高（等比）。
        let scaled_part = (theme.sizes.line_height_body + theme.sizes.line_height_small) * 0.25;
        approx(large - normal, scaled_part);

        // 系统消息（小字行高）同样缩放。
        let system_estimate = |scale: f32| {
            let params = LayoutParams {
                font_scale: FontScale::from_ratio(scale),
                ..params(320)
            };
            estimate_row(&theme, &message(Role::System, text), &params)
        };
        assert!(system_estimate(1.25) > system_estimate(1.0));

        // 实测（galley 高度）随字号增长：无头上下文下比较 100% 与 125%。
        let ctx = egui::Context::default();
        let mut heights = Vec::new();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            for scale in [1.0_f32, 1.25] {
                let params = LayoutParams {
                    font_scale: FontScale::from_ratio(scale),
                    ..params(320)
                };
                heights
                    .push(measure_row(painter, &theme, &message(Role::User, text), &params).height);
            }
        });
        output.drop_without_applying_deltas();
        let (normal_height, large_height) = (heights[0], heights[1]);
        assert!(
            large_height > normal_height,
            "字号档变大 → 实测高度应变大：{normal_height} vs {large_height}"
        );
        let ratio = large_height / normal_height;
        assert!(
            (1.05..=1.45).contains(&ratio),
            "125% 档实测高度比例应在 1.05–1.45：{ratio}"
        );
        // S5 冻结 token 不随字号缩放（行外壳 padding 换行宽公式保持稳定）。
        assert_eq!(
            theme.sizes.row_shell_padding_y,
            ThemeTokens::with_font_scale(1.25).sizes.row_shell_padding_y
        );
    }

    /// 图片附件：加载中固定占位；就绪后按实际宽等高、内容签名变化、行高随之变化（S3）。
    #[test]
    fn image_attachment_ready_changes_content_sig_and_row_height() {
        attachments::reset();
        let theme = theme();
        let params = params(320);
        let mut with_image = message(Role::Agent, "看图");
        with_image.attachments = vec![AttachmentView::new(
            IMAGE_FILE_ID,
            "image/png",
            "截图.png",
            2048,
            None,
        )];
        let text_only = estimate_row(&theme, &message(Role::Agent, "看图"), &params);
        let pending_estimate = estimate_row(&theme, &with_image, &params);
        assert!(
            pending_estimate > text_only,
            "带图片附件的行应更高：{pending_estimate} vs {text_only}"
        );
        let sig_pending = content_sig(&with_image);
        let mut measured_pending = 0.0;
        let mut measured_ready = 0.0;
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            measured_pending = measure_row(ui.painter(), &theme, &with_image, &params).height;
        });
        output.drop_without_applying_deltas();

        // 就绪：800×1200 竖图 → 显示 320×480（宽受 320 上限夹取，高于 160 占位）。
        attachments::mark_ready_for_test(IMAGE_FILE_ID, 800, 1200);
        let sig_ready = content_sig(&with_image);
        assert_ne!(
            sig_pending, sig_ready,
            "图片就绪后内容签名必须变化（触发 U2 单行重测）"
        );
        let ready_estimate = estimate_row(&theme, &with_image, &params);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            measured_ready = measure_row(ui.painter(), &theme, &with_image, &params).height;
        });
        output.drop_without_applying_deltas();
        assert!(
            measured_ready > measured_pending,
            "就绪图（320×480）应高于占位（220×160）：{measured_ready} vs {measured_pending}"
        );
        // 估算与实测同向（估算走同一 block_layout）。
        assert!(
            ready_estimate > pending_estimate,
            "估算也应随就绪尺寸变大：{ready_estimate} vs {pending_estimate}"
        );
        // 行高 = 内容高 + 2 × shell padding（D-01 由 U2 加）。
        approx(
            row_height(&theme, measured_ready),
            measured_ready + 2.0 * theme.sizes.row_shell_padding_y,
        );
        attachments::reset();
    }

    /// 非图片附件：文件卡片（固定高、与可用宽同宽）+ 无附件时高度不变。
    #[test]
    fn file_attachment_reserves_card_height_and_paints_headless() {
        attachments::reset();
        let theme = theme();
        let params = params(480);
        let plain = message(Role::Agent, "一个文件");
        let mut with_file = message(Role::Agent, "一个文件");
        with_file.attachments = vec![AttachmentView::new(
            PDF_FILE_ID,
            "application/pdf",
            "报告.pdf",
            1_830_000,
            None,
        )];
        let ctx = egui::Context::default();
        let mut heights = Vec::new();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            heights.push(measure_row(ui.painter(), &theme, &with_file, &params).height);
            heights.push(measure_row(ui.painter(), &theme, &plain, &params).height);
        });
        output.drop_without_applying_deltas();
        assert!(heights[1] > 0.0);
        assert!(heights[0] > heights[1], "文件卡行应更高：{heights:?}");
        // 附件改变内容签名（无附件消息的签名不含附件戳 → 既有消息行高不受影响）。
        assert_ne!(content_sig(&plain), content_sig(&with_file));
        attachments::reset();
    }
}
