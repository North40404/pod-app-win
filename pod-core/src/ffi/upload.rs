//! FFI 14 附件上传运行时（attachment-send-contract §5.4）：共享调度器 + 锁外流式上传。
//!
//! - 调度/保底/队 cap/取消/permit 生命周期在 crate::runtime::attachment_scheduler（纯状态机）；
//! - H3：429 + 可重试 5xx/transport 的自动重试分类/attempt 预算/延迟与 scheduler 转移统一在
//!   crate::runtime::attachment_upload_retry；本模块只按 plan 更新 item 并 spawn permits；
//! - 本模块只做执行适配：启动任务、进度节流事件、文件/网络（不持 Core Mutex）、结果归位；
//! - 上传事件进入 FfiCore 独立队列（FfiEvent::AttachmentUploadUpdated），由 poll_events 合并；
//! - epoch dispose（登出/换服/wipe/auth 失败）后旧任务结果全部丢弃；不清旧账号以外的状态。

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::db;
use crate::error::{CoreError, TransportKind};
use crate::ffi::dto::{
    FfiAttachmentInfo, FfiAttachmentUploadError, FfiAttachmentUploadRequest,
    FfiAttachmentUploadView, FfiEvent,
};
use crate::ffi::error::FfiError;
use crate::net::AttachmentUsage;
use crate::runtime::attachment_scheduler::{
    SchedulerError, UploadClass, UploadPermit, UploadScheduler,
};
use crate::runtime::attachment_upload_retry::{
    UploadRetryPlan, apply_upload_failure, upload_retry_after_ms,
};
use crate::runtime::{AttachmentUploadHandle, Core};

use crate::sync::CancelToken;

/// 进程内 run nonce 序号（同一进程创建多个 UploadManager 也保证不同）。
static RUN_NONCE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// 每次 UploadManager 创建（通常 = 每次进程/FFI 启动）生成新的 run nonce。
/// 合并 unix 纳秒、pid、进程内单调序号及 std 随机种子，避免重启后从 0 重放 key；
/// 仅返回非零 u64。
fn new_run_nonce() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0_u128, |delta| delta.as_nanos());
    let sequence = RUN_NONCE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(nanos);
    hasher.write_u32(std::process::id());
    hasher.write_u64(sequence);
    let mixed = hasher.finish();
    if mixed == 0 { 1 } else { mixed }
}

/// X-Upload-Id = upload-{run_nonce}-{upload_id}：只含 [A-Za-z0-9_-] 且 <= 64 字节。
/// 同 manager 的同一 logical upload（429/5xx/transport 自动重试与手动 retry）key 不变；
/// upload_id 进程内唯一；run_nonce 每次启动不同 → 重启后即使同文件同 upload_id 也不撞旧 key。
fn upload_key(run_nonce: u64, upload_id: u64) -> String {
    format!("upload-{run_nonce}-{upload_id}")
}

pub(crate) struct UploadManager {
    core: Arc<Mutex<Core>>,
    runtime: tokio::runtime::Handle,
    state: Mutex<UploadState>,
}

struct UploadState {
    epoch: u64,
    /// 本 manager（一次进程生命周期）的随机 run 标识；只进入 upload key，不参与代次校验。
    run_nonce: u64,
    next_upload_id: u64,
    scheduler: UploadScheduler,
    items: HashMap<u64, UploadItem>,
    events: VecDeque<FfiEvent>,
}

struct UploadItem {
    upload_id: u64,
    conversation_id: String,
    source_path: PathBuf,
    display_name: String,
    total_bytes: u64,
    bytes_sent: u64,
    state: &'static str,
    attachment: Option<FfiAttachmentInfo>,
    expires_at_ms: Option<i64>,
    error: Option<FfiAttachmentUploadError>,
    attempt: u32,
    cancel: CancelToken,
    handle: Option<AttachmentUploadHandle>,
}

impl UploadItem {
    fn view(&self) -> FfiAttachmentUploadView {
        FfiAttachmentUploadView {
            upload_id: self.upload_id,
            conversation_id: self.conversation_id.clone(),
            state: self.state.to_owned(),
            bytes_sent: self.bytes_sent,
            total_bytes: self.total_bytes,
            attachment: self.attachment.clone(),
            expires_at_ms: self.expires_at_ms,
            error: self.error.clone(),
            attempt: self.attempt,
        }
    }

    fn is_active_for_draft(&self) -> bool {
        // expired/cancelled 不再占 per-conv ≤10 draft 名额（TTL 过期后允许重新添加）。
        matches!(self.state, "queued" | "uploading" | "ready" | "failed")
    }
}

impl UploadManager {
    pub(crate) fn new(core: Arc<Mutex<Core>>, runtime: tokio::runtime::Handle) -> Self {
        Self {
            core,
            runtime,
            state: Mutex::new(UploadState {
                epoch: 0,
                run_nonce: new_run_nonce(),
                next_upload_id: 1,
                scheduler: UploadScheduler::new(),
                items: HashMap::new(),
                events: VecDeque::new(),
            }),
        }
    }

    fn lock_core(&self) -> MutexGuard<'_, Core> {
        self.core
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_state(&self) -> MutexGuard<'_, UploadState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 登出/换服/wipe/AuthRequired：旧 epoch 任务结果全部丢弃，取消令牌触发中止。
    pub(crate) fn dispose(&self) {
        let mut state = self.lock_state();
        state.epoch = state.epoch.wrapping_add(1);
        state.scheduler.clear();
        for item in state.items.values() {
            item.cancel.cancel();
        }
        state.items.clear();
        state.events.clear();
    }

    /// poll_events 的附件事件出口（最多 max 条；FfiCore poll 在 core 事件之后追加）。
    /// 将 Ready 超 TTL 的项置 Expired（Q11：禁发并提示重选；不自动重传）。
    /// 本地已消费为消息附件：释放这些 upload 的 per-conv ≤10 草稿名额（不 DELETE、不联网）。
    ///
    /// 与 cancel 不同：server pending 文件保留，失败消息仍可用本地 row refs 重试；本方法只把
    /// 管理器里的 draft 项移除（ready/failed/expired/cancelled）。queued/uploading 项必须走
    /// cancel_attachment_upload（先中止），这里忽略。未知/重复 id 幂等忽略。
    pub(crate) fn release_drafts(&self, conversation_id: &str, upload_ids: &[u64]) {
        if upload_ids.is_empty() {
            return;
        }
        let mut state = self.lock_state();
        let removable: Vec<u64> = state
            .items
            .iter()
            .filter_map(|(upload_id, item)| {
                (upload_ids.contains(upload_id)
                    && item.conversation_id == conversation_id
                    && matches!(item.state, "ready" | "failed" | "expired" | "cancelled"))
                .then_some(*upload_id)
            })
            .collect();
        for upload_id in removable {
            state.items.remove(&upload_id);
        }
    }

