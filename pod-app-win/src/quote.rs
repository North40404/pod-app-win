//! H5 会话增强：引用目标的 host-only 派生（摘要/解析/临时 jump 状态）。
//!
//! 引文不落库、不进协议/FFI/通知：仅从当页 `Message` 或内存 quote cache 派生 80 scalar
//! 摘要；找不到/目标非法显示「原文不可用」。所有缓存都仅在进程内存。

use std::collections::HashMap;

use crate::demo::{ConversationId, DeliveryState, Message, Role};

/// 引用摘要最多显示 Unicode scalar 数（Rust char；不能按 UTF-16 长度/字节截断）。
pub const QUOTE_PREVIEW_MAX_CHARS: usize = 80;

/// 输入区/右键选中的引用目标（仅 messageId + seq；UI 内存，不持久化）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuoteTarget {
    pub message_id: String,
    pub seq: i64,
}

/// 引用块派生预览：有原文时 sender/time + summary；不可得时只有 `原文不可用`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotePreview {
    pub sender: String,
    pub time: String,
    pub summary: String,
    pub available: bool,
    /// 点击引用块是否可发起 jump（本地/远端）；原文不可用且无 seq 时不可点。
    pub can_jump: bool,
}

/// 窗口外引用上下文的临时只读视图（不并入主窗口 messages / DB）。
#[derive(Clone, Debug, Default)]
pub struct QuoteJump {
    pub view_id: ConversationId,
    pub target_message_id: String,
    pub target_seq: i64,
    pub loading: bool,
    /// 临时窗口消息（seq 升序）；loading/失败时为空。
    pub messages: Vec<Message>,
    pub target_found: bool,
    pub after_loaded: bool,
    pub after_error_code: Option<String>,
    pub error: Option<String>,
}

/// 引用原文缓存键：`(conversationId, messageId)`（仅内存；窗口替换/切换/登出清）。
pub type QuoteCacheKey = (ConversationId, String);

/// 是否提供「引用」入口：Synced + messageId 非空 + seq>0；system 消息无气泡不提供。
#[must_use]
pub fn quote_target_of(message: &Message) -> Option<QuoteTarget> {
    if message.delivery != DeliveryState::Synced || message.role == Role::System || message.seq <= 0
    {
        return None;
    }
    let message_id = message
        .message_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    Some(QuoteTarget {
        message_id: message_id.to_owned(),
        seq: message.seq,
    })
}

