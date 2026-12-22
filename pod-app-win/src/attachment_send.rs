//! 聊天附件发送（Phase C · 附件第一批）：Windows 宿主共享的待发区视图与发送门。
//!
//! 这里是**纯数据/纯函数**：worker 负责上传调度与网络，UI 只读快照并显示；发送门是唯一
//! 判定「待发附件是否全部 Ready、可附带哪些快照」的地方，避免状态行、Enter 与 `send_draft` 三处
//! 各写一套状态判断（task-58：发送按钮始终可点，只回传点击，统一进 `send_draft`）。上传队列/并发/429 暂停完全复用 `pod_core::runtime::UploadScheduler`。

use pod_core::net::AttachmentUsage;
use pod_core::protocol::types::MessageAttachment;
use pod_core::runtime::AttachmentLimitsSnapshot;

use crate::demo::ConversationId;

/// 待发附件状态（UI 呈现用的最终快照；Cancelled 内部 tombstone 不进入快照）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadItemState {
    /// 已入调度队列，等待 permit（可带 attempt）。
    Queued,
    /// 获得 permit，正在流式上传（bytes_sent / total_bytes）。
    Uploading,
    /// 上传 200，有 attachment + expires_at_ms，可发送。
    Ready,
    /// 上传失败；error_message / retryable 给出后续动作。
    Failed,
    /// upload 200 后超过 expiresAt；禁止发送，只能移除后重新选择。
    Expired,
    /// 用户取消/移除（只在 worker 内部短暂存在；快照不含）。
    Cancelled,
}

impl UploadItemState {
    /// 是否仍处于可发送前的活跃态（用于 10 条计数）。
    #[must_use]
    pub const fn counts_toward_limit(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Uploading | Self::Ready | Self::Failed | Self::Expired
        )
    }
}

/// 单个待发附件的 UI 快照（worker → reducer → UI；按 upload_id 升序即选择顺序）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadItemView {
    /// worker 内单调 logical upload id（发送顺序/操作身份）。
    pub upload_id: u64,
    /// 所属会话视图 id。
    pub view_id: ConversationId,
    /// 协议会话 id（发送时用；快照仅排障）。
    pub protocol_id: String,
    /// 显示名（file_name；成功后用服务端回显的 name）。
    pub display_name: String,
    /// 选中时文件大小（字节）。
    pub total_bytes: u64,
    /// 已发送字节（仅 Uploading 有意义；单调 0..=total）。
    pub bytes_sent: u64,
    /// 当前状态。
    pub state: UploadItemState,
    /// Ready 时上传 200 返回的附件快照；发送时只用其中的 id/kind（请求只序列化引用）。
    pub attachment: Option<MessageAttachment>,
    /// Ready 的本地到期时间（毫秒；从响应 createdAt/expiresAt 相对值换算）。
    pub expires_at_ms: Option<i64>,
    /// 当前 attempt（首次 1；429 自动重排/手动重试递增）。
    pub attempt: u32,
    /// 失败机读 code（成功/无错误为空）。
    pub error_code: Option<String>,
    /// 失败可读文案。
    pub error_message: Option<String>,
    /// 失败后是否显示「重试」。
    pub retryable: bool,
}

/// 待发区状态（每会话列表 + 全局 limits/usage 快照）。
#[derive(Clone, Debug, Default)]
pub struct AttachmentUploadState {
    /// 所有会话的活跃待发项（不含 Cancelled；顺序不保证，按 upload_id 看作选择序）。
    pub items: Vec<UploadItemView>,
    /// 当前 core 缓存的上传限制（无服务端值时为协议默认）。
    pub limits: AttachmentLimitsSnapshot,
    /// 当前 core 缓存的账号附件 usage（未刷新时为全 0）。
    pub usage: AttachmentUsage,
}

