//! 聊天附件发送（Windows 宿主适配器）：core 共享 `UploadScheduler` + 锁外流式上传。
//!
//! - 调度/全局 2 并发/ChatSend 队列 20/保底/429 暂停全部由 `pod_core::runtime::UploadScheduler`
//!   决策（本模块不另造队列、不直接 spawn 无界请求）；
//! - 上传 task 在 worker 的网络 runtime 上运行，只持 `AttachmentUploadHandle`（不持 Core），
//!   进度/完成经 std mpsc 回 worker；worker 主循环 `poll_uploads` 非阻塞收结果 → 改快照 → 发事件；
//! - 每会话待发项在 `AttachmentUploadState.items`（view_id 区分）；上传队列是账号全局的；
//! - epoch：**每次 `Uploads::new` 用跨重启唯一的 run nonce 初始化**（unix ns + pid + 进程内
//!   seq）；dispose（登出/换服/认证失效）清空队列并在其上递增，旧 task 的晚到结果/进度丢弃；
//!   X-Upload-Id = `win-{epoch}-{upload_id}` 因而跨进程重启不复用（不会撞已 attached 的旧 key）；
//! - 失败分类/attempt 预算/429 全局暂停/5xx+transport 尾插入队/所有 permit 转移**只由 core**
//!   `attachment_upload_retry::apply_upload_failure` 决定（H3；attempt 1-based 累计，<3 自动，
//!   429 与 5xx/transport 共用预算；429 同 X-Upload-Id 原 FIFO 位，5xx 同 key 回 ChatSend 尾）；
//!   host 只按返回 `UploadRetryPlan` 更新 item（queued: attempt=next_attempt, bytes=0, error 保留；
//!   failed: retryable=plan.retryable）并 spawn 全部 returned permits；
//! - 上传成功只进入 Ready（不自动发送）；发送由 `SendWithAttachments` 携带快照完成。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{SystemTime, UNIX_EPOCH};

use pod_core::error::TransportKind;
use pod_core::net::UploadAttachmentResponse;
use pod_core::protocol::types::{AttachmentKind, MessageAttachment};
use pod_core::runtime::attachment_scheduler::{
    SchedulerError, UploadClass, UploadPermit, UploadScheduler,
};
use pod_core::runtime::{
    AttachmentUploadHandle, UploadFailureResult, UploadRetryPlan, apply_upload_failure,
};
use pod_core::sync::CancelToken;

use super::*;
use crate::attachment_send::{
    AttachmentUploadState, UploadItemState, UploadItemView, format_bytes,
};

/// 一次上传的结局（task → worker；不跨线程持有 Core）。
enum UploadOutcome {
    Success(UploadAttachmentResponse),
    Failure(CoreError),
}

/// 上传 task 回给 worker 的更新（std mpsc；worker 每 tick 非阻塞 drain）。
enum UploadUpdate {
    Progress {
        epoch: u64,
        upload_id: u64,
        bytes_sent: u64,
    },
    Done {
        epoch: u64,
        upload_id: u64,
        attempt: u32,
        generation: u64,
        outcome: UploadOutcome,
    },
}

struct UploadItem {
    upload_id: u64,
    view_id: ConversationId,
    protocol_id: String,
    source_path: PathBuf,
    display_name: String,
    total_bytes: u64,
    bytes_sent: u64,
    state: UploadItemState,
    attachment: Option<MessageAttachment>,
    expires_at_ms: Option<i64>,
    attempt: u32,
    error_code: Option<String>,
    error_message: Option<String>,
    retryable: bool,
    cancel: CancelToken,
    handle: AttachmentUploadHandle,
}

impl UploadItem {
    fn view(&self) -> UploadItemView {
        UploadItemView {
            upload_id: self.upload_id,
            view_id: self.view_id,
            protocol_id: self.protocol_id.clone(),
            display_name: self.display_name.clone(),
            total_bytes: self.total_bytes,
            bytes_sent: self.bytes_sent,
            state: self.state,
            attachment: self.attachment.clone(),
            expires_at_ms: self.expires_at_ms,
            attempt: self.attempt,
            error_code: self.error_code.clone(),
            error_message: self.error_message.clone(),
            retryable: self.retryable,
        }
    }
}

