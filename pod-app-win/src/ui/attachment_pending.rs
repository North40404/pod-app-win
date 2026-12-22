//! 聊天待发附件条（composer 上方）：每项 name/size/状态/进度 + 取消/重试/移除。
//!
//! 只读 `AttachmentUploadState` 快照；返回本帧用户动作，由 `chat::detail` 统一发 worker 命令。
//! 可访问性：每个按钮有包含附件的稳定可读 name；每项容器有含状态摘要的 label。

use eframe::egui::{self, RichText};

use crate::attachment_send::{
    AttachmentAction, AttachmentUploadState, UploadItemState, UploadItemView, format_bytes,
};
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};

/// 绘制当前会话的待发区；无待发项时不占空间（返回空动作）。
pub fn pending_attachments_strip(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    state: &AttachmentUploadState,
    items: &[UploadItemView],
) -> Vec<AttachmentAction> {
    let mut actions = Vec::new();
    if items.is_empty() {
        return actions;
    }
    let colors = theme.colors;
    let sizes = theme.sizes;
    let max_attachments = if state.limits.max_attachments_per_message == 0 {
        10
    } else {
        state.limits.max_attachments_per_message as usize
    };
    egui::Frame::new()
        .fill(colors.panel)
        .stroke(egui::Stroke::new(sizes.line_width, colors.line))
        .inner_margin(theme.margin(sizes.space_s, sizes.space_s))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("待发附件 {}/{}", items.len(), max_attachments))
                        .size(theme.font_small())
                        .strong()
                        .color(colors.text),
                );
                let quota = state.usage.quota_bytes.max(0) as u64;
                if quota > 0 {
                    ui.label(
                        RichText::new(format!(
                            "已用 {} / 配额 {}",
                            format_bytes(state.usage.used_bytes.max(0) as u64),
                            format_bytes(quota)
                        ))
                        .size(theme.font_small())
                        .color(colors.muted),
                    );
                }
            });
            ui.add_space(sizes.space_xs);
            egui::ScrollArea::vertical()
                .id_salt("pod_pending_attachments_scroll")
                .max_height(sizes.space_xl * 9.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for item in items {
                        ui.push_id(("pod_pending_attachment", item.upload_id), |ui| {
                            let row = ui.scope(|ui| {
                                pending_attachment_item(ui, theme, item, &mut actions);
                            });
                            let summary = pending_attachment_a11y(item);
                            row.response.widget_info(|| {
                                egui::WidgetInfo::labeled(egui::Role::Label, true, summary.as_str())
                            });
                        });
                        ui.add_space(sizes.space_xs);
                    }
                });
        });
    actions
}

fn pending_attachment_item(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    item: &UploadItemView,
    actions: &mut Vec<AttachmentAction>,
) {
    let colors = theme.colors;
    let sizes = theme.sizes;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = sizes.space_s;
        ui.label(
            RichText::new(item.display_name.as_str())
                .size(theme.font_small())
                .strong()
                .color(colors.text),
        );
        ui.label(
            RichText::new(format_bytes(item.total_bytes))
                .size(theme.font_small())
                .color(colors.muted),
        );
        let (status, status_color) = match item.state {
            UploadItemState::Queued => ("等待上传".to_owned(), colors.muted),
            UploadItemState::Uploading => {
                let pct = upload_percent(item);
                let ratio = if item.total_bytes > 0 {
                    item.bytes_sent.min(item.total_bytes) as f32 / item.total_bytes as f32
                } else {
                    0.0
                };
                ui.label(
                    RichText::new(format!("上传中 {pct}%"))
                        .size(theme.font_small())
                        .color(colors.accent),
                );
                ui.add(
                    egui::ProgressBar::new(ratio)
                        .desired_width(sizes.space_xl * 4.0)
                        .fill(colors.accent),
                );
                (
                    format!(
                        "上传中 {pct}% · {} / {}",
                        format_bytes(item.bytes_sent),
                        format_bytes(item.total_bytes)
                    ),
                    colors.accent,
                )
            }
            UploadItemState::Ready => ("已就绪".to_owned(), colors.success),
            UploadItemState::Failed => (
                format!(
                    "上传失败：{}",
                    item.error_message.as_deref().unwrap_or("请重试或移除附件")
                ),
                colors.danger,
            ),
            UploadItemState::Expired => ("附件已过期，请重新选择".to_owned(), colors.warning),
            UploadItemState::Cancelled => (String::new(), colors.muted),
        };
        // Uploading 的百分比/进度条已单独画；其余状态在这里显示状态文案。
        if item.state != UploadItemState::Uploading && !status.is_empty() {
            ui.label(
                RichText::new(status.as_str())
                    .size(theme.font_small())
                    .color(status_color),
            );
        }
        ui.with_layout(
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| match item.state {
                UploadItemState::Queued | UploadItemState::Uploading => {
                    let label = "取消";
                    let response = ui
                        .add(buttons::button(
                            theme,
                            ButtonKind::Secondary,
                            ButtonSize::Compact,
                            label,
                        ))
                        .on_hover_text(format!("取消上传「{}」", item.display_name))
                        .accessible_name(format!("取消上传 {}", item.display_name));
                    if response.clicked() {
                        actions.push(AttachmentAction::Cancel(item.upload_id));
                    }
                }
                UploadItemState::Ready => {
                    if pending_remove_button(ui, theme, item) {
                        actions.push(AttachmentAction::Remove(item.upload_id));
                    }
                }
                UploadItemState::Failed => {
                    if pending_remove_button(ui, theme, item) {
                        actions.push(AttachmentAction::Remove(item.upload_id));
                    }
                    if item.retryable {
                        let response = ui
                            .add(buttons::button(
                                theme,
                                ButtonKind::Secondary,
                                ButtonSize::Compact,
                                "重试",
                            ))
                            .on_hover_text(format!("重试上传「{}」", item.display_name))
                            .accessible_name(format!("重试上传 {}", item.display_name));
                        if response.clicked() {
                            actions.push(AttachmentAction::Retry(item.upload_id));
                        }
                    }
                }
                UploadItemState::Expired | UploadItemState::Cancelled => {
                    if pending_remove_button(ui, theme, item) {
                        actions.push(AttachmentAction::Remove(item.upload_id));
                    }
                }
            },
        );
    });
}

