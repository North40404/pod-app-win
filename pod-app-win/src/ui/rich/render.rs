//! 富内容绘制（U3 渲染层 · `desktop/03` §3.3/§4/§5/§9/§11）。
//!
//! 渲染只回放 [`super::layout::RichLayout`]：**不做任何排版/测量/哈希**（S1→S2 不变量）。
//! 命中区域（代码复制按钮、表格横滚）在本层内部直接消费：
//! - 代码块「复制」→ `Context::copy_text`（§5；不需要协议/平台层）；
//! - 链接只显示样式与文本，**不自动打开**（§11.2 安全边界）；
//! - 表格超宽 → 气泡内 `ScrollArea::horizontal` 横滚（§4.2，不建纵向滚动）。
//!
//! 公式：`pod_math::paint` 回放矢量 shapes，CJK 由 `MathLayout::paint_text` 用宿主已
//! 注入的中文字体补画（D-76-2 overlay 方案）；`MathError`/超宽/坏语法已由布局层整条回退源码。

use eframe::egui::{
    self, Align2, FontFamily, FontId, Pos2, Rect, ScrollArea, Sense, Stroke, StrokeKind, UiBuilder,
    Vec2,
};

use crate::theme::ThemeTokens;

use super::layout::{
    BlockKind, CodeBlockLayout, MathBlockLayout, MathBody, RichLayout, TableLayout, TextBlock,
};

/// 复制按钮文案（§5：右上角「复制」）。
pub const COPY_LABEL: &str = "复制";

/// 绘制整条富内容（`origin` = 气泡内容区左上角，`content_width` = 气泡内容区宽）。
pub fn paint_blocks(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    origin: Pos2,
    content_width: f32,
    layout: &RichLayout,
    seed: u64,
) {
    let content = theme.content;
    let sizes = theme.sizes;
    let painter = ui.painter().clone();
    let mut y = origin.y;
    for (index, block) in layout.blocks.iter().enumerate() {
        let left = origin.x + block.indent;
        let available = (content_width - block.indent).max(1.0);
        let block_rect = Rect::from_min_size(
            Pos2::new(left, y),
            Vec2::new(available, block.height.max(1.0)),
        );
        if !ui.clip_rect().intersects(block_rect) {
            // 完全在视口外（overscan 行）：不建子 Ui/不注册命中区域。
            y += block.height + block.gap_after;
            continue;
        }
        if block.quote {
            let bar = Rect::from_min_size(
                Pos2::new(
                    (origin.x + block.indent - sizes.quote_indent + 1.0).max(origin.x),
                    y,
                ),
                Vec2::new(sizes.quote_bar_width, block.height.max(1.0)),
            );
            painter.rect_filled(bar, sizes.radius_none as u8, content.quote_bar);
        }
        if let Some(marker) = &block.marker {
            let marker_pos = Pos2::new(
                left - block.marker_width - sizes.list_marker_gap,
                y + (theme.line_height_body() - marker.size().y) * 0.5,
            );
            painter.galley(marker_pos, marker.clone(), theme.colors.muted);
        }
        match &block.kind {
            BlockKind::Text(text) => paint_text_block(&painter, theme, block_rect, text),
            BlockKind::Rule => {
                let mid = y + block.height * 0.5;
                painter.line_segment(
                    [Pos2::new(left, mid), Pos2::new(left + available, mid)],
                    Stroke::new(sizes.line_width, theme.colors.line),
                );
            }
            BlockKind::Code(code) => paint_code_block(ui, theme, block_rect, code, seed, index),
            BlockKind::Table(table) => {
                paint_table(ui, theme, block_rect, table, seed, index);
            }
            BlockKind::Math(math) => paint_math(&painter, theme, block_rect, math),
        }
        y += block.height + block.gap_after;
    }
}

fn paint_text_block(painter: &egui::Painter, theme: &ThemeTokens, rect: Rect, text: &TextBlock) {
    painter.galley(rect.min, text.galley.clone(), theme.colors.bubble_them_text);
    // 行内公式：用占位字符位置回填矢量公式（§9.6 首版垂直居中）。
    for item in &text.inline_math {
        let cursor = egui::text::CCursor::new(item.char_index);
        let placeholder = text.galley.pos_from_cursor(cursor);
        let origin = Pos2::new(
            rect.min.x + placeholder.left(),
            rect.min.y + placeholder.top() + (placeholder.height() - item.layout.height()) * 0.5,
        );
        pod_math::paint(painter, &item.layout, origin);
        item.layout
            .paint_text(painter, origin, &FontFamily::Proportional);
    }
}

