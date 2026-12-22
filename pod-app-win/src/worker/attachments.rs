//! 附件：磁盘缓存 / 解码 / 事件 / 保存（task-89，desktop/03 §6/§8/§11；M4 §2.2 异步化）。
//!
//! 只含 `impl Worker` 方法块；`Worker` 结构、公开命令/事件与共享状态仍在 `worker.rs`。
//!
//! **M4 异步化**：网络下载不再在 worker 主循环里同步等待（旧 `fetch_attachment_bytes` 持
//! `Core` 跑 `run_op`，最长 10s 停泵）。现在：
//! - 缓存命中：本模块同步读缓存 → 解码/保存（不联网，原行为）；
//! - 未命中：`worker::downloads` 的后台线程用 `AttachmentDownloadHandle` 锁外下载；
//!   结果回到 worker 线程后由 `cache_attachment_bytes` 写缓存 + LRU，再走本模块的
//!   `emit_decoded_attachment` / `save_attachment_bytes`（事件与旧路径一致）。

use super::*;
use pod_core::runtime::SubscribeOrigin;

impl Worker {
    // ------------------------------------------------------------------
    // 附件（缓存 / 解码 / 保存；task-89，desktop/03 §6/§8/§11；M4 §2.2）
    // ------------------------------------------------------------------

    /// 附件磁盘缓存目录：`<data_dir>/cache/attachments`（core 提供路径公式）。
    pub(super) fn attachment_cache_dir(&self) -> PathBuf {
        pod_core::runtime::attachments_cache_dir(&self.config.data_dir)
    }

    /// 原子写附件缓存 + LRU 淘汰（失败只告警，不阻断本次展示/保存；不留半成品由
    /// `crate::attachments::write_cache` 的原子写保证）。
    pub(super) fn cache_attachment_bytes(&self, file_id: &str, bytes: &[u8]) {
        let cache_dir = self.attachment_cache_dir();
        if let Err(error) = crate::attachments::write_cache(&cache_dir, file_id, bytes) {
            crate::warn!("worker", "写附件缓存失败（本次仍展示）：{error}");
            return;
        }
        let report = crate::attachments::evict_cache(
            &cache_dir,
            crate::attachments::CACHE_MAX_BYTES,
            crate::attachments::CACHE_MAX_FILES,
        );
        if report.removed_files > 0 {
            crate::info!(
                "worker",
                "附件缓存 LRU 淘汰 {} 个（{} 字节）",
                report.removed_files,
                report.removed_bytes
            );
        }
    }

    /// 解码字节 → [`WorkerEvent::AttachmentReady`]（失败 → `AttachmentFailed`）。
    pub(super) fn emit_decoded_attachment(&self, file_id: &str, bytes: &[u8]) {
        match crate::attachments::decode_image(bytes) {
            Ok(image) => self.emit(WorkerEvent::AttachmentReady {
                file_id: file_id.to_owned(),
                image,
            }),
            Err(error) => self.emit(WorkerEvent::AttachmentFailed {
                file_id: file_id.to_owned(),
                error: format!("图片解码失败：{error}"),
            }),
        }
    }

    /// 把字节保存到 `Downloads\Pod`（同名不覆盖，自动追加 ` (n)`）→ `AttachmentSaved` / `Notice`。
    pub(super) fn save_attachment_bytes(
        &self,
        file_id: &str,
        name: &str,
        bytes: &[u8],
        request_id: u64,
    ) {
        if let Err(error) = self.save_attachment_result(file_id, name, bytes, request_id) {
            self.emit(WorkerEvent::Notice(error));
        }
    }

    /// 保存附件并发出 `AttachmentSaved`；失败只返回可读错误（由调用方按用途发事件）。
    pub(super) fn save_attachment_result(
        &self,
        file_id: &str,
        name: &str,
        bytes: &[u8],
        request_id: u64,
    ) -> Result<String, String> {
        let dir = self
            .download_save_dir
            .clone()
            .unwrap_or_else(crate::attachments::downloads_dir);
        match crate::attachments::save_attachment(&dir, name, bytes) {
            Ok(path) => {
                let path = path.display().to_string();
                self.emit(WorkerEvent::AttachmentSaved {
                    file_id: file_id.to_owned(),
                    path: path.clone(),
                    request_id,
                });
                Ok(path)
            }
            Err(error) => Err(format!("保存附件失败：{error}")),
        }
    }

    /// 旧测试/旧调用兼容入口：等同于 Explicit Decode。UI 用 with_origin 区分 auto/explicit。
    #[cfg(test)]
    pub(super) fn handle_download_attachment(&mut self, file_id: &str) {
        self.handle_download_attachment_with_origin(file_id, SubscribeOrigin::Explicit);
    }