impl AttachmentUploadState {
    /// 某会话的待发项（按 upload_id 升序 = 选择顺序）。
    #[must_use]
    pub fn for_conversation(&self, view_id: ConversationId) -> Vec<UploadItemView> {
        let mut items: Vec<UploadItemView> = self
            .items
            .iter()
            .filter(|item| item.view_id == view_id && item.state != UploadItemState::Cancelled)
            .cloned()
            .collect();
        items.sort_by_key(|item| item.upload_id);
        items
    }

    /// 选择/拖入/粘贴时的批次预检（只拦「明确超」；服务端 413 仍权威）。
    ///
    /// 返回 `Ok(existing_count)` 可继续；`Err(message)` = 整批拒绝，不改已有列表。
    /// - `new_sizes`: 本批文件大小（已知）；
    /// - `max_attachments`: maxAttachmentsPerMessage（默认 10）：本会话所有未发送项都计数；
    /// - 单文件 > fileMaxBytes → 整批拒绝（并点名第一超限文件）；
    /// - 有最新 usage（quota_bytes > 0）且 used+batch > quota → 整批拒绝；
    /// - `pending_count + new_count > max` → 整批拒绝。
    pub fn validate_new_batch(
        &self,
        view_id: ConversationId,
        new_sizes: &[u64],
    ) -> Result<usize, String> {
        let existing: Vec<UploadItemView> = self
            .items
            .iter()
            .filter(|item| item.view_id == view_id && item.state.counts_toward_limit())
            .cloned()
            .collect();
        let max_attachments = usize::try_from(self.limits.max_attachments_per_message).unwrap_or(0);
        if max_attachments == 0 {
            // 极端旧服务端/坏 limits 回退默认 10，避免 0 使所有选择被拦。
            if existing.len().saturating_add(new_sizes.len()) > 10 {
                return Err("每条消息最多 10 个附件".to_owned());
            }
        } else if existing.len().saturating_add(new_sizes.len()) > max_attachments {
            return Err(format!("每条消息最多 {max_attachments} 个附件"));
        }
        if let Some((index, _size)) = new_sizes
            .iter()
            .enumerate()
            .find(|(_, size)| **size > self.limits.file_max_bytes)
        {
            return Err(format!(
                "第 {} 个附件超过单文件上限（{}）",
                index + 1,
                format_bytes(self.limits.file_max_bytes)
            ));
        }
        let batch_total: u64 = new_sizes
            .iter()
            .fold(0_u64, |acc, size| acc.saturating_add(*size));
        let quota = self.usage.quota_bytes.max(0) as u64;
        let used = self.usage.used_bytes.max(0) as u64;
        if quota > 0 && used.saturating_add(batch_total) > quota {
            return Err(format!(
                "附件空间不足：已用 {} / 配额 {}",
                format_bytes(used),
                format_bytes(quota)
            ));
        }
        Ok(existing.len())
    }
}

/// 附件发送门结果（唯一判定：UI 状态行、Enter 与 `send_draft` 共用；发送按钮只回传点击，统一进 `send_draft`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachmentSendGate {
    /// 当前会话没有待发附件：走原纯文本发送路径。
    None,
    /// 全部 Ready（且未过期）：按选择顺序携带这些快照。
    Ready(Vec<MessageAttachment>),
    /// 存在未就绪/失败/过期项：发送被阻塞并给出原因（发送键仍可点，由 `send_draft` set_notice）。
    Blocked(String),
}

impl AttachmentSendGate {
    /// 是否允许发送（文本非空由调用方再与 `draft` 合并判定）。
    #[must_use]
    pub fn has_ready_attachments(&self) -> bool {
        matches!(self, Self::Ready(items) if !items.is_empty())
    }

    /// 发送门是否通过（None/Ready 都通过；Blocked 不通过）。
    #[must_use]
    pub fn permits_send(&self) -> bool {
        !matches!(self, Self::Blocked(_))
    }

