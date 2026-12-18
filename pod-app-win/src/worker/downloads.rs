//! 附件异步下载（M4 §2.2 桌面端）：下载 task + worker 主循环非阻塞收结果。
//!
//! 旧路径在 worker 主循环里持 `Core` 同步上网（`fetch_attachment_bytes`，最长 10s），期间
//! SSE 事件、连接状态、typing/已读/未读、设备请求全部停泵。现路径：
//!
//! ```text
//! UI DownloadAttachment / SaveAttachment / DownloadFileAttachment / LoadAttachmentPreview
//!   → 缓存命中：同步解码/保存/预览（原行为，不联网）
//!   → 未命中：短锁 core.begin_attachment_download(file_id) 取 AttachmentDownloadHandle
//!             （只校验 + 克隆 ApiClient，不联网、不跨 await 持锁）→ 投递同一网络 runtime → 立即返回
//! 同一 worker 网络 runtime 的下载 task（与普通网络共用同一个 reqwest Client）
//!   → handle.download_with_progress(file_id)  [不持 Core] → 流式字节 + 进度
//!   → 取消：watch 信号 true → tokio::select! drop 下载 future（中止网络）；不写缓存/目标
//! worker 主循环每轮（命令排空后、pump 前；最迟一个 tick = 40ms）poll_download_results()
//!   → 校验 shutdown / 已登录 / 认证代次 / 缓存 epoch
//!       ├─ 成功：写缓存 + LRU + 解码/保存/预览 → 既有/新增事件
//!       ├─ 失败（当前代次）：core.finish_attachment_download_error(gen, "net.attachment", &err)
//!       │                    → 失败事件/Notice
//!       ├─ 取消：不落盘、不发失败 Notice；通知 UI 清除下载态
//!       └─ 过期：静默丢弃（不写缓存、不发事件、不污染新会话）
//! ```
//!
//! 注意：`AttachmentDownloadHandle` 已克隆 `ApiClient` 与共享 `AuthSession`，下载 task**从不**
//! 触碰 `Core`。401 只在结果回到 worker 线程、且认证代次仍相同的情况下才走 core 的统一
//! `note_net_error` 出口（清 token/停同步/发 `AuthRequired`）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc as tokio_mpsc, watch};

use super::*;

use pod_core::runtime::AttachmentDownloadHandle;