    pub(crate) fn expire_due(&self) {
        let now = db::now_ms();
        let mut state = self.lock_state();
        let mut events = Vec::new();
        for item in state.items.values_mut() {
            if item.state == "ready"
                && item
                    .expires_at_ms
                    .is_some_and(|expires_at| expires_at <= now)
            {
                item.state = "expired";
                events.push(FfiEvent::AttachmentUploadUpdated {
                    upload: item.view(),
                });
            }
        }
        state.events.extend(events);
    }

    pub(crate) fn poll_events(&self, max: usize) -> Vec<FfiEvent> {
        if max == 0 {
            return Vec::new();
        }
        let mut state = self.lock_state();
        let count = max.min(state.events.len());
        state.events.drain(..count).collect()
    }

    /// 原子批量预检 + 入队。返回 queued 初始视图（即便有 permit 也先返回 queued；
    /// 任务会异步推 uploading 事件）。队列满 → FfiError::Backpressure。
    pub(crate) fn start_batch(
        self: &Arc<Self>,
        requests: Vec<FfiAttachmentUploadRequest>,
    ) -> Result<Vec<FfiAttachmentUploadView>, FfiError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        // TTL 先到则先置 expired（不再计入 ≤10），不要求 host 必须先 poll_events。
        self.expire_due();
        let (handle, limits, usage) = {
            let core = self.lock_core();
            (
                core.attachment_upload_handle().map_err(FfiError::from)?,
                core.attachment_limits(),
                core.attachment_usage(),
            )
        };

        let mut prepared: Vec<(String, PathBuf, String, u64)> = Vec::with_capacity(requests.len());
        let mut requested_bytes = 0_u64;
        for request in requests {
            if request.conversation_id.trim().is_empty() {
                return Err(protocol_error(
                    400,
                    "invalid_request",
                    "conversationId 不能为空",
                ));
            }
            let path = PathBuf::from(&request.source_path);
            let metadata = std::fs::metadata(&path).map_err(|error| {
                protocol_error(
                    400,
                    "invalid_request",
                    format!("无法读取上传源文件（{}）：{error}", request.source_path),
                )
            })?;
            if !metadata.is_file() {
                return Err(protocol_error(
                    400,
                    "invalid_request",
                    "上传路径不是普通文件",
                ));
            }
            let total_bytes = metadata.len();
            if total_bytes > limits.file_max_bytes {
                return Err(protocol_error(
                    413,
                    "too_large",
                    format!(
                        "文件超过单文件上限 {} 字节（实际 {}）",
                        limits.file_max_bytes, total_bytes
                    ),
                ));
            }
            if let Some(declared) = request.declared_size
                && declared != total_bytes
            {
                return Err(protocol_error(
                    400,
                    "invalid_request",
                    "declaredSize 与实际文件大小不一致",
                ));
            }
            let display_name = if request.display_name.trim().is_empty() {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                request.display_name
            };
            if display_name.is_empty() {
                return Err(protocol_error(
                    400,
                    "invalid_request",
                    "displayName 不能为空",
                ));
            }
            requested_bytes = requested_bytes.saturating_add(total_bytes);
            prepared.push((request.conversation_id, path, display_name, total_bytes));
        }
        if usage.quota_bytes > 0
            && usage
                .used_bytes
                .saturating_add(i64::try_from(requested_bytes).unwrap_or(i64::MAX))
                > usage.quota_bytes
        {
            return Err(protocol_error(
                413,
                "quota_exceeded",
                "附件空间不足（基于最近一次 usage；以服务端 413 为准）",
            ));
        }

