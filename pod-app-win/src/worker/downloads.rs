//! 附件异步下载：Windows 薄适配器（task-70，core share DownloadScheduler）。
//!
//! 旧 unbounded DownloadJob channel / 单 downloader_loop / per-purpose cancels map 已退场。
//! 调度/队列/单飞/等待 promotion/auto 水位/on_finished 全由
//! pod_core::runtime::attachment_download_scheduler 决定；本模块只做：
//! - subscribe(key, class, origin) → 只按 ack.permits spawn 网络 task（permit 可能为空）；
//! - 同 key 多 purpose 订阅共享一个 transfer；同 (purpose,file) 活跃请求 join 同一 subscription
//!   （不 supersede；失败后显式重试才建新 transfer）；
//! - AutoPrefetchDeferred → 内存 deferred 队列（best-effort，不 Failed/不 notice）；
//!   容量恢复（subscribe 成功 / cancel / on_finished / promotion）后重试；
//! - worker 主循环统一样接收 task 进度/结果：校验 epoch/generation → 单写者 cache/LRU
//!   → per-subscription fanout → on_finished（permit 覆盖整个 transfer 生命周期）。
//!
//! Decode/Preview 是 Interactive；Download/Save 是 ChatAttach。Decode 可由可见图片
//! ensure_loaded 以 AutoPrefetch 发起；重试/点击/预览一律 Explicit。缓存命中的路径在
//! worker/attachments.rs 同步读取，不进入本模块，也不占调度器任何队列/permit。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use tokio::sync::watch;

use super::*;
use pod_core::runtime::{
    AUTO_DEFERRED_CAPACITY, AttachmentDownloadHandle, AutoDeferredQueue, CancelOutcome,
    DownloadClass, DownloadKey, DownloadPermit, DownloadScheduler, DownloadSchedulerError,
    SubscribeAck, SubscribeOrigin,
};

/// Explicit 队列满的固定可重试文案（契约 §10.1/§10.3）。
pub(super) const QUEUE_FULL_TEXT: &str = "下载队列已满，请稍后再试";

/// 下载任务完成后的去向（决定 class / progress 事件 / 成功 fanout）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DownloadPurpose {
    /// 解码为图片 → WorkerEvent::AttachmentReady（失败 → AttachmentFailed）。
    Decode,
    /// 图片查看器顶栏「保存」：保存到下载目录 → AttachmentSaved（无进度/取消按钮）。
    Save {
        /// 显示名（保存前由 crate::attachments::save_attachment 净化；同名不覆盖）。
        name: String,
    },
    /// 文件卡片下载图标：保存到下载目录；显示圆环进度并可取消。
    Download {
        /// 显示名（同上）。
        name: String,
    },
    /// 文件卡片主体预览：下载到缓存并返回文本；不写下载目录。
    Preview {
        /// 显示名。
        name: String,
        /// MIME（预览判定在 worker 再校验一次）。
        mime: String,
    },
}

/// 用于按用途取消的判别键（忽略 Save/Download 的 name 差异）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownloadPurposeKind {
    Decode,
    Save,
    Download,
    Preview,
}

impl DownloadPurpose {
    fn kind(&self) -> DownloadPurposeKind {
        match self {
            Self::Decode => DownloadPurposeKind::Decode,
            Self::Save { .. } => DownloadPurposeKind::Save,
            Self::Download { .. } => DownloadPurposeKind::Download,
            Self::Preview { .. } => DownloadPurposeKind::Preview,
        }
    }

    /// PURPOSE map：Decode/Preview → Interactive；Download/Save → ChatAttach。
    pub(super) fn download_class(&self) -> DownloadClass {
        match self {
            Self::Decode | Self::Preview { .. } => DownloadClass::Interactive,
            Self::Download { .. } | Self::Save { .. } => DownloadClass::ChatAttach,
        }
    }

    /// 只有文件卡片 Download 订阅发进度；Decode/Preview/Save 不显示下载圆环。
    fn emits_progress(&self) -> bool {
        matches!(self, Self::Download { .. })
    }
}