fn paint_math(painter: &egui::Painter, theme: &ThemeTokens, rect: Rect, math: &MathBlockLayout) {
    match &math.body {
        MathBody::Layout {
            layout,
            width,
            height,
        } => {
            let origin = Pos2::new(
                rect.min.x + (rect.width() - width) * 0.5,
                rect.min.y + (rect.height() - height) * 0.5,
            );
            pod_math::paint(painter, layout, origin);
            layout.paint_text(painter, origin, &FontFamily::Proportional);
        }
        MathBody::Source { galley, .. } => {
            let content = theme.content;
            let sizes = theme.sizes;
            painter.rect_filled(rect, sizes.radius_s as u8, content.code_bg);
            painter.rect_stroke(
                rect,
                sizes.radius_s as u8,
                Stroke::new(sizes.line_width, content.code_border),
                StrokeKind::Inside,
            );
            painter.galley(rect.min, galley.clone(), theme.colors.muted);
        }
    }
}

fn paint_code_block(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    rect: Rect,
    code: &CodeBlockLayout,
    seed: u64,
    index: usize,
) {
    let colors = theme.colors;
    let content = theme.content;
    let sizes = theme.sizes;
    let painter = ui.painter().clone();
    painter.rect_filled(rect, sizes.radius_s as u8, content.code_bg);
    painter.rect_stroke(
        rect,
        sizes.radius_s as u8,
        Stroke::new(sizes.line_width, content.code_border),
        StrokeKind::Inside,
    );
    // 语言标签（空标签不显示，§5）。
    let header_height = code.header_height;
    let header_baseline = rect.top() + (header_height - theme.font_small()) * 0.5;
    if let Some(lang) = code.lang.as_deref().filter(|lang| !lang.is_empty()) {
        let label = truncate_label(lang, 24);
        painter.text(
            Pos2::new(rect.left() + sizes.code_padding, header_baseline),
            Align2::LEFT_TOP,
            label,
            FontId::proportional(theme.font_small()),
            content.code_label,
        );
    }
    if code.truncated {
        painter.text(
            Pos2::new(
                rect.left() + sizes.code_padding + sizes.code_truncated_hint_dx,
                header_baseline,
            ),
            Align2::LEFT_TOP,
            "代码过长，已截断",
            FontId::proportional(theme.font_small()),
            colors.warning,
        );
    }
    // 右上角「复制」按钮（§5：复制原始代码，不含语言标签/行号）。
    let label_galley = painter.layout_no_wrap(
        COPY_LABEL.to_owned(),
        FontId::proportional(theme.font_small()),
        colors.on_accent,
    );
    let button_width = label_galley.size().x + theme.code_copy_button_pad();
    let button_height = theme.code_copy_button_height();
    let button_rect = Rect::from_min_size(
        Pos2::new(
            rect.right() - sizes.code_padding - button_width,
            rect.top() + (header_height - button_height) * 0.5,
        ),
        Vec2::new(button_width, button_height),
    );
    let response = if ui.clip_rect().intersects(button_rect) {
        Some(ui.interact(
            button_rect,
            ui.scope_id().with(("pod_rich_code_copy", seed, index)),
            Sense::click(),
        ))
    } else {
        None
    };
    let hovered = response.as_ref().is_some_and(egui::Response::hovered);
    let fill = if hovered {
        colors.accent_strong
    } else {
        colors.panel_alt
    };
    painter.rect_filled(button_rect, sizes.radius_s as u8, fill);
    painter.galley(
        button_rect.min
            + Vec2::new(
                (button_rect.width() - label_galley.size().x) * 0.5,
                (button_rect.height() - label_galley.size().y) * 0.5,
            ),
        label_galley,
        colors.on_accent,
    );
    if let Some(response) = response {
        if response.clicked() {
            ui.ctx().copy_text(code.text.clone());
            response.on_hover_text("已复制代码");
        } else {
            response.on_hover_text("复制代码");
        }
    }
    // 代码内容：等宽、不换行；超宽 → 气泡内横向滚动（§5）。
    let content_rect = Rect::from_min_size(
        Pos2::new(rect.left(), rect.top() + header_height),
        Vec2::new(rect.width(), (rect.height() - header_height).max(1.0)),
    );
    let galley = code.galley.clone();
    with_horizontal_scroll(
        ui,
        content_rect,
        code.content_width,
        ui.scope_id().with(("pod_rich_code", seed, index)),
        |painter, inner| {
            painter.galley(
                inner.min + Vec2::new(sizes.code_padding, sizes.code_padding * 0.5),
                galley,
                content.code_text,
            );
        },
    );
}