    /// 下载 + 解码一张图片附件 → [`WorkerEvent::AttachmentReady`]（失败 → `AttachmentFailed`）。
    ///
    /// origin：可见图片 ensure_loaded→AutoPrefetch；点击/重试→Explicit。缓存命中同步返回
    /// （不联网，不进入调度器）；未命中订阅 core DownloadScheduler（Interactive）后立即返回。
    pub(super) fn handle_download_attachment_with_origin(
        &mut self,
        file_id: &str,
        origin: SubscribeOrigin,
    ) {
        if !pod_core::files::is_valid_file_id(file_id) {
            self.emit(WorkerEvent::AttachmentFailed {
                file_id: file_id.to_owned(),
                error: "附件 id 非法".to_owned(),
            });
            return;
        }
        if let Some(bytes) = crate::attachments::read_cache(&self.attachment_cache_dir(), file_id) {
            self.emit_decoded_attachment(file_id, &bytes);
            return;
        }
        self.start_attachment_download(file_id, DownloadPurpose::Decode, origin);
    }

    /// 保存附件到 `Downloads\Pod`（未缓存则先后台下载；同名不覆盖，自动追加 ` (n)`）。
    ///
    /// 缓存命中同步保存；未命中投递后台下载线程，完成后仍发 `AttachmentSaved` / `Notice`。
    pub(super) fn handle_save_attachment(&mut self, file_id: &str, name: &str) {
        if !pod_core::files::is_valid_file_id(file_id) {
            self.emit(WorkerEvent::Notice("保存附件失败：附件 id 非法".to_owned()));
            return;
        }
        if let Some(bytes) = crate::attachments::read_cache(&self.attachment_cache_dir(), file_id) {
            self.save_attachment_bytes(file_id, name, &bytes, self.event_request_id);
            return;
        }
        self.start_attachment_download(
            file_id,
            DownloadPurpose::Save {
                name: name.to_owned(),
            },
            SubscribeOrigin::Explicit,
        );
    }

    /// 文件卡片下载图标：保存到下载目录，并回传进度（可取消）。
    ///
    /// 缓存命中同步保存；未命中走后台上传通道的 `Download` 用途。
    pub(super) fn handle_download_file_attachment(&mut self, file_id: &str, name: &str) {
        if !pod_core::files::is_valid_file_id(file_id) {
            self.emit(WorkerEvent::AttachmentDownloadFailed {
                file_id: file_id.to_owned(),
                error: "下载附件失败：附件 id 非法".to_owned(),
                request_id: self.event_request_id,
            });
            return;
        }
        if let Some(bytes) = crate::attachments::read_cache(&self.attachment_cache_dir(), file_id) {
            if let Err(error) =
                self.save_attachment_result(file_id, name, &bytes, self.event_request_id)
            {
                self.emit(WorkerEvent::AttachmentDownloadFailed {
                    file_id: file_id.to_owned(),
                    error,
                    request_id: self.event_request_id,
                });
            }
            return;
        }
        self.start_attachment_download(
            file_id,
            DownloadPurpose::Download {
                name: name.to_owned(),
            },
            SubscribeOrigin::Explicit,
        );
    }

    /// 主体点击预览：缓存命中 → 直接发文本；未命中 → 下载到缓存并打开阅读器。
    pub(super) fn handle_load_attachment_preview(
        &mut self,
        file_id: &str,
        name: &str,
        mime: &str,
        size: i64,
    ) {
        if !pod_core::files::is_valid_file_id(file_id) {
            self.emit(WorkerEvent::AttachmentPreviewFailed {
                file_id: file_id.to_owned(),
                error: "加载预览失败：附件 id 非法".to_owned(),
            });
            return;
        }
        if !crate::attachments::is_previewable(mime, name) {
            self.emit(WorkerEvent::AttachmentPreviewFailed {
                file_id: file_id.to_owned(),
                error: "此类型暂不支持预览，请点击下载按钮".to_owned(),
            });
            return;
        }
        if size > crate::attachments::PREVIEW_MAX_BYTES as i64 {
            self.emit(WorkerEvent::AttachmentPreviewFailed {
                file_id: file_id.to_owned(),
                error: "文件过大，请下载后查看".to_owned(),
            });
            return;
        }
        if let Some(bytes) = crate::attachments::read_cache(&self.attachment_cache_dir(), file_id) {
            self.emit_attachment_preview(file_id, mime, &bytes);
            return;
        }
        self.start_attachment_download(
            file_id,
            DownloadPurpose::Preview {
                name: name.to_owned(),
                mime: mime.to_owned(),
            },
            SubscribeOrigin::Explicit,
        );
    }

    /// 预览字节 → `AttachmentPreviewReady`（UTF-8 文本，去 BOM；超限给出可读错误）。
    pub(super) fn emit_attachment_preview(&self, file_id: &str, _mime: &str, bytes: &[u8]) {
        if bytes.len() > crate::attachments::PREVIEW_MAX_BYTES {
            self.emit(WorkerEvent::AttachmentPreviewFailed {
                file_id: file_id.to_owned(),
                error: "文件过大，请下载后查看".to_owned(),
            });
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned();
        self.emit(WorkerEvent::AttachmentPreviewReady {
            file_id: file_id.to_owned(),
            text,
        });
    }
}