        let now = now_ms_u64();
        let mut state = self.lock_state();
        let epoch = state.epoch;
        // 每会话待发区 ≤ max_attachments_per_message（failed/ready/queued/uploading 都算）。
        let mut per_conversation: HashMap<String, usize> = HashMap::new();
        for (conversation_id, _, _, _) in &prepared {
            *per_conversation.entry(conversation_id.clone()).or_insert(0) += 1;
        }
        for (conversation_id, requested) in &per_conversation {
            let active = state
                .items
                .values()
                .filter(|item| {
                    item.conversation_id == *conversation_id && item.is_active_for_draft()
                })
                .count();
            if active + requested > limits.max_attachments_per_message as usize {
                return Err(protocol_error(
                    400,
                    "invalid_attachments",
                    format!(
                        "单条消息附件最多 {} 个（当前待发 {} + 本次 {}）",
                        limits.max_attachments_per_message, active, requested
                    ),
                ));
            }
        }
        let start_id = state.next_upload_id;
        let mut jobs = Vec::with_capacity(prepared.len());
        let mut ids = Vec::with_capacity(prepared.len());
        for (index, _) in prepared.iter().enumerate() {
            let id = start_id + index as u64;
            ids.push(id);
            jobs.push((id, UploadClass::ChatSend));
        }
        let permits = match state.scheduler.enqueue_batch(&jobs, now) {
            Ok(permits) => permits,
            Err(error) => return Err(scheduler_error_to_ffi(error)),
        };
        state.next_upload_id = start_id + prepared.len() as u64;
        for (index, (conversation_id, source_path, display_name, total_bytes)) in
            prepared.into_iter().enumerate()
        {
            let upload_id = ids[index];
            state.items.insert(
                upload_id,
                UploadItem {
                    upload_id,
                    conversation_id,
                    source_path,
                    display_name,
                    total_bytes,
                    bytes_sent: 0,
                    state: "queued",
                    attachment: None,
                    expires_at_ms: None,
                    error: None,
                    attempt: 1,
                    cancel: CancelToken::new(),
                    handle: Some(handle.clone()),
                },
            );
        }
        let mut views = Vec::with_capacity(ids.len());
        for upload_id in &ids {
            if let Some(item) = state.items.get(upload_id) {
                let view = item.view();
                state.events.push_back(FfiEvent::AttachmentUploadUpdated {
                    upload: view.clone(),
                });
                views.push(view);
            }
        }
        let pause_until = state.scheduler.pause_until_ms();
        drop(state);
        if let Some(until) = pause_until.filter(|until| *until > now) {
            self.spawn_pause_wake(epoch, until);
        }
        self.spawn_permits(epoch, permits);
        Ok(views)
    }

    /// 取消上传（幂等）：queued 零网络移除；uploading token 取消等 task 退出归还 permit；
    /// ready 进入 cancelled + best-effort DELETE；终态事件 AttachmentUploadUpdated(cancelled)。
    pub(crate) fn cancel_upload(self: &Arc<Self>, upload_id: u64) -> Result<(), FfiError> {
        let mut deletion: Option<(AttachmentUploadHandle, String)> = None;
        {
            let mut state = self.lock_state();
            let Some(kind) = state.items.get(&upload_id).map(|item| item.state) else {
                return Ok(());
            };
            match kind {
                "cancelled" | "expired" => return Ok(()),
                "queued" => {
                    state.scheduler.cancel_queued(upload_id);
                }
                "uploading" | "ready" | "failed" => {}
                _ => return Ok(()),
            }
            let view = {
                let item = state
                    .items
                    .get_mut(&upload_id)
                    .expect("upload state checked");
                match kind {
                    "queued" => {
                        item.state = "cancelled";
                        item.error = None;
                    }
                    "uploading" => {
                        item.cancel.cancel();
                        item.state = "cancelled";
                        item.error = None;
                    }
                    "ready" | "failed" => {
                        item.state = "cancelled";
                        if let (Some(handle), Some(attachment)) =
                            (item.handle.clone(), item.attachment.clone())
                        {
                            deletion = Some((handle, attachment.file_id));
                        }
                        item.attachment = None;
                    }
                    _ => {}
                }
                item.view()
            };
            state
                .events
                .push_back(FfiEvent::AttachmentUploadUpdated { upload: view });
        }
        if let Some((handle, file_id)) = deletion {
            self.spawn_delete(handle, file_id);
        }
        Ok(())
    }

    /// Failed → Queued（尾部，attempt+1），重新校验大小/上限；返回 queued 快照。
    pub(crate) fn retry_upload(
        self: &Arc<Self>,
        upload_id: u64,
    ) -> Result<FfiAttachmentUploadView, FfiError> {
        let (handle, limits) = {
            let core = self.lock_core();
            (
                core.attachment_upload_handle().map_err(FfiError::from)?,
                core.attachment_limits(),
            )
        };
        let now = now_ms_u64();
        let mut state = self.lock_state();
        let epoch = state.epoch;
        let (view, attempt) = {
            let Some(item) = state.items.get_mut(&upload_id) else {
                return Err(not_found_error());
            };
            if item.state != "failed" {
                return Err(protocol_error(
                    409,
                    "invalid_state",
                    format!("只有 failed 可重试（当前 {}）", item.state),
                ));
            }
            let metadata = std::fs::metadata(&item.source_path).map_err(|error| {
                protocol_error(
                    400,
                    "invalid_request",
                    format!("无法读取上传源文件：{error}"),
                )
            })?;
            if metadata.len() > limits.file_max_bytes {
                return Err(protocol_error(413, "too_large", "文件超过单文件上限"));
            }
            let total_bytes = metadata.len();
            let attempt = item.attempt.saturating_add(1);
            item.total_bytes = total_bytes;
            item.bytes_sent = 0;
            item.state = "queued";
            item.attachment = None;
            item.expires_at_ms = None;
            item.error = None;
            item.attempt = attempt;
            item.cancel = CancelToken::new();
            item.handle = Some(handle);
            (item.view(), attempt)
        };
        state.events.push_back(FfiEvent::AttachmentUploadUpdated {
            upload: view.clone(),
        });
        let permits =
            match state
                .scheduler
                .enqueue_retry_tail(upload_id, UploadClass::ChatSend, attempt, now)
            {
                Ok(permits) => permits,
                Err(error) => {
                    if let Some(item) = state.items.get_mut(&upload_id) {
                        item.state = "failed";
                        item.error = Some(FfiAttachmentUploadError {
                            code: "queue_full".to_owned(),
                            message: error.to_string(),
                            retryable: true,
                            retry_after_ms: None,
                        });
                    }
                    return Err(scheduler_error_to_ffi(error));
                }
            };
        let pause_until = state.scheduler.pause_until_ms();
        drop(state);
        if let Some(until) = pause_until.filter(|until| *until > now) {
            self.spawn_pause_wake(epoch, until);
        }
        self.spawn_permits(epoch, permits);
        Ok(view)
    }

    /// 发送成功（attachments 已绑定）后把对应 Ready 待发项移出管理列表：不再计入待发区
    /// 数量/上限，旧过期值不再影响 UI（host 已清自己的待发区）。
    pub(crate) fn mark_bound(&self, conversation_id: &str, file_ids: &[String]) {
        let mut state = self.lock_state();
        state.items.retain(|_, item| {
            !(item.conversation_id == conversation_id
                && item.state == "ready"
                && item
                    .attachment
                    .as_ref()
                    .is_some_and(|attachment| file_ids.contains(&attachment.file_id)))
        });
    }

    fn spawn_pause_wake(self: &Arc<Self>, epoch: u64, until_ms: u64) {
        let manager = Arc::clone(self);
        self.runtime.spawn(async move {
            let now = now_ms_u64();
            if until_ms > now {
                tokio::time::sleep(Duration::from_millis(until_ms - now)).await;
            }
            let permits = {
                let mut state = manager.lock_state();
                if state.epoch != epoch {
                    return;
                }
                state.scheduler.dispatch(now_ms_u64())
            };
            manager.spawn_permits(epoch, permits);
        });
    }

    fn spawn_permits(self: &Arc<Self>, epoch: u64, permits: Vec<UploadPermit>) {
        for permit in permits {
            self.spawn_permit(epoch, permit);
        }
    }

    fn spawn_permit(self: &Arc<Self>, epoch: u64, permit: UploadPermit) {
        let job = {
            let mut state = self.lock_state();
            if state.epoch != epoch {
                return;
            }
            let Some(item_state) = state.items.get(&permit.upload_id).map(|item| item.state) else {
                let follow = state.scheduler.on_finished(permit.upload_id, now_ms_u64());
                drop(state);
                self.spawn_permits(epoch, follow);
                return;
            };
            if item_state != "queued" {
                let follow = state.scheduler.on_finished(permit.upload_id, now_ms_u64());
                drop(state);
                self.spawn_permits(epoch, follow);
                return;
            }
            let view = {
                let item = state
                    .items
                    .get_mut(&permit.upload_id)
                    .expect("checked upload item");
                item.state = "uploading";
                item.attempt = permit.attempt;
                item.bytes_sent = 0;
                item.error = None;
                item.view()
            };
            state
                .events
                .push_back(FfiEvent::AttachmentUploadUpdated { upload: view });
            let item = state
                .items
                .get(&permit.upload_id)
                .expect("checked upload item");
            let job = (
                item.display_name.clone(),
                item.source_path.clone(),
                item.cancel.clone(),
                item.handle.clone().expect("upload handle"),
                item.upload_id,
                state.run_nonce,
            );
            drop(state);
            job
        };
        let (display_name, source_path, cancel, handle, upload_id, run_nonce) = job;
        let manager = Arc::clone(self);
        self.runtime.spawn(async move {
            let upload_key = upload_key(run_nonce, upload_id);
            let progress_manager = Arc::clone(&manager);
            let progress = move |sent: u64, total: u64| {
                progress_manager.record_progress(upload_id, epoch, sent, total);
            };
            let result = handle
                .upload_file(
                    &display_name,
                    &source_path,
                    Some(&upload_key),
                    &progress,
                    &cancel,
                )
                .await;
            manager.finish_upload(upload_id, epoch, permit.attempt, result);
        });
    }

    fn record_progress(&self, upload_id: u64, epoch: u64, sent: u64, _total: u64) {
        let mut state = self.lock_state();
        if state.epoch != epoch {
            return;
        }
        let Some(item) = state.items.get_mut(&upload_id) else {
            return;
        };
        if item.state != "uploading" {
            return;
        }
        let sent = sent.min(item.total_bytes);
        if sent <= item.bytes_sent {
            return;
        }
        item.bytes_sent = sent;
        let view = item.view();
        state
            .events
            .push_back(FfiEvent::AttachmentUploadUpdated { upload: view });
    }

    fn finish_upload(
        self: &Arc<Self>,
        upload_id: u64,
        epoch: u64,
        attempt: u32,
        result: Result<crate::net::UploadAttachmentResponse, CoreError>,
    ) {
        let mut usage_update: Option<(u64, AttachmentUsage)> = None;
        let mut deletion: Option<(AttachmentUploadHandle, String)> = None;
        let mut auth_error: Option<(u64, CoreError)> = None;
        let follow_up: Vec<UploadPermit>;
        let mut pause_until: Option<u64> = None;
        let mut state = self.lock_state();
        if state.epoch != epoch {
            return;
        }
        let now = now_ms_u64();
        let Some((current_state, current_attempt)) = state
            .items
            .get(&upload_id)
            .map(|item| (item.state, item.attempt))
        else {
            // Defensive: an in-flight task whose item disappeared must still release the permit.
            let follow = state.scheduler.on_finished(upload_id, now);
            drop(state);
            self.spawn_permits(epoch, follow);
            return;
        };
        if current_state != "uploading" || current_attempt != attempt {
            let follow = state.scheduler.on_finished(upload_id, now);
            drop(state);
            self.spawn_permits(epoch, follow);
            return;
        }

        match result {
            Ok(response) => {
                let mut events = Vec::new();
                let cancelled = state
                    .items
                    .get(&upload_id)
                    .is_some_and(|item| item.cancel.is_cancelled());
                let item = state
                    .items
                    .get_mut(&upload_id)
                    .expect("uploading item checked above");
                if cancelled {
                    item.state = "cancelled";
                    item.error = None;
                    events.push(FfiEvent::AttachmentUploadUpdated {
                        upload: item.view(),
                    });
                    if let Some(handle) = item.handle.clone() {
                        deletion = Some((handle, response.file.id.clone()));
                    }
                } else {
                    item.state = "ready";
                    item.bytes_sent = item.total_bytes;
                    item.expires_at_ms = response.file.expires_at;
                    item.attachment = Some(attachment_info_from_file(&response.file));
                    item.error = None;
                    events.push(FfiEvent::AttachmentUploadUpdated {
                        upload: item.view(),
                    });
                    usage_update = item
                        .handle
                        .as_ref()
                        .map(|handle| (handle.generation(), response.usage.clone()));
                }
                follow_up = state.scheduler.on_finished(upload_id, now);
                state.events.extend(events);
            }
            Err(error) => {
                let error_view = upload_error_from_core(&error);
                let generation = state
                    .items
                    .get(&upload_id)
                    .and_then(|item| item.handle.as_ref().map(|handle| handle.generation()));
                // Shared H3 policy: classify/budget/delay and the single scheduler release path.
                let outcome = apply_upload_failure(
                    &mut state.scheduler,
                    UploadClass::ChatSend,
                    upload_id,
                    attempt,
                    &error,
                    now,
                );
                let plan = outcome.plan;
                let mut events = Vec::new();
                let item = state
                    .items
                    .get_mut(&upload_id)
                    .expect("uploading item checked above");
                match plan {
                    UploadRetryPlan::RetryRateLimited { next_attempt, .. }
                    | UploadRetryPlan::RetryTransientTail { next_attempt } => {
                        item.state = "queued";
                        item.attempt = next_attempt;
                        item.bytes_sent = 0;
                        item.error = Some(error_view);
                        events.push(FfiEvent::AttachmentUploadUpdated {
                            upload: item.view(),
                        });
                    }
                    UploadRetryPlan::StopAndPauseRateLimited { .. } => {
                        item.state = "failed";
                        item.error = Some(error_view);
                        events.push(FfiEvent::AttachmentUploadUpdated {
                            upload: item.view(),
                        });
                    }
                    UploadRetryPlan::AuthRequired => {
                        item.state = "failed";
                        item.error = Some(error_view);
                        events.push(FfiEvent::AttachmentUploadUpdated {
                            upload: item.view(),
                        });
                        auth_error = generation.map(|generation| (generation, error));
                    }
                    UploadRetryPlan::Cancelled => {
                        item.state = "cancelled";
                        item.error = None;
                        events.push(FfiEvent::AttachmentUploadUpdated {
                            upload: item.view(),
                        });
                    }
                    UploadRetryPlan::Failed { .. } => {
                        item.state = "failed";
                        item.error = Some(error_view);
                        events.push(FfiEvent::AttachmentUploadUpdated {
                            upload: item.view(),
                        });
                    }
                }
                state.events.extend(events);
                follow_up = outcome.permits;
                if matches!(
                    plan,
                    UploadRetryPlan::RetryRateLimited { .. }
                        | UploadRetryPlan::StopAndPauseRateLimited { .. }
                ) {
                    pause_until = outcome.pause_until_ms;
                }
            }
        }
        drop(state);

        if let Some((generation, usage)) = usage_update {
            let mut core = self.lock_core();
            if core.attachment_generation_is_current(generation) {
                core.note_attachment_usage(usage);
            }
        }
        if let Some((handle, file_id)) = deletion {
            self.spawn_delete(handle, file_id);
        }
        if let Some((generation, error)) = auth_error {
            let handled = {
                let mut core = self.lock_core();
                core.finish_attachment_download_error(generation, "net.attachment.upload", &error)
            };
            if handled {
                self.dispose();
                return;
            }
        }
        if let Some(until) = pause_until.filter(|until| *until > now_ms_u64()) {
            self.spawn_pause_wake(epoch, until);
        }
        self.spawn_permits(epoch, follow_up);
    }

    fn spawn_delete(self: &Arc<Self>, handle: AttachmentUploadHandle, file_id: String) {
        self.runtime.spawn(async move {
            // best-effort：404/409 均不阻塞其它上传；usage 由后续 refresh 校准。
            let _ = handle.delete_pending(&file_id).await;
        });
    }
}