fn pending_remove_button(ui: &mut egui::Ui, theme: &ThemeTokens, item: &UploadItemView) -> bool {
    ui.add(buttons::button(
        theme,
        ButtonKind::Secondary,
        ButtonSize::Compact,
        "移除",
    ))
    .on_hover_text(format!("移除附件「{}」", item.display_name))
    .accessible_name(format!("移除附件 {}", item.display_name))
    .clicked()
}

fn upload_percent(item: &UploadItemView) -> u32 {
    let clamped = item.bytes_sent.min(item.total_bytes);
    u32::try_from(
        clamped
            .saturating_mul(100)
            .checked_div(item.total_bytes)
            .unwrap_or(0),
    )
    .unwrap_or(0)
}

/// 每项容器的可访问摘要（状态/名称/进度；与可见状态一致；不含路径）。
#[must_use]
pub fn pending_attachment_a11y(item: &UploadItemView) -> String {
    let state = match item.state {
        UploadItemState::Queued => "等待上传".to_owned(),
        UploadItemState::Uploading => {
            let pct = upload_percent(item);
            format!("上传中 {pct}%")
        }
        UploadItemState::Ready => "已就绪".to_owned(),
        UploadItemState::Failed => "上传失败".to_owned(),
        UploadItemState::Expired => "已过期，请重新选择".to_owned(),
        UploadItemState::Cancelled => "已取消".to_owned(),
    };
    format!(
        "附件 {}，{}，{}",
        item.display_name,
        state,
        format_bytes(item.total_bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment_send::AttachmentUploadState;
    use pod_core::protocol::types::{AttachmentKind, MessageAttachment};

    fn item(id: u64, state: UploadItemState, name: &str) -> UploadItemView {
        UploadItemView {
            upload_id: id,
            view_id: 1,
            protocol_id: "c1".to_owned(),
            display_name: name.to_owned(),
            total_bytes: 1024,
            bytes_sent: if state == UploadItemState::Uploading {
                512
            } else {
                0
            },
            state,
            attachment: (state == UploadItemState::Ready).then(|| MessageAttachment {
                kind: AttachmentKind::Chat,
                id: format!("{id:032x}"),
                name: name.to_owned(),
                size: 1024,
                mime: "application/pdf".to_owned(),
                duration_ms: None,
            }),
            expires_at_ms: (state == UploadItemState::Ready).then_some(9_999_999_999_999),
            attempt: 1,
            error_code: None,
            error_message: (state == UploadItemState::Failed).then(|| "网络错误".to_owned()),
            retryable: state == UploadItemState::Failed,
        }
    }

    #[test]
    fn pending_strip_shows_status_progress_actions_and_a11y_summary() {
        use crate::ui::dialog::test_support;
        let theme = ThemeTokens::dark();
        let ctx = egui::Context::default();
        theme.apply(&ctx);
        let state = AttachmentUploadState {
            usage: pod_core::net::AttachmentUsage {
                used_bytes: 5_000_000,
                quota_bytes: 1_073_741_824,
                file_count: 1,
            },
            ..Default::default()
        };
        let items = vec![
            item(1, UploadItemState::Uploading, "report.pdf"),
            item(2, UploadItemState::Ready, "photo.png"),
            item(3, UploadItemState::Failed, "notes.txt"),
        ];
        assert_eq!(
            pending_attachment_a11y(&items[0]),
            "附件 report.pdf，上传中 50%，1.0 KiB"
        );
        assert_eq!(
            pending_attachment_a11y(&items[1]),
            "附件 photo.png，已就绪，1.0 KiB"
        );
        let (actions, full) = test_support::run(&ctx, Vec::new(), |ui| {
            pending_attachments_strip(ui, &theme, &state, &items)
        });
        assert!(actions.is_empty());
        let texts: Vec<String> = full
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        for expected in [
            "待发附件 3/10",
            "report.pdf",
            "photo.png",
            "notes.txt",
            "上传中 50%",
            "已就绪",
            "上传失败：网络错误",
            "取消",
            "移除",
            "重试",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "缺少 {expected:?}：{texts:?}"
            );
        }
        assert!(
            texts
                .iter()
                .any(|text| text.contains("已用") && text.contains("配额"))
        );
        // 点「取消」→ Cancel(upload_id=1)；点「重试」→ Retry(upload_id=3)。
        let cancel_pos = test_support::text_center(&full, "取消").expect("取消按钮");
        let retry_pos = test_support::text_center(&full, "重试").expect("重试按钮");
        full.drop_without_applying_deltas();
        let (cancel_actions, cfull) = test_support::click(&ctx, cancel_pos, |ui| {
            pending_attachments_strip(ui, &theme, &state, &items)
        });
        assert_eq!(cancel_actions, vec![AttachmentAction::Cancel(1)]);
        cfull.drop_without_applying_deltas();
        let (retry_actions, rfull) = test_support::click(&ctx, retry_pos, |ui| {
            pending_attachments_strip(ui, &theme, &state, &items)
        });
        assert_eq!(retry_actions, vec![AttachmentAction::Retry(3)]);
        rfull.drop_without_applying_deltas();
    }
}
