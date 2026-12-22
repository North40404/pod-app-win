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
/// H5：引用块布局（气泡内首块）。sender/time 可空（原文不可用时只显示「原文不可用」）。
pub struct QuoteLayout {
    pub sender: Option<Arc<egui::Galley>>,
    pub summary: Arc<egui::Galley>,
    pub size: Vec2,
    pub bar_width: f32,
    pub pad_x: f32,
    pub pad_y: f32,
}

pub struct RowLayout {
    /// 正文 galley（富内容行**不绘制**它，仅保持字段形状/兜底）。
    pub body: Arc<egui::Galley>,
    /// 元信息（作者 · 时间）galley；system 消息为 `None`。
    pub meta: Option<Arc<egui::Galley>>,
    /// 气泡尺寸（system = 居中弱化气泡；纯附件行 height=0、width=附件列宽）。
    pub bubble_size: Vec2,
    /// 是否绘制正文/引用气泡（纯附件、无 quote/text 时为 false：不画空 bubble rect）。
    pub has_bubble: bool,
    /// H5 引用块布局（仅 reply_to_id/reply_to_seq 存在时 Some）。
    pub quote: Option<QuoteLayout>,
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

/// H5：引用块布局尺寸（layout_row/paint_row 共用；80 scalar/原文不可用/附件-only 摘要
/// 已在 `message.quote_preview` 派生；这里只做排版，不落库）。
fn quote_layout(
    painter: &egui::Painter,
    theme: &ThemeTokens,
    message: &Message,
    width: f32,
    scale: f32,
) -> Option<QuoteLayout> {
    let sizes = theme.sizes;
    let colors = theme.colors;
    let has_reply = message
        .reply_to_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty())
        || message.reply_to_seq.is_some();
    if !has_reply {
        return None;
    }
    let preview = message.quote_preview.as_ref();
    let sender_text = preview
        .filter(|preview| preview.available)
        .map(|preview| format!("{} · {}", preview.sender, preview.time))
        .unwrap_or_default();
    let summary_text = preview
        .filter(|preview| preview.available)
        .map(|preview| preview.summary.clone())
        .unwrap_or_else(|| "原文不可用".to_owned());
    let bar_width = (sizes.line_width * 2.0).max(2.0);
    let pad_x = sizes.space_s;
    let pad_y = sizes.space_xs;
    let inner_width = (width - pad_x * 2.0 - bar_width - sizes.space_xs).max(24.0);
    let sender = (!sender_text.is_empty()).then(|| {
        painter.layout(
            sender_text,
            FontId::proportional(sizes.font_size_small * scale),
            colors.muted,
            inner_width,
        )
    });
    let summary = painter.layout(
        summary_text,
        FontId::proportional(sizes.font_size_body * scale),
        colors.text,
        inner_width,
    );
    let sender_h = sender.as_ref().map_or(0.0, |galley| galley.size().y);
    let gap = if sender.is_some() {
        sizes.space_xs
    } else {
        0.0
    };
    let inner_w = summary
        .size()
        .x
        .max(sender.as_ref().map_or(0.0, |galley| galley.size().x));
    let size = egui::vec2(
        (inner_w + pad_x * 2.0 + bar_width + sizes.space_xs).min(width.max(1.0)),
        pad_y * 2.0 + sender_h + gap + summary.size().y,
    );
    Some(QuoteLayout {
        sender,
        summary,
        size,
        bar_width,
        pad_x,
        pad_y,
    })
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
    // H5：引用块是内容。reply 字段或派生摘要/可用性/发送者/时间变化必须触发重测（S3）。
    if message.reply_to_id.is_some() || message.reply_to_seq.is_some() {
        hash = fnv_byte(hash, 0x51);
        if let Some(id) = message.reply_to_id.as_deref() {
            for byte in id.as_bytes() {
                hash = fnv_byte(hash, *byte);
            }
        }
        for byte in message.reply_to_seq.unwrap_or(0).to_le_bytes() {
            hash = fnv_byte(hash, byte);
        }
        if let Some(preview) = &message.quote_preview {
            hash = fnv_byte(hash, u8::from(preview.available));
            hash = fnv_byte(hash, u8::from(preview.can_jump));
            for byte in preview
                .sender
                .as_bytes()
                .iter()
                .chain(preview.time.as_bytes())
                .chain(preview.summary.as_bytes())
            {
                hash = fnv_byte(hash, *byte);
            }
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
            let has_text = !message.text.trim().is_empty();
            let has_reply = message
                .reply_to_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
                || message.reply_to_seq.is_some();
            let quote_h = if has_reply {
                let preview = message.quote_preview.as_ref();
                let summary = preview
                    .filter(|preview| preview.available)
                    .map(|preview| preview.summary.as_str())
                    .unwrap_or("原文不可用");
                let summary_lines = estimated_line_count(
                    summary,
                    sizes.font_size_body * scale,
                    (width - 2.0 * sizes.space_s - sizes.line_width * 2.0).max(24.0),
                );
                let sender_h = if preview.is_some_and(|preview| preview.available) {
                    sizes.line_height_small * scale + sizes.space_xs
                } else {
                    0.0
                };
                summary_lines * sizes.line_height_body * scale + sender_h + 2.0 * sizes.space_xs
            } else {
                0.0
            };
            let (media_height, media_gap) = media_estimate(message, sizes.space_s);
            let has_bubble = has_text || has_reply || media_height > 0.0;
            // task-121 最终口径：附件块自身宽度仍按 content width（不拉宽到 bubble 外宽）；
            // 混合消息只在 paint 按消息方向贴气泡外沿（mine 右对齐 / them 左对齐）。
            let attachment_block = attachments::block_layout(&message.attachments, width, theme);
            // task-120：估算与 layout_row 同口径——纯文本先看自然宽（fit-content）；
            // 只有超过最大 width 才按 width 换行；quote/附件/media 仍按 max width。
            let fit_width = if has_text && !has_reply && media_height <= 0.0 {
                // task-122：带附件的普通文本同样 natural fit-content（附件块高度另计）。
                estimated_natural_text_width(&message.text, sizes.font_size_body * scale)
                    .min(width)
                    .max(1.0)
            } else {
                width
            };
            let body_height = if has_text {
                estimated_line_count(&message.text, sizes.font_size_body * scale, fit_width)
                    * sizes.line_height_body
                    * scale
            } else {
                0.0
            };
            let quote_gap = if has_reply && has_text {
                sizes.space_s
            } else {
                0.0
            };
            let bubble_height = if has_bubble {
                body_height + quote_h + quote_gap + 2.0 * sizes.bubble_padding_y
            } else {
                0.0
            };
            // 竖向 gap 保持原样（task-121 更正：只改横向，不改竖向）；media_gap 也不改。
            let attachment_gap = if attachment_block.is_empty() {
                0.0
            } else if has_bubble {
                sizes.space_s
            } else {
                0.0
            };
            bubble_height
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
            has_bubble: true,
            quote: None,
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
    // H5：正文空白判定（Q-ENH-07：仅空白也按无正文）；quote 块是内容，纯附件不再画空气泡。
    let has_text = !message.text.trim().is_empty();
    let quote = quote_layout(painter, theme, message, width, scale);
    let quote_h = quote.as_ref().map_or(0.0, |quote| quote.size.y);
    let quote_w = quote.as_ref().map_or(0.0, |quote| quote.size.x);
    let quote_gap = if quote.is_some() && has_text {
        sizes.space_s
    } else {
        0.0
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
        let content_width = rich_width.max(attachment_block.width).max(quote_w);
        if attachment_block.width < content_width {
            attachment_block =
                attachments::block_layout(&message.attachments, content_width, theme);
        }
        let bubble_size = egui::vec2(
            content_width + sizes.bubble_padding_x * 2.0,
            quote_h + quote_gap + rich.height + sizes.bubble_padding_y * 2.0,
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
            has_bubble: true,
            quote,
            body,
            meta: Some(meta),
            media_height,
            system: false,
            rich: Some(rich),
            rich_width,
            attachment_block,
        };
    }

    // task-120：普通纯文本气泡 fit-content（自然宽，最大 width）；有 quote/附件/
    // media 占位时保持旧口径 max(body, attachment_block, quote_w)（body 按 max 布局）。
    // task-122：无 quote/media 的普通文本即使带附件块也 fit-content（附件块宽不变）；
    // quote/media 仍保持 max 宽旧口径（纯附件走 has_text=false 分支不变）。
    let force_full_width = quote.is_some() || media_height > 0.0;
    let (body, fitted_text_width) = if has_text {
        let font = FontId::proportional(sizes.font_size_body * scale);
        if force_full_width {
            (
                painter.layout(message.text.clone(), font, text_color, width),
                None,
            )
        } else {
            let natural = painter.layout_no_wrap(message.text.clone(), font.clone(), text_color);
            let natural_width = natural.size().x;
            if natural_width <= width {
                (natural, Some(natural_width))
            } else {
                let wrapped = painter.layout(message.text.clone(), font, text_color, width);
                let wrapped_width = wrapped.size().x; // 先取宽再 move Arc；超最大宽固定为 width。
                (wrapped, Some(width.max(wrapped_width.min(width))))
            }
        }
    } else {
        // 纯附件/仅引用：不测空正文（不生成正文文字气泡）；保留字段形状供兼容。
        (
            painter.layout_no_wrap(
                String::new(),
                FontId::proportional(sizes.font_size_body * scale),
                text_color,
            ),
            None,
        )
    };
    let body_h = if has_text { body.size().y } else { 0.0 };
    let has_bubble = has_text || quote.is_some() || media_height > 0.0;
    let content_width =
        fitted_text_width.unwrap_or_else(|| body.size().x.max(attachment_block.width).max(quote_w));
    if attachment_block.width < content_width {
        attachment_block = attachments::block_layout(&message.attachments, content_width, theme);
    }
    let bubble_h = if has_bubble {
        quote_h + quote_gap + body_h + sizes.bubble_padding_y * 2.0
    } else {
        0.0
    };
    let bubble_size = if has_bubble {
        egui::vec2(content_width + sizes.bubble_padding_x * 2.0, bubble_h)
    } else {
        // 纯附件：宽度仅用于对齐（mine 贴右 / them 贴头像后），高度为 0 → 无空 bubble rect。
        egui::vec2(content_width, 0.0)
    };
    let attachment_gap = if attachment_block.is_empty() {
        0.0
    } else if has_bubble {
        sizes.space_s
    } else {
        0.0
    };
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
        has_bubble,
        quote,
        body,
        meta: Some(meta),
        media_height,
        system: false,
        rich: None,
        rich_width: 0.0,
        attachment_block,
    }
}

/// H5/task-126：消息内容区的右键动作（复制文本 / 引用）与点击 quote block 的 jump。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowInteraction {
    /// task-126：复制 message.text 原文（不含 quote/sender/time；含 failed/readOnly/transient）。
    CopyText(String),
    Quote(crate::quote::QuoteTarget),
    JumpQuote(crate::quote::QuoteTarget),
}