fn now_ms_u64() -> u64 {
    u64::try_from(db::now_ms()).unwrap_or(0)
}

fn protocol_error(status: u16, code: &str, message: impl Into<String>) -> FfiError {
    FfiError::Protocol {
        code: code.to_owned(),
        status: i32::from(status),
        server_message: message.into(),
        retryable: false,
        details: None,
    }
}

fn not_found_error() -> FfiError {
    protocol_error(404, "not_found", "上传项不存在")
}

fn scheduler_error_to_ffi(error: SchedulerError) -> FfiError {
    FfiError::Backpressure {
        reason: error.to_string(),
    }
}

fn attachment_info_from_file(file: &crate::net::AttachmentFile) -> FfiAttachmentInfo {
    FfiAttachmentInfo {
        file_id: file.id.clone(),
        kind: "chat".to_owned(),
        name: file.name.clone(),
        mime: file.mime.clone(),
        size: file.size,
        duration_ms: None,
    }
}

fn upload_error_from_core(error: &CoreError) -> FfiAttachmentUploadError {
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
    FfiAttachmentUploadError {
        code,
        message: error.to_string(),
        retryable: error.is_retryable(),
        retry_after_ms: upload_retry_after_ms(error).and_then(|millis| i64::try_from(millis).ok()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CoreConfig, ServerProfile};
    use crate::crypto::{InMemoryKeyStore, InMemorySecretStore};
    use crate::net::{HttpTransport, MemoryTransport};
    use crate::runtime::CoreIdentity;

    const ACCOUNT: &str = "acc0000000001";
    const ORIGIN: &str = "https://pod.example.com";
    const TOKEN: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const SERVER_TIME: i64 = 1_766_580_000_000;

    fn start_core(runtime: &tokio::runtime::Runtime) -> (Arc<Mutex<Core>>, Arc<MemoryTransport>) {
        let config = CoreConfig::new(
            ServerProfile::new(ORIGIN),
            PathBuf::from("unused-in-memory"),
        );
        let mut core = Core::start_in_memory(config, CoreIdentity::new(ACCOUNT, "d1")).unwrap();
        let transport = Arc::new(MemoryTransport::new());
        core.install_key_store(Arc::new(InMemoryKeyStore::new()));
        core.install_secret_store(Arc::new(InMemorySecretStore::new()));
        core.install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .unwrap();
        transport.respond_ok(serde_json::json!({
            "accountId": ACCOUNT,
            "deviceId": "d1",
            "role": "app",
            "token": TOKEN,
            "account": {"accountId": ACCOUNT, "nickname": "阿岚"},
            "serverTime": SERVER_TIME
        }));
        runtime
            .block_on(core.register("correct-horse-9", Some("阿岚"), None))
            .unwrap();
        let _ = core.drain_events();
        let _ = transport.take_requests();
        (Arc::new(Mutex::new(core)), transport)
    }

    fn temp_file(tag: &str, bytes: &[u8]) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |delta| delta.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "pod-core-ffi-upload-{tag}-{}-{nanos}.bin",
            std::process::id()
        ));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn upload_ok(file_id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({
            "ok": true,
            "file": {
                "id": file_id,
                "name": name,
                "size": 12,
                "mime": "application/pdf",
                "status": "pending",
                "createdAt": SERVER_TIME,
                "expiresAt": SERVER_TIME + 3_600_000_i64
            },
            "usage": {"usedBytes": 100, "quotaBytes": 1000, "fileCount": 1}
        })
    }

    fn wait_state(
        manager: &Arc<UploadManager>,
        upload_id: u64,
        target: &str,
        timeout: Duration,
    ) -> (FfiAttachmentUploadView, Vec<String>) {
        let started = std::time::Instant::now();
        let mut states = Vec::new();
        while started.elapsed() < timeout {
            for event in manager.poll_events(100) {
                if let FfiEvent::AttachmentUploadUpdated { upload } = event
                    && upload.upload_id == upload_id
                {
                    states.push(upload.state.clone());
                    if upload.state == target {
                        return (upload, states);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("upload {upload_id} did not reach {target}; states={states:?}");
    }

    #[test]
    fn ffi14_upload_reaches_ready_emits_events_updates_usage_and_delete_on_cancel() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (core, transport) = start_core(&runtime);
        let manager = Arc::new(UploadManager::new(
            Arc::clone(&core),
            runtime.handle().clone(),
        ));
        let file_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        transport.respond_ok(upload_ok(file_id, "server.pdf"));
        let path = temp_file("happy", b"hello world!");
        let view = manager
            .start_batch(vec![FfiAttachmentUploadRequest {
                conversation_id: "c1".to_owned(),
                source_path: path.to_string_lossy().into_owned(),
                display_name: "report.pdf".to_owned(),
                declared_size: Some(12),
            }])
            .expect("start upload");
        assert_eq!(view.len(), 1);
        assert_eq!(view[0].state, "queued");
        assert_eq!(view[0].total_bytes, 12);
        let upload_id = view[0].upload_id;

        let (ready, states) = wait_state(&manager, upload_id, "ready", Duration::from_secs(5));
        assert!(states.iter().any(|state| state == "queued"));
        assert!(states.iter().any(|state| state == "uploading"));
        assert_eq!(ready.state, "ready");
        assert_eq!(ready.bytes_sent, 12);
        assert_eq!(ready.attempt, 1);
        assert_eq!(ready.attachment.as_ref().unwrap().file_id, file_id);
        assert_eq!(ready.attachment.as_ref().unwrap().kind, "chat");
        assert_eq!(ready.expires_at_ms, Some(SERVER_TIME + 3_600_000));
        assert!(ready.error.is_none());
        assert_eq!(core.lock().unwrap().attachment_usage().used_bytes, 100);

        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, format!("{ORIGIN}/attachments"));
        let expected_key = upload_key(manager.lock_state().run_nonce, upload_id);
        assert_eq!(
            requests[0].header("x-upload-id"),
            Some(expected_key.as_str())
        );
        assert!(expected_key.starts_with("upload-"));
        assert!(expected_key.ends_with("-1"));
        assert!(expected_key.len() <= 64);
        assert!(
            expected_key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        );
        assert_eq!(requests[0].header("content-length"), Some("12"));
        assert_eq!(
            requests[0].body.as_deref(),
            Some(b"hello world!".as_slice())
        );

        // Ready 取消 → cancelled 事件 + best-effort DELETE /attachments/{id}。
        transport.respond_ok(serde_json::json!({"ok": true}));
        manager.cancel_upload(upload_id).expect("cancel ready");
        let mut cancelled = None;
        for event in manager.poll_events(100) {
            if let FfiEvent::AttachmentUploadUpdated { upload } = event
                && upload.upload_id == upload_id
            {
                cancelled = Some(upload);
            }
        }
        assert_eq!(cancelled.expect("cancel event").state, "cancelled");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while transport.requests().len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let requests = transport.requests();
        assert_eq!(requests.len(), 2, "cancel ready must best-effort DELETE");
        assert_eq!(requests[1].method, crate::net::HttpMethod::Delete);
        assert_eq!(requests[1].url, format!("{ORIGIN}/attachments/{file_id}"));
        manager.dispose();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn ffi14_429_pauses_and_retries_same_upload_id_key_with_attempt_two() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (core, transport) = start_core(&runtime);
        let manager = Arc::new(UploadManager::new(
            Arc::clone(&core),
            runtime.handle().clone(),
        ));
        transport.respond_error_with_details(
            429,
            "rate_limited",
            "slow down",
            Some(serde_json::json!({"retryAfterMs": 20})),
        );
        transport.respond_ok(upload_ok("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "retry.pdf"));
        let path = temp_file("429", b"hello world!");
        let initial = manager
            .start_batch(vec![FfiAttachmentUploadRequest {
                conversation_id: "c1".to_owned(),
                source_path: path.to_string_lossy().into_owned(),
                display_name: "retry.pdf".to_owned(),
                declared_size: None,
            }])
            .expect("start");
        let upload_id = initial[0].upload_id;
        let (ready, states) = wait_state(&manager, upload_id, "ready", Duration::from_secs(5));
        assert!(
            states.iter().filter(|state| **state == "queued").count() >= 2,
            "429 requeued: {states:?}"
        );
        assert_eq!(ready.attempt, 2);
        assert_eq!(ready.state, "ready");
        let requests = transport.requests();
        assert_eq!(requests.len(), 2, "429 first attempt + one retry");
        assert_eq!(
            requests[0].header("x-upload-id"),
            requests[1].header("x-upload-id")
        );
        let expected_key = upload_key(manager.lock_state().run_nonce, upload_id);
        assert_eq!(
            requests[0].header("x-upload-id"),
            Some(expected_key.as_str())
        );
        assert!(expected_key.starts_with("upload-"));
        assert!(expected_key.ends_with("-1"));
        manager.dispose();
        std::fs::remove_file(path).ok();
    }
    fn upload_ok_live(file_id: &str, name: &str) -> serde_json::Value {
        let now = crate::db::now_ms();
        serde_json::json!({
            "ok": true,
            "file": {
                "id": file_id,
                "name": name,
                "size": 12,
                "mime": "application/pdf",
                "status": "pending",
                "createdAt": now,
                "expiresAt": now + 3_600_000_i64
            },
            "usage": {"usedBytes": 100, "quotaBytes": 100000, "fileCount": 1}
        })
    }

    fn wait_ready_set(
        manager: &Arc<UploadManager>,
        expected: &[u64],
        timeout: Duration,
    ) -> std::collections::HashSet<u64> {
        let started = std::time::Instant::now();
        let mut ready = std::collections::HashSet::new();
        while started.elapsed() < timeout {
            for event in manager.poll_events(500) {
                if let FfiEvent::AttachmentUploadUpdated { upload } = event
                    && upload.state == "ready"
                    && expected.contains(&upload.upload_id)
                {
                    ready.insert(upload.upload_id);
                }
            }
            if expected.iter().all(|id| ready.contains(id)) {
                return ready;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("not all uploads ready; expected={expected:?} ready={ready:?}");
    }

    fn request_for(path: &std::path::Path, name: &str) -> FfiAttachmentUploadRequest {
        FfiAttachmentUploadRequest {
            conversation_id: "c1".to_owned(),
            source_path: path.to_string_lossy().into_owned(),
            display_name: name.to_owned(),
            declared_size: None,
        }
    }

    #[test]
    fn ffi14_draft_count_released_by_release_drafts_and_expiry() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (core, transport) = start_core(&runtime);
        let manager = Arc::new(UploadManager::new(
            Arc::clone(&core),
            runtime.handle().clone(),
        ));
        let path = temp_file("draft-count", b"hello world!");

        // 10 Ready = per-conversation max_attachments_per_message (10 default).
        for i in 0..10u64 {
            transport.respond_ok(upload_ok_live(
                &format!("{:032x}", 100 + i),
                &format!("a{i}.pdf"),
            ));
        }
        let first_views = manager
            .start_batch(
                (0..10u64)
                    .map(|i| request_for(&path, &format!("a{i}.pdf")))
                    .collect(),
            )
            .expect("start 10");
        let first_ids: Vec<u64> = first_views.iter().map(|view| view.upload_id).collect();
        wait_ready_set(&manager, &first_ids, Duration::from_secs(5));

        // 10 Ready → 11th rejected (≤10 draft cap).
        let err = manager
            .start_batch(vec![request_for(&path, "blocked.pdf")])
            .expect_err("10 ready blocks");
        assert!(
            matches!(&err, FfiError::Protocol { code, .. } if code == "invalid_attachments"),
            "unexpected: {err:?}"
        );

        // 本地已消费 → release drafts（不 DELETE；items 移除）→ 新批 10 可 start。
        manager.release_drafts("c1", &first_ids);
        assert_eq!(manager.lock_state().items.len(), 0);
        for i in 0..10u64 {
            transport.respond_ok(upload_ok_live(
                &format!("{:032x}", 200 + i),
                &format!("b{i}.pdf"),
            ));
        }
        let second_views = manager
            .start_batch(
                (0..10u64)
                    .map(|i| request_for(&path, &format!("b{i}.pdf")))
                    .collect(),
            )
            .expect("after release, start 10 again");
        let second_ids: Vec<u64> = second_views.iter().map(|view| view.upload_id).collect();
        wait_ready_set(&manager, &second_ids, Duration::from_secs(5));

        // TTL 到期：expire_due → expired；不再占 ≤10，不要求先 poll。
        {
            let mut state = manager.lock_state();
            for item in state.items.values_mut() {
                item.expires_at_ms = Some(0);
            }
        }
        manager.expire_due();
        assert!(
            manager
                .lock_state()
                .items
                .values()
                .all(|item| !item.is_active_for_draft())
        );

        transport.respond_ok(upload_ok_live(
            "cccccccccccccccccccccccccccccccc",
            "after-ttl.pdf",
        ));
        let after_ttl = manager
            .start_batch(vec![request_for(&path, "after-ttl.pdf")])
            .expect("expired items must not block add");
        assert_eq!(after_ttl.len(), 1);
        assert_eq!(after_ttl[0].state, "queued");
        wait_ready_set(&manager, &[after_ttl[0].upload_id], Duration::from_secs(5));
        assert_eq!(
            transport
                .requests()
                .iter()
                .filter(|request| request.method == crate::net::HttpMethod::Delete)
                .count(),
            0,
            "release_drafts 不得 DELETE server pending"
        );

        manager.dispose();
        std::fs::remove_file(path).ok();
    }
    #[test]
    fn ffi14_upload_key_run_nonce_is_unique_across_manager_restarts() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (core, transport) = start_core(&runtime);
        // 两个 manager 模拟“重启前后的两次进程”：upload_id 都从 1 开始。
        let manager1 = Arc::new(UploadManager::new(
            Arc::clone(&core),
            runtime.handle().clone(),
        ));
        let manager2 = Arc::new(UploadManager::new(
            Arc::clone(&core),
            runtime.handle().clone(),
        ));
        let nonce1 = manager1.lock_state().run_nonce;
        let nonce2 = manager2.lock_state().run_nonce;
        assert_ne!(nonce1, 0);
        assert_ne!(nonce2, 0);
        assert_ne!(nonce1, nonce2, "each UploadManager needs a fresh run nonce");
        assert_ne!(
            upload_key(nonce1, 1),
            upload_key(nonce2, 1),
            "restart same upload_id must not reuse old X-Upload-Id"
        );

        let path = temp_file("run-nonce", b"hello world!");
        transport.respond_ok(upload_ok("11111111111111111111111111111111", "first.pdf"));
        let first = manager1
            .start_batch(vec![request_for(&path, "same-content.pdf")])
            .expect("first manager upload");
        let first_id = first[0].upload_id;
        wait_state(&manager1, first_id, "ready", Duration::from_secs(5));

        transport.respond_ok(upload_ok("22222222222222222222222222222222", "second.pdf"));
        let second = manager2
            .start_batch(vec![request_for(&path, "same-content.pdf")])
            .expect("second manager upload");
        let second_id = second[0].upload_id;
        wait_state(&manager2, second_id, "ready", Duration::from_secs(5));

        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        let key1 = requests[0]
            .header("x-upload-id")
            .expect("first upload key")
            .to_owned();
        let key2 = requests[1]
            .header("x-upload-id")
            .expect("second upload key")
            .to_owned();
        assert_eq!(key1, upload_key(nonce1, first_id));
        assert_eq!(key2, upload_key(nonce2, second_id));
        assert_ne!(
            key1, key2,
            "same file after restart must not collide on server"
        );
        for key in [&key1, &key2] {
            assert!(key.len() <= 64);
            assert!(
                key.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
            );
        }

        manager1.dispose();
        manager2.dispose();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn ffi14_auto_retryable_503_then_manual_retry_attempt_four_reuses_same_key() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (core, transport) = start_core(&runtime);
        let manager = Arc::new(UploadManager::new(
            Arc::clone(&core),
            runtime.handle().clone(),
        ));
        let path = temp_file("manual-retry-key", b"hello world!");
        // Three 503s exhaust the shared attempt budget (initial + 2 automatic retries).
        for _ in 0..3 {
            transport.respond_error(503, "service_unavailable", "temporary");
        }
        let initial = manager
            .start_batch(vec![request_for(&path, "manual-retry.pdf")])
            .expect("start");
        let upload_id = initial[0].upload_id;
        let (failed, states) = wait_state(&manager, upload_id, "failed", Duration::from_secs(5));
        assert_eq!(failed.attempt, 3, "auto retry exhausted at attempt 3");
        assert!(
            failed.error.as_ref().is_some_and(|error| error.retryable),
            "exhausted 503 must remain manually retryable"
        );
        let requests = transport.requests();
        assert_eq!(requests.len(), 3, "initial + two automatic retries");
        let first_key = requests[0]
            .header("x-upload-id")
            .expect("first attempt key")
            .to_owned();
        assert!(
            requests
                .iter()
                .all(|request| request.header("x-upload-id") == Some(first_key.as_str()))
        );
        assert_eq!(
            first_key,
            upload_key(manager.lock_state().run_nonce, upload_id)
        );
        assert!(
            states.iter().any(|state| *state == "queued"),
            "auto retry emits queued intermediate states"
        );

        transport.respond_ok(upload_ok(
            "dddddddddddddddddddddddddddddddd",
            "manual-retry.pdf",
        ));
        let retrying = manager
            .retry_upload(upload_id)
            .expect("manual retry after auto exhaustion");
        assert_eq!(retrying.state, "queued");
        assert_eq!(retrying.attempt, 4);
        let (ready, _) = wait_state(&manager, upload_id, "ready", Duration::from_secs(5));
        assert_eq!(ready.attempt, 4);

        let requests = transport.requests();
        assert_eq!(requests.len(), 4, "three auto attempts + one manual retry");
        assert_eq!(
            requests[3].header("x-upload-id"),
            Some(first_key.as_str()),
            "manual retry after auto exhaustion reuses the same logical upload key"
        );

        manager.dispose();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn ffi14_5xx_auto_retry_reaches_ready_on_third_attempt_with_same_key_and_no_intermediate_failed()
     {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (core, transport) = start_core(&runtime);
        let manager = Arc::new(UploadManager::new(
            Arc::clone(&core),
            runtime.handle().clone(),
        ));
        let path = temp_file("auto-5xx", b"hello world!");
        transport.respond_error(500, "internal", "temporary");
        transport.respond_error(503, "unavailable", "temporary");
        transport.respond_ok(upload_ok(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "auto-5xx.pdf",
        ));
        let initial = manager
            .start_batch(vec![request_for(&path, "auto-5xx.pdf")])
            .expect("start");
        let upload_id = initial[0].upload_id;
        let (ready, states) = wait_state(&manager, upload_id, "ready", Duration::from_secs(5));
        assert_eq!(
            ready.attempt, 3,
            "500 -> 503 -> ready: total three attempts"
        );
        assert_eq!(ready.bytes_sent, ready.total_bytes);
        assert!(
            !states.iter().any(|state| state == "failed"),
            "auto retry must not emit intermediate failed: {states:?}"
        );
        assert!(
            states.iter().filter(|state| *state == "queued").count() >= 2,
            "auto retry emits queued intermediate snapshots: {states:?}"
        );
        let requests = transport.requests();
        assert_eq!(
            requests.len(),
            3,
            "initial 500 + automatic 503 retry + success"
        );
        let key = requests[0]
            .header("x-upload-id")
            .expect("first key")
            .to_owned();
        assert!(
            requests
                .iter()
                .all(|request| request.header("x-upload-id") == Some(key.as_str()))
        );
        assert_eq!(key, upload_key(manager.lock_state().run_nonce, upload_id));
        manager.dispose();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn ffi14_transport_retryable_then_503_succeeds_and_400_507_never_auto_retry() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (core, transport) = start_core(&runtime);
        let manager = Arc::new(UploadManager::new(
            Arc::clone(&core),
            runtime.handle().clone(),
        ));
        let path = temp_file("auto-transport", b"hello world!");
        transport.fail_next(CoreError::Transport {
            kind: TransportKind::Timeout,
            message: "simulated timeout".to_owned(),
            retryable: true,
        });
        transport.respond_error(503, "unavailable", "temporary");
        transport.respond_ok(upload_ok(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "auto-transport.pdf",
        ));
        let initial = manager
            .start_batch(vec![request_for(&path, "auto-transport.pdf")])
            .expect("start");
        let upload_id = initial[0].upload_id;
        let (ready, states) = wait_state(&manager, upload_id, "ready", Duration::from_secs(5));
        assert_eq!(ready.attempt, 3, "retryable transport -> 503 -> ready");
        assert!(!states.iter().any(|state| state == "failed"));
        assert_eq!(transport.request_count(), 3);
        let first_key = transport.requests()[0]
            .header("x-upload-id")
            .expect("first key")
            .to_owned();
        assert!(
            transport
                .requests()
                .iter()
                .all(|request| request.header("x-upload-id") == Some(first_key.as_str()))
        );

        // Explicit 400 invalid_request: one request only, no auto retry.
        let before_400 = transport.request_count();
        transport.respond_error(400, "invalid_request", "bad");
        let second = manager
            .start_batch(vec![request_for(&path, "bad.pdf")])
            .expect("start 400");
        let (failed_400, states_400) = wait_state(
            &manager,
            second[0].upload_id,
            "failed",
            Duration::from_secs(5),
        );
        assert_eq!(failed_400.attempt, 1);
        assert_eq!(
            transport.request_count(),
            before_400 + 1,
            "400 must not auto retry"
        );
        assert!(
            failed_400
                .error
                .as_ref()
                .is_some_and(|error| !error.retryable)
        );
        assert_eq!(
            states_400.iter().filter(|state| *state == "queued").count(),
            1,
            "only the initial queued snapshot, no retry requeue"
        );

        // 507 storage_full: also one request, retryable=false (never classified as auto 5xx).
        let before_507 = transport.request_count();
        transport.respond_error(507, "storage_full", "no space");
        let third = manager
            .start_batch(vec![request_for(&path, "full.pdf")])
            .expect("start 507");
        let (failed_507, _) = wait_state(
            &manager,
            third[0].upload_id,
            "failed",
            Duration::from_secs(5),
        );
        assert_eq!(failed_507.attempt, 1);
        assert_eq!(
            transport.request_count(),
            before_507 + 1,
            "507 must not auto retry"
        );
        assert!(
            failed_507
                .error
                .as_ref()
                .is_some_and(|error| !error.retryable)
        );

        manager.dispose();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn ffi14_429_then_503_share_attempt_budget_and_ready_third_attempt() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (core, transport) = start_core(&runtime);
        let manager = Arc::new(UploadManager::new(
            Arc::clone(&core),
            runtime.handle().clone(),
        ));
        let path = temp_file("mixed-429-503", b"hello world!");
        transport.respond_error_with_details(
            429,
            "rate_limited",
            "slow down",
            Some(serde_json::json!({"retryAfterMs": 1})),
        );
        transport.respond_error(503, "unavailable", "temporary");
        transport.respond_ok(upload_ok("cccccccccccccccccccccccccccccccc", "mixed.pdf"));
        let initial = manager
            .start_batch(vec![request_for(&path, "mixed.pdf")])
            .expect("start");
        let upload_id = initial[0].upload_id;
        let (ready, states) = wait_state(&manager, upload_id, "ready", Duration::from_secs(8));
        assert_eq!(
            ready.attempt, 3,
            "429 attempt1 -> 503 attempt2 -> ready attempt3"
        );
        assert!(!states.iter().any(|state| state == "failed"));
        let requests = transport.requests();
        assert_eq!(requests.len(), 3);
        let key = requests[0]
            .header("x-upload-id")
            .expect("first key")
            .to_owned();
        assert!(
            requests
                .iter()
                .all(|request| request.header("x-upload-id") == Some(key.as_str()))
        );
        manager.dispose();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn ffi14_third_429_exhausts_budget_and_fails_attempt3_without_attempt4() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (core, transport) = start_core(&runtime);
        let manager = Arc::new(UploadManager::new(
            Arc::clone(&core),
            runtime.handle().clone(),
        ));
        let path = temp_file("three-429", b"hello world!");
        for _ in 0..3 {
            transport.respond_error_with_details(
                429,
                "rate_limited",
                "slow down",
                Some(serde_json::json!({"retryAfterMs": 1})),
            );
        }
        let initial = manager
            .start_batch(vec![request_for(&path, "three-429.pdf")])
            .expect("start");
        let upload_id = initial[0].upload_id;
        let (failed, states) = wait_state(&manager, upload_id, "failed", Duration::from_secs(8));
        assert_eq!(failed.attempt, 3);
        assert!(failed.error.as_ref().is_some_and(|error| error.retryable));
        assert_eq!(transport.request_count(), 3);
        assert!(states.iter().filter(|state| *state == "queued").count() >= 2);
        let requests = transport.requests();
        let key = requests[0]
            .header("x-upload-id")
            .expect("first key")
            .to_owned();
        assert!(
            requests
                .iter()
                .all(|request| request.header("x-upload-id") == Some(key.as_str()))
        );
        manager.dispose();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn ffi14_cancel_or_dispose_during_429_pause_prevents_next_attempt() {
        for dispose in [false, true] {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let (core, transport) = start_core(&runtime);
            let manager = Arc::new(UploadManager::new(
                Arc::clone(&core),
                runtime.handle().clone(),
            ));
            let path = temp_file("cancel-pause", b"hello world!");
            transport.respond_error_with_details(
                429,
                "rate_limited",
                "slow down",
                Some(serde_json::json!({"retryAfterMs": 500})),
            );
            transport.respond_ok(upload_ok("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee", "cancel.pdf"));
            let initial = manager
                .start_batch(vec![request_for(&path, "cancel.pdf")])
                .expect("start");
            let upload_id = initial[0].upload_id;
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut saw_queued_second_attempt = false;
            while std::time::Instant::now() < deadline {
                for event in manager.poll_events(100) {
                    if let FfiEvent::AttachmentUploadUpdated { upload } = event
                        && upload.upload_id == upload_id
                        && upload.state == "queued"
                        && upload.attempt == 2
                    {
                        saw_queued_second_attempt = true;
                    }
                }
                if saw_queued_second_attempt {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                saw_queued_second_attempt,
                "429 should enqueue attempt 2 in the pause window"
            );
            if dispose {
                manager.dispose();
                std::thread::sleep(Duration::from_millis(650));
                assert_eq!(
                    transport.request_count(),
                    1,
                    "disposed epoch must drop the 429 retry"
                );
            } else {
                manager
                    .cancel_upload(upload_id)
                    .expect("cancel queued retry");
                let (cancelled, _) =
                    wait_state(&manager, upload_id, "cancelled", Duration::from_secs(5));
                assert_eq!(cancelled.state, "cancelled");
                std::thread::sleep(Duration::from_millis(650));
                assert_eq!(
                    transport.request_count(),
                    1,
                    "cancel queued retry must prevent next attempt"
                );
            }
            std::fs::remove_file(path).ok();
        }
    }
}