/// 下载 task 的结局（取消不是错误：不落盘、不提示网络失败）。
pub(super) enum DownloadOutcome {
    /// 完整收到全部字节。
    Success(Vec<u8>),
    /// 网络/协议/401 错误。
    Failed(CoreError),
    /// 用户取消，或被取消全部/退出打断。
    Cancelled,
}

/// 下载 task 回传的 transfer 级更新（经 std mpsc；worker 主循环非阻塞轮询）。
pub(super) enum DownloadUpdate {
    /// transfer 级进度快照（received/total）；worker 只转发给 emits_progress 的订阅。
    Progress {
        transfer_id: u64,
        received: u64,
        total: Option<u64>,
    },
    /// transfer 终态。
    Done {
        transfer_id: u64,
        outcome: DownloadOutcome,
    },
}

/// 一条 subscription 的适配器元数据（scheduler 只存 id→transfer，不存 UI 语义）。
#[derive(Clone, Debug)]
struct SubscriptionMeta {
    subscription_id: u64,
    transfer_id: u64,
    file_id: String,
    purpose: DownloadPurpose,
    request_id: u64,
}

/// transfer 级结果校验/commit 所需的稳定快照。
#[derive(Clone, Debug)]
pub(super) struct TransferSnapshot {
    pub file_id: String,
    pub generation: u64,
    pub cache_epoch: u64,
}

/// task 网络侧状态（只由 worker 线程改；task 只 clone handle 后不碰 Core）。
struct TransferRuntime {
    file_id: String,
    generation: u64,
    cache_epoch: u64,
    /// 尚未拿到 permit 时保留的锁外下载句柄；permit 到达 spawn task 时 take。
    handle: Option<AttachmentDownloadHandle>,
    /// in-flight task 的取消信号（task 完成后 on_finished 释放整条 runtime）。
    cancel_tx: Option<watch::Sender<bool>>,
    /// 最新 transfer 级进度；供后到的订阅初始读取（尤其 Download join）。
    progress: Option<(u64, Option<u64>)>,
}

/// 被 core 推迟的 AutoPrefetch 请求（仅内存；不占 scheduler 队列/auto 水位）。
struct AutoDeferredRequest {
    file_id: String,
    purpose: DownloadPurpose,
    request_id: u64,
    handle: AttachmentDownloadHandle,
    cache_epoch: u64,
}

/// subscribe 成功 / 进入 deferred 的结果（Worker 只进一步发初始进度/失败事件）。
pub(super) enum DownloadStart {
    Subscribed {
        progress: Option<(u64, Option<u64>)>,
    },
    Deferred,
}

/// Windows 下载适配器：core DownloadScheduler + 订阅/transfer 元数据 + deferred auto 队列。
pub(super) struct Downloads {
    scheduler: DownloadScheduler,
    updates: Receiver<DownloadUpdate>,
    update_tx: Sender<DownloadUpdate>,
    runtime: tokio::runtime::Handle,
    transfers: HashMap<u64, TransferRuntime>,
    subs: HashMap<u64, SubscriptionMeta>,
    deferred_auto: AutoDeferredQueue<AutoDeferredRequest>,
    closed: bool,
}

impl Downloads {
    pub(super) fn new(runtime: tokio::runtime::Handle) -> Self {
        let (update_tx, updates) = mpsc::channel();
        Self {
            scheduler: DownloadScheduler::new(),
            updates,
            update_tx,
            runtime,
            transfers: HashMap::new(),
            subs: HashMap::new(),
            deferred_auto: AutoDeferredQueue::new(AUTO_DEFERRED_CAPACITY),
            closed: false,
        }
    }

    /// 非阻塞取一条进度/结果。
    pub(super) fn try_recv(&self) -> Option<DownloadUpdate> {
        self.updates.try_recv().ok()
    }

