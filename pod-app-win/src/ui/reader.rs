//! 文本附件预览阅读器（`.txt` / `.md` / `.markdown`；均按 Markdown 富内容渲染，超预算退回纯文本）。
//!
//! 全屏 `Order::Foreground` 覆盖层：顶栏文件名 + 关闭；内容区可滚动；Esc 由
//! `OverlayLayer::Reader` 统一关闭。加载中显示「正在加载预览…」，关闭即取消加载。

use eframe::egui::{self, RichText};

use crate::demo::{DeliveryState, Message, Role};
use crate::theme::ThemeTokens;
use crate::ui::list::ChatListState;
use crate::ui::rich;

/// 阅读器正文最大宽度（逻辑 px；居中显示，窗口更宽也不至于行太长）。
const READER_MAX_WIDTH: f32 = 860.0;

/// 阅读器内容状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReaderContent {
    /// 正在下载/读取（关闭即取消）。
    Loading,
    /// 已就绪的完整文本。
    Ready(String),
    /// 加载失败（可读原因）。
    Failed(String),
}

/// 当前打开的阅读器状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReaderState {
    /// 协议文件 id。
    pub file_id: String,
    /// 显示名（顶栏）。
    pub name: String,
    /// 内容状态。
    pub content: ReaderContent,
}

impl ReaderState {
    /// 打开阅读器（先显示「正在加载预览…」）。
    #[must_use]
    pub fn loading(file_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            file_id: file_id.into(),
            name: name.into(),
            content: ReaderContent::Loading,
        }
    }

    /// 是否仍在加载（关闭时需发取消预览命令）。
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.content == ReaderContent::Loading
    }
}

