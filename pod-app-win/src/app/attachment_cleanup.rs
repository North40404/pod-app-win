//! 设置→文件与缓存→服务器附件：清理预览/提交的动作层（worker 命令入队，不直接 HTTP）。
//! 状态与 server preview 都只在内存；不落盘、不做日期/字节分桶计算。

use super::state::*;
use super::*;

impl PodApp {
    /// 「清理服务器附件…」：先发 preview 命令并打开 loading 弹窗（每次打开都重新取 server preview）。
    pub fn start_attachment_cleanup_preview(&mut self) {
        if self.demo_mode || !self.authenticated() {
            let now = self.frame_time;
            self.set_notice("登录后才能清理服务器附件", now);
            return;
        }
        self.attachment_cleanup = Some(AttachmentCleanupDialog::loading_preview(None));
        let Some(request_id) = self.enqueue_with_id(UiCommand::AttachmentCleanupPreview) else {
            self.attachment_cleanup = Some(AttachmentCleanupDialog::preview_error(
                "本地数据服务不可用：无法获取清理预览",
            ));
            return;
        };
        if let Some(dialog) = self.attachment_cleanup.as_mut() {
            dialog.preview_request = Some(request_id);
        }
    }

    /// 取消/关闭清理弹窗（Esc/取消）：丢弃内存 preview；迟到的 worker 回包按 request id 忽略。
    pub fn cancel_attachment_cleanup(&mut self) {
        self.attachment_cleanup = None;
    }

    /// 二次确认的「取消」/Esc：回到范围选择（无副作用，保留 preview 仅内存态）。
    pub fn back_to_attachment_cleanup_selection(&mut self) {
        if let Some(dialog) = self.attachment_cleanup.as_mut()
            && dialog.phase == AttachmentCleanupPhase::Confirming
        {
            dialog.phase = AttachmentCleanupPhase::Selecting;
        }
    }

    /// 「清理…」→ 普通二次确认（count==0 时不允许进入确认）。
    pub fn confirm_attachment_cleanup_selection(&mut self) {
        if let Some(dialog) = self.attachment_cleanup.as_mut()
            && dialog.phase == AttachmentCleanupPhase::Selecting
            && dialog.selected_bucket().file_count > 0
        {
            dialog.phase = AttachmentCleanupPhase::Confirming;
        }
    }

    /// 「确认清理」：置 Submitting（防双击）→ 入队唯一 cleanup 命令；失败留在弹窗内可重试。
    pub fn submit_attachment_cleanup(&mut self, scope: AttachmentCleanupScope) {
        let Some(dialog) = self.attachment_cleanup.as_mut() else {
            return;
        };
        dialog.scope = scope;
        dialog.phase = AttachmentCleanupPhase::Submitting;
        dialog.submit_request = None;
        let Some(request_id) = self.enqueue_with_id(UiCommand::CleanupAttachments {
            scope: scope.token().to_owned(),
        }) else {
            if let Some(dialog) = self.attachment_cleanup.as_mut() {
                dialog.phase = AttachmentCleanupPhase::SubmitError(
                    "本地数据服务不可用：无法提交清理".to_owned(),
                );
            }
            return;
        };
        if let Some(dialog) = self.attachment_cleanup.as_mut() {
            dialog.submit_request = Some(request_id);
        }
    }

    /// cleanup 失败后的「重试」：按当前 scope 再入队一次（同一确认；loading 防双击）。
    pub fn retry_attachment_cleanup_submit(&mut self) {
        let Some(dialog) = self.attachment_cleanup.as_ref() else {
            return;
        };
        if !matches!(dialog.phase, AttachmentCleanupPhase::SubmitError(_)) {
            return;
        }
        let scope = dialog.scope;
        self.submit_attachment_cleanup(scope);
    }
}