/// 空白折叠（所有 Unicode 空白序列→单个空格并 trim）；不压缩中文正文。
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_scalars(text: &str) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(QUOTE_PREVIEW_MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// 从原文派生 80 scalar 摘要（host-only）：正文优先（空白折叠）；纯附件用 H2 风格摘要；
/// 都空则返回 None（调用方按「原文不可用」兜底）。
#[must_use]
pub fn quote_summary_of(message: &Message) -> Option<String> {
    let text = collapse_whitespace(&message.text);
    if !text.is_empty() {
        return Some(truncate_scalars(&text));
    }
    let names: Vec<&str> = message
        .attachments
        .iter()
        .map(|item| item.name.trim())
        .collect();
    if names.is_empty() {
        return None;
    }
    let first = if names[0].is_empty() {
        "未命名文件"
    } else {
        names[0]
    };
    let base = if names.len() == 1 {
        format!("[附件] {first}")
    } else {
        format!("[附件] {first} 等 {} 个文件", names.len())
    };
    Some(truncate_scalars(&base))
}

/// 引用块解析：① 主窗口 messageId 主匹配 + seq 二次校验；② 内存 cache；③ 未命中
/// 「原文不可用」（有合法 seq 仍可点 jump）；④ SYSTEM/非 Synced 目标不改用其摘要。
#[must_use]
pub fn resolve_quote(
    message: &Message,
    conversation_id: ConversationId,
    window: &[Message],
    cache: &HashMap<QuoteCacheKey, Message>,
) -> Option<QuotePreview> {
    let reply_id = message
        .reply_to_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    if reply_id.is_none() && message.reply_to_seq.is_none() {
        return None;
    }
    let seq = message.reply_to_seq;
    let can_jump_seq = seq.is_some_and(|value| value > 0);
    let reply_id = match reply_id {
        Some(id) => id,
        None => {
            return Some(QuotePreview {
                sender: String::new(),
                time: String::new(),
                summary: "原文不可用".to_owned(),
                available: false,
                can_jump: false,
            });
        }
    };
    let matches = |candidate: &Message| {
        candidate.message_id.as_deref() == Some(reply_id)
            && seq.is_none_or(|expected| candidate.seq == expected)
    };
    let target = window
        .iter()
        .find(|candidate| matches(candidate))
        .or_else(|| {
            cache
                .get(&(conversation_id, reply_id.to_owned()))
                .filter(|candidate| matches(candidate))
        });
    let Some(target) = target else {
        return Some(QuotePreview {
            sender: String::new(),
            time: String::new(),
            summary: "原文不可用".to_owned(),
            available: false,
            can_jump: can_jump_seq,
        });
    };
    if target.delivery != DeliveryState::Synced || target.role == Role::System {
        return Some(QuotePreview {
            sender: String::new(),
            time: String::new(),
            summary: "原文不可用".to_owned(),
            available: false,
            can_jump: false,
        });
    }
    match quote_summary_of(target) {
        Some(summary) => Some(QuotePreview {
            sender: target.author.clone(),
            time: target.at.clone(),
            summary,
            available: true,
            can_jump: true,
        }),
        None => Some(QuotePreview {
            sender: String::new(),
            time: String::new(),
            summary: "原文不可用".to_owned(),
            available: false,
            can_jump: true,
        }),
    }
}

/// 输入区引用预览：从选中的 QuoteTarget 按 ① 主窗口 ② cache 解析，显示 sender/time/摘要。
/// 目标不可得时返回 None（输入区仍显示 messageId/seq 的轻量「原文不可用」不可取消行）。
#[must_use]
pub fn quote_preview_for_target(
    target: &QuoteTarget,
    conversation_id: ConversationId,
    window: &[Message],
    cache: &HashMap<QuoteCacheKey, Message>,
) -> Option<QuotePreview> {
    let matches = |candidate: &Message| {
        candidate.message_id.as_deref() == Some(target.message_id.as_str())
            && (target.seq <= 0 || candidate.seq == target.seq)
    };
    let target_message = window
        .iter()
        .find(|candidate| matches(candidate))
        .or_else(|| {
            cache
                .get(&(conversation_id, target.message_id.clone()))
                .filter(|candidate| matches(candidate))
        })?;
    if target_message.delivery != DeliveryState::Synced || target_message.role == Role::System {
        return None;
    }
    let summary = quote_summary_of(target_message)?;
    Some(QuotePreview {
        sender: target_message.author.clone(),
        time: target_message.at.clone(),
        summary,
        available: true,
        can_jump: true,
    })
}

/// 给一页消息预先填充引用预览（先读窗口快照再写回，避免借用冲突）。
pub fn enrich_quotes(
    messages: &mut [Message],
    conversation_id: ConversationId,
    cache: &HashMap<QuoteCacheKey, Message>,
) {
    let previews: Vec<Option<QuotePreview>> = messages
        .iter()
        .map(|message| resolve_quote(message, conversation_id, messages, cache))
        .collect();
    for (message, preview) in messages.iter_mut().zip(previews) {
        message.quote_preview = preview;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::AttachmentView;

    fn source(seq: i64, id: &str, text: &str) -> Message {
        Message {
            role: Role::Agent,
            author: "小助手".to_owned(),
            at: "10:05".to_owned(),
            text: text.to_owned(),
            divider: None,
            media: None,
            attachments: Vec::new(),
            mentions: Vec::new(),
            seq,
            delivery: DeliveryState::Synced,
            client_msg_id: None,
            message_id: Some(id.to_owned()),
            reply_to_id: None,
            reply_to_seq: None,
            quote_preview: None,
        }
    }

    #[test]
    fn summary_collapses_whitespace_truncates_80_scalars_and_attachment_only() {
        assert_eq!(
            quote_summary_of(&source(1, "m1", "  第一行\n\t第二行  ")).as_deref(),
            Some("第一行 第二行")
        );
        let exact = "字".repeat(80);
        assert_eq!(
            quote_summary_of(&source(1, "m1", &exact)).as_deref(),
            Some(exact.as_str())
        );
        let long = format!("{}　尾", "字".repeat(80));
        let got = quote_summary_of(&source(1, "m1", &long)).unwrap();
        assert_eq!(got.chars().count(), 81);
        assert!(got.ends_with('…'));

        let mut attach = source(1, "m1", " \n\t ");
        attach.attachments = vec![AttachmentView::new("f1", "text/plain", "照片.jpg", 1, None)];
        assert_eq!(
            quote_summary_of(&attach).as_deref(),
            Some("[附件] 照片.jpg")
        );
        attach
            .attachments
            .push(AttachmentView::new("f2", "image/png", "b.png", 1, None));
        assert_eq!(
            quote_summary_of(&attach).as_deref(),
            Some("[附件] 照片.jpg 等 2 个文件")
        );
        attach.attachments[0].name = "  ".to_owned();
        assert_eq!(
            quote_summary_of(&attach).as_deref(),
            Some("[附件] 未命名文件 等 2 个文件")
        );
        assert_eq!(quote_summary_of(&source(1, "m1", " \n ")), None);
    }

    #[test]
    fn resolve_uses_window_then_cache_and_unavailable_fallbacks() {
        let target = source(5, "m5", "原始原文");
        let cache = HashMap::new();
        let mut reply = source(8, "m8", "回复");
        reply.reply_to_id = Some("m5".to_owned());
        reply.reply_to_seq = Some(5);
        let resolved = resolve_quote(&reply, 1, &[target.clone(), reply.clone()], &cache).unwrap();
        assert!(resolved.available);
        assert_eq!(resolved.summary, "原始原文");
        assert_eq!(resolved.sender, "小助手");
        assert_eq!(resolved.time, "10:05");
        assert!(resolved.can_jump);

        let unavailable = resolve_quote(&reply, 1, &[reply.clone()], &cache).unwrap();
        assert!(!unavailable.available);
        assert_eq!(unavailable.summary, "原文不可用");
        assert!(unavailable.can_jump, "有 seq 的未命中仍可远端 jump");

        let mut cache = HashMap::new();
        cache.insert((1, "m5".to_owned()), target.clone());
        assert!(
            resolve_quote(&reply, 1, &[reply.clone()], &cache)
                .unwrap()
                .available
        );

        let mut wrong_seq = reply.clone();
        wrong_seq.reply_to_seq = Some(6);
        let miss = resolve_quote(&wrong_seq, 1, &[target], &cache).unwrap();
        assert!(!miss.available);
        let mut no_seq = reply.clone();
        no_seq.reply_to_seq = None;
        no_seq.reply_to_id = Some("missing".to_owned());
        let unavailable = resolve_quote(&no_seq, 1, &[no_seq.clone()], &cache).unwrap();
        assert!(
            !unavailable.can_jump,
            "无 seq 的 legacy 未命中只显示不可点文本"
        );
    }

    #[test]
    fn quote_target_of_requires_synced_message_id_and_seq() {
        let mut message = source(3, "m3", "x");
        assert!(quote_target_of(&message).is_some());
        message.delivery = DeliveryState::Pending;
        assert!(quote_target_of(&message).is_none());
        message.delivery = DeliveryState::Synced;
        message.seq = 0;
        assert!(quote_target_of(&message).is_none());
        message.seq = 1;
        message.role = Role::System;
        assert!(quote_target_of(&message).is_none());
    }
}