    /// 发起或加入一次下载（同 key 单飞；同 (purpose,file) 活跃请求 join 同一订阅，不 supersede）。
    ///
    /// 返回 Err 时调用方按 purpose 发失败事件；Ok(Deferred) = AutoPrefetch 被推迟，
    /// 不 Failed/不 notice，等容量恢复自动重试；Explicit QueueFull 返回固定可重试文案。
    pub(super) fn start(
        &mut self,
        file_id: &str,
        purpose: DownloadPurpose,
        origin: SubscribeOrigin,
        handle: AttachmentDownloadHandle,
        cache_epoch: u64,
        request_id: u64,
    ) -> Result<DownloadStart, String> {
        if self.closed {
            return Err("附件下载失败：下载器已关闭".to_owned());
        }
        let class = purpose.download_class();
        let key = DownloadKey::chat(file_id);
        // 同 key 已有 deferred auto：不重复排队（旧 deferred 会最终拿结果）。
        if origin == SubscribeOrigin::AutoPrefetch && self.deferred_auto.contains_key(&key) {
            return Ok(DownloadStart::Deferred);
        }
        // Explicit 请求优先于同 key 的 deferred auto（丢弃后者，避免重复订阅）。
        if origin == SubscribeOrigin::Explicit {
            while self.deferred_auto.remove_key(&key).is_some() {}
        }
        match self.scheduler.subscribe(key, class, origin) {
            Ok(ack) => {
                let started =
                    self.accept_ack(file_id, purpose, request_id, handle, cache_epoch, ack);
                self.drain_deferred_auto();
                Ok(started)
            }
            Err(DownloadSchedulerError::AutoPrefetchDeferred { .. })
                if origin == SubscribeOrigin::AutoPrefetch =>
            {
                self.defer_auto(file_id, purpose, request_id, handle, cache_epoch);
                Ok(DownloadStart::Deferred)
            }
            Err(DownloadSchedulerError::QueueFull { .. }) => Err(QUEUE_FULL_TEXT.to_owned()),
            Err(DownloadSchedulerError::InvalidOrigin { class }) => {
                Err(format!("附件下载失败：无效的下载来源（{class:?}）"))
            }
            Err(DownloadSchedulerError::AutoPrefetchDeferred { .. }) => {
                Err("附件下载失败：自动预加载被推迟".to_owned())
            }
        }
    }

    /// 接受 subscribe ack：登记 transfer/订阅；**始终遍历 ack.permits** 决定 spawn。
    fn accept_ack(
        &mut self,
        file_id: &str,
        purpose: DownloadPurpose,
        request_id: u64,
        handle: AttachmentDownloadHandle,
        cache_epoch: u64,
        ack: SubscribeAck,
    ) -> DownloadStart {
        let new_transfer = !self.transfers.contains_key(&ack.transfer_id);
        let generation = handle.generation();
        let progress_before = if new_transfer {
            self.transfers.insert(
                ack.transfer_id,
                TransferRuntime {
                    file_id: file_id.to_owned(),
                    generation,
                    cache_epoch,
                    handle: Some(handle),
                    cancel_tx: None,
                    progress: None,
                },
            );
            None
        } else {
            self.transfers
                .get(&ack.transfer_id)
                .and_then(|transfer| transfer.progress)
        };
        self.subs.insert(
            ack.subscription_id,
            SubscriptionMeta {
                subscription_id: ack.subscription_id,
                transfer_id: ack.transfer_id,
                file_id: file_id.to_owned(),
                purpose,
                request_id,
            },
        );
        self.spawn_permits(ack.permits);
        let progress = self
            .transfers
            .get(&ack.transfer_id)
            .and_then(|transfer| transfer.progress)
            .or(progress_before);
        DownloadStart::Subscribed { progress }
    }