/// 上传管理器：所有可变状态只在 worker 线程；task 只通过 `tx/rx` 回传。
pub(super) struct Uploads {
    scheduler: UploadScheduler,
    items: HashMap<u64, UploadItem>,
    next_upload_id: u64,
    epoch: u64,
    tx: Sender<UploadUpdate>,
    rx: Receiver<UploadUpdate>,
    runtime: tokio::runtime::Handle,
}

impl Uploads {
    pub(super) fn new(runtime: tokio::runtime::Handle) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            scheduler: UploadScheduler::new(),
            items: HashMap::new(),
            next_upload_id: 1,
            // 不能用 0：第一次登录 dispose→1 会让每次重启都复用 win-1-1（server 已 attached
            // 的旧 key → 409）。用 unix ns + pid + 进程内序号作为 run nonce，重启唯一。
            epoch: run_epoch_nonce(),
            tx,
            rx,
            runtime,
        }
    }

    /// 测试用只读/可变 scheduler 访问（验证 H3 plan/queue-full/caps；生产不编译）。
    #[cfg(test)]
    pub(super) fn scheduler(&self) -> &UploadScheduler {
        &self.scheduler
    }

    #[cfg(test)]
    pub(super) fn scheduler_mut(&mut self) -> &mut UploadScheduler {
        &mut self.scheduler
    }

    /// 登出/换服/认证失效/退出：清空全部会话待发项与调度状态，取消令牌并递增 epoch。
    pub(super) fn dispose(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.scheduler.clear();
        for item in self.items.values() {
            item.cancel.cancel();
        }
        self.items.clear();
        while self.rx.try_recv().is_ok() {}
    }

    /// 当前活跃项（排除 Cancelled tombstone），按 upload_id 升序 = 选择顺序。
    fn views(&self) -> Vec<UploadItemView> {
        let mut items: Vec<UploadItemView> = self
            .items
            .values()
            .filter(|item| item.state != UploadItemState::Cancelled)
            .map(UploadItem::view)
            .collect();
        items.sort_by_key(|item| item.upload_id);
        items
    }

    /// 发送前重验（worker 权威快照）：全部指定 upload 项仍 Ready、未过期且属于此会话，
    /// 按 upload_id 升序返回 upload 200 的 MessageAttachment 快照。
    pub(super) fn sendable_attachments(
        &self,
        view_id: ConversationId,
        upload_ids: &[u64],
        now_ms: i64,
    ) -> Result<Vec<MessageAttachment>, String> {
        let mut ids: Vec<u64> = upload_ids.to_vec();
        ids.sort_unstable();
        let original_len = ids.len();
        ids.dedup();
        if ids.len() != original_len {
            return Err("附件引用重复，请重新选择".to_owned());
        }
        let mut attachments = Vec::with_capacity(ids.len());
        for upload_id in ids {
            let Some(item) = self.items.get(&upload_id) else {
                return Err("附件已不存在，请重新选择".to_owned());
            };
            if item.view_id != view_id {
                return Err("附件不属于当前会话，请重新选择".to_owned());
            }
            if item.state == UploadItemState::Expired
                || (item.state == UploadItemState::Ready
                    && item.expires_at_ms.is_some_and(|expiry| expiry <= now_ms))
            {
                return Err("附件已过期，请重新选择".to_owned());
            }
            match item.state {
                UploadItemState::Ready => {}
                UploadItemState::Failed => {
                    return Err("有附件上传失败，请重试或移除".to_owned());
                }
                UploadItemState::Queued | UploadItemState::Uploading => {
                    return Err("附件仍在上传，全部就绪后才能发送".to_owned());
                }
                UploadItemState::Expired | UploadItemState::Cancelled => {
                    return Err("附件已过期，请重新选择".to_owned());
                }
            }
            let Some(attachment) = item.attachment.clone() else {
                return Err("附件状态异常，请移除后重新选择".to_owned());
            };
            attachments.push(attachment);
        }
        if attachments.is_empty() {
            return Err("没有可发送的附件，请重新选择".to_owned());
        }
        Ok(attachments)
    }

    /// 本地准备成功后，从待发区移除已绑定到本地行的 upload 项（不 DELETE；发送失败也不回填）。
    pub(super) fn mark_sent(&mut self, upload_ids: &[u64]) {
        for upload_id in upload_ids {
            self.items.remove(upload_id);
        }
    }

    /// X-Upload-Id（`win-{epoch}-{upload_id}`，1–64 [A-Za-z0-9_-]）：epoch 是 run nonce +
    /// 本进程 dispose 次数 → 跨重启唯一，同 upload_id 的重试稳定不变。
    fn upload_key_for(&self, upload_id: u64) -> String {
        format!("win-{}-{upload_id}", self.epoch)
    }

    fn spawn_delete(&self, handle: AttachmentUploadHandle, file_id: String) {
        self.runtime.spawn(async move {
            // best-effort：404（已清）/409（已绑定）均不阻塞其它上传；usage 由后续响应校准。
            let _ = handle.delete_pending(&file_id).await;
        });
    }

    /// 把调度器刚发放的许可变成实际上传 task（只在拿到 permit 后启动网络）。
    ///
    /// 若许可对应的 item 已不在或不是 Queued，不能只丢弃许可：必须 `on_finished` 归还并
    /// 继续消费它返回的下一批 permit（否则 scheduler 已 dispatch、却无人 spawn task，
    /// in_flight 会永久 ghost 占位）。
    fn spawn_permits(&mut self, permits: Vec<UploadPermit>) {
        let mut pending: VecDeque<UploadPermit> = permits.into();
        while let Some(permit) = pending.pop_front() {
            let state = self.items.get(&permit.upload_id).map(|item| item.state);
            if state != Some(UploadItemState::Queued) {
                pending.extend(self.scheduler.on_finished(permit.upload_id, now_ms_u64()));
                continue;
            }
            let item = self
                .items
                .get_mut(&permit.upload_id)
                .expect("Queued item checked above");
            item.state = UploadItemState::Uploading;
            item.attempt = permit.attempt;
            item.bytes_sent = 0;
            item.error_code = None;
            item.error_message = None;
            item.retryable = false;
            let handle = item.handle.clone();
            let cancel = item.cancel.clone();
            let source_path = item.source_path.clone();
            let display_name = item.display_name.clone();
            let upload_id = item.upload_id;
            let epoch = self.epoch;
            let tx = self.tx.clone();
            let generation = handle.generation();
            // X-Upload-Id：含 run nonce 的 epoch + upload_id；同一次 logical upload 的
            // 429/5xx/transport 自动重试与手动重试复用（attempt 变化但 key 不变），
            // 进程重启后 epoch 不同 → key 不同（不复用旧已 attached key）。
            let upload_key = self.upload_key_for(upload_id);
            self.runtime.spawn(async move {
                let progress_tx = tx.clone();
                let on_progress = |sent: u64, _total: u64| {
                    let _ = progress_tx.send(UploadUpdate::Progress {
                        epoch,
                        upload_id,
                        bytes_sent: sent,
                    });
                };
                let outcome = match handle
                    .upload_file(
                        &display_name,
                        &source_path,
                        Some(upload_key.as_str()),
                        &on_progress,
                        &cancel,
                    )
                    .await
                {
                    Ok(response) => UploadOutcome::Success(response),
                    Err(error) => UploadOutcome::Failure(error),
                };
                let _ = tx.send(UploadUpdate::Done {
                    epoch,
                    upload_id,
                    attempt: permit.attempt,
                    generation,
                    outcome,
                });
            });
        }
    }
}