fn quote_target_from_reply(message: &Message) -> Option<crate::quote::QuoteTarget> {
    let reply_id = message
        .reply_to_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    Some(crate::quote::QuoteTarget {
        message_id: reply_id.to_owned(),
        seq: message.reply_to_seq.unwrap_or(0),
    })
}

fn paint_quote_block(
    clipped: &egui::Painter,
    theme: &ThemeTokens,
    quote: &QuoteLayout,
    origin: egui::Pos2,
) {
    let sizes = theme.sizes;
    let colors = theme.colors;
    let rect = egui::Rect::from_min_size(origin, quote.size);
    clipped.rect_filled(rect, sizes.radius_s as u8, colors.panel_alt);
    let bar = egui::Rect::from_min_size(origin, egui::vec2(quote.bar_width, quote.size.y));
    clipped.rect_filled(bar, sizes.radius_s as u8, colors.accent);
    let text_x = origin.x + quote.bar_width + quote.pad_x;
    let mut y = origin.y + quote.pad_y;
    if let Some(sender) = &quote.sender {
        clipped.galley(egui::pos2(text_x, y), sender.clone(), colors.muted);
        y += sender.size().y + sizes.space_xs;
    }
    clipped.galley(egui::pos2(text_x, y), quote.summary.clone(), colors.text);
}