    fn defer_auto(
        &mut self,
        file_id: &str,
        purpose: DownloadPurpose,
        request_id: u64,
        handle: AttachmentDownloadHandle,
        cache_epoch: u64,
    ) {
        let key = DownloadKey::chat(file_id);
        if self.deferred_auto.contains_key(&key) {
            return;
        }
        let class = purpose.download_class();
        if let Err(full) = self.deferred_auto.enqueue(
            key,
            class,
            AutoDeferredRequest {
                file_id: file_id.to_owned(),
                purpose,
                request_id,
                handle,
                cache_epoch,
            },
        ) {
            crate::info!(
                "worker",
                "附件自动预取 deferred 队列已满（{}），跳过：{file_id}",
                full.capacity
            );
        }
    }

    /// 容量恢复后重试 deferred auto（core 共享 FIFO；再遇 deferred 停住，其余保留）。
    /// 不 Failed/不 notice。
    fn drain_deferred_auto(&mut self) {
        while let Some(entry) = self.deferred_auto.peek_front() {
            let key = entry.key.clone();
            let class = entry.class;
            match self
                .scheduler
                .subscribe(key, class, SubscribeOrigin::AutoPrefetch)
            {
                Ok(ack) => {
                    let Some(entry) = self.deferred_auto.pop_front() else {
                        break;
                    };
                    let AutoDeferredRequest {
                        file_id,
                        purpose,
                        request_id,
                        handle,
                        cache_epoch,
                    } = entry.payload;
                    let _ =
                        self.accept_ack(&file_id, purpose, request_id, handle, cache_epoch, ack);
                }
                Err(DownloadSchedulerError::AutoPrefetchDeferred { .. }) => break,
                Err(error) => {
                    let Some(entry) = self.deferred_auto.pop_front() else {
                        break;
                    };
                    crate::warn!(
                        "worker",
                        "deferred auto 重试失败（不重排）：file={} error={error:?}",
                        entry.payload.file_id
                    );
                }
            }
        }
    }

    /// 只按 permit spawn task；同一个 transfer 只能 spawn 一次。
    fn spawn_permits(&mut self, permits: Vec<DownloadPermit>) {
        let runtime = self.runtime.clone();
        let update_tx = self.update_tx.clone();
        for permit in permits {
            let transfer_id = permit.transfer_id;
            let Some(transfer) = self.transfers.get_mut(&transfer_id) else {
                crate::warn!("worker", "下载 permit 指向未知 transfer={transfer_id}");
                continue;
            };
            if transfer.cancel_tx.is_some() {
                crate::warn!(
                    "worker",
                    "下载 permit 重复（transfer={transfer_id} 已 spawn）"
                );
                continue;
            }
            let Some(handle) = transfer.handle.take() else {
                crate::warn!(
                    "worker",
                    "下载 permit 缺少 handle（transfer={transfer_id}）"
                );
                continue;
            };
            let (cancel_tx, cancel_rx) = watch::channel(false);
            transfer.cancel_tx = Some(cancel_tx);
            let file_id = transfer.file_id.clone();
            runtime.spawn(run_download_transfer(
                transfer_id,
                file_id,
                handle,
                cancel_rx,
                update_tx.clone(),
            ));
        }
    }

    /// 取消某 (purpose kind,file) 的全部订阅；返回被取消订阅（供 per-purpose 事件）。
    fn cancel_matching(
        &mut self,
        file_id: &str,
        kind: DownloadPurposeKind,
    ) -> Vec<SubscriptionMeta> {
        let mut ids: Vec<u64> = self
            .subs
            .values()
            .filter(|meta| meta.file_id == file_id && meta.purpose.kind() == kind)
            .map(|meta| meta.subscription_id)
            .collect();
        ids.sort_unstable();
        let mut cancelled = Vec::new();
        for subscription_id in ids {
            if let Some(meta) = self.cancel_subscription_now(subscription_id) {
                cancelled.push(meta);
            }
        }
        cancelled
    }