    /// 未通过时的状态行/提示文案。
    #[must_use]
    pub fn block_reason(&self) -> Option<&str> {
        match self {
            Self::Blocked(reason) => Some(reason.as_str()),
            Self::None | Self::Ready(_) => None,
        }
    }

    /// Ready 时返回待发送快照（选择顺序）；其他情况为空。
    #[must_use]
    pub fn ready_attachments(&self) -> &[MessageAttachment] {
        match self {
            Self::Ready(items) => items,
            _ => &[],
        }
    }

    /// 发送前置条件（替换/扩展原 `can_send_draft`）：有文本或 Ready 附件、无在途发送、门通过。
    #[must_use]
    pub fn can_send(&self, draft: &str, send_in_flight: u32) -> bool {
        send_in_flight == 0
            && self.permits_send()
            && (!draft.trim().is_empty() || self.has_ready_attachments())
    }
}

/// 对当前会话待发项计算发送门；`now_ms` 用于把恰好到期的 Ready 项即时视为 Expired。
#[must_use]
pub fn attachment_send_gate(items: &[UploadItemView], now_ms: i64) -> AttachmentSendGate {
    let mut active: Vec<&UploadItemView> = items
        .iter()
        .filter(|item| item.state != UploadItemState::Cancelled)
        .collect();
    active.sort_by_key(|item| item.upload_id);
    if active.is_empty() {
        return AttachmentSendGate::None;
    }
    let expired = active.iter().any(|item| {
        item.state == UploadItemState::Expired
            || (item.state == UploadItemState::Ready
                && item.expires_at_ms.is_some_and(|expiry| expiry <= now_ms))
    });
    if expired {
        return AttachmentSendGate::Blocked("有附件已过期，请重新选择".to_owned());
    }
    if active
        .iter()
        .any(|item| item.state == UploadItemState::Failed)
    {
        return AttachmentSendGate::Blocked("有附件上传失败，请重试或移除".to_owned());
    }
    if active.iter().any(|item| {
        matches!(
            item.state,
            UploadItemState::Queued | UploadItemState::Uploading
        )
    }) {
        return AttachmentSendGate::Blocked("附件仍在上传，全部就绪后才能发送".to_owned());
    }
    let mut attachments = Vec::with_capacity(active.len());
    for item in active {
        let Some(attachment) = item.attachment.clone() else {
            return AttachmentSendGate::Blocked("附件状态异常，请移除后重新选择".to_owned());
        };
        attachments.push(attachment);
    }
    AttachmentSendGate::Ready(attachments)
}

/// 文件/配额大小显示（二进制 KiB/MiB/GiB；用 100 MiB 的精确 104,857,600 B 口径）。
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// 待发区本帧收集到的用户动作（绘制后统一发 worker 命令）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentAction {
    /// 取消 queued/uploading 上传。
    Cancel(u64),
    /// 重试失败项。
    Retry(u64),
    /// 移除项（Ready 时 best-effort DELETE）。
    Remove(u64),
}

#[cfg(test)]
mod tests {
    use super::*;
    use pod_core::net::AttachmentUsage;
    use pod_core::protocol::types::AttachmentKind;

    fn ready(id: u64, view_id: ConversationId, expires_at_ms: Option<i64>) -> UploadItemView {
        UploadItemView {
            upload_id: id,
            view_id,
            protocol_id: format!("c{view_id}"),
            display_name: format!("file-{id}.txt"),
            total_bytes: 100,
            bytes_sent: 100,
            state: UploadItemState::Ready,
            attachment: Some(MessageAttachment {
                kind: AttachmentKind::Chat,
                id: format!("{id:032x}"),
                name: format!("file-{id}.txt"),
                size: 100,
                mime: "text/plain".to_owned(),
                duration_ms: None,
            }),
            expires_at_ms,
            attempt: 1,
            error_code: None,
            error_message: None,
            retryable: false,
        }
    }