/// 绘制阅读器浮层；返回 `true` 表示用户点了关闭（由调用方清理状态并取消加载）。
pub fn reader_ui(
    ctx: &egui::Context,
    state: &mut Option<ReaderState>,
    theme: &ThemeTokens,
) -> bool {
    let Some(reader) = state.as_mut() else {
        return false;
    };
    let screen = ctx.content_rect();
    if screen.width() < 1.0 || screen.height() < 1.0 {
        return false;
    }
    let colors = theme.colors;
    let sizes = theme.sizes;
    let mut close = false;
    egui::Area::new(egui::Id::unique("pod_attachment_reader"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            let painter = ui.painter().clone().with_clip_rect(screen);
            painter.rect_filled(screen, 0.0, colors.bg);

            let bar_rect = egui::Rect::from_min_size(
                screen.min,
                egui::vec2(screen.width(), sizes.bar_top_height),
            );
            painter.rect_filled(bar_rect, 0.0, colors.panel);
            painter.line_segment(
                [
                    egui::pos2(screen.left(), bar_rect.bottom()),
                    egui::pos2(screen.right(), bar_rect.bottom()),
                ],
                egui::Stroke::new(sizes.line_width, colors.line),
            );
            painter.text(
                egui::pos2(bar_rect.left() + sizes.space_m, bar_rect.center().y),
                egui::Align2::LEFT_CENTER,
                format!("预览 · {}", reader.name),
                egui::FontId::proportional(theme.font_title()),
                colors.text,
            );

            let close_rect = egui::Rect::from_center_size(
                egui::pos2(bar_rect.right() - sizes.space_m, bar_rect.center().y),
                egui::vec2(sizes.control_button_height, sizes.control_button_height),
            );
            let close_response = ui
                .interact(
                    close_rect,
                    ui.scope_id().with("pod-reader-close"),
                    egui::Sense::click(),
                )
                .on_hover_text("关闭（Esc）");
            let close_info =
                egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), "关闭预览");
            close_response.widget_info(|| close_info.clone());
            let title_area = egui::Rect::from_min_max(
                bar_rect.min,
                egui::pos2(close_rect.left() - sizes.space_s, bar_rect.max.y),
            );
            let title_response = ui.interact(
                title_area,
                ui.scope_id().with("pod-reader-title"),
                egui::Sense::hover(),
            );
            let title_info = egui::WidgetInfo::labeled(
                egui::Role::Label,
                ui.is_enabled(),
                format!("预览 · {}", reader.name),
            );
            title_response.widget_info(|| title_info.clone());
            if close_response.hovered() {
                painter.rect_filled(close_rect, sizes.radius_m as u8, colors.panel_alt);
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            painter.text(
                close_rect.center(),
                egui::Align2::CENTER_CENTER,
                "×",
                egui::FontId::proportional(theme.font_title()),
                colors.text,
            );
            if close_response.clicked() {
                close = true;
            }

            let body = egui::Rect::from_min_max(
                egui::pos2(
                    screen.left() + sizes.space_m,
                    bar_rect.bottom() + sizes.space_m,
                ),
                egui::pos2(
                    screen.right() - sizes.space_m,
                    screen.bottom() - sizes.space_m,
                ),
            );
            match &reader.content {
                ReaderContent::Loading => {
                    painter.text(
                        body.center(),
                        egui::Align2::CENTER_CENTER,
                        "正在加载预览…",
                        egui::FontId::proportional(theme.font_body()),
                        colors.muted,
                    );
                }
                ReaderContent::Failed(error) => {
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(body)
                            .layout(egui::Layout::top_down(egui::Align::Center)),
                    );
                    child.set_clip_rect(body);
                    child.add_space(sizes.space_xl);
                    child.label(
                        RichText::new(error)
                            .size(theme.font_body())
                            .color(colors.danger),
                    );
                }
                ReaderContent::Ready(text) => {
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(body)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    child.set_clip_rect(body);
                    egui::ScrollArea::vertical()
                        .id_salt("pod_reader_scroll")
                        .auto_shrink([false, false])
                        .show(&mut child, |ui| {
                            let content_width = body.width().min(READER_MAX_WIDTH);
                            let side = ((body.width() - content_width) * 0.5).max(0.0);
                            ui.horizontal(|ui| {
                                ui.add_space(side);
                                ui.vertical(|ui| {
                                    ui.set_width(content_width);
                                    render_text(ui, theme, text);
                                });
                            });
                        });
                }
            }
            if let ReaderContent::Ready(text) = &reader.content {
                let body_response = ui.interact(
                    body,
                    ui.scope_id().with("pod-reader-body"),
                    egui::Sense::hover(),
                );
                let body_info =
                    egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), text.clone());
                body_response.widget_info(|| body_info.clone());
            }
        });
    close
}

/// 渲染正文：在 256 KiB 富内容预算内复用聊天页 Markdown 布局；超预算退回只读纯文本。
fn render_text(ui: &mut egui::Ui, theme: &ThemeTokens, text: &str) {
    let width = ui.available_width().max(1.0);
    let message = Message {
        role: Role::Agent,
        author: String::new(),
        at: String::new(),
        text: text.to_owned(),
        divider: None,
        media: None,
        attachments: Vec::new(),
        mentions: Vec::new(),
        seq: 0,
        delivery: DeliveryState::Synced,
        client_msg_id: None,
        message_id: None,
        reply_to_id: None,
        reply_to_seq: None,
        quote_preview: None,
    };
    if text.len() <= rich::parse::MAX_BODY_BYTES {
        let params = ChatListState::params_for_width(width, theme, ui.ctx().pixels_per_point());
        let painter = ui.painter().clone();
        if let Some(layout) = rich::layout_message(&painter, theme, &message, &params) {
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(width, layout.height.max(1.0)),
                egui::Sense::hover(),
            );
            rich::render::paint_blocks(
                ui,
                theme,
                rect.min,
                width,
                &layout,
                rich::content_hash(&message.text),
            );
            return;
        }
    }
    ui.add(
        egui::Label::new(
            RichText::new(text)
                .size(theme.font_body())
                .color(theme.colors.text),
        )
        .wrap(),
    );
}