    /// 取消一条订阅：Noop 无副作用；Detached 继续其它订阅；queued 移除；in-flight 发 cancel token。
    fn cancel_subscription_now(&mut self, subscription_id: u64) -> Option<SubscriptionMeta> {
        let meta = self.subs.remove(&subscription_id)?;
        let outcome = self.scheduler.cancel_subscription(subscription_id);
        match outcome {
            CancelOutcome::CancelledQueued { transfer_id } => {
                self.transfers.remove(&transfer_id);
            }
            CancelOutcome::CancelInFlight { transfer_id } => {
                if let Some(transfer) = self.transfers.get_mut(&transfer_id)
                    && let Some(cancel_tx) = transfer.cancel_tx.as_ref()
                {
                    let _ = cancel_tx.send(true);
                }
            }
            CancelOutcome::Noop => return None,
            CancelOutcome::Detached => {}
        }
        Some(meta)
    }

    /// 用户/UI 取消某用途（Download 或 Preview）：返回要发取消事件的订阅；并尝试接纳 deferred。
    fn cancel_for_purpose(
        &mut self,
        file_id: &str,
        kind: DownloadPurposeKind,
    ) -> Vec<SubscriptionMeta> {
        let cancelled = self.cancel_matching(file_id, kind);
        self.drain_deferred_auto();
        cancelled
    }

    /// 取消全部（CancelAllDownloads/清缓存/换服）：逐订阅取消 → scheduler.clear → 清内存队列。
    fn cancel_all(&mut self) -> Vec<SubscriptionMeta> {
        let mut ids: Vec<u64> = self.subs.keys().copied().collect();
        ids.sort_unstable();
        let mut cancelled = Vec::new();
        for subscription_id in ids {
            if let Some(meta) = self.cancel_subscription_now(subscription_id) {
                cancelled.push(meta);
            }
        }
        // 已取消 in-flight（无订阅）的 transfer 也要收到 token；随后 scheduler 整体 clear。
        for transfer in self.transfers.values() {
            if let Some(cancel_tx) = transfer.cancel_tx.as_ref() {
                let _ = cancel_tx.send(true);
            }
        }
        self.scheduler.clear();
        self.transfers.clear();
        self.subs.clear();
        self.deferred_auto.clear();
        cancelled
    }

    /// 登出/换号/认证失效/退出：取消所有 task 并清空状态（不发取消事件）。
    pub(super) fn dispose(&mut self) {
        let _ = self.cancel_all();
    }

    /// 停止适配器（Worker 退出）：取消全部 task，之后不再接受新订阅。
    pub(super) fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.dispose();
    }

    pub(super) fn transfer_info(&self, transfer_id: u64) -> Option<TransferSnapshot> {
        self.transfers
            .get(&transfer_id)
            .map(|transfer| TransferSnapshot {
                file_id: transfer.file_id.clone(),
                generation: transfer.generation,
                cache_epoch: transfer.cache_epoch,
            })
    }

    fn subscriptions_for_transfer(&self, transfer_id: u64) -> Vec<SubscriptionMeta> {
        let mut list: Vec<SubscriptionMeta> = self
            .subs
            .values()
            .filter(|meta| meta.transfer_id == transfer_id)
            .cloned()
            .collect();
        list.sort_by_key(|meta| meta.subscription_id);
        list
    }

    pub(super) fn record_progress(&mut self, transfer_id: u64, received: u64, total: Option<u64>) {
        if let Some(transfer) = self.transfers.get_mut(&transfer_id) {
            transfer.progress = Some((received, total));
        }
    }

    /// 一条 transfer 终态已处理完（cache/fanout/错误出口）：on_finished → spawn permits → drain deferred。
    pub(super) fn finish_transfer(&mut self, transfer_id: u64) {
        let permits = self.scheduler.on_finished(transfer_id);
        self.transfers.remove(&transfer_id);
        self.subs.retain(|_, meta| meta.transfer_id != transfer_id);
        self.spawn_permits(permits);
        self.drain_deferred_auto();
    }

    #[cfg(test)]
    pub(super) fn scheduler(&self) -> &DownloadScheduler {
        &self.scheduler
    }

    #[cfg(test)]
    pub(super) fn deferred_auto_len(&self) -> usize {
        self.deferred_auto.len()
    }
}

