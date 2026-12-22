//! 主界面外壳绘制（`desktop/01` §4.1）：三段式布局（顶栏/状态条/列表面板/详情区）
//! 与附件查看器浮层。所有文案/间距/颜色 token 均保持拆分前一致。

use super::state::*;
use super::*;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};

/// U-01：底部状态栏默认态文案 = `昵称 · 未读 N`（连接串只在顶栏；瞬时 notice 分支不动）。
fn status_bar_default_text(nickname: Option<&str>, unread: u32) -> String {
    match nickname {
        Some(nickname) => format!("{nickname} · 未读 {unread}"),
        None => "未登录".to_owned(),
    }
}

impl PodApp {
    // ==================================================================
    // 附件/图片（task-89：下载队列/磁盘缓存/纹理/查看器/保存）
    // ==================================================================

    /// 每帧把附件模块排队的动作转成 worker 命令或查看器状态（UI 线程零阻塞）。
    pub(super) fn pump_attachment_actions(&mut self) {
        for action in attachments::drain_actions() {
            match action {
                attachments::AttachmentAction::Download { file_id, origin } => {
                    let _ = self.enqueue(UiCommand::DownloadAttachment { file_id, origin });
                }
                attachments::AttachmentAction::Save { file_id, name } => {
                    let _ = self.enqueue(UiCommand::SaveAttachment { file_id, name });
                }
                attachments::AttachmentAction::DownloadFile { file_id, name } => {
                    let command = UiCommand::DownloadFileAttachment {
                        file_id: file_id.clone(),
                        name,
                    };
                    if let Some(request_id) = self.enqueue_with_id(command) {
                        attachments::set_download_request_id(&file_id, request_id);
                    }
                }
                attachments::AttachmentAction::CancelDownload { file_id } => {
                    let _ = self.enqueue(UiCommand::CancelAttachmentDownload { file_id });
                }
                attachments::AttachmentAction::Preview {
                    file_id,
                    name,
                    mime,
                    size,
                } => self.open_attachment_preview(file_id, name, mime, size),
                attachments::AttachmentAction::OpenViewer { file_id, name } => {
                    self.viewer = Some(attachments::ViewerState::new(file_id, name));
                }
            }
        }
    }

    /// 全屏图片查看器浮层（`desktop/03` §6.2：Esc / × / 背景关闭，0.25x–8x 缩放）。
    pub(super) fn attachment_viewer(&mut self, ctx: &egui::Context) {
        attachments::viewer_ui(ctx, &mut self.viewer, &self.theme);
    }