/// 下载任务完成后的去向。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DownloadPurpose {
    /// 解码为图片 → [`WorkerEvent::AttachmentReady`]（失败 → `AttachmentFailed`）。
    Decode,
    /// 图片查看器顶栏「保存」：保存到下载目录 → `AttachmentSaved`（无进度/取消按钮）。
    Save {
        /// 显示名（保存前由 `crate::attachments::save_attachment` 净化；同名不覆盖）。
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

impl DownloadPurpose {
    /// 取消令牌键：按用途分开，同一 file_id 的下载与预览互不干扰。
    fn cancel_key(&self, file_id: &str) -> String {
        let prefix = match self {
            Self::Decode => "decode",
            Self::Save { .. } => "save",
            Self::Download { .. } => "download",
            Self::Preview { .. } => "preview",
        };
        format!("{prefix}:{file_id}")
    }

    /// 只有文件卡片下载按钮需要把进度发回 UI（预览不混用下载圆环）。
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
    /// 用户取消或登出/清缓存触发的取消。
    Cancelled,
}

/// 投递给下载 task 的任务。
pub(super) struct DownloadJob {
    /// worker 内单调任务号（清理取消令牌用）。
    job_id: u64,
    /// 协议文件 id（32 位小写 hex；提交前已校验）。
    file_id: String,
    /// 完成后怎么处理字节。
    purpose: DownloadPurpose,
    /// 短锁时准备的锁外下载句柄（含捕获的认证代次）。
    handle: AttachmentDownloadHandle,
    /// 提交任务时的附件缓存代次（`WorkerConfig::download_epoch` 的快照）。
    cache_epoch: u64,
    /// 发起该下载命令的全局 request id（D-06：进度回执身份）。
    request_id: u64,
    /// 取消令牌；worker 收到取消命令 / 登出 / 清缓存时置 true。
    cancel: watch::Receiver<bool>,
}

/// 下载 task回传的结果（经 mpsc；worker 主循环非阻塞轮询）。
pub(super) struct DownloadResult {
    job_id: u64,
    file_id: String,
    purpose: DownloadPurpose,
    /// 下载句柄捕获的认证代次（`AuthSession::generation`）。
    generation: u64,
    /// 提交任务时的附件缓存代次。
    cache_epoch: u64,
    /// 发起该下载命令的全局 request id（D-06：结束回执清理匹配）。
    request_id: u64,
    /// 下载结局。
    outcome: DownloadOutcome,
}

/// 下载 task → worker 的非阻塞消息：进度（仅文件卡片下载）或最终结果。
pub(super) enum DownloadUpdate {
    /// 已收到 `received` 字节；`total` 未知时为 `None`。
    Progress {
        /// 协议文件 id。
        file_id: String,
        /// 已收字节。
        received: u64,
        /// 总字节（Content-Length；未知为 None）。
        total: Option<u64>,
        /// 发起该下载的命令 request id（D-06 进度回执匹配）。
        request_id: u64,
    },
    /// 任务结束（成功/失败/取消）。
    Done(DownloadResult),
}

struct CancelEntry {
    job_id: u64,
    sender: watch::Sender<bool>,
    cancelled: bool,
}

/// 任务完成时取消令牌的归宿。
enum Completion {
    /// 仍是当前任务：`cancelled` 表示取消信号在结果落地前已到达。
    Current { cancelled: bool },
    /// 已被同一用途+file_id 的新任务取代（旧结果必须丢弃，不发旧事件）。
    Superseded,
}

/// 附件下载器句柄：`jobs` 发给下载 task，`updates` 由 worker 主循环非阻塞轮询，
/// `cancels` 保存每个任务（按用途+file_id）的取消信号。
pub(super) struct Downloads {
    /// `None` = 已关闭（`finish` 后不再接收新任务；下载 task做完当前任务即退出）。
    jobs: Option<tokio_mpsc::UnboundedSender<DownloadJob>>,
    updates: Receiver<DownloadUpdate>,
    next_job_id: AtomicU64,
    cancels: Arc<Mutex<HashMap<String, CancelEntry>>>,
}

impl Downloads {
    /// 在同一 worker 网络 runtime 上启动下载任务（handle.spawn，不另建线程/runtime）。
    pub(super) fn spawn(runtime: &tokio::runtime::Handle) -> Self {
        let (job_tx, job_rx) = tokio_mpsc::unbounded_channel::<DownloadJob>();
        let (update_tx, update_rx) = mpsc::channel::<DownloadUpdate>();
        runtime.spawn(async move {
            downloader_loop(job_rx, update_tx).await;
        });
        Self {
            jobs: Some(job_tx),
            updates: update_rx,
            next_job_id: AtomicU64::new(0),
            cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 投递一个下载任务（非阻塞）；返回任务号。下载器已关闭/线程已退出时返回可读错误。
    pub(super) fn submit(
        &mut self,
        file_id: String,
        purpose: DownloadPurpose,
        handle: AttachmentDownloadHandle,
        cache_epoch: u64,
        request_id: u64,
    ) -> Result<u64, String> {
        let job_id = self.next_job_id.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel_key = purpose.cancel_key(&file_id);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        if let Ok(mut cancels) = self.cancels.lock()
            && let Some(old) = cancels.insert(
                cancel_key.clone(),
                CancelEntry {
                    job_id,
                    sender: cancel_tx,
                    cancelled: false,
                },
            )
        {
            // 同一用途+file_id 的旧任务被新任务取代 → 中止旧任务。
            let _ = old.sender.send(true);
        }
        let jobs = self
            .jobs
            .as_ref()
            .ok_or_else(|| "下载器已关闭".to_owned())?;
        let job = DownloadJob {
            job_id,
            file_id,
            purpose,
            handle,
            cache_epoch,
            request_id,
            cancel: cancel_rx,
        };
        if jobs.send(job).is_err() {
            if let Ok(mut cancels) = self.cancels.lock()
                && cancels
                    .get(&cancel_key)
                    .is_some_and(|entry| entry.job_id == job_id)
            {
                cancels.remove(&cancel_key);
            }
            return Err("附件下载线程已退出".to_owned());
        }
        Ok(job_id)
    }

    /// 非阻塞取一条进度/结果。
    pub(super) fn try_recv(&self) -> Option<DownloadUpdate> {
        self.updates.try_recv().ok()
    }

    /// 取消某文件卡片的下载任务（只影响 Download 用途）。
    pub(super) fn cancel_download(&self, file_id: &str) {
        self.cancel_key(&format!("download:{file_id}"));
    }

    /// 取消某附件的预览加载任务（只影响 Preview 用途）。
    pub(super) fn cancel_preview(&self, file_id: &str) {
        self.cancel_key(&format!("preview:{file_id}"));
    }

    /// 取消所有在途/排队的下载（登出、换服、清缓存、清空本机数据、退出）。
    pub(super) fn cancel_all(&self) {
        if let Ok(mut cancels) = self.cancels.lock() {
            for entry in cancels.values_mut() {
                entry.cancelled = true;
                let _ = entry.sender.send(true);
            }
        }
    }

    fn cancel_key(&self, key: &str) {
        if let Ok(mut cancels) = self.cancels.lock()
            && let Some(entry) = cancels.get_mut(key)
        {
            entry.cancelled = true;
            let _ = entry.sender.send(true);
        }
    }

    /// 任务结束：仅当映射仍是本任务时移除取消令牌，并报告是否已被取消/取代。
    fn complete(&self, job_id: u64, key: &str) -> Completion {
        if let Ok(mut cancels) = self.cancels.lock()
            && cancels.get(key).is_some_and(|entry| entry.job_id == job_id)
        {
            let cancelled = cancels.remove(key).is_some_and(|entry| entry.cancelled);
            return Completion::Current { cancelled };
        }
        Completion::Superseded
    }

    /// 关闭任务入口（丢弃 sender；下载 task做完当前任务后自然退出）。
    ///
    /// 不 join：退出路径不能等待网络；结果通道随 worker 一起丢弃。
    pub(super) fn close(&mut self) {
        self.cancel_all();
        self.jobs.take();
    }
}

/// 下载任务主循环：串行处理任务；任务在 worker 的网络 runtime 上，共用同一个 reqwest Client。
async fn downloader_loop(
    mut jobs: tokio_mpsc::UnboundedReceiver<DownloadJob>,
    updates: Sender<DownloadUpdate>,
) {
    while let Some(job) = jobs.recv().await {
        let DownloadJob {
            job_id,
            file_id,
            purpose,
            handle,
            cache_epoch,
            request_id,
            cancel,
        } = job;
        let generation = handle.generation();
        let outcome = if *cancel.borrow() {
            DownloadOutcome::Cancelled
        } else {
            let progress_enabled = purpose.emits_progress();
            let progress_tx = updates.clone();
            let progress_file = file_id.clone();
            let job_file = file_id.clone();
            let mut cancel = cancel;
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

            // 进度节流：有总大小时每 1% 发一次；未知总大小时每 256 KiB 发一次。
            let last_percent = AtomicI64::new(-2);
            let last_unknown = AtomicU64::new(u64::MAX);
            let on_progress = move |received: u64, total: Option<u64>| {
                if !progress_enabled {
                    return;
                }
                let show = match total {
                    Some(total) if total > 0 => {
                        let percent =
                            ((u128::from(received.min(total)) * 100) / u128::from(total)) as i64;
                        last_percent.swap(percent, Ordering::Relaxed) != percent
                    }
                    _ => {
                        let previous = last_unknown.swap(received, Ordering::Relaxed);
                        previous == u64::MAX || received.saturating_sub(previous) >= 256 * 1024
                    }
                };
                if show {
                    let _ = progress_tx.send(DownloadUpdate::Progress {
                        file_id: progress_file.clone(),
                        received,
                        total,
                        request_id,
                    });
                }
            };
            let download = handle.download_with_progress(&job_file, &on_progress);
            tokio::pin!(download);
            tokio::select! {
                biased;
                _ = &mut cancelled => DownloadOutcome::Cancelled,
                result = &mut download => match result {
                    Ok(bytes) => DownloadOutcome::Success(bytes),
                    Err(error) => DownloadOutcome::Failed(error),
                },
            }
        };
        if updates
            .send(DownloadUpdate::Done(DownloadResult {
                job_id,
                file_id,
                purpose,
                generation,
                cache_epoch,
                request_id,
                outcome,
            }))
            .is_err()
        {
            // worker 已退出：结果无人接收，任务结束。
            break;
        }
    }
}

impl Worker {
    /// 非阻塞排空附件下载进度与结果（主循环在命令排空后、`pump_core_events` 之前调用）。
    pub(super) fn poll_download_results(&mut self) {
        while let Some(update) = self.downloads.try_recv() {
            match update {
                DownloadUpdate::Progress {
                    file_id,
                    received,
                    total,
                    request_id,
                } => {
                    if self.logged_in {
                        self.emit(WorkerEvent::AttachmentProgress {
                            file_id,
                            received,
                            total,
                            request_id,
                        });
                    }
                }
                DownloadUpdate::Done(mut result) => {
                    let cancel_key = result.purpose.cancel_key(&result.file_id);
                    match self.downloads.complete(result.job_id, &cancel_key) {
                        Completion::Superseded => {
                            crate::info!(
                                "worker",
                                "附件下载旧任务结果已丢弃（被新任务取代）：{}",
                                result.file_id
                            );
                        }
                        Completion::Current { cancelled } => {
                            // 完整字节已收到，但保存前取消/登出/清缓存已到：按取消处理，
                            // 不写缓存/下载目录、不发失败提示，只清 UI 下载态。
                            if cancelled {
                                result.outcome = DownloadOutcome::Cancelled;
                            }
                            self.apply_download_result(result);
                        }
                    }
                }
            }
        }
    }

    /// 开始一次锁外附件下载：校验 fileId → 短锁 `begin_attachment_download` → 投递下载 task。
    ///
    /// 立即返回（不等待网络）；失败按用途发事件：Decode → `AttachmentFailed`；
    /// Save → `Notice`；Download → `AttachmentDownloadFailed`；Preview → `AttachmentPreviewFailed`。
    pub(super) fn start_attachment_download(&mut self, file_id: &str, purpose: DownloadPurpose) {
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
        if let Err(error) = self.downloads.submit(
            file_id.to_owned(),
            purpose.clone(),
            handle,
            cache_epoch,
            self.event_request_id,
        ) {
            self.emit_download_failure(
                file_id,
                &purpose,
                &format!("附件下载失败：{error}"),
                self.event_request_id,
            );
        }
    }

    /// 一条下载结果回到 worker 线程：校验代次 → 写缓存/解码/保存/预览，或按当前代次结算错误。
    fn apply_download_result(&mut self, result: DownloadResult) {
        let DownloadResult {
            job_id: _,
            file_id,
            purpose,
            generation,
            cache_epoch,
            request_id,
            outcome,
        } = result;
        // 1) 退出/未登录：结果丢弃（退出时下载 task的结果无人接收；这里覆盖登出后的残留）。
        if self.signal.shutdown() || !self.logged_in {
            crate::info!("worker", "附件下载结果已丢弃（已退出/未登录）：{file_id}");
            return;
        }
        // 2) 缓存代次已变（UI 清缓存/登出/换服 bump）：不写旧缓存、不发事件。
        if self.config.download_epoch.load(Ordering::SeqCst) != cache_epoch {
            crate::info!("worker", "附件下载结果已丢弃（缓存代次已变）：{file_id}");
            return;
        }
        // 3) 认证代次已变（登出/换服/重登/401）：静默丢弃，不污染新会话。
        let generation_current = self
            .core
            .as_ref()
            .is_some_and(|core| core.attachment_generation_is_current(generation));
        if !generation_current {
            crate::info!("worker", "附件下载结果已丢弃（认证代次已变）：{file_id}");
            return;
        }
        match outcome {
            DownloadOutcome::Success(bytes) => {
                // 写缓存 + LRU 淘汰（与旧同步路径同序：先缓存，再解码/保存/预览）。
                self.cache_attachment_bytes(&file_id, &bytes);
                match purpose {
                    DownloadPurpose::Decode => self.emit_decoded_attachment(&file_id, &bytes),
                    DownloadPurpose::Save { name } => {
                        self.save_attachment_bytes(&file_id, &name, &bytes, request_id);
                    }
                    DownloadPurpose::Download { name } => {
                        if let Err(error) =
                            self.save_attachment_result(&file_id, &name, &bytes, request_id)
                        {
                            self.emit(WorkerEvent::AttachmentDownloadFailed {
                                file_id,
                                error,
                                request_id,
                            });
                        }
                    }
                    DownloadPurpose::Preview { mime, .. } => {
                        self.emit_attachment_preview(&file_id, &mime, &bytes);
                    }
                }
            }
            DownloadOutcome::Cancelled => match purpose {
                DownloadPurpose::Download { .. } => {
                    self.emit(WorkerEvent::AttachmentDownloadCancelled {
                        file_id,
                        request_id,
                    });
                }
                DownloadPurpose::Preview { .. } => {
                    self.emit(WorkerEvent::AttachmentPreviewCancelled { file_id });
                }
                DownloadPurpose::Decode | DownloadPurpose::Save { .. } => {}
            },
            DownloadOutcome::Failed(error) => {
                // 仅当前代次走 core 统一错误出口：401 → 清 token/停同步/发 AuthRequired；
                // 其它非 401 → Event::Error(scope="net.attachment")（与旧路径一致）。
                let handled = self.core.as_mut().is_some_and(|core| {
                    core.finish_attachment_download_error(generation, "net.attachment", &error)
                });
                if !handled {
                    return;
                }
                let text = format!("附件下载失败：{error}");
                self.emit_download_failure(&file_id, &purpose, &text, request_id);
            }
        }
    }

    /// 按用途发下载失败事件（与旧同步路径文案一致）。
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

    /// 取消文件卡片下载（用户点 `||`）。
    pub(super) fn handle_cancel_attachment_download(&self, file_id: &str) {
        self.downloads.cancel_download(file_id);
    }

    /// 取消预览加载（关闭阅读器等）。
    pub(super) fn handle_cancel_attachment_preview(&self, file_id: &str) {
        self.downloads.cancel_preview(file_id);
    }

    /// 取消全部在途/排队下载（登出/换服/清缓存/清空本机数据）。
    pub(super) fn handle_cancel_all_downloads(&self) {
        self.downloads.cancel_all();
    }
}