/// 一条 transfer 的网络 task：只持锁外 AttachmentDownloadHandle（不碰 Core）。
async fn run_download_transfer(
    transfer_id: u64,
    file_id: String,
    handle: AttachmentDownloadHandle,
    mut cancel: watch::Receiver<bool>,
    updates: Sender<DownloadUpdate>,
) {
    if *cancel.borrow() {
        let _ = updates.send(DownloadUpdate::Done {
            transfer_id,
            outcome: DownloadOutcome::Cancelled,
        });
        return;
    }
    let progress_tx = updates.clone();
    let progress_enabled = true; // transfer 级进度；worker 只向 emits_progress 订阅发事件
    let cancelled = async {
        loop {
            if *cancel.borrow() {
                return;
            }
            if cancel.changed().await.is_err() {
                return;
            }
        }
    };
    tokio::pin!(cancelled);

    // 进度节流：有总大小时每 1% 发一次；未知总大小时每 256 KiB 发一次（与旧路径一致）。
    let last_percent = AtomicI64::new(-2);
    let last_unknown = AtomicU64::new(u64::MAX);
    let on_progress = move |received: u64, total: Option<u64>| {
        if !progress_enabled {
            return;
        }
        let show = match total {
            Some(total) if total > 0 => {
                let percent = ((u128::from(received.min(total)) * 100) / u128::from(total)) as i64;
                last_percent.swap(percent, Ordering::Relaxed) != percent
            }
            _ => {
                let previous = last_unknown.swap(received, Ordering::Relaxed);
                previous == u64::MAX || received.saturating_sub(previous) >= 256 * 1024
            }
        };
        if show {
            let _ = progress_tx.send(DownloadUpdate::Progress {
                transfer_id,
                received,
                total,
            });
        }
    };

    let outcome = tokio::select! {
        result = handle.download_with_progress(&file_id, &on_progress) => {
            match result {
                Ok(bytes) => DownloadOutcome::Success(bytes),
                Err(error) => DownloadOutcome::Failed(error),
            }
        }
        _ = &mut cancelled => DownloadOutcome::Cancelled,
    };
    let _ = updates.send(DownloadUpdate::Done {
        transfer_id,
        outcome,
    });
}

impl Worker {
    /// 非阻塞排空附件下载进度与结果（主循环在命令排空后、pump_core_events 之前调用）。
    pub(super) fn poll_download_results(&mut self) {
        while let Some(update) = self.downloads.try_recv() {
            match update {
                DownloadUpdate::Progress {
                    transfer_id,
                    received,
                    total,
                } => {
                    self.downloads.record_progress(transfer_id, received, total);
                    if !self.logged_in {
                        continue;
                    }
                    let subscriptions = self.downloads.subscriptions_for_transfer(transfer_id);
                    for meta in subscriptions {
                        if meta.purpose.emits_progress() {
                            self.emit(WorkerEvent::AttachmentProgress {
                                file_id: meta.file_id,
                                received,
                                total,
                                request_id: meta.request_id,
                            });
                        }
                    }
                }
                DownloadUpdate::Done {
                    transfer_id,
                    outcome,
                } => self.finish_download_transfer(transfer_id, outcome),
            }
        }
    }

