//! 聊天附件发送：UI 侧命令/待发区读取/异步文件选择器轮询（薄壳；权威状态在 worker）。
//!
//! - 文件选择器在后台线程；本模块 `poll_attachment_picker` 在每帧 `tick_platform` 末尾非阻塞收结果；
//! - 预检/调度/上传/取消/重试/移除都由 worker `worker::uploads` 与 core `UploadScheduler` 决策；
//! - UI 只读 `PodApp.attachment_uploads` 快照（WorkerEvent::AttachmentUploads 整体替换）。

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};

use super::*;
use crate::attachment_send::{
    AttachmentAction, AttachmentSendGate, UploadItemView, attachment_send_gate,
};
use crate::platform::clipboard_paste::ClipboardAttachment;

/// 正在等待的原生多选文件选择器（绑定发起它的会话：切换会话后仍加到原会话）。
pub(crate) struct AttachmentPicker {
    pub(super) view_id: ConversationId,
    pub(super) protocol_id: String,
    pub(super) rx: Receiver<Result<Vec<PathBuf>, String>>,
}

/// 正在等待的剪贴板附件探测（Ctrl+V/粘贴事件触发；与文件选择器互不阻塞）。
pub(crate) struct AttachmentClipboardProbe {
    view_id: ConversationId,
    protocol_id: String,
    rx: Receiver<Result<ClipboardAttachment, String>>,
}

impl PodApp {
    /// 当前选中会话的待发项（按选择顺序 = upload_id 升序）。
    #[must_use]
    pub fn selected_attachment_items(&self) -> Vec<UploadItemView> {
        let Some(view_id) = self.selected else {
            return Vec::new();
        };
        self.attachment_uploads.for_conversation(view_id)
    }

    /// 当前选中会话的发送门（UI 状态行/Enter/`send_draft` 共用；task-58 后发送按钮始终可点）。
    #[must_use]
    pub fn selected_attachment_gate(&self, now_ms: i64) -> AttachmentSendGate {
        let items = self.selected_attachment_items();
        attachment_send_gate(&items, now_ms)
    }

    /// 登录成功后拉一次 limits/usage（best-effort；worker 失败保留默认/旧值）。
    pub(super) fn request_attachment_meta_refresh(&mut self) {
        let _ = self.enqueue(UiCommand::RefreshAttachmentMeta);
    }