/// 绘制一行（**不画行外壳**之外的交互；命中区域/折叠展开属后续 U3 阶段）。
///
/// H5：消息内容区（气泡 + quote 块 + 附件块）统一右键「引用」；点击 quote 块 → jump。
/// 纯附件（text 空白且无 quote/占位）不画空 bubble rect，也不 `painter.layout` 正文。
#[allow(clippy::too_many_arguments)]
pub fn paint_row(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    message: &Message,
    row_rect: egui::Rect,
    params: &LayoutParams,
    allow_quote: bool,
    allow_quote_jump: bool,
    highlighted: bool,
) -> Option<RowInteraction> {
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
    let accessible_label = if message.text.trim().is_empty() {
        "附件"
    } else {
        message.text.as_str()
    };
    let message_info =
        egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), accessible_label);
    row_response.widget_info(|| message_info.clone());
    // H5：空白 text 的纯附件行 AccessKit 可访问名必须是「附件」（显式 name，不依赖 Label 自动推导）。
    let _row_response = row_response.accessible_name(accessible_label);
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
        return None;
    }

    let mine = message.role == Role::User;
    let has_text = !message.text.trim().is_empty();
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
    // task-122：短文本气泡可窄于附件块；内容区取 bubble∪attachment 的外包（不得裁掉
    // 伸到 bubble 左侧的 mine 附件，也不得裁掉 them 向右伸出的 block），供右键/可访问区。
    let attachment_left = if mine && layout.has_bubble && !layout.attachment_block.is_empty() {
        // mine：attachment_right = bubble.right（可短于 attachment → left 可 < bubble.left）。
        bubble_left + layout.bubble_size.x - layout.attachment_block.width
    } else {
        bubble_left
    };
    let attachment_right = attachment_left + layout.attachment_block.width;
    let content_left = bubble_left.min(attachment_left);
    let content_right = (bubble_left + layout.bubble_size.x).max(attachment_right);
    // 内容区（不含头像/行外壳/元信息）：覆盖气泡+quote+媒体占位+附件块，供右键引用。
    let media_extra = if layout.media_height > 0.0 {
        sizes.space_s + layout.media_height
    } else {
        0.0
    };
    let attachment_extra = if layout.attachment_block.is_empty() {
        0.0
    } else {
        (if layout.has_bubble {
            sizes.space_s
        } else {
            0.0
        }) + layout.attachment_block.height
    };
    let content_height = (layout.bubble_size.y + media_extra + attachment_extra).max(1.0);
    let content_rect = egui::Rect::from_min_size(
        egui::pos2(content_left, content_top),
        egui::vec2((content_right - content_left).max(1.0), content_height),
    );
    let content_response = ui.interact(
        content_rect,
        row_id.with(("quote-content", row_rect.top().to_bits())),
        egui::Sense::click(),
    );
    let quote_rect = layout.quote.as_ref().map(|quote| {
        egui::Rect::from_min_size(
            egui::pos2(
                bubble_left + sizes.bubble_padding_x,
                content_top + sizes.bubble_padding_y,
            ),
            quote.size,
        )
    });

    let bubble =
        egui::Rect::from_min_size(egui::pos2(bubble_left, content_top), layout.bubble_size);
    let quote_gap = if layout.quote.is_some() && has_text {
        sizes.space_s
    } else {
        0.0
    };
    if layout.has_bubble {
        clipped.rect_filled(bubble, bubble_radius as u8, fill);
        let content_origin =
            bubble.min + egui::vec2(sizes.bubble_padding_x, sizes.bubble_padding_y);
        let mut cursor_y = content_origin.y;
        if let Some(quote) = &layout.quote {
            paint_quote_block(
                &clipped,
                theme,
                quote,
                egui::pos2(content_origin.x, cursor_y),
            );
            cursor_y += quote.size.y + quote_gap;
        }
        if let Some(rich) = &layout.rich {
            rich::render::paint_blocks(
                ui,
                theme,
                egui::pos2(content_origin.x, cursor_y),
                layout.rich_width,
                rich,
                rich::content_hash(&message.text),
            );
        } else if has_text {
            clipped.galley(
                egui::pos2(content_origin.x, cursor_y),
                layout.body.clone(),
                text_color,
            );
        }
    }

    let mut below = content_top + layout.bubble_size.y;
    if layout.media_height > 0.0 {
        below += sizes.space_s;
        let media_rect = egui::Rect::from_min_size(
            egui::pos2(bubble_left, below),
            egui::vec2(layout.bubble_size.x, layout.media_height),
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
        if layout.has_bubble {
            below += sizes.space_s;
        }
        // task-122：attachment_left 已按 bubble∪attachment 计算（mine right=bubble.right，
        // 可短于 attachment → left 可 < bubble.left；them left=bubble.left）；块宽不变。
        attachments::paint_block(
            ui,
            theme,
            &layout.attachment_block,
            egui::pos2(attachment_left, below),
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
            egui::pos2(bubble_left, below + sizes.space_xs)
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

    if highlighted {
        clipped.rect_stroke(
            content_rect.expand(1.0),
            sizes.radius_m as u8,
            Stroke::new(sizes.line_width * 2.0, colors.accent),
            StrokeKind::Inside,
        );
    }

    // task-126（用户最终定稿）：左键点击消息气泡内容区 → 同一套「消息操作菜单」。
    // - 菜单项：复制文本（text trim 非空即可；failed/pending/只读 DM/transient 也可）、
    //   引用（仅 allow_quote && quote_target_of：Synced/messageId/seq>0/非 System）。
    // - 不再有右键气泡菜单；左键点 quote block 仍优先 JumpQuote、不弹菜单；
    //   附件预览/下载等子控件先消费点击（content_response.clicked() 为 false）→ 不弹菜单。
    // - 空白 + 不可引用 → 不注册/不弹菜单；点击菜单外/ESC/动作后由 Popup 关闭。
    let can_copy_text = !message.text.trim().is_empty();
    let quote_target = allow_quote
        .then(|| crate::quote::quote_target_of(message))
        .flatten();
    let menu_enabled = can_copy_text || quote_target.is_some();
    let clicked = content_response.clicked();
    let clicked_quote_block = clicked
        && quote_rect.is_some_and(|rect| {
            content_response
                .interact_pointer_pos()
                .is_some_and(|pos| rect.contains(pos))
        });
    let jump_target = if clicked_quote_block
        && allow_quote_jump
        && message
            .quote_preview
            .as_ref()
            .is_some_and(|preview| preview.can_jump)
    {
        quote_target_from_reply(message)
    } else {
        None
    };
    let mut copy_action = None;
    let mut quote_action = None;
    if menu_enabled {
        let menu_was_open = egui::Popup::menu(&content_response).is_open();
        // 仅左键触发；再次点同一气泡切换关闭；quote block 点击永远不开菜单（并关旧菜单）。
        let open_command = if clicked_quote_block {
            Some(egui::SetOpenCommand::Bool(false))
        } else if clicked {
            Some(egui::SetOpenCommand::Bool(!menu_was_open))
        } else {
            None
        };
        egui::Popup::menu(&content_response)
            .open_memory(open_command)
            .at_pointer_fixed()
            .show(|ui| {
                if can_copy_text && ui.button("复制文本").clicked() {
                    copy_action = Some(message.text.clone());
                    ui.close();
                }
                if let Some(target) = quote_target.as_ref()
                    && ui.button("引用").clicked()
                {
                    quote_action = Some(target.clone());
                    ui.close();
                }
            });
    }
    if let Some(text) = copy_action {
        return Some(RowInteraction::CopyText(text));
    }
    if let Some(target) = quote_action {
        return Some(RowInteraction::Quote(target));
    }
    if let Some(target) = jump_target {
        return Some(RowInteraction::JumpQuote(target));
    }
    None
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
/// 估算自然文字宽（不换行；显式换行取最长行）：与 layout_row 的 `layout_no_wrap` text width
/// fit-content 口径对齐（全角=1×字号、半角=0.55×字号）。
fn estimated_natural_text_width(text: &str, font_size: f32) -> f32 {
    text.split('\n')
        .map(|line| {
            let units: f32 = line
                .chars()
                .map(|value| if value.is_ascii() { 0.55 } else { 1.0 })
                .sum();
            units * font_size
        })
        .fold(0.0, f32::max)
}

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
            reply_to_id: None,
            reply_to_seq: None,
            quote_preview: None,
        }
    }

    /// task-126 测试助手：打开某条消息的整内容区右键菜单，点击指定文案项，返回 RowInteraction。
    /// 独立 Context/主题；label 不存在（无菜单/无该项）返回 None。
    fn message_menu_action(
        theme: &ThemeTokens,
        message: &Message,
        allow_quote: bool,
        allow_jump: bool,
        label: &str,
    ) -> Option<RowInteraction> {
        let params = params(600);
        let row_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 400.0));
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let (layout, warm) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            let _ = paint_row(ui, theme, message, row_rect, &params, false, false, false);
            layout_row(ui.painter(), theme, message, &params)
        });
        warm.drop_without_applying_deltas();
        let sizes = theme.sizes;
        let bubble_left = if message.role == Role::User {
            600.0 - sizes.row_shell_padding_x - layout.bubble_size.x
        } else {
            sizes.row_shell_padding_x + sizes.avatar_size + sizes.row_shell_gap_x
        };
        // task-126：左键点击气泡正文区域开菜单；有 quote block 时点正文（避免落在 quote 块
        // 上触发 jump/抑制菜单）；纯附件等 has_bubble=false 用内容中心。
        let center = if layout.has_bubble {
            if let Some(quote) = &layout.quote {
                let quote_gap = if message.text.trim().is_empty() {
                    0.0
                } else {
                    sizes.space_s
                };
                egui::pos2(
                    bubble_left
                        + sizes.bubble_padding_x
                        + (layout.bubble_size.x - 2.0 * sizes.bubble_padding_x).max(1.0) * 0.5,
                    sizes.row_shell_padding_y
                        + sizes.bubble_padding_y
                        + quote.size.y
                        + quote_gap
                        + layout.body.size().y.max(1.0) * 0.5,
                )
            } else {
                egui::pos2(
                    bubble_left + layout.bubble_size.x.max(1.0) * 0.5,
                    sizes.row_shell_padding_y + layout.bubble_size.y.max(1.0) * 0.5,
                )
            }
        } else {
            egui::pos2(
                bubble_left + layout.bubble_size.x.max(1.0) * 0.5,
                sizes.row_shell_padding_y + layout.content_height.max(1.0) * 0.5,
            )
        };
        let paint = |ui: &mut egui::Ui| -> Option<RowInteraction> {
            paint_row(
                ui,
                theme,
                message,
                row_rect,
                &params,
                allow_quote,
                allow_jump,
                false,
            )
        };
        let (_, output) = crate::ui::dialog::test_support::run(
            &ctx,
            vec![
                egui::Event::PointerMoved(center),
                egui::Event::PointerButton {
                    pos: center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            paint,
        );
        output.drop_without_applying_deltas();
        let (_, output) = crate::ui::dialog::test_support::run(
            &ctx,
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            paint,
        );
        output.drop_without_applying_deltas();
        let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint);
        let item = crate::ui::dialog::test_support::text_center(&output, label);
        output.drop_without_applying_deltas();
        let item = item?;
        let (action, clicked) = crate::ui::dialog::test_support::click(&ctx, item, paint);
        clicked.drop_without_applying_deltas();
        action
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

    /// H5：quote 块是内容（在正文上方），80 scalar 摘要/原文不可用均按可用宽测量；
    /// 摘要/可用性变化必须进入 ContentSig → 触发单行重测。纯附件不画空 bubble。
    #[test]
    fn quote_block_layout_and_content_sig_cover_summary_and_availability() {
        let theme = theme();
        let params = params(480);
        let mut target = message(Role::Agent, &"超长原文".repeat(30));
        target.seq = 5;
        target.message_id = Some("m5".to_owned());
        target.author = "小助手".to_owned();
        target.at = "10:05".to_owned();
        let mut reply = message(Role::User, "回复正文");
        reply.seq = 6;
        reply.message_id = Some("m6".to_owned());
        reply.reply_to_id = Some("m5".to_owned());
        reply.reply_to_seq = Some(5);
        let mut plain = reply.clone();
        plain.reply_to_id = None;
        plain.reply_to_seq = None;
        let cache = std::collections::HashMap::new();
        let mut window = vec![target, reply];
        crate::quote::enrich_quotes(&mut window, 1, &cache);
        let with_quote = window[1].clone();
        let preview = with_quote.quote_preview.clone().expect("quote preview");
        assert!(preview.available);
        assert_eq!(preview.sender, "小助手");
        assert_eq!(preview.time, "10:05");
        assert!(preview.summary.ends_with('…'));
        assert_eq!(preview.summary.chars().count(), 81, "80 scalar + ellipsis");

        let mut plain_bubble = 0.0;
        let mut quote_bubble = 0.0;
        let mut quote_height = 0.0;
        let mut quote_width = 0.0;
        let mut plain_height = 0.0;
        let ordinary = message(Role::Agent, "普通消息");
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            let plain_layout = layout_row(painter, &theme, &plain, &params);
            let quote_layout = layout_row(painter, &theme, &with_quote, &params);
            let ordinary_layout = layout_row(painter, &theme, &ordinary, &params);
            plain_bubble = plain_layout.bubble_size.y;
            plain_height = plain_layout.content_height;
            quote_bubble = quote_layout.bubble_size.y;
            quote_height = quote_layout.quote.as_ref().expect("quote layout").size.y;
            quote_width = quote_layout.quote.as_ref().expect("quote layout").size.x;
            assert!(quote_layout.quote.is_some());
            // task-120：有 quote 时保持 max 宽度（body 按可用宽布局，不 fit 到短正文）。
            // egui 的 CJK 换行结果可能略小于 width（实测 477+2*pad=497），但必须接近 max；
            // 不能像纯文本一样缩到自然宽（回复正文自然宽 ~64）。
            let quote_outer = 480.0 + theme.sizes.bubble_padding_x * 2.0;
            assert!(
                quote_layout.bubble_size.x <= quote_outer + 0.01
                    && quote_layout.bubble_size.x >= quote_outer - 10.0,
                "quote 气泡应保持 max 宽度：{} vs {quote_outer}",
                quote_layout.bubble_size.x
            );
            assert!(quote_layout.bubble_size.x > plain_layout.bubble_size.x + 100.0);
            assert!(
                quote_layout.content_height > plain_layout.content_height,
                "quote 是内容，行高必须增加"
            );
            assert!(ordinary_layout.quote.is_none());
            // 纯附件/仅 quote：不画空正文 bubble。
            let mut att = message(Role::Agent, " \n\t ");
            att.attachments = vec![AttachmentView::new(
                PDF_FILE_ID,
                "application/pdf",
                "报告.pdf",
                1_830_000,
                None,
            )];
            let att_layout = layout_row(painter, &theme, &att, &params);
            assert!(!att_layout.has_bubble, "空白 text + 附件不能画空 bubble");
            approx(att_layout.bubble_size.y, 0.0);
            assert!(att_layout.bubble_size.x > 0.0);
            assert!(att_layout.attachment_block.height > 0.0);
            let mut att_with_quote = att.clone();
            att_with_quote.reply_to_id = Some("m5".to_owned());
            att_with_quote.reply_to_seq = Some(5);
            att_with_quote.quote_preview = Some(preview.clone());
            let att_quote_layout = layout_row(painter, &theme, &att_with_quote, &params);
            assert!(att_quote_layout.has_bubble);
            assert!(att_quote_layout.quote.is_some());
            assert_ne!(content_sig(&att), content_sig(&att_with_quote));
            assert_ne!(content_sig(&plain), content_sig(&with_quote));
            let mut changed = with_quote.clone();
            if let Some(preview) = changed.quote_preview.as_mut() {
                preview.summary.push('变');
            }
            assert_ne!(content_sig(&with_quote), content_sig(&changed));
            let mut unavailable = with_quote.clone();
            unavailable.quote_preview = Some(crate::quote::QuotePreview {
                sender: String::new(),
                time: String::new(),
                summary: "原文不可用".to_owned(),
                available: false,
                can_jump: true,
            });
            assert_ne!(content_sig(&with_quote), content_sig(&unavailable));
        });
        output.drop_without_applying_deltas();
        assert!(quote_bubble > plain_bubble && quote_height > 0.0 && quote_width > 0.0);
        assert!(plain_height > 0.0);
    }

    /// H5：纯附件行无气泡 rect；可访问名称必须是「附件」，不是空 Label / 空白正文。
    #[test]
    fn pure_attachment_row_has_no_bubble_and_accessible_name_is_attachment() {
        attachments::reset();
        let theme = theme();
        let params = params(480);
        let mut att = message(Role::Agent, "   ");
        att.seq = 7;
        att.message_id = Some("m7".to_owned());
        att.attachments = vec![AttachmentView::new(
            PDF_FILE_ID,
            "application/pdf",
            "报告.pdf",
            1_830_000,
            None,
        )];
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut labels = Vec::new();
        for _ in 0..3 {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let row_rect =
                    egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(480.0, 160.0));
                let _ = paint_row(ui, &theme, &att, row_rect, &params, false, false, false);
            });
            if let Some(update) = output.platform_output.accesskit_update.as_ref() {
                labels.extend(
                    update
                        .nodes
                        .iter()
                        .map(|(_, node)| format!("{:?}|{:?}", node.role(), node.label())),
                );
            }
            output.drop_without_applying_deltas();
        }
        assert!(
            labels
                .iter()
                .any(|label| label.ends_with("|Some(\"附件\")")),
            "纯附件行的可访问名应为「附件」，实际 {labels:?}"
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
    /// H5：点击 quote 块 → JumpQuote（本地/远端由 app 决策）；整内容区右键菜单「引用」→
    /// Quote(目标消息自身)（不把 quote 当新引用目标）；整个右键动作均不改变消息内容。
    #[test]
    fn quote_block_click_and_content_context_menu_emit_quote_actions() {
        let theme = theme();
        let params = params(600);
        let mut target = message(Role::Agent, "被引用的原文");
        target.seq = 5;
        target.message_id = Some("m5".to_owned());
        target.author = "小助手".to_owned();
        target.at = "10:05".to_owned();
        let mut reply = message(Role::User, "收到并引用");
        reply.seq = 6;
        reply.message_id = Some("m6".to_owned());
        reply.reply_to_id = Some("m5".to_owned());
        reply.reply_to_seq = Some(5);
        let mut window = vec![target, reply];
        crate::quote::enrich_quotes(&mut window, 1, &std::collections::HashMap::new());
        let reply = window[1].clone();
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let (layout, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            let row_rect =
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 300.0));
            paint_row(ui, &theme, &reply, row_rect, &params, false, false, false);
            layout_row(ui.painter(), &theme, &reply, &params)
        });
        output.drop_without_applying_deltas();
        let quote = layout.quote.as_ref().expect("quote layout");
        let sizes = theme.sizes;
        let bubble_left = if reply.role == Role::User {
            600.0 - sizes.row_shell_padding_x - layout.bubble_size.x
        } else {
            sizes.row_shell_padding_x + sizes.avatar_size + sizes.row_shell_gap_x
        };
        let quote_center = egui::pos2(
            bubble_left + sizes.bubble_padding_x + quote.size.x * 0.5,
            sizes.row_shell_padding_y + sizes.bubble_padding_y + quote.size.y * 0.5,
        );
        let paint = |ui: &mut egui::Ui| -> Option<RowInteraction> {
            let row_rect =
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 300.0));
            paint_row(ui, &theme, &reply, row_rect, &params, true, true, false)
        };
        let (action, clicked) = crate::ui::dialog::test_support::click(&ctx, quote_center, paint);
        assert!(
            crate::ui::dialog::test_support::text_center(&clicked, "复制文本").is_none(),
            "左键点 quote block 不应弹消息操作菜单（应 jump）"
        );
        assert!(crate::ui::dialog::test_support::text_center(&clicked, "引用").is_none());
        clicked.drop_without_applying_deltas();
        assert!(
            matches!(action, Some(RowInteraction::JumpQuote(ref target)) if target.message_id == "m5" && target.seq == 5),
            "点击 quote 块应返回 JumpQuote(m5, seq5)：{action:?}"
        );

        // task-115：只读 DM = 禁「引用」选择（allow_quote=false）但保留 quote block jump
        // （allow_quote_jump=true）；仍是同一点击行为，不需要写入口。
        let ctx_readonly = egui::Context::default();
        theme.apply(&ctx_readonly);
        // egui 交互需先有上一帧 widget 注册，再注入 press/release。
        let (_, warmup) = crate::ui::dialog::test_support::run(&ctx_readonly, Vec::new(), |ui| {
            let row_rect =
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 300.0));
            paint_row(ui, &theme, &reply, row_rect, &params, false, true, false)
        });
        warmup.drop_without_applying_deltas();
        let (action, clicked) =
            crate::ui::dialog::test_support::click(&ctx_readonly, quote_center, |ui| {
                let row_rect =
                    egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 300.0));
                paint_row(ui, &theme, &reply, row_rect, &params, false, true, false)
            });
        clicked.drop_without_applying_deltas();
        assert!(
            matches!(action, Some(RowInteraction::JumpQuote(ref target)) if target.message_id == "m5" && target.seq == 5),
            "只读 DM（allow_quote=false, allow_jump=true）仍应可点击 quote 块 jump：{action:?}"
        );

        // 左键整内容区（点 quote 外正文区域）→ 消息操作菜单「引用」→ Quote(消息自身 m6)。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let body_center = egui::pos2(
            bubble_left + sizes.bubble_padding_x + 60.0,
            sizes.row_shell_padding_y
                + sizes.bubble_padding_y
                + quote.size.y
                + sizes.space_s
                + 10.0,
        );
        // 左键 clicked 需要先有一帧 widget 注册（真实 app 每帧都绘制；新建测试 ctx 先 warmup）。
        let (_, warm) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint);
        warm.drop_without_applying_deltas();
        let press = vec![
            egui::Event::PointerMoved(body_center),
            egui::Event::PointerButton {
                pos: body_center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let (_, output) = crate::ui::dialog::test_support::run(&ctx, press, paint);
        output.drop_without_applying_deltas();
        let (_, output) = crate::ui::dialog::test_support::run(
            &ctx,
            vec![egui::Event::PointerButton {
                pos: body_center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            paint,
        );
        output.drop_without_applying_deltas();
        let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint);
        let menu_item = crate::ui::dialog::test_support::text_center(&output, "引用")
            .expect("左键消息菜单应有「引用」项");
        output.drop_without_applying_deltas();
        let (action, clicked) = crate::ui::dialog::test_support::click(&ctx, menu_item, paint);
        clicked.drop_without_applying_deltas();
        assert!(
            matches!(action, Some(RowInteraction::Quote(ref target)) if target.message_id == "m6" && target.seq == 6),
            "左键菜单「引用」应指向整条消息自身（m6），不是 quote 目标：{action:?}"
        );
    }
    /// task-120：普通纯文本气泡 fit-content（自然宽 + 2 padding，明显 < max）；超最大宽仍
    /// 在 width 换行；显式多行按最长行；窄窗不超宽；估算与高度同向/同口径。
    #[test]
    fn plain_text_bubble_fits_natural_width_and_wraps_at_max_width() {
        let theme = theme();
        let max_width = 360.0_f32;
        let pad_x = theme.sizes.bubble_padding_x;
        let base_params = params(max_width as u32);
        let params = base_params;
        let short = message(Role::User, "123");
        let long_text = "这是一条很长的中文文本".repeat(24);
        let long = message(Role::Agent, &long_text);
        let multiline = message(Role::User, "第一行\n第二行更长一些");
        let narrow = LayoutParams {
            avail_width: 160,
            ..base_params
        };
        let long_narrow = message(Role::Agent, &long_text);
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            let short_l = layout_row(painter, &theme, &short, &params);
            let long_l = layout_row(painter, &theme, &long, &params);
            let multi_l = layout_row(painter, &theme, &multiline, &params);
            let narrow_l = layout_row(painter, &theme, &long_narrow, &narrow);

            // 短纯文本：bubble = 自然文字宽 + padding，不再被拉满。
            approx(short_l.bubble_size.x, short_l.body.size().x + pad_x * 2.0);
            assert!(
                short_l.bubble_size.x < max_width + pad_x * 2.0 - 40.0,
                "短文本气泡应明显窄于 max：bubble={} body={} max_outer={}",
                short_l.bubble_size.x,
                short_l.body.size().x,
                max_width + pad_x * 2.0
            );
            assert!(
                short_l.body.size().x < max_width * 0.5,
                "123 不应按 max width 布局：{}",
                short_l.body.size().x
            );
            assert!(short_l.body.rows.len() == 1);
            // user 与 agent 的普通纯文本同口径（富文本走既有 fit-content 分支不受影响）。
            let short_agent = message(Role::Agent, "123");
            let short_agent_l = layout_row(painter, &theme, &short_agent, &params);
            approx(
                short_agent_l.bubble_size.x,
                short_agent_l.body.size().x + pad_x * 2.0,
            );
            assert!(short_agent_l.bubble_size.x < max_width + pad_x * 2.0 - 40.0);

            // 长文本：最大宽不变（width + 2 padding），正文在 width 内换行。
            approx(long_l.bubble_size.x, max_width + pad_x * 2.0);
            assert!(long_l.body.size().x <= max_width + 0.01);
            assert!(long_l.body.rows.len() > 1, "超宽文本必须换行");
            assert!(long_l.content_height > short_l.content_height);

            // 显式多行短文本：按最长行 fit-content，不是 max；行数保留。
            assert!(multi_l.bubble_size.x < max_width + pad_x * 2.0);
            assert!(multi_l.body.rows.len() >= 2);
            assert!(multi_l.bubble_size.x >= multi_l.body.size().x + pad_x * 2.0 - 0.01);

            // 窄窗：长文本仍封顶在当前可用宽，不横向溢出；窄窗换更多行/更高。
            approx(narrow_l.bubble_size.x, 160.0 + pad_x * 2.0);
            assert!(narrow_l.body.size().x <= 160.01);
            assert!(narrow_l.body.rows.len() >= long_l.body.rows.len());
            assert!(narrow_l.content_height >= long_l.content_height);

            // estimate_row 同口径：短文本不因 max width 多算行；长文本/窄窗更大。
            let short_est = estimate_row(&theme, &short, &params);
            let long_est = estimate_row(&theme, &long, &params);
            let multi_est = estimate_row(&theme, &multiline, &params);
            let narrow_est = estimate_row(&theme, &long_narrow, &narrow);
            assert!(short_est < long_est, "short={short_est} long={long_est}");
            assert!(short_est < multi_est, "short={short_est} multi={multi_est}");
            assert!(
                narrow_est >= long_est,
                "narrow={narrow_est} long={long_est}"
            );
            // 纯文本 fit-width 的估算行数 = 1（不是按 360 宽也不改变行数）；long 估算 > 1 行高度。
            assert!(
                short_est
                    < theme.sizes.line_height_body * 1.5
                        + 2.0 * theme.sizes.bubble_padding_y
                        + theme.sizes.line_height_small
                        + theme.sizes.space_xs
            );
        });
        output.drop_without_applying_deltas();
    }

    /// task-121 最终口径（像素实测 827x214）：附件块自身宽保持 content_width（不拉宽到
    /// bubble 外宽）；混合消息按方向贴气泡外沿——mine 右缘=bubble.right（left=bubble.left+
    /// 2*pad；与顶部普通附件一致），them 左缘=bubble.left；竖向 gap 仍 space_s；纯附件不变。
    #[test]
    fn mixed_attachment_follows_bubble_outer_edge_by_direction_and_keeps_vertical_gap() {
        attachments::reset();
        let theme = theme();
        let sizes = theme.sizes;
        let width = 480.0_f32;
        let params = params(480);
        let att = vec![AttachmentView::new(
            PDF_FILE_ID,
            "application/pdf",
            "报告.pdf",
            1_830_000,
            None,
        )];
        let text_only = message(Role::Agent, "看附件");
        let mut mixed_them = message(Role::Agent, "看附件");
        mixed_them.attachments = att.clone();
        let mut mixed_mine = message(Role::User, "看附件");
        mixed_mine.attachments = att.clone();
        let mut pure = message(Role::Agent, "  ");
        pure.attachments = att.clone();
        let mut pure_mine = message(Role::User, "  ");
        pure_mine.attachments = att.clone();
        let mut with_media = message(Role::Agent, "带占位图");
        with_media.media = Some(MediaPlaceholder::Image);
        let mut mixed_bubble_width = 0.0_f32;
        let mut mixed_block_width = 0.0_f32;
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            let them_l = layout_row(painter, &theme, &mixed_them, &params);
            let mine_l = layout_row(painter, &theme, &mixed_mine, &params);
            let text_l = layout_row(painter, &theme, &text_only, &params);
            let pure_l = layout_row(painter, &theme, &pure, &params);
            let pure_mine_l = layout_row(painter, &theme, &pure_mine, &params);
            let media_l = layout_row(painter, &theme, &with_media, &params);
            let meta_h = them_l.meta.as_ref().map_or(0.0, |meta| meta.size().y);

            // task-122：短文本即使带附件也 fit-content；附件块自身宽仍 content_width=480
            // （不随气泡变窄，也不拉宽到 bubble 外宽）。
            approx(
                them_l.bubble_size.x,
                them_l.body.size().x + sizes.bubble_padding_x * 2.0,
            );
            approx(
                mine_l.bubble_size.x,
                mine_l.body.size().x + sizes.bubble_padding_x * 2.0,
            );
            assert!(them_l.bubble_size.x < width + sizes.bubble_padding_x * 2.0 - 40.0);
            assert!(mine_l.bubble_size.x < width + sizes.bubble_padding_x * 2.0 - 40.0);
            approx(them_l.attachment_block.width, width);
            approx(mine_l.attachment_block.width, width);
            approx(them_l.attachment_block.items[0].width, width);
            approx(mine_l.attachment_block.items[0].width, width);
            assert!(them_l.attachment_block.width > them_l.bubble_size.x);
            mixed_bubble_width = them_l.bubble_size.x;
            mixed_block_width = them_l.attachment_block.width;
            // 竖向 gap 仍为 space_s（task-121 两版 vertical/widen 更正均作废，不改 gap）。
            approx(
                them_l.content_height,
                them_l.bubble_size.y
                    + sizes.space_s
                    + them_l.attachment_block.height
                    + sizes.space_xs
                    + meta_h,
            );
            approx(
                mine_l.content_height,
                mine_l.bubble_size.y
                    + sizes.space_s
                    + mine_l.attachment_block.height
                    + sizes.space_xs
                    + meta_h,
            );
            // 纯附件：has_bubble=false，bubble 宽=自身宽（不参与 480+2pad），高度 0。
            assert!(!pure_l.has_bubble && !pure_mine_l.has_bubble);
            approx(pure_l.bubble_size.x, width);
            approx(pure_l.bubble_size.y, 0.0);
            approx(pure_mine_l.bubble_size.x, width);
            approx(pure_l.attachment_block.width, width);
            approx(pure_mine_l.attachment_block.width, width);
            approx(
                pure_l.content_height,
                pure_l.attachment_block.height + sizes.space_xs + meta_h,
            );
            // media placeholder gap 仍 space_s。
            assert_eq!(
                media_l.media_height,
                MediaPlaceholder::Image.reserved_height()
            );
            approx(
                media_l.content_height,
                media_l.bubble_size.y
                    + sizes.space_s
                    + media_l.media_height
                    + sizes.space_xs
                    + meta_h,
            );
            // estimate 同步：混合相对纯文本增量仍 = 附件块高度 + 竖向 gap（宽度方向不改高度）。
            let est_mixed = estimate_row(&theme, &mixed_them, &params);
            let est_text = estimate_row(&theme, &text_only, &params);
            approx(
                est_mixed - est_text,
                them_l.attachment_block.height + sizes.space_s,
            );
            let est_pure = estimate_row(&theme, &pure, &params);
            approx(
                est_pure,
                pure_l.attachment_block.height + sizes.space_xs + sizes.line_height_small,
            );
            // task-122：短文本附加附件后气泡宽不再变大（同自然宽 fit）。
            approx(text_l.bubble_size.x, them_l.bubble_size.x);
        });
        output.drop_without_applying_deltas();

        // 实际 paint 几何：找 file card 的 panel_alt 矩形（宽/高 == block 尺寸），验证方向贴边。
        let row_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 400.0));
        let paint_cards = |message: &Message| -> Vec<egui::Rect> {
            let (_, painted) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
                let _ = paint_row(ui, &theme, message, row_rect, &params, false, false, false);
            });
            let mut cards = Vec::new();
            for clipped in &painted.shapes {
                if let egui::Shape::Rect(shape) = &clipped.shape
                    && shape.fill == theme.colors.panel_alt
                    && (shape.rect.width() - width).abs() <= 0.5
                    && shape.rect.height() > 20.0
                {
                    cards.push(shape.rect);
                }
            }
            painted.drop_without_applying_deltas();
            cards
        };
        let them_cards = paint_cards(&mixed_them);
        assert_eq!(
            them_cards.len(),
            1,
            "应有且仅一张 file card：{them_cards:?}"
        );
        let them_bubble_left =
            row_rect.left() + sizes.row_shell_padding_x + sizes.avatar_size + sizes.row_shell_gap_x;
        approx(them_cards[0].left(), them_bubble_left);
        approx(them_cards[0].right(), them_bubble_left + width);
        assert!(
            them_cards[0].right() > them_bubble_left + mixed_bubble_width + 1.0,
            "them 短气泡 + 正常宽附件：block 应向右伸到 bubble 外"
        );

        let mine_cards = paint_cards(&mixed_mine);
        assert_eq!(
            mine_cards.len(),
            1,
            "应有且仅一张 file card：{mine_cards:?}"
        );
        let mine_bubble_left = row_rect.right() - sizes.row_shell_padding_x - mixed_bubble_width;
        let mine_bubble_right = row_rect.right() - sizes.row_shell_padding_x;
        // task-122：mine attachment_right=bubble.right（可短于 attachment → left < bubble.left）。
        approx(mine_cards[0].right(), mine_bubble_right);
        approx(mine_cards[0].left(), mine_bubble_right - mixed_block_width);
        approx(mine_cards[0].width(), mixed_block_width);
        assert!(
            mine_cards[0].left() < mine_bubble_left - 1.0,
            "短气泡 + 正常宽附件：mine block 应伸到 bubble.left 左侧（right=bubble.right）"
        );
        assert!(mine_cards[0].right() > them_cards[0].right());

        // 纯附件（mine）不变：bubble 宽=附件宽，card 贴在 bubble.left（=气泡外沿），不偏移。
        let pure_cards = paint_cards(&pure_mine);
        assert_eq!(
            pure_cards.len(),
            1,
            "应有且仅一张 file card：{pure_cards:?}"
        );
        let pure_bubble_left = row_rect.right() - sizes.row_shell_padding_x - width;
        approx(pure_cards[0].left(), pure_bubble_left);
        approx(
            pure_cards[0].right(),
            row_rect.right() - sizes.row_shell_padding_x,
        );
        attachments::reset();
    }
    /// task-122：短文本+附件（用户 r16 场景）文字气泡也 fit-content；附件块宽不变；
    /// 长文本+附件回到 max 封顶换行；quote/media 保持旧宽；height/estimate 同口径。
    #[test]
    fn mixed_short_text_fits_content_while_long_quote_media_stay_capped() {
        attachments::reset();
        let theme = theme();
        let sizes = theme.sizes;
        let width = 480.0_f32;
        let outer = width + sizes.bubble_padding_x * 2.0;
        let params = params(480);
        let att = vec![AttachmentView::new(
            PDF_FILE_ID,
            "application/pdf",
            "报告.pdf",
            1_830_000,
            None,
        )];
        let short_plain = message(Role::User, "123");
        let mut short_mixed = message(Role::User, "123");
        short_mixed.attachments = att.clone();
        let long_text = "这是一条很长的中文文本".repeat(24);
        let long_plain = message(Role::User, &long_text);
        let mut long_mixed = message(Role::User, &long_text);
        long_mixed.attachments = att.clone();
        let mut quote_short = message(Role::User, "123");
        quote_short.reply_to_id = Some("m5".to_owned());
        quote_short.reply_to_seq = Some(5);
        quote_short.quote_preview = Some(crate::quote::QuotePreview {
            sender: "小助手".to_owned(),
            time: "10:05".to_owned(),
            summary: "被引用的原文摘要被引用的原文摘要被引用的原文摘要".to_owned(),
            available: true,
            can_jump: true,
        });
        let mut media_short = message(Role::Agent, "123");
        media_short.media = Some(MediaPlaceholder::Image);
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            let sp = layout_row(painter, &theme, &short_plain, &params);
            let sm = layout_row(painter, &theme, &short_mixed, &params);
            let lp = layout_row(painter, &theme, &long_plain, &params);
            let lm = layout_row(painter, &theme, &long_mixed, &params);
            let q = layout_row(painter, &theme, &quote_short, &params);
            let md = layout_row(painter, &theme, &media_short, &params);
            let meta_h = sm.meta.as_ref().map_or(0.0, |meta| meta.size().y);

            // 关键：短 123 + 附件 → 气泡按自然文字宽 fit（明显<max）；不是满宽。
            approx(
                sm.bubble_size.x,
                sm.body.size().x + sizes.bubble_padding_x * 2.0,
            );
            approx(sp.bubble_size.x, sm.bubble_size.x);
            assert!(
                sm.bubble_size.x < outer - 200.0,
                "混合短文本气泡必须 fit-content：bubble={} max_outer={outer}",
                sm.bubble_size.x
            );
            // 附件块保持正常宽（content_width=480），不被短气泡带着变窄。
            approx(sm.attachment_block.width, width);
            approx(sm.attachment_block.items[0].width, width);
            assert!(sm.attachment_block.width > sm.bubble_size.x);
            // 竖向 gap/高度口径保持：bubble + space_s gap + attachment + meta。
            approx(
                sm.content_height,
                sm.bubble_size.y
                    + sizes.space_s
                    + sm.attachment_block.height
                    + sizes.space_xs
                    + meta_h,
            );

            // 长文本+附件：自然宽 > max → 按 max 换行、气泡封顶 max（不超宽）。
            approx(lm.bubble_size.x, outer);
            assert!(lm.body.size().x <= width + 0.01);
            assert!(lm.body.rows.len() > 1);
            approx(lp.bubble_size.x, outer);
            approx(lm.bubble_size.x, lp.bubble_size.x);
            approx(lm.attachment_block.width, width);

            // quote/media 保持旧宽口径（body 按 width 布局，不再按纯文本自然宽 fit；
            // q.bubble = max(body, quote_w)+2pad；md.body 由 layout(width) 求得）。
            let quote_inner = q.quote.as_ref().expect("quote layout").size.x;
            approx(
                q.bubble_size.x,
                q.body.size().x.max(quote_inner) + sizes.bubble_padding_x * 2.0,
            );
            assert!(
                q.bubble_size.x > sm.bubble_size.x + 100.0,
                "quote 气泡不应 fit 到 123 自然宽：quote={} short={}",
                q.bubble_size.x,
                sm.bubble_size.x
            );
            approx(
                md.bubble_size.x,
                md.body.size().x + sizes.bubble_padding_x * 2.0,
            );
            assert!(md.media_height > 0.0);
            assert!(
                md.content_height > sm.content_height,
                "media placeholder 仍占高度"
            );

            // estimate 同步：混合短文本相对纯短文本的增量 = 附件块高 + vertical gap；
            // 长文本同口径；不因 bubble fit-content 而把 gap/height 算错。
            let est_sp = estimate_row(&theme, &short_plain, &params);
            let est_sm = estimate_row(&theme, &short_mixed, &params);
            let est_lp = estimate_row(&theme, &long_plain, &params);
            let est_lm = estimate_row(&theme, &long_mixed, &params);
            approx(est_sm - est_sp, sm.attachment_block.height + sizes.space_s);
            approx(est_lm - est_lp, lm.attachment_block.height + sizes.space_s);
            assert!(est_sm < est_lm);
        });
        output.drop_without_applying_deltas();
        attachments::reset();
    }
    /// task-124：群聊 quote 的 UI 段回归——群 id 下 enrich_quotes 给自己的消息填 sender
    /// 「我」；quote block 显示「我 · 10:05」；点击 block → JumpQuote；整内容区右键 → 菜单
    /// 「引用」→ Quote(自己的群消息 m5)。群与 DM 共用本 UI，无群专用分支。
    #[test]
    fn group_quote_context_menu_quote_block_and_jump_for_own_message_show_me() {
        let theme = theme();
        let params = params(600);
        let gid = crate::view::view_id("g99");
        let mut own = message(Role::User, "群里自己的原文");
        own.seq = 5;
        own.message_id = Some("m5".to_owned());
        own.author = "我".to_owned();
        own.at = "10:05".to_owned();
        let mut reply = message(Role::Agent, "群里的引用回复");
        reply.seq = 6;
        reply.message_id = Some("m6".to_owned());
        reply.author = "小助手".to_owned();
        reply.at = "10:06".to_owned();
        reply.reply_to_id = Some("m5".to_owned());
        reply.reply_to_seq = Some(5);
        let mut window = vec![own.clone(), reply.clone()];
        crate::quote::enrich_quotes(&mut window, gid, &std::collections::HashMap::new());
        let reply = window[1].clone();
        assert_eq!(
            reply
                .quote_preview
                .as_ref()
                .map(|preview| preview.sender.as_str()),
            Some("我")
        );

        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let row_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 300.0));
        let (layout, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            paint_row(ui, &theme, &reply, row_rect, &params, false, false, false);
            layout_row(ui.painter(), &theme, &reply, &params)
        });
        output.drop_without_applying_deltas();
        let quote = layout.quote.as_ref().expect("群引用回复的 quote layout");
        let quote_sender = quote
            .sender
            .as_ref()
            .expect("可用的 quote sender")
            .text()
            .to_owned();
        assert_eq!(
            quote_sender, "我 · 10:05",
            "群聊引用自己的消息必须显示「我」而非「对方」"
        );
        assert!(quote.summary.text().contains("群里自己的原文"));

        let sizes = theme.sizes;
        let bubble_left = sizes.row_shell_padding_x + sizes.avatar_size + sizes.row_shell_gap_x;
        let quote_center = egui::pos2(
            bubble_left + sizes.bubble_padding_x + quote.size.x * 0.5,
            sizes.row_shell_padding_y + sizes.bubble_padding_y + quote.size.y * 0.5,
        );
        let paint_reply = |ui: &mut egui::Ui| -> Option<RowInteraction> {
            paint_row(ui, &theme, &reply, row_rect, &params, true, true, false)
        };
        let (action, clicked) =
            crate::ui::dialog::test_support::click(&ctx, quote_center, paint_reply);
        clicked.drop_without_applying_deltas();
        assert!(
            matches!(action, Some(RowInteraction::JumpQuote(ref target)) if target.message_id == "m5" && target.seq == 5),
            "群聊点击自己的 quote block 应 JumpQuote(m5,5)：{action:?}"
        );

        // 左键自己的群消息正文 → 消息操作菜单「引用」→ Quote(消息自身 m5)。
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let paint_own = |ui: &mut egui::Ui| -> Option<RowInteraction> {
            paint_row(ui, &theme, &own, row_rect, &params, true, true, false)
        };
        let (own_layout, warm) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            paint_row(ui, &theme, &own, row_rect, &params, false, false, false);
            layout_row(ui.painter(), &theme, &own, &params)
        });
        warm.drop_without_applying_deltas();
        let own_bubble_left = 600.0 - sizes.row_shell_padding_x - own_layout.bubble_size.x;
        let own_center = egui::pos2(
            own_bubble_left + own_layout.bubble_size.x * 0.5,
            sizes.row_shell_padding_y + own_layout.bubble_size.y * 0.5,
        );
        let press = vec![
            egui::Event::PointerMoved(own_center),
            egui::Event::PointerButton {
                pos: own_center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let (_, output) = crate::ui::dialog::test_support::run(&ctx, press, paint_own);
        output.drop_without_applying_deltas();
        let (_, output) = crate::ui::dialog::test_support::run(
            &ctx,
            vec![egui::Event::PointerButton {
                pos: own_center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            paint_own,
        );
        output.drop_without_applying_deltas();
        let (_, output) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint_own);
        let menu_item = crate::ui::dialog::test_support::text_center(&output, "引用")
            .expect("群聊左键消息菜单应有「引用」项");
        output.drop_without_applying_deltas();
        let (action, clicked) = crate::ui::dialog::test_support::click(&ctx, menu_item, paint_own);
        clicked.drop_without_applying_deltas();
        assert!(
            matches!(action, Some(RowInteraction::Quote(ref target)) if target.message_id == "m5" && target.seq == 5),
            "群聊左键菜单「引用」自己的消息应 Quote(m5,5)：{action:?}"
        );
    }
    /// task-126：消息右键菜单「复制文本」——非空 text 即显示（failed/pending/readOnly/
    /// transient 也可），与「引用」共存；引用仍仅 Synced target；复制值是 message.text
    /// 原文（不含 quote block/sender/time）；无文字+不可引用不弹；纯附件/空白不显示复制。
    #[test]
    fn message_context_menu_copies_exact_text_and_coexists_with_quote() {
        attachments::reset();
        let theme = theme();

        // 1) 普通 Synced 自己消息：菜单同时有「复制文本」「引用」；引用目标=自身。
        let mut own = message(Role::User, "123");
        own.seq = 5;
        own.message_id = Some("m5".to_owned());
        own.author = "我".to_owned();
        assert_eq!(
            message_menu_action(&theme, &own, true, true, "复制文本"),
            Some(RowInteraction::CopyText("123".to_owned())),
            "Synced 可引用消息：复制文本应可用且精确"
        );
        assert_eq!(
            message_menu_action(&theme, &own, true, true, "引用"),
            Some(RowInteraction::Quote(crate::quote::QuoteTarget {
                message_id: "m5".to_owned(),
                seq: 5
            })),
            "Synced 可引用消息：引用项仍在"
        );

        // 2) 带 quote block 的引用回复：复制只写 message.text，不含 quote 摘要/sender/time；
        //    右键「引用」仍指向自身 m6（不是它引用的 m5）。
        let mut reply = message(Role::Agent, "回复正文第一行\n回复正文第二行");
        reply.seq = 6;
        reply.message_id = Some("m6".to_owned());
        reply.author = "小助手".to_owned();
        reply.reply_to_id = Some("m5".to_owned());
        reply.reply_to_seq = Some(5);
        reply.quote_preview = Some(crate::quote::QuotePreview {
            sender: "我".to_owned(),
            time: "10:00".to_owned(),
            summary: "被引用摘要不可进入复制文本".to_owned(),
            available: true,
            can_jump: true,
        });
        let copied = message_menu_action(&theme, &reply, true, true, "复制文本");
        assert_eq!(
            copied,
            Some(RowInteraction::CopyText(reply.text.clone())),
            "复制文本必须精确等于 message.text"
        );
        if let Some(RowInteraction::CopyText(text)) = copied {
            assert!(text.contains("\n"), "多行原文应保留换行");
            assert!(!text.contains("被引用摘要"), "复制不得混入 quote 摘要");
            assert!(!text.contains("小助手"), "复制不得混入 sender");
            assert!(!text.contains("10:00"), "复制不得混入 time");
        }
        assert_eq!(
            message_menu_action(&theme, &reply, true, true, "引用"),
            Some(RowInteraction::Quote(crate::quote::QuoteTarget {
                message_id: "m6".to_owned(),
                seq: 6
            })),
            "右键引用应指向消息自身 m6，而不是 quote 目标 m5"
        );

        // 3) failed / pending：可复制原文，但不可引用（仅 Synced target）。
        let mut failed = message(Role::User, "发送失败的原文");
        failed.delivery = crate::demo::DeliveryState::Failed;
        assert_eq!(
            message_menu_action(&theme, &failed, true, true, "复制文本"),
            Some(RowInteraction::CopyText("发送失败的原文".to_owned()))
        );
        assert_eq!(
            message_menu_action(&theme, &failed, true, true, "引用"),
            None,
            "failed 行不得出现引用项"
        );
        let mut pending = message(Role::Agent, "发送中的原文");
        pending.delivery = crate::demo::DeliveryState::Pending;
        assert_eq!(
            message_menu_action(&theme, &pending, true, true, "复制文本"),
            Some(RowInteraction::CopyText("发送中的原文".to_owned()))
        );
        assert_eq!(
            message_menu_action(&theme, &pending, true, true, "引用"),
            None
        );

        // 4) 只读 DM（allow_quote=false, jump=true）/ transient（false,false）：
        //    可复制，无引用项。allow_quote 关时即使 Synced+有 messageId 也不给引用。
        let mut quotable = message(Role::User, "只读也可复制的原文");
        quotable.seq = 7;
        quotable.message_id = Some("m7".to_owned());
        assert_eq!(
            message_menu_action(&theme, &quotable, false, true, "复制文本"),
            Some(RowInteraction::CopyText("只读也可复制的原文".to_owned())),
            "只读 DM 仍可复制"
        );
        assert_eq!(
            message_menu_action(&theme, &quotable, false, true, "引用"),
            None
        );
        assert_eq!(
            message_menu_action(&theme, &quotable, false, false, "复制文本"),
            Some(RowInteraction::CopyText("只读也可复制的原文".to_owned())),
            "transient 只读窗口仍可复制"
        );
        assert_eq!(
            message_menu_action(&theme, &quotable, false, false, "引用"),
            None
        );

        // 5) 空白文本：不显示复制；若可引用仍只有「引用」；不可引用则无菜单。
        let mut blank = message(Role::Agent, "  \n\t ");
        blank.seq = 8;
        blank.message_id = Some("m8".to_owned());
        assert_eq!(
            message_menu_action(&theme, &blank, true, true, "复制文本"),
            None,
            "空白文本不得显示复制文本"
        );
        // 注：空白不可见行本身没有可右击的可见内容区（has_bubble=false），因此不要求
        // 空白消息出现引用菜单；无文字 + 不可引用（下行）必须无任何菜单。
        let mut blank_unquotable = message(Role::Agent, " \t ");
        assert_eq!(
            message_menu_action(&theme, &blank_unquotable, true, true, "复制文本"),
            None
        );
        assert_eq!(
            message_menu_action(&theme, &blank_unquotable, true, true, "引用"),
            None
        );

        // 6) 纯附件（无文字）：整卡是预览/下载子控件（左键优先）→ 不显示「复制文本」也不弹菜单。
        let att = vec![AttachmentView::new(
            PDF_FILE_ID,
            "application/pdf",
            "报告.pdf",
            1_830_000,
            None,
        )];
        let mut pure = message(Role::Agent, "  ");
        pure.attachments = att;
        pure.seq = 9;
        pure.message_id = Some("m9".to_owned());
        assert_eq!(
            message_menu_action(&theme, &pure, true, true, "复制文本"),
            None
        );
        assert_eq!(
            message_menu_action(&theme, &pure, true, true, "引用"),
            None,
            "纯附件整卡点击是预览/下载子控件，不弹消息菜单（无文字气泡）"
        );
        let mut pure_unquotable = pure.clone();
        pure_unquotable.seq = 0;
        pure_unquotable.message_id = None;
        assert_eq!(
            message_menu_action(&theme, &pure_unquotable, true, true, "复制文本"),
            None
        );
        assert_eq!(
            message_menu_action(&theme, &pure_unquotable, true, true, "引用"),
            None
        );
        blank_unquotable.text = "  ".to_owned();
        attachments::reset();
    }
    /// task-126：左键菜单的关闭语义——点空白、ESC、选动作后关闭；右键不再弹菜单。
    #[test]
    fn left_click_menu_closes_on_blank_escape_action_and_right_click_is_ignored() {
        let theme = theme();
        let params = params(600);
        let mut own = message(Role::User, "123");
        own.seq = 5;
        own.message_id = Some("m5".to_owned());
        let row_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 400.0));
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let paint = |ui: &mut egui::Ui| -> Option<RowInteraction> {
            paint_row(ui, &theme, &own, row_rect, &params, true, true, false)
        };
        let (layout, warm) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            let _ = paint_row(ui, &theme, &own, row_rect, &params, false, false, false);
            layout_row(ui.painter(), &theme, &own, &params)
        });
        warm.drop_without_applying_deltas();
        let sizes = theme.sizes;
        let center = egui::pos2(
            600.0 - sizes.row_shell_padding_x - layout.bubble_size.x + layout.bubble_size.x * 0.5,
            sizes.row_shell_padding_y + layout.bubble_size.y * 0.5,
        );

        // 左键点气泡 → 菜单打开（两项；首个 popup sizing 帧后下一帧可见）。
        let (action, out) = crate::ui::dialog::test_support::click(&ctx, center, paint);
        assert!(action.is_none());
        out.drop_without_applying_deltas();
        let (_, out) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint);
        assert!(crate::ui::dialog::test_support::text_center(&out, "复制文本").is_some());
        assert!(crate::ui::dialog::test_support::text_center(&out, "引用").is_some());
        out.drop_without_applying_deltas();

        // 点空白 → 菜单关闭。
        let blank = egui::pos2(950.0, 700.0);
        let (action, out) = crate::ui::dialog::test_support::click(&ctx, blank, paint);
        assert!(action.is_none());
        out.drop_without_applying_deltas();
        let (_, out) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint);
        assert!(crate::ui::dialog::test_support::text_center(&out, "复制文本").is_none());
        assert!(crate::ui::dialog::test_support::text_center(&out, "引用").is_none());
        out.drop_without_applying_deltas();

        // 重新打开 → ESC 关闭。
        let (_, out) = crate::ui::dialog::test_support::click(&ctx, center, paint);
        out.drop_without_applying_deltas();
        let (_, out) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint);
        assert!(crate::ui::dialog::test_support::text_center(&out, "复制文本").is_some());
        out.drop_without_applying_deltas();
        let escape = vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        let (_, out) = crate::ui::dialog::test_support::run(&ctx, escape, paint);
        out.drop_without_applying_deltas();
        let (_, out) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint);
        assert!(crate::ui::dialog::test_support::text_center(&out, "复制文本").is_none());
        assert!(crate::ui::dialog::test_support::text_center(&out, "引用").is_none());
        out.drop_without_applying_deltas();

        // 重新打开 → 选「复制文本」：动作返回 + 菜单关闭。
        let (_, out) = crate::ui::dialog::test_support::click(&ctx, center, paint);
        out.drop_without_applying_deltas();
        let (_, out) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint);
        let item = crate::ui::dialog::test_support::text_center(&out, "复制文本")
            .expect("重新打开后应有复制文本");
        out.drop_without_applying_deltas();
        let (action, out) = crate::ui::dialog::test_support::click(&ctx, item, paint);
        out.drop_without_applying_deltas();
        assert_eq!(action, Some(RowInteraction::CopyText("123".to_owned())));
        let (_, out) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint);
        assert!(crate::ui::dialog::test_support::text_center(&out, "复制文本").is_none());
        assert!(crate::ui::dialog::test_support::text_center(&out, "引用").is_none());
        out.drop_without_applying_deltas();

        // 右键不再弹菜单（新 Context 验证，避免旧 popup 记忆干扰）。
        let ctx2 = egui::Context::default();
        theme.apply(&ctx2);
        let paint2 = |ui: &mut egui::Ui| -> Option<RowInteraction> {
            paint_row(ui, &theme, &own, row_rect, &params, true, true, false)
        };
        let (_, warm) = crate::ui::dialog::test_support::run(&ctx2, Vec::new(), paint2);
        warm.drop_without_applying_deltas();
        let press = vec![
            egui::Event::PointerMoved(center),
            egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let (_, out) = crate::ui::dialog::test_support::run(&ctx2, press, paint2);
        out.drop_without_applying_deltas();
        let (_, out) = crate::ui::dialog::test_support::run(
            &ctx2,
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            paint2,
        );
        out.drop_without_applying_deltas();
        let (_, out) = crate::ui::dialog::test_support::run(&ctx2, Vec::new(), paint2);
        assert!(crate::ui::dialog::test_support::text_center(&out, "复制文本").is_none());
        assert!(crate::ui::dialog::test_support::text_center(&out, "引用").is_none());
        out.drop_without_applying_deltas();
    }

    /// task-126：左键菜单不抢附件子控件——文件卡预览点击/下载按钮点击均不弹菜单
    /// （content_response.clicked() 被附件 interact 消费）；同一混合消息点文字气泡仍可开菜单。
    #[test]
    fn left_click_menu_does_not_steal_attachment_preview_or_download_clicks() {
        attachments::reset();
        let theme = theme();
        let params = params(600);
        let sizes = theme.sizes;
        let row_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 400.0));
        let mut mixed = message(Role::Agent, "看附件");
        mixed.seq = 9;
        mixed.message_id = Some("m9".to_owned());
        mixed.attachments = vec![AttachmentView::new(
            PDF_FILE_ID,
            "application/pdf",
            "报告.pdf",
            1_830_000,
            None,
        )];

        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let paint = |ui: &mut egui::Ui| -> Option<RowInteraction> {
            paint_row(ui, &theme, &mixed, row_rect, &params, true, true, false)
        };
        let (layout, warm) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), |ui| {
            let _ = paint_row(ui, &theme, &mixed, row_rect, &params, false, false, false);
            layout_row(ui.painter(), &theme, &mixed, &params)
        });
        warm.drop_without_applying_deltas();
        let bubble_left = sizes.row_shell_padding_x + sizes.avatar_size + sizes.row_shell_gap_x;
        let item = &layout.attachment_block.items[0];
        let card = egui::Rect::from_min_size(
            egui::pos2(
                bubble_left,
                sizes.row_shell_padding_y + layout.bubble_size.y + sizes.space_s,
            ),
            egui::vec2(item.width, item.height),
        );
        let download_center = egui::pos2(
            card.right() - sizes.space_s - sizes.control_button_height * 0.5,
            card.center().y,
        );
        let (action, out) = crate::ui::dialog::test_support::click(&ctx, download_center, paint);
        out.drop_without_applying_deltas();
        assert!(action.is_none(), "点击下载按钮不得变成菜单动作：{action:?}");
        let (_, out) = crate::ui::dialog::test_support::run(&ctx, Vec::new(), paint);
        assert!(crate::ui::dialog::test_support::text_center(&out, "复制文本").is_none());
        assert!(crate::ui::dialog::test_support::text_center(&out, "引用").is_none());
        out.drop_without_applying_deltas();

        // 文件卡主体（预览）点击：新 context，同样不得弹菜单。
        let ctx2 = egui::Context::default();
        theme.apply(&ctx2);
        let paint2 = |ui: &mut egui::Ui| -> Option<RowInteraction> {
            paint_row(ui, &theme, &mixed, row_rect, &params, true, true, false)
        };
        let (_, warm) = crate::ui::dialog::test_support::run(&ctx2, Vec::new(), paint2);
        warm.drop_without_applying_deltas();
        let preview_center = egui::pos2(card.left() + card.width() * 0.25, card.center().y);
        let (action, out) = crate::ui::dialog::test_support::click(&ctx2, preview_center, paint2);
        out.drop_without_applying_deltas();
        assert!(
            action.is_none(),
            "点击文件卡预览不得变成菜单动作：{action:?}"
        );
        let (_, out) = crate::ui::dialog::test_support::run(&ctx2, Vec::new(), paint2);
        assert!(crate::ui::dialog::test_support::text_center(&out, "复制文本").is_none());
        assert!(crate::ui::dialog::test_support::text_center(&out, "引用").is_none());
        out.drop_without_applying_deltas();

        // 同一混合消息点文字气泡：正常打开菜单（复制文本=正文，不含附件名）。
        assert_eq!(
            message_menu_action(&theme, &mixed, true, true, "复制文本"),
            Some(RowInteraction::CopyText("看附件".to_owned()))
        );
        attachments::reset();
    }
}