    /// 一条 transfer 的终态：校验 epoch/generation → 单写者 cache/LRU → per-sub fanout
    /// → on_finished。permit 覆盖整个 transfer 生命周期（含 cache commit 与事件 fanout）。
    fn finish_download_transfer(&mut self, transfer_id: u64, outcome: DownloadOutcome) {
        let Some(info) = self.downloads.transfer_info(transfer_id) else {
            return; // cancel_all/clear 后旧 task 的晚到结果：忽略
        };
        let subscriptions = self.downloads.subscriptions_for_transfer(transfer_id);
        if subscriptions.is_empty() {
            // 最后订阅者取消后旧 task 的结局：不写缓存、不发事件，只释放 slot。
            self.downloads.finish_transfer(transfer_id);
            return;
        }
        if self.signal.shutdown() || !self.logged_in {
            crate::info!(
                "worker",
                "附件下载结果已丢弃（已退出/未登录）：{}",
                info.file_id
            );
            self.downloads.finish_transfer(transfer_id);
            return;
        }
        if self.config.download_epoch.load(Ordering::SeqCst) != info.cache_epoch {
            crate::info!(
                "worker",
                "附件下载结果已丢弃（缓存代次已变）：{}",
                info.file_id
            );
            self.downloads.finish_transfer(transfer_id);
            return;
        }
        let generation_current = self
            .core
            .as_ref()
            .is_some_and(|core| core.attachment_generation_is_current(info.generation));
        if !generation_current {
            crate::info!(
                "worker",
                "附件下载结果已丢弃（认证代次已变）：{}",
                info.file_id
            );
            self.downloads.finish_transfer(transfer_id);
            return;
        }
        match outcome {
            DownloadOutcome::Success(bytes) => {
                // 单写者 cache/LRU → per-sub fanout → on_finished：permit 覆盖整个 transfer 生命周期。
                self.cache_attachment_bytes(&info.file_id, &bytes);
                for meta in &subscriptions {
                    self.fanout_download_success(meta, &bytes);
                }
                self.downloads.finish_transfer(transfer_id);
            }
            DownloadOutcome::Cancelled => {
                for meta in &subscriptions {
                    self.emit_download_cancelled(meta);
                }
                self.downloads.finish_transfer(transfer_id);
            }
            DownloadOutcome::Failed(error) => {
                let handled = self.core.as_mut().is_some_and(|core| {
                    core.finish_attachment_download_error(info.generation, "net.attachment", &error)
                });
                if handled {
                    let text = format!("附件下载失败：{error}");
                    for meta in &subscriptions {
                        self.emit_download_failure(
                            &meta.file_id,
                            &meta.purpose,
                            &text,
                            meta.request_id,
                        );
                    }
                }
                self.downloads.finish_transfer(transfer_id);
            }
        }
    }

    /// 一个订阅的成功 fanout（cache 已写一次）。
    fn fanout_download_success(&mut self, meta: &SubscriptionMeta, bytes: &[u8]) {
        match &meta.purpose {
            DownloadPurpose::Decode => self.emit_decoded_attachment(&meta.file_id, bytes),
            DownloadPurpose::Save { name } => {
                self.save_attachment_bytes(&meta.file_id, name, bytes, meta.request_id);
            }
            DownloadPurpose::Download { name } => {
                if let Err(error) =
                    self.save_attachment_result(&meta.file_id, name, bytes, meta.request_id)
                {
                    self.emit(WorkerEvent::AttachmentDownloadFailed {
                        file_id: meta.file_id.clone(),
                        error,
                        request_id: meta.request_id,
                    });
                }
            }
            DownloadPurpose::Preview { mime, .. } => {
                self.emit_attachment_preview(&meta.file_id, mime, bytes);
            }
        }
    }

    /// 取消事件按 purpose 合成（Decode/Save 无专属取消事件）。
    fn emit_download_cancelled(&self, meta: &SubscriptionMeta) {
        match meta.purpose {
            DownloadPurpose::Download { .. } => {
                self.emit(WorkerEvent::AttachmentDownloadCancelled {
                    file_id: meta.file_id.clone(),
                    request_id: meta.request_id,
                });
            }
            DownloadPurpose::Preview { .. } => {
                self.emit(WorkerEvent::AttachmentPreviewCancelled {
                    file_id: meta.file_id.clone(),
                });
            }
            DownloadPurpose::Decode | DownloadPurpose::Save { .. } => {}
        }
    }