    /// 顶部窗口标题/状态栏（`desktop/01` §2.2/§4.1）。
    pub(super) fn top_bar(&mut self, ui: &mut egui::Ui) {
        let theme = self.theme.clone();
        let colors = theme.colors;
        let sizes = theme.sizes;
        let current_title = match self.nav {
            NavSection::Conversations => self.selected_conversation().map_or_else(
                || NavSection::Conversations.label().to_owned(),
                |c| c.title.clone(),
            ),
            other => other.label().to_owned(),
        };
        let (conn_text, conn_color) = if self.demo_mode {
            ("演示模式（--demo）".to_owned(), colors.warning)
        } else if !self.authenticated() {
            ("未登录".to_owned(), colors.warning)
        } else if self.connected {
            (self.connection.clone(), colors.success)
        } else {
            (self.connection.clone(), colors.danger)
        };

        ui.horizontal_centered(|ui| {
            ui.label(
                RichText::new(APP_TITLE)
                    .size(theme.font_title())
                    .strong()
                    .color(colors.text),
            );
            ui.add_space(sizes.space_s);
            ui.label(
                RichText::new("|")
                    .size(theme.font_small())
                    .color(colors.line),
            );
            ui.add_space(sizes.space_s);
            ui.label(
                RichText::new(current_title)
                    .size(theme.font_body())
                    .color(colors.muted),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.authenticated() {
                    if ui
                        .add(buttons::button(
                            &theme,
                            ButtonKind::Secondary,
                            ButtonSize::Compact,
                            "登出",
                        ))
                        .clicked()
                    {
                        let now = ui.input(|input| input.time);
                        self.logout(now);
                    }
                    ui.add_space(sizes.space_m);
                }
                ui.label(
                    RichText::new(conn_text)
                        .size(theme.font_small())
                        .color(conn_color),
                );
                ui.label(
                    RichText::new("●")
                        .size(theme.font_small())
                        .color(conn_color),
                );
            });
        });
    }

    /// 底部状态条（`desktop/01` §4.1：连接 · 同步 · 错误摘要）。
    pub(super) fn status_bar(&mut self, ui: &mut egui::Ui) {
        let theme = self.theme.clone();
        let colors = theme.colors;
        let (text, text_color) = match &self.notice {
            Some((notice, _)) => (notice.clone(), colors.accent),
            None if self.demo_mode => {
                let text = if self.perf_demo {
                    "演示模式 · 性能演示（10,000 条）".to_owned()
                } else {
                    "演示模式 · 仅本机演示数据（不联网）".to_owned()
                };
                (text, colors.muted)
            }
            None => {
                let unread = self.conversations.iter().map(|c| c.unread).sum::<u32>();
                let nickname = self.auth.as_ref().map(|auth| auth.nickname.as_str());
                (status_bar_default_text(nickname, unread), colors.muted)
            }
        };

        ui.horizontal_centered(|ui| {
            ui.label(
                RichText::new("●")
                    .size(theme.font_small())
                    .color(if self.core_ready() {
                        colors.success
                    } else {
                        colors.danger
                    }),
            );
            ui.label(
                RichText::new(text)
                    .size(theme.font_small())
                    .color(text_color),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "Pod {} · Windows 桌面端",
                        crate::app::PRODUCT_VERSION
                    ))
                    .size(theme.font_small())
                    .color(colors.muted),
                );
            });
        });
    }

    /// 主界面：三段式布局。
    pub(super) fn shell(&mut self, ui: &mut egui::Ui) {
        let theme = self.theme.clone();
        let colors = theme.colors;
        let sizes = theme.sizes;

        egui::Panel::top("pod_top_bar")
            .exact_size(sizes.bar_top_height)
            .frame(
                egui::Frame::new()
                    .fill(colors.panel)
                    .inner_margin(Margin::symmetric(sizes.space_m as i8, 0)),
            )
            .show(ui, |ui| self.top_bar(ui));

        egui::Panel::bottom("pod_status_bar")
            .exact_size(sizes.bar_status_height)
            .frame(
                egui::Frame::new()
                    .fill(colors.panel)
                    .inner_margin(Margin::symmetric(sizes.space_m as i8, 0)),
            )
            .show(ui, |ui| self.status_bar(ui));

        egui::Panel::left("pod_primary_nav")
            .exact_size(sizes.nav_width)
            .frame(
                egui::Frame::new()
                    .fill(colors.panel)
                    .inner_margin(Margin::symmetric(sizes.space_xs as i8, sizes.space_s as i8)),
            )
            .show(ui, |ui| nav::nav_bar(ui, self));

        // 列表面板只出现在「列表 + 详情」型页面（`desktop/01` §4.1）。
        if self.nav.has_list_panel() {
            if self.reset_conversation_list_panel {
                self.reset_conversation_list_panel = false;
                // egui 在内存 PanelState 里记着拖动后的宽度；恢复默认布局时清掉它，
                // 下一次 show 才会用 default_size（settings.json 的默认 260）。
                let panel_id = ui.scope_id().with("pod_conversation_list");
                ui.ctx()
                    .data_mut(|data| data.remove::<egui::PanelState>(panel_id));
            }
            let default_width = crate::layout::sanitize_conversation_list_width(
                self.ui_settings.conversation_list_width,
            );
            let panel_response = egui::Panel::left("pod_conversation_list")
                .min_size(sizes.list_width_min)
                .max_size(sizes.list_width_max)
                .default_size(default_width)
                .frame(
                    egui::Frame::new()
                        .fill(colors.bg)
                        .inner_margin(Margin::symmetric(sizes.space_s as i8, 0)),
                )
                .show(ui, |ui| conversations::conversation_list(ui, self));
            self.observe_conversation_list_width(panel_response.response.rect.width());
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(colors.bg)
                    .inner_margin(Margin::same(sizes.space_l as i8)),
            )
            .show(ui, |ui| {
                if self.profile_page.is_some() {
                    crate::ui::profile::profile_page(ui, self);
                    return;
                }
                if self.group_info_page.is_some() {
                    crate::ui::group::group_info_page(ui, self);
                    return;
                }
                match self.nav {
                    NavSection::Conversations => chat::detail(ui, self),
                    NavSection::Contacts => contacts::contacts_page(ui, self),
                    NavSection::Moments => moments::moments_page(ui, self),
                    NavSection::Drive => placeholders::drive(ui, self),
                    NavSection::Settings => settings::settings_page(ui, self),
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_panel_frame(ctx: &egui::Context, default_width: f32, reset: bool) -> (f32, egui::Id) {
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 768.0));
        let mut result = None;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let id = ui.scope_id().with("pod_conversation_list");
                if reset {
                    ui.ctx()
                        .data_mut(|data| data.remove::<egui::PanelState>(id));
                }
                let response = egui::Panel::left("pod_conversation_list")
                    .min_size(180.0)
                    .max_size(360.0)
                    .default_size(default_width)
                    .show(ui, |ui| {
                        // 会话列表内容会铺满可用宽度（标题行/分隔线）；用最小宽度模拟，
                        // 才能让 egui 的 default_size 真正决定外框宽度。
                        ui.set_min_width(ui.available_width());
                        ui.label("x");
                    });
                result = Some((response.response.rect.width(), id));
            },
        );
        output.drop_without_applying_deltas();
        result.expect("一帧必须运行")
    }

    #[test]
    fn reset_layout_clears_egui_panel_state_for_conversation_list() {
        let ctx = egui::Context::default();
        let (first, id) = run_panel_frame(&ctx, 300.0, false);
        assert_eq!(first.round(), 300.0);
        let (without_reset, _) = run_panel_frame(&ctx, 260.0, false);
        assert_eq!(
            without_reset.round(),
            300.0,
            "内存 PanelState 覆盖 default_size（旧宽度）"
        );
        let (reset, id_after) = run_panel_frame(&ctx, 260.0, true);
        assert_eq!(
            id, id_after,
            "恢复默认时用来清 PanelState 的 id 必须与面板一致"
        );
        assert_eq!(
            reset.round(),
            260.0,
            "清掉 PanelState 后重新采用恢复默认的 260"
        );
    }

    /// U-01：底部状态栏默认态只留「昵称 · 未读 N」；连接串只在顶栏（notice/demo 分支不动）。
    #[test]
    fn status_bar_default_text_is_nickname_and_unread_only() {
        assert_eq!(status_bar_default_text(Some("阿岚"), 0), "阿岚 · 未读 0");
        assert_eq!(status_bar_default_text(Some("阿岚"), 3), "阿岚 · 未读 3");
        assert!(!status_bar_default_text(Some("阿岚"), 3).contains("已连接"));
        assert_eq!(status_bar_default_text(None, 3), "未登录");
    }
}