    /// 「添加附件」：打开异步多选文件选择器；绑定当前会话（切会话后结果仍归原会话）。
    pub(crate) fn open_attachment_picker(&mut self) {
        if self.demo_mode || self.selected_is_pod_system() || self.selected_is_read_only() {
            return;
        }
        let Some(view_id) = self.selected else {
            return;
        };
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            self.set_notice("会话未登记（等待结构同步）", self.frame_time);
            return;
        };
        if self.attachment_picker.is_some() {
            // 已有一个对话框在等待：不叠开第二个；用户先完成/取消当前选择。
            return;
        }
        let rx = crate::platform::file_picker::pick_files_async(None);
        self.attachment_picker = Some(AttachmentPicker {
            view_id,
            protocol_id: meta.protocol_id,
            rx,
        });
    }

    /// 每帧（含 `logic`）轮询异步文件选择器结果；不阻塞。
    pub(super) fn poll_attachment_picker(&mut self) {
        let result = match self.attachment_picker.as_ref() {
            Some(picker) => match picker.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err("文件选择器异常退出：未返回结果".to_owned()))
                }
            },
            None => return,
        };
        let Some(result) = result else {
            return;
        };
        let Some(picker) = self.attachment_picker.take() else {
            return;
        };
        match result {
            Ok(paths) if paths.is_empty() => {} // 取消：无选择、不提示
            Ok(paths) => {
                if self.core_meta.contains_key(&picker.view_id)
                    && !self.read_only_conversations.contains(&picker.view_id)
                {
                    self.enqueue_attachment_uploads(picker.view_id, picker.protocol_id, paths);
                } else {
                    self.set_notice("原会话已不可用，未添加附件", self.frame_time);
                }
            }
            Err(error) => self.set_notice(format!("无法打开文件选择器：{error}"), self.frame_time),
        }
    }

    /// 拖放/文件选择器的共用入口：给指定会话发 `StartAttachmentUploads`（预检在 worker）。
    pub(super) fn enqueue_attachment_uploads(
        &mut self,
        view_id: ConversationId,
        protocol_id: String,
        paths: Vec<PathBuf>,
    ) {
        if paths.is_empty() {
            return;
        }
        if !self.enqueue(UiCommand::StartAttachmentUploads {
            view_id,
            protocol_id,
            paths,
        }) {
            self.set_notice("本地数据服务不可用：无法添加附件", self.frame_time);
        }
    }

    /// 当前聊天页拖入/粘贴的本地路径（仅非只读的普通会话；其他页面不会调此入口）。
    pub(crate) fn add_dropped_attachment_paths(&mut self, paths: Vec<PathBuf>) {
        if self.demo_mode
            || self.selected_is_pod_system()
            || self.selected_is_read_only()
            || paths.is_empty()
        {
            return;
        }
        let Some(view_id) = self.selected else {
            return;
        };
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            self.set_notice("会话未登记（等待结构同步）", self.frame_time);
            return;
        };
        self.enqueue_attachment_uploads(view_id, meta.protocol_id, paths);
    }

    /// 会话被删除/隐藏/解散或联系人变只读后，立即取消其待发上传（queued 零网络；uploading 取消；
    /// Ready 由 worker best-effort DELETE），不留孤儿条。每个 tick 幂等调用。
    pub(crate) fn prune_unavailable_attachment_uploads(&mut self) {
        if self.attachment_uploads.items.is_empty() {
            return;
        }
        let available: std::collections::HashSet<ConversationId> = self
            .conversations
            .iter()
            .map(|conversation| conversation.id)
            .filter(|view_id| !self.read_only_conversations.contains(view_id))
            .collect();
        let orphans: Vec<u64> = self
            .attachment_uploads
            .items
            .iter()
            .filter(|item| !available.contains(&item.view_id))
            .map(|item| item.upload_id)
            .collect();
        if orphans.is_empty() {
            return;
        }
        for upload_id in &orphans {
            let _ = self.enqueue(UiCommand::RemoveAttachmentUpload {
                upload_id: *upload_id,
            });
        }
        self.attachment_uploads
            .items
            .retain(|item| !orphans.contains(&item.upload_id));
    }

    /// Ctrl+V/粘贴事件：后台探测剪贴板文件列表/图片位图；普通文本返回 None 不影响 TextEdit。
    pub(crate) fn start_attachment_clipboard_probe(&mut self) {
        if self.demo_mode || self.selected_is_pod_system() || self.selected_is_read_only() {
            return;
        }
        if self.attachment_clipboard_probe.is_some() {
            return;
        }
        let Some(view_id) = self.selected else {
            return;
        };
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            return;
        };
        let rx = crate::platform::clipboard_paste::probe_async(
            crate::platform::clipboard_paste::paste_dir(),
        );
        self.attachment_clipboard_probe = Some(AttachmentClipboardProbe {
            view_id,
            protocol_id: meta.protocol_id,
            rx,
        });
    }

    /// 每帧轮询剪贴板附件探测结果（同文件选择器一样绑定发起会话）。
    pub(super) fn poll_attachment_clipboard_probe(&mut self) {
        let result = match self.attachment_clipboard_probe.as_ref() {
            Some(probe) => match probe.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err("剪贴板探测异常退出：未返回结果".to_owned()))
                }
            },
            None => return,
        };
        let Some(result) = result else {
            return;
        };
        let Some(probe) = self.attachment_clipboard_probe.take() else {
            return;
        };
        match result {
            Ok(ClipboardAttachment::None) => {}
            Ok(ClipboardAttachment::ImageTooLarge) => {
                self.set_notice("粘贴图片过大：最多 10MB / 16MP", self.frame_time)
            }
            Ok(ClipboardAttachment::Files(paths)) => {
                if !paths.is_empty()
                    && self.core_meta.contains_key(&probe.view_id)
                    && !self.read_only_conversations.contains(&probe.view_id)
                {
                    self.enqueue_attachment_uploads(probe.view_id, probe.protocol_id, paths);
                }
            }
            Ok(ClipboardAttachment::Image(path)) => {
                if self.core_meta.contains_key(&probe.view_id)
                    && !self.read_only_conversations.contains(&probe.view_id)
                {
                    self.enqueue_attachment_uploads(probe.view_id, probe.protocol_id, vec![path]);
                }
            }
            Err(error) => crate::warn!("app", "剪贴板附件探测失败：{error}"),
        }
    }

    /// 待发区按钮动作：取消（Queued/Uploading）/ 重试（Failed）/ 移除（任意）。
    pub(crate) fn handle_attachment_action(&mut self, action: AttachmentAction) {
        let command = match action {
            AttachmentAction::Cancel(upload_id) => UiCommand::CancelAttachmentUpload { upload_id },
            AttachmentAction::Retry(upload_id) => UiCommand::RetryAttachmentUpload { upload_id },
            AttachmentAction::Remove(upload_id) => UiCommand::RemoveAttachmentUpload { upload_id },
        };
        if !self.enqueue(command) {
            self.set_notice("本地数据服务不可用：无法更新附件", self.frame_time);
        }
    }
}