    /// 开始一次锁外附件下载：校验 fileId → 短锁 begin_attachment_download → scheduler。
    ///
    /// origin: 可见图片 ensure_loaded→Decode 用 AutoPrefetch；点击/重试/预览 Explicit。
    pub(super) fn start_attachment_download(
        &mut self,
        file_id: &str,
        purpose: DownloadPurpose,
        origin: SubscribeOrigin,
    ) {
        if !pod_core::files::is_valid_file_id(file_id) {
            self.emit_download_failure(file_id, &purpose, "附件 id 非法", self.event_request_id);
            return;
        }
        let prepared = match self.core.as_mut() {
            Some(core) => core.begin_attachment_download(file_id),
            None => {
                self.emit_download_failure(
                    file_id,
                    &purpose,
                    "附件下载失败：本地内核不可用：无法下载附件",
                    self.event_request_id,
                );
                return;
            }
        };
        let handle = match prepared {
            Ok(handle) => handle,
            Err(error) => {
                self.emit_download_failure(
                    file_id,
                    &purpose,
                    &format!("附件下载失败：{error}"),
                    self.event_request_id,
                );
                return;
            }
        };
        let cache_epoch = self.config.download_epoch.load(Ordering::SeqCst);
        let request_id = self.event_request_id;
        match self.downloads.start(
            file_id,
            purpose.clone(),
            origin,
            handle,
            cache_epoch,
            request_id,
        ) {
            Ok(DownloadStart::Subscribed { progress }) => {
                if purpose.emits_progress()
                    && let Some((received, total)) = progress
                {
                    self.emit(WorkerEvent::AttachmentProgress {
                        file_id: file_id.to_owned(),
                        received,
                        total,
                        request_id,
                    });
                }
            }
            Ok(DownloadStart::Deferred) => {}
            Err(message) => {
                self.emit_download_failure(file_id, &purpose, &message, request_id);
            }
        }
    }

    /// 按用途发下载失败事件（与旧同步路径文案一致；QueueFull 文案由 downloads.start 直接给）。
    fn emit_download_failure(
        &self,
        file_id: &str,
        purpose: &DownloadPurpose,
        error: &str,
        request_id: u64,
    ) {
        match purpose {
            DownloadPurpose::Decode => self.emit(WorkerEvent::AttachmentFailed {
                file_id: file_id.to_owned(),
                error: error.to_owned(),
            }),
            DownloadPurpose::Save { .. } => {
                self.emit(WorkerEvent::Notice(format!("保存附件失败：{error}")));
            }
            DownloadPurpose::Download { .. } => {
                self.emit(WorkerEvent::AttachmentDownloadFailed {
                    file_id: file_id.to_owned(),
                    error: error.to_owned(),
                    request_id,
                });
            }
            DownloadPurpose::Preview { .. } => {
                self.emit(WorkerEvent::AttachmentPreviewFailed {
                    file_id: file_id.to_owned(),
                    error: error.to_owned(),
                });
            }
        }
    }

    /// 取消文件卡片下载（用户点 ||）：移除匹配订阅，合成 AttachmentDownloadCancelled。
    pub(super) fn handle_cancel_attachment_download(&mut self, file_id: &str) {
        let cancelled = self
            .downloads
            .cancel_for_purpose(file_id, DownloadPurposeKind::Download);
        for meta in &cancelled {
            self.emit_download_cancelled(meta);
        }
    }

    /// 取消预览加载（关闭阅读器等）：移除匹配订阅，合成 AttachmentPreviewCancelled。
    pub(super) fn handle_cancel_attachment_preview(&mut self, file_id: &str) {
        let cancelled = self
            .downloads
            .cancel_for_purpose(file_id, DownloadPurposeKind::Preview);
        for meta in &cancelled {
            self.emit_download_cancelled(meta);
        }
    }

    /// 取消全部在途/排队下载（登出/换服/清缓存/清空本机数据）：逐订阅合成取消事件并 clear。
    pub(super) fn handle_cancel_all_downloads(&mut self) {
        let cancelled = self.downloads.cancel_all();
        for meta in &cancelled {
            self.emit_download_cancelled(meta);
        }
    }
}