    #[test]
    fn gate_requires_all_ready_and_keeps_selection_order_not_completion_order() {
        let mut items = vec![ready(2, 1, Some(10_000)), ready(1, 1, Some(10_000))];
        assert_eq!(
            attachment_send_gate(&items, 100),
            AttachmentSendGate::Ready(vec![
                items[1].attachment.clone().unwrap(),
                items[0].attachment.clone().unwrap(),
            ]),
            "发送数组按 upload_id 升序 = 选择顺序，不是完成顺序"
        );
        assert!(attachment_send_gate(&items, 100).can_send("", 0));
        assert!(attachment_send_gate(&items, 100).can_send("hello", 0));
        assert!(!attachment_send_gate(&items, 100).can_send("", 1));

        items[0].state = UploadItemState::Queued;
        let gate = attachment_send_gate(&items, 100);
        assert!(matches!(&gate, AttachmentSendGate::Blocked(reason) if reason.contains("上传")));
        assert!(!gate.can_send("hello", 0), "上传中即使有文本也禁发");

        items[0].state = UploadItemState::Uploading;
        items[0].bytes_sent = 50;
        assert!(attachment_send_gate(&items, 100).block_reason().is_some());

        items[0].state = UploadItemState::Failed;
        assert!(
            matches!(attachment_send_gate(&items, 100), AttachmentSendGate::Blocked(ref r) if r.contains("失败"))
        );

        items[0] = ready(2, 1, Some(50));
        assert!(
            matches!(attachment_send_gate(&items, 100), AttachmentSendGate::Blocked(ref r) if r.contains("过期"))
        );
        assert!(attachment_send_gate(&items, 49).has_ready_attachments());
        assert!(matches!(
            attachment_send_gate(&items, 50),
            AttachmentSendGate::Blocked(_)
        ));

        assert_eq!(attachment_send_gate(&[], 100), AttachmentSendGate::None);
        assert!(!attachment_send_gate(&[], 100).can_send("", 0));
        assert!(attachment_send_gate(&[], 100).can_send("text", 0));
    }

    #[test]
    fn validate_new_batch_rejects_whole_batch_only_when_explicitly_over() {
        let mut state = AttachmentUploadState::default();
        assert_eq!(state.limits.max_attachments_per_message, 10);
        assert_eq!(state.limits.file_max_bytes, 104_857_600);
        for id in 1..=8 {
            state.items.push(ready(id, 1, None));
        }
        // 8 + 2 = 10 可；8 + 3 = 11 整批拒绝。
        assert_eq!(state.validate_new_batch(1, &[10, 20]), Ok(8));
        let error = state.validate_new_batch(1, &[10, 20, 30]).unwrap_err();
        assert!(error.contains("每条消息最多 10 个附件"), "{error}");
        // 别的会话不占本会话 10 条计数。
        assert_eq!(state.validate_new_batch(2, &[1; 10]), Ok(0));
        // 单文件超限：整批拒绝（不部分入队）。
        let error = state
            .validate_new_batch(2, &[state.limits.file_max_bytes + 1])
            .unwrap_err();
        assert!(error.contains("单文件上限"), "{error}");
        // quota 预检只在有最新 usage（quota_bytes>0）且明确超时拒绝。
        state.usage = AttachmentUsage {
            used_bytes: 900,
            quota_bytes: 1000,
            file_count: 1,
        };
        let error = state.validate_new_batch(2, &[101]).unwrap_err();
        assert!(error.contains("附件空间不足"), "{error}");
        assert_eq!(state.validate_new_batch(2, &[100]), Ok(0));
        state.usage = AttachmentUsage::default();
        assert_eq!(
            state.validate_new_batch(2, &[state.limits.file_max_bytes]),
            Ok(0),
            "无 usage 缓存时不能凭默认 quota 阻断（服务端 413 权威）"
        );
    }

    #[test]
    fn format_bytes_uses_binary_units_and_exact_100_mib() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(104_857_600), "100.0 MiB");
        assert_eq!(format_bytes(1_073_741_824), "1.0 GiB");
    }
}