impl Worker {
    /// 发布待发区快照（整体替换；含 core 当前 limits/usage）。
    pub(super) fn publish_uploads_snapshot(&mut self) {
        let (limits, usage) = match self.core.as_ref() {
            Some(core) => (core.attachment_limits(), core.attachment_usage()),
            None => (Default::default(), Default::default()),
        };
        let state = AttachmentUploadState {
            items: self.uploads.views(),
            limits,
            usage,
        };
        self.emit(WorkerEvent::AttachmentUploads(state));
    }

    /// 登录后刷新 limits/usage（best-effort；失败保留默认/旧值，服务端 413 仍权威）。
    pub(super) fn refresh_attachment_meta(&mut self) {
        if let Some(core) = self.core.as_mut() {
            let _ = run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                core.refresh_attachment_limits(),
            );
        }
        if let Some(core) = self.core.as_mut() {
            let _ = run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                core.get_attachment_usage(),
            );
        }
        self.publish_uploads_snapshot();
    }

    /// 设置→文件与缓存→服务器附件：拉取 server 权威清理 preview。
    /// 不缓存/不做日期计算；成功时 core 已按响应 usage 回写，随后发 snapshot 校准 UI 用量。
    pub(super) fn handle_attachment_cleanup_preview(&mut self) {
        let outcome: Result<pod_core::net::AttachmentCleanupPreview, String> =
            if let Some(core) = self.core.as_mut() {
                match run_op(
                    &self.net,
                    &self.signal,
                    self.config.command_timeout,
                    self.config.cancel_poll,
                    false,
                    core.attachment_cleanup_preview(),
                ) {
                    Ok(Ok(preview)) => Ok(preview),
                    Ok(Err(error)) => Err(format!("获取清理预览失败：{error}")),
                    Err(interrupt) => Err(interrupt_text(interrupt, "获取附件清理预览")),
                }
            } else {
                Err("本地内核不可用：无法获取清理预览".to_owned())
            };
        self.emit(WorkerEvent::AttachmentCleanupPreview(outcome));
        self.publish_uploads_snapshot();
    }

    /// 提交服务器附件清理（scope 严格 token；core 本地校验，成功后响应 usage 回写缓存）。
    /// 失败不改任何本地状态；后续由弹窗内重试/取消处理。
    pub(super) fn handle_cleanup_attachments(&mut self, scope: String) {
        let outcome: Result<pod_core::net::AttachmentCleanupResult, String> =
            if let Some(core) = self.core.as_mut() {
                match run_op(
                    &self.net,
                    &self.signal,
                    self.config.command_timeout,
                    self.config.cancel_poll,
                    false,
                    core.cleanup_attachments(&scope),
                ) {
                    Ok(Ok(result)) => Ok(result),
                    Ok(Err(error)) => Err(format!("清理服务器附件失败：{error}")),
                    Err(interrupt) => Err(interrupt_text(interrupt, "清理服务器附件")),
                }
            } else {
                Err("本地内核不可用：无法清理服务器附件".to_owned())
            };
        self.emit(WorkerEvent::AttachmentCleanupResult(outcome));
        self.publish_uploads_snapshot();
    }

    /// 批量加入当前会话的待发区：先本地原子预检（10 条/单文件/quota），再入 core 调度器。
    pub(super) fn handle_start_attachment_uploads(
        &mut self,
        view_id: ConversationId,
        protocol_id: String,
        paths: Vec<PathBuf>,
    ) {
        if paths.is_empty() {
            return;
        }
        let mut specs: Vec<(PathBuf, String, u64)> = Vec::with_capacity(paths.len());
        for path in paths {
            let display_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| "附件".to_owned());
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    specs.push((path, display_name, metadata.len()));
                }
                Ok(_) => {
                    self.emit(WorkerEvent::Notice(format!(
                        "无法添加附件：{} 不是普通文件",
                        display_name
                    )));
                    return;
                }
                Err(error) => {
                    self.emit(WorkerEvent::Notice(format!(
                        "无法读取文件「{}」：{error}",
                        display_name
                    )));
                    return;
                }
            }
        }
        let Some(core) = self.core.as_ref() else {
            self.emit(WorkerEvent::Notice(
                "本地内核不可用：无法添加附件".to_owned(),
            ));
            return;
        };
        let snapshot = AttachmentUploadState {
            items: self.uploads.views(),
            limits: core.attachment_limits(),
            usage: core.attachment_usage(),
        };
        let sizes: Vec<u64> = specs.iter().map(|(_, _, size)| *size).collect();
        if let Err(message) = snapshot.validate_new_batch(view_id, &sizes) {
            self.emit(WorkerEvent::Notice(format!("无法添加附件：{message}")));
            return;
        }
        let handle = match self
            .core
            .as_ref()
            .map(|core| core.attachment_upload_handle())
        {
            Some(Ok(handle)) => handle,
            Some(Err(error)) => {
                self.emit(WorkerEvent::Notice(format!("无法开始上传（{error}）")));
                return;
            }
            None => {
                self.emit(WorkerEvent::Notice(
                    "本地内核不可用：无法添加附件".to_owned(),
                ));
                return;
            }
        };
        let start_id = self.uploads.next_upload_id;
        let jobs: Vec<(u64, UploadClass)> = (0..specs.len())
            .map(|index| (start_id + index as u64, UploadClass::ChatSend))
            .collect();
        let now = now_ms_u64();
        let permits = match self.uploads.scheduler.enqueue_batch(&jobs, now) {
            Ok(permits) => permits,
            Err(error) => {
                self.emit(WorkerEvent::Notice(format!(
                    "无法添加附件：{}",
                    scheduler_error_text(&error)
                )));
                return;
            }
        };
        self.uploads.next_upload_id = start_id + specs.len() as u64;
        for (index, (source_path, display_name, total_bytes)) in specs.into_iter().enumerate() {
            let upload_id = start_id + index as u64;
            self.uploads.items.insert(
                upload_id,
                UploadItem {
                    upload_id,
                    view_id,
                    protocol_id: protocol_id.clone(),
                    source_path,
                    display_name,
                    total_bytes,
                    bytes_sent: 0,
                    state: UploadItemState::Queued,
                    attachment: None,
                    expires_at_ms: None,
                    attempt: 1,
                    error_code: None,
                    error_message: None,
                    retryable: false,
                    cancel: CancelToken::new(),
                    handle: handle.clone(),
                },
            );
        }
        self.uploads.spawn_permits(permits);
        self.publish_uploads_snapshot();
    }

    /// 取消（Queued 零网络 / Uploading 取消令牌 / Ready 等同移除+DELETE）。
    pub(super) fn handle_cancel_attachment_upload(&mut self, upload_id: u64) {
        if self.uploads.items.contains_key(&upload_id) {
            self.remove_or_cancel_upload(upload_id);
            self.publish_uploads_snapshot();
        }
    }

    /// 移除：Queued/Uploading→取消；Ready→best-effort DELETE；Failed/Expired→本地移除。
    pub(super) fn handle_remove_attachment_upload(&mut self, upload_id: u64) {
        if self.uploads.items.contains_key(&upload_id) {
            self.remove_or_cancel_upload(upload_id);
            self.publish_uploads_snapshot();
        }
    }

    fn remove_or_cancel_upload(&mut self, upload_id: u64) {
        let Some(state) = self.uploads.items.get(&upload_id).map(|item| item.state) else {
            return;
        };
        match state {
            UploadItemState::Queued => {
                self.uploads.scheduler.cancel_queued(upload_id);
                self.uploads.items.remove(&upload_id);
            }
            UploadItemState::Uploading => {
                if let Some(item) = self.uploads.items.get_mut(&upload_id) {
                    item.cancel.cancel();
                    // tombstone 保留到 task 真正退出归还 permit；快照过滤 Cancelled。
                    item.state = UploadItemState::Cancelled;
                }
            }
            UploadItemState::Ready | UploadItemState::Failed | UploadItemState::Expired => {
                if let Some(item) = self.uploads.items.remove(&upload_id)
                    && let Some(attachment) = item.attachment
                {
                    self.uploads.spawn_delete(item.handle, attachment.id);
                }
            }
            UploadItemState::Cancelled => {
                self.uploads.items.remove(&upload_id);
            }
        }
    }

    /// 手动重试 Failed 项：重新校验文件/limits、同 upload_id 与同 X-Upload-Id 排到 ChatSend FIFO 尾。
    pub(super) fn handle_retry_attachment_upload(&mut self, upload_id: u64) {
        let Some(item) = self.uploads.items.get(&upload_id) else {
            return;
        };
        if item.state != UploadItemState::Failed {
            return;
        }
        if !item.retryable {
            self.emit(WorkerEvent::Notice(
                "该附件不可重试，请移除后重新选择".to_owned(),
            ));
            return;
        }
        let metadata = match std::fs::metadata(&item.source_path) {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => {
                self.emit(WorkerEvent::Notice(format!(
                    "无法读取文件「{}」，请重新选择",
                    item.display_name
                )));
                return;
            }
        };
        let limits = self
            .core
            .as_ref()
            .map_or_else(Default::default, Core::attachment_limits);
        if metadata.len() > limits.file_max_bytes {
            self.emit(WorkerEvent::Notice(format!(
                "无法重试：文件超过单文件上限（{}）",
                format_bytes(limits.file_max_bytes)
            )));
            return;
        }
        let attempt = item.attempt.saturating_add(1);
        let now = now_ms_u64();
        let permits = match self.uploads.scheduler.enqueue_retry_tail(
            upload_id,
            UploadClass::ChatSend,
            attempt,
            now,
        ) {
            Ok(permits) => permits,
            Err(error) => {
                self.emit(WorkerEvent::Notice(format!(
                    "无法重试：{}",
                    scheduler_error_text(&error)
                )));
                return;
            }
        };
        if let Some(item) = self.uploads.items.get_mut(&upload_id) {
            item.state = UploadItemState::Queued;
            item.attempt = attempt;
            item.bytes_sent = 0;
            item.error_code = None;
            item.error_message = None;
            item.retryable = false;
        }
        self.uploads.spawn_permits(permits);
        self.publish_uploads_snapshot();
    }

    /// worker 主循环每 tick 调用：非阻塞收进度/完成，处理 429/过期/暂停恢复并发布快照。
    #[allow(
        clippy::while_let_loop,
        reason = "需同时处理流结束/空；loop+match 更直观"
    )]
    pub(super) fn poll_uploads(&mut self) {
        let now = now_ms_u64();
        let mut changed = false;
        let mut permits: Vec<UploadPermit> = Vec::new();
        let mut auth_error: Option<(u64, CoreError)> = None;
        let mut dispose_after = false;
        loop {
            let update = match self.uploads.rx.try_recv() {
                Ok(update) => update,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            };
            match update {
                UploadUpdate::Progress {
                    epoch,
                    upload_id,
                    bytes_sent,
                } => {
                    if epoch != self.uploads.epoch {
                        continue;
                    }
                    if let Some(item) = self.uploads.items.get_mut(&upload_id)
                        && item.state == UploadItemState::Uploading
                    {
                        let bytes_sent = bytes_sent.min(item.total_bytes);
                        if bytes_sent > item.bytes_sent {
                            item.bytes_sent = bytes_sent;
                            changed = true;
                        }
                    }
                }
                UploadUpdate::Done {
                    epoch,
                    upload_id,
                    attempt,
                    generation,
                    outcome,
                } => {
                    if epoch != self.uploads.epoch {
                        continue;
                    }
                    let Some(mut item) = self.uploads.items.remove(&upload_id) else {
                        // 不能静默丢许可：丢失 item 的 Done 仍需释放 in-flight 并驱动后续排队项。
                        permits.extend(self.uploads.scheduler.on_finished(upload_id, now));
                        changed = true;
                        continue;
                    };
                    // 用户已取消：仍要等 task 真正退出再归还 permit；若响应已成功到达，
                    // 拿到的 fileId 做 best-effort DELETE（不置 Ready、不再显示）。
                    if item.state == UploadItemState::Cancelled {
                        permits.extend(self.uploads.scheduler.on_finished(upload_id, now));
                        if let UploadOutcome::Success(response) = outcome {
                            self.uploads
                                .spawn_delete(item.handle.clone(), response.file.id);
                        }
                        changed = true;
                        continue;
                    }
                    if item.state != UploadItemState::Uploading || item.attempt != attempt {
                        permits.extend(self.uploads.scheduler.on_finished(upload_id, now));
                        changed = true;
                        continue;
                    }
                    let generation_current = self
                        .core
                        .as_ref()
                        .is_some_and(|core| core.attachment_generation_is_current(generation));
                    if !generation_current {
                        permits.extend(self.uploads.scheduler.on_finished(upload_id, now));
                        changed = true;
                        continue;
                    }
                    match outcome {
                        UploadOutcome::Success(response) => {
                            if let Some(core) = self.core.as_mut() {
                                core.note_attachment_usage(response.usage.clone());
                            }
                            let expires_at_ms = local_expiry_ms(
                                response.file.created_at,
                                response.file.expires_at,
                                i64::try_from(now).unwrap_or(i64::MAX),
                            );
                            item.state = UploadItemState::Ready;
                            item.bytes_sent = item.total_bytes;
                            if !response.file.name.is_empty() {
                                item.display_name = response.file.name.clone();
                            }
                            item.attachment = Some(MessageAttachment {
                                kind: AttachmentKind::Chat,
                                id: response.file.id.clone(),
                                name: response.file.name.clone(),
                                size: response.file.size,
                                mime: response.file.mime.clone(),
                                duration_ms: None,
                            });
                            item.expires_at_ms = expires_at_ms;
                            item.error_code = None;
                            item.error_message = None;
                            item.retryable = false;
                            permits.extend(self.uploads.scheduler.on_finished(upload_id, now));
                            self.uploads.items.insert(upload_id, item);
                            changed = true;
                        }
                        UploadOutcome::Failure(error) => {
                            // H3：失败分类、attempt 预算、429 pause、5xx/transport 尾插全部由 core
                            // attachment_upload_retry 的 shared helper 决策；host 只 apply plan。
                            let failure = apply_upload_failure(
                                &mut self.uploads.scheduler,
                                UploadClass::ChatSend,
                                upload_id,
                                attempt,
                                &error,
                                now,
                            );
                            let UploadFailureResult {
                                plan,
                                permits: failure_permits,
                                pause_until_ms,
                            } = failure;
                            // 429 的全局 pause 已由 apply_upload_failure 写入 scheduler；这里反射的
                            // pause_until_ms 供诊断，poll_uploads 尾部每 tick 的 dispatch(now) 会按
                            // scheduler 内部 pause 自动门控/恢复，无需 host 另算 delay/timer。
                            let _ = pause_until_ms;
                            permits.extend(failure_permits);
                            let view = upload_error_view(&error);
                            match plan {
                                UploadRetryPlan::RetryRateLimited { next_attempt, .. } => {
                                    item.state = UploadItemState::Queued;
                                    item.attempt = next_attempt;
                                    item.bytes_sent = 0;
                                    item.error_code = Some(view.0);
                                    item.error_message = Some(view.1);
                                    item.retryable = true;
                                    self.uploads.items.insert(upload_id, item);
                                    changed = true;
                                }
                                UploadRetryPlan::RetryTransientTail { next_attempt } => {
                                    item.state = UploadItemState::Queued;
                                    item.attempt = next_attempt;
                                    item.bytes_sent = 0;
                                    item.error_code = Some(view.0);
                                    item.error_message = Some(view.1);
                                    item.retryable = true;
                                    self.uploads.items.insert(upload_id, item);
                                    changed = true;
                                }
                                UploadRetryPlan::StopAndPauseRateLimited { .. } => {
                                    item.state = UploadItemState::Failed;
                                    item.attempt = attempt;
                                    item.error_code = Some(view.0);
                                    item.error_message = Some(view.1);
                                    item.retryable = true;
                                    self.uploads.items.insert(upload_id, item);
                                    changed = true;
                                }
                                UploadRetryPlan::Failed { retryable } => {
                                    item.state = UploadItemState::Failed;
                                    item.attempt = attempt;
                                    item.error_code = Some(view.0);
                                    item.error_message = Some(view.1);
                                    item.retryable = retryable;
                                    self.uploads.items.insert(upload_id, item);
                                    changed = true;
                                }
                                UploadRetryPlan::AuthRequired => {
                                    // Auth/Cancel 保持现有 Windows 语义：AuthRequired 走 dispose；
                                    // dispose 会 clear scheduler，因此无需/不可 spawn 这里的 permits。
                                    auth_error = Some((generation, error));
                                    dispose_after = true;
                                    changed = true;
                                    break;
                                }
                                UploadRetryPlan::Cancelled => {
                                    changed = true;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }
        // Ready 到期 → Expired（发送门随之关闭；不自动重传）。
        for item in self.uploads.items.values_mut() {
            if item.state == UploadItemState::Ready
                && item
                    .expires_at_ms
                    .is_some_and(|expiry| expiry <= i64::try_from(now).unwrap_or(i64::MAX))
            {
                item.state = UploadItemState::Expired;
                changed = true;
            }
        }
        if dispose_after {
            if let Some((generation, error)) = auth_error
                && let Some(core) = self.core.as_mut()
            {
                core.finish_attachment_download_error(generation, "net.attachment.upload", &error);
            }
            self.uploads.dispose();
        } else {
            // 429 暂停到期：dispatch 本身检查 pauseUntil；每 tick 调一次即可恢复。
            permits.extend(self.uploads.scheduler.dispatch(now));
            if !permits.is_empty() {
                changed = true;
            }
            // H3：自动重试的中间态是 queued(attempt=next, error 保留)，不是 failed。
            // 若同一 poll 立刻把 queued permit spawn 成 uploading，先把 queued 快照发布出去；
            // 随后 spawn_permits 改 Uploading，尾部再发最终快照（保证 UI 可观察中间 queued）。
            if changed && !permits.is_empty() {
                self.publish_uploads_snapshot();
            }
            self.uploads.spawn_permits(permits);
        }
        if changed {
            self.publish_uploads_snapshot();
        }
    }
}

/// 进程级 run nonce：unix 纳秒（≈20 位）+ PID + 本进程 Uploads 构造序号（防同 ns 碰撞）。
/// 仅用于 epoch/X-Upload-Id 的跨重启唯一性，不是安全随机数；同进程多个测试 Worker 也不等。
fn run_epoch_nonce() -> u64 {
    static NEXT_RUN: AtomicU64 = AtomicU64::new(0);
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
        });
    let seq = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    since_epoch ^ u64::from(std::process::id()).rotate_left(32) ^ seq
}

fn now_ms_u64() -> u64 {
    u64::try_from(crate::app::wall_now_ms()).unwrap_or(0)
}

fn scheduler_error_text(error: &SchedulerError) -> String {
    match error {
        SchedulerError::QueueFull { .. } => "上传队列已满，请稍后再试".to_owned(),
        SchedulerError::DuplicateUploadId { .. } => "上传项重复，请重试".to_owned(),
    }
}

/// 用响应 createdAt/expiresAt 的相对 TTL 换算本地到期（避免客户端时钟偏差）。
fn local_expiry_ms(created_at: i64, expires_at: Option<i64>, now_ms: i64) -> Option<i64> {
    let expires_at = expires_at?;
    let ttl = expires_at.saturating_sub(created_at).max(0);
    Some(now_ms.saturating_add(ttl))
}

/// 失败机读 code/可读文案（UI 待发区显示；不丢服务端 code）。
fn upload_error_view(error: &CoreError) -> (String, String) {
    let code = match error {
        CoreError::Protocol { code, .. } => code.clone(),
        CoreError::AuthRequired { .. } => "unauthorized".to_owned(),
        CoreError::Cancelled => "cancelled".to_owned(),
        CoreError::Transport { kind, .. } => match kind {
            TransportKind::Timeout => "timeout".to_owned(),
            TransportKind::Connect => "unavailable".to_owned(),
            TransportKind::Cancelled => "cancelled".to_owned(),
            _ => "transport".to_owned(),
        },
        CoreError::NotReady { .. } => "not_ready".to_owned(),
        _ => "upload_failed".to_owned(),
    };
    (code, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// task-54：run nonce 初始化 epoch，跨 Uploads 实例（模拟进程重启）的同一 upload_id
    /// X-Upload-Id 必须不同；同一实例内同一 upload_id 的 429/5xx/manual retry 必须稳定同 key；
    /// dispose（同进程重新登录）后 epoch 递增，旧 key 不再复用。
    #[test]
    fn upload_key_is_unique_across_uploads_instances_and_stable_for_retries() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let handle = runtime.handle().clone();
        let a = Uploads::new(handle.clone());
        let b = Uploads::new(handle.clone());
        let key_a = a.upload_key_for(1);
        let key_b = b.upload_key_for(1);
        assert_ne!(a.epoch, b.epoch, "每个 Uploads 实例 run nonce 必须不同");
        assert_ne!(
            key_a, key_b,
            "重启后同 upload_id=1 不得复用旧 X-Upload-Id（win-1-1）"
        );
        assert_eq!(
            key_a,
            a.upload_key_for(1),
            "同 upload_id 重试 key 稳定（attempt 不入 key）"
        );
        assert_ne!(key_a, a.upload_key_for(2), "不同 upload_id 的 key 不同");
        for key in [&key_a, &key_b] {
            assert!(key.starts_with("win-"));
            assert!(key.len() <= 64);
            assert!(
                key.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
            );
        }
        let mut a = a;
        let before_dispose = a.epoch;
        a.dispose();
        assert_eq!(
            a.epoch,
            before_dispose.wrapping_add(1),
            "同进程重新登录 dispose 仍递增"
        );
        assert_ne!(key_a, a.upload_key_for(1), "dispose 后旧 key 不得复用");
        let c = Uploads::new(handle);
        assert_ne!(key_a, c.upload_key_for(1));
        assert_ne!(key_b, c.upload_key_for(1));
    }
}