fn paint_table(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    rect: Rect,
    table: &TableLayout,
    seed: u64,
    index: usize,
) {
    let content = theme.content;
    let sizes = theme.sizes;
    let total_width = table.total_width.max(1.0);
    with_horizontal_scroll(
        ui,
        rect,
        total_width,
        ui.scope_id().with(("pod_rich_table", seed, index)),
        |painter, inner| {
            let mut y = inner.top();
            for (row_index, row) in table.rows.iter().enumerate() {
                let header = row_index < table.header_rows;
                let row_rect = Rect::from_min_size(
                    Pos2::new(inner.left(), y),
                    Vec2::new(total_width, row.height),
                );
                if header {
                    painter.rect_filled(row_rect, sizes.radius_none as u8, content.table_header_bg);
                }
                for cell in &row.cells {
                    let offset = match cell.align {
                        super::parse::Align::Center => (cell.width - cell.galley.size().x) * 0.5,
                        super::parse::Align::Right => (cell.width - cell.galley.size().x).max(0.0),
                        _ => 0.0,
                    };
                    let galley_pos =
                        Pos2::new(inner.left() + cell.x + offset, y + sizes.table_cell_pad_y);
                    painter.galley(galley_pos, cell.galley.clone(), content.table_cell_text);
                }
                painter.line_segment(
                    [
                        Pos2::new(inner.left(), y + row.height),
                        Pos2::new(inner.left() + total_width, y + row.height),
                    ],
                    Stroke::new(sizes.line_width, content.table_border),
                );
                y += row.height;
            }
        },
    );
    // 外框（固定，不随横滚）。
    ui.painter().rect_stroke(
        rect,
        sizes.radius_s as u8,
        Stroke::new(sizes.line_width, content.table_border),
        StrokeKind::Inside,
    );
}

/// 气泡内横向滚动容器（§4.2：无纵向滚动、内容不足时不建 ScrollArea）。
///
/// `rect` 是块的**完整**矩形（内容坐标）；`visible`（与视口求交）只用于裁剪/命中，
/// 绘制原点始终按完整矩形计算——即使块被视口纵向裁掉一部分，内容也不会上移。
fn with_horizontal_scroll(
    ui: &mut egui::Ui,
    rect: Rect,
    content_width: f32,
    id: egui::Id,
    draw: impl FnOnce(&egui::Painter, Rect),
) {
    let visible = rect.intersect(ui.clip_rect());
    if visible.width() <= 0.0 || visible.height() <= 0.0 {
        return;
    }
    if content_width <= rect.width() + 0.5 {
        let painter = ui.painter().with_clip_rect(visible);
        draw(&painter, rect);
        return;
    }
    let mut child = ui.new_child(UiBuilder::new().max_rect(rect).id_salt(id));
    child.set_clip_rect(visible);
    ScrollArea::horizontal()
        .id_salt(id)
        .auto_shrink([false, true])
        .max_height(rect.height())
        .show(&mut child, |ui| {
            let (inner, _) =
                ui.allocate_exact_size(Vec2::new(content_width, rect.height()), Sense::hover());
            let painter = ui.painter().with_clip_rect(visible);
            draw(&painter, inner);
        });
}

fn truncate_label(label: &str, max_chars: usize) -> String {
    if label.chars().count() <= max_chars {
        return label.to_owned();
    }
    label.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_label_keeps_char_boundaries() {
        assert_eq!(truncate_label("rust", 24), "rust");
        assert_eq!(truncate_label("中文语言标签超长截断", 4), "中文语言");
        assert_eq!(truncate_label("abc", 0), "");
    }

    #[test]
    fn copy_label_is_defined() {
        assert!(!COPY_LABEL.is_empty());
    }
}
