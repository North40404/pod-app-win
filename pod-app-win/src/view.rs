//! `pod-core` 本地库行 → UI 视图模型的只读投射（P2-B1 数据接线）。
//!
//! 职责边界（`desktop/01` §7.4：UI 不保留业务权威副本）：
//! - 视图 id：协议会话 id（`c{n}`/`g{n}`）→ 稳定 `u64`（[`view_id`]，重启/刷新不变）；
//! - 会话摘要：[`conversation`]（只含列表字段，消息窗口由 app 单独装载）；
//! - 消息：[`message`]（`MessageRow` → 气泡视图，含投递状态/幂等键/`seq`）；
//! - 附件：[`attachments`]（协议 `MessageAttachment` → 视图附件：图片缩略图 / 文件卡片）。
//! - 时间：毫秒墙钟 → `HH:MM`（**UTC**；P2-B1 不引入时区依赖，相对时间按 `desktop/01` §6 后续补）。
//!
//! 本模块是**纯函数**投射，不做 I/O、不调用 core、不改状态，便于单测。

use pod_core::db::{self, MessageRow, MessageState};
use pod_core::protocol::types::{ConversationType, MemberRef, MessageAttachment, SenderKind};

use crate::demo::{AttachmentView, Conversation, ConversationKind, DeliveryState, Message, Role};

/// 视图 id 偏移：`g{n}`（群）与未知前缀放进不同区段，避免与 `c{n}` 冲突。
pub const VIEW_ID_GROUP_OFFSET: u64 = 10_000_000;
/// 视图 id 偏移：未知前缀（防御未知会话类型；协议禁止用前缀猜类型，这里只保证唯一）。
pub const VIEW_ID_OTHER_OFFSET: u64 = 20_000_000;

/// 协议会话 id → 稳定视图 id（同一 id 恒等；解析失败按 0 处理，不 panic）。
#[must_use]
pub fn view_id(conversation_id: &str) -> u64 {
    let mut chars = conversation_id.chars();
    let prefix = chars.next().unwrap_or('c');
    let number = chars.as_str().parse::<u64>().unwrap_or(0);
    let offset = match prefix {
        'c' => 0,
        'g' => VIEW_ID_GROUP_OFFSET,
        _ => VIEW_ID_OTHER_OFFSET,
    };
    offset + number
}

/// 本地会话行 → 列表视图（不含消息正文；未读数按服务端/本地缓存）。
#[must_use]
pub fn conversation(row: &db::Conversation) -> Conversation {
    let title = if row.title.trim().is_empty() {
        row.conversation_id.as_str()
    } else {
        row.title.as_str()
    };
    // H4：普通会话顺序唯一 owner 是 core `conversations::list`（hidden→pinned_at DESC→
    // last_message_at DESC→id ASC）；host 只做该顺序的视图投影，不再据此排序普通行。
    // sort_at_ms 只用于显示 + PodSystem 单行插入比较（=last_message_at，不带 updated_at）。
    let sort_at_ms = row.last_message_at;
    let is_group = row.conversation_type == ConversationType::Group;
    Conversation {
        id: view_id(&row.conversation_id),
        title: title.to_owned(),
        last_message: row.last_preview.clone().unwrap_or_default(),
        unread: u32::try_from(row.unread_count.max(0)).unwrap_or(0),
        updated_at: clock_opt(sort_at_ms),
        avatar: avatar_of(title, &row.conversation_id),
        messages: Vec::new(),
        kind: if is_group {
            ConversationKind::Group
        } else {
            ConversationKind::Normal
        },
        // 单一事实源：群成员/设置只来自 Conversation.members / Conversation.settings；
        // 不新增 memberCount / ownerAccountId / myRole 平行字段。
        members: if is_group {
            row.members.clone()
        } else {
            Vec::new()
        },
        settings: if is_group {
            serde_json::from_value(row.settings.clone()).ok()
        } else {
            None
        },
        sort_at_ms,
        pinned_at: row.pinned_at,
        muted: row.muted,
    }
}

/// 本地消息行 → 气泡视图（投递状态、幂等键、`seq` 一并带出，供结算/重试用）。
#[must_use]
pub fn message(row: &MessageRow) -> Message {
    Message {
        role: role_of(row),
        author: author_of(row),
        at: clock(row.at_ms),
        text: row.text.clone(),
        divider: None,
        media: None,
        attachments: attachments(&row.attachments),
        mentions: mention_labels(&row.mentions),
        seq: row.seq,
        delivery: delivery_of(row.state),
        client_msg_id: row.client_msg_id.clone(),
        message_id: row.message_id.clone(),
        reply_to_id: row.reply_to_id.clone(),
        reply_to_seq: row.reply_to_seq,
        quote_preview: None,
    }
}

/// @mention 显示名解析（账号 v2 / S4 §5）：**优先 `name` 快照**（发送时昵称），
/// 缺失时回退 `id`（防御；正常链路服务端会回填 name）。空串/空白视为缺失。
#[must_use]
pub fn mention_labels(items: &[MemberRef]) -> Vec<String> {
    items.iter().filter_map(mention_label).collect()
}

/// 单个 mention 的显示名（`name` 快照 → 防御性回退 `id`；都没有则 `None`）。
#[must_use]
pub fn mention_label(member: &MemberRef) -> Option<String> {
    let name = member.name.as_deref().map(str::trim).unwrap_or_default();
    if !name.is_empty() {
        return Some(name.to_owned());
    }
    let id = member.id.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

/// 协议附件快照 → 视图附件（图片/文件种类由 `mime` 决定，`desktop/03` §6/§8）。
#[must_use]
pub fn attachments(items: &[MessageAttachment]) -> Vec<AttachmentView> {
    items
        .iter()
        .map(|attachment| {
            AttachmentView::new(
                attachment.id.clone(),
                attachment.mime.clone(),
                attachment.name.clone(),
                attachment.size,
                attachment.duration_ms,
            )
        })
        .collect()
}

/// H5：只读引用上下文消息 → 临时 jump 视图 Message（无 local row id/clientMsgId/state；
/// 仅用于 transient 只读列表，绝不可并入主窗口 send/retry/markRead）。
#[must_use]
pub fn context_message(message: &pod_core::runtime::message_context::ContextMessage) -> Message {
    let role = if message.is_mine {
        Role::User
    } else {
        match message.sender.kind {
            SenderKind::Account => Role::User,
            SenderKind::Agent => Role::Agent,
            SenderKind::System | SenderKind::Unknown(_) => Role::System,
        }
    };
    let author = if message.is_mine {
        "我".to_owned()
    } else if let Some(name) = message
        .sender
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
    {
        name.to_owned()
    } else {
        match message.sender.kind {
            SenderKind::System | SenderKind::Unknown(_) => "系统".to_owned(),
            SenderKind::Agent => "Agent".to_owned(),
            SenderKind::Account => "对方".to_owned(),
        }
    };
    Message {
        role,
        author,
        at: clock(message.at_ms),
        text: message.text.clone(),
        divider: None,
        media: None,
        attachments: attachments(&message.attachments),
        mentions: mention_labels(&message.mentions),
        seq: message.seq,
        delivery: DeliveryState::Synced,
        client_msg_id: None,
        message_id: Some(message.message_id.clone()),
        reply_to_id: message.reply_to_id.clone(),
        reply_to_seq: message.reply_to_seq,
        quote_preview: None,
    }
}

/// 一批本地消息行 → 视图消息（保持 core 分页顺序：`seq` 升序、乐观行末尾）。
#[must_use]
pub fn messages(rows: &[MessageRow]) -> Vec<Message> {
    rows.iter().map(message).collect()
}

/// 在消息窗口里定位同一消息（结算/更新时优先 `messageId`，乐观行退化为 `clientMsgId`）。
#[must_use]
pub fn find_message_index(window: &[Message], row: &MessageRow) -> Option<usize> {
    if let Some(message_id) = row.message_id.as_deref()
        && let Some(index) = window
            .iter()
            .position(|item| item.message_id.as_deref() == Some(message_id))
    {
        return Some(index);
    }
    row.client_msg_id.as_deref().and_then(|client_msg_id| {
        window
            .iter()
            .position(|item| item.client_msg_id.as_deref() == Some(client_msg_id))
    })
}

/// 按 `seq` 升序重排（乐观行 `seq = 0` 排在末尾，稳定排序保持追加顺序）。
pub fn sort_messages(window: &mut [Message]) {
    window.sort_by_key(|message| {
        if message.seq > 0 {
            (0_u8, message.seq)
        } else {
            (1_u8, 0)
        }
    });
}

/// `MessageState` → 视图投递状态（`abandoned` 按失败展示，重试入口另判）。
fn delivery_of(state: MessageState) -> DeliveryState {
    match state {
        MessageState::Synced => DeliveryState::Synced,
        MessageState::Pending => DeliveryState::Pending,
        MessageState::Failed | MessageState::Abandoned => DeliveryState::Failed,
    }
}

fn role_of(row: &MessageRow) -> Role {
    if row.is_mine {
        return Role::User;
    }
    match row.sender.kind {
        SenderKind::Account => Role::User,
        SenderKind::Agent => Role::Agent,
        SenderKind::System | SenderKind::Unknown(_) => Role::System,
    }
}

/// 发送者显示名：自己的行统一「我」；否则优先 sender 快照名（`INV-9`）。
///
/// 快照缺失时**不展示原始 id**（S4 §2.3：其它 UI 不显示 accountId / `a{n}`），
/// 退化为「对方 / Agent / 系统」防御文案（正常链路 sender.name 由服务端回填）。
fn author_of(row: &MessageRow) -> String {
    if row.is_mine {
        return "我".to_owned();
    }
    if let Some(name) = row
        .sender
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
    {
        return name.to_owned();
    }
    match row.sender.kind {
        SenderKind::System | SenderKind::Unknown(_) => "系统".to_owned(),
        SenderKind::Agent => "Agent".to_owned(),
        SenderKind::Account => "对方".to_owned(),
    }
}

/// 头像占位：标题首个非空白码点；标题全空时退化为会话 id 首字符。
fn avatar_of(title: &str, conversation_id: &str) -> String {
    title
        .trim()
        .chars()
        .next()
        .or_else(|| conversation_id.chars().next())
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_default()
}

/// 毫秒墙钟 → `HH:MM`（UTC；`0`/负值返回空串）。
#[must_use]
pub fn clock(at_ms: i64) -> String {
    if at_ms <= 0 {
        return String::new();
    }
    let minutes_of_day = at_ms.div_euclid(60_000).rem_euclid(24 * 60);
    format!("{:02}:{:02}", minutes_of_day / 60, minutes_of_day % 60)
}

fn clock_opt(at_ms: i64) -> String {
    clock(at_ms)
}

#[cfg(test)]
mod tests {
    use pod_core::db::sender;
    use pod_core::protocol::types::SenderKind;

    use super::*;

    fn row(text: &str, seq: i64, is_mine: bool, kind: SenderKind) -> MessageRow {
        MessageRow {
            id: seq.max(1),
            conversation_id: "c1".to_owned(),
            message_id: Some(format!("m{}", seq.max(1))),
            client_msg_id: None,
            seq,
            at_ms: 1_766_580_000_000,
            sender: sender(kind, Some("acc0000000001"), Some("阿岚")),
            text: text.to_owned(),
            attachments: Vec::new(),
            mentions: Vec::new(),
            reply_to_id: None,
            reply_to_seq: None,
            state: MessageState::Synced,
            is_mine,
            created_at: 0,
        }
    }

    #[test]
    fn view_id_is_stable_and_namespaced() {
        assert_eq!(view_id("c1"), 1);
        assert_eq!(view_id("c42"), 42);
        assert_eq!(view_id("g1"), VIEW_ID_GROUP_OFFSET + 1);
        assert_eq!(view_id("x7"), VIEW_ID_OTHER_OFFSET + 7);
        assert_eq!(view_id("c"), 0, "缺数字按 0，不 panic");
        assert_ne!(view_id("c1"), view_id("g1"));
    }

    #[test]
    fn clock_formats_utc_hh_mm() {
        assert_eq!(clock(0), "");
        assert_eq!(clock(-1), "");
        // 2026-01-01T00:00:00Z = 1767225600000。
        assert_eq!(clock(1_767_225_600_000), "00:00");
        assert_eq!(
            clock(1_767_225_600_000 + 9 * 3_600_000 + 42 * 60_000),
            "09:42"
        );
    }

    #[test]
    fn message_maps_attachments_to_view() {
        use pod_core::protocol::types::AttachmentKind;

        let image_id = "0123456789abcdef0123456789abcdef";
        let pdf_id = "fedcba9876543210fedcba9876543210";
        let mut row = row("看图", 7, false, SenderKind::Agent);
        row.attachments = vec![
            MessageAttachment {
                kind: AttachmentKind::Chat,
                id: image_id.to_owned(),
                name: "截图.png".to_owned(),
                size: 2048,
                mime: "image/png".to_owned(),
                duration_ms: None,
            },
            MessageAttachment {
                kind: AttachmentKind::Chat,
                id: pdf_id.to_owned(),
                name: "报告.pdf".to_owned(),
                size: 1_830_000,
                mime: "application/pdf".to_owned(),
                duration_ms: Some(3000),
            },
        ];
        let view = message(&row);
        assert_eq!(view.attachments.len(), 2);
        assert_eq!(view.attachments[0].file_id, image_id);
        assert!(view.attachments[0].is_image());
        assert_eq!(view.attachments[0].label(), "截图.png");
        assert!(!view.attachments[1].is_image());
        assert_eq!(view.attachments[1].mime, "application/pdf");
        assert_eq!(view.attachments[1].size, 1_830_000);
        assert_eq!(view.attachments[1].duration_ms, Some(3000));

        // 空附件 → 空向量（无附件消息行为不变）。
        assert!(message(&row_without_attachments()).attachments.is_empty());
    }

    fn row_without_attachments() -> MessageRow {
        row("纯文本", 8, false, SenderKind::Agent)
    }

    #[test]
    fn message_maps_sender_and_delivery() {
        let mine = row("你好", 3, true, SenderKind::Account);
        let view = message(&mine);
        assert_eq!(view.role, Role::User);
        assert_eq!(view.author, "我");
        assert_eq!(view.seq, 3);
        assert_eq!(view.delivery, DeliveryState::Synced);
        assert_eq!(view.message_id.as_deref(), Some("m3"));

        let agent = row("回复", 4, false, SenderKind::Agent);
        assert_eq!(message(&agent).role, Role::Agent);
        assert_eq!(message(&agent).author, "阿岚");

        let mut system = row("系统提示", 5, false, SenderKind::System);
        system.sender.name = None;
        assert_eq!(message(&system).role, Role::System);
        assert_eq!(message(&system).author, "系统");

        let mut failed = row("失败", 6, true, SenderKind::Account);
        failed.state = MessageState::Failed;
        assert_eq!(message(&failed).delivery, DeliveryState::Failed);
    }

    #[test]
    fn find_index_matches_message_id_then_client_msg_id() {
        let mut window = messages(&[row("a", 1, false, SenderKind::Agent)]);
        let mut row = row("a", 1, false, SenderKind::Agent);
        assert_eq!(find_message_index(&window, &row), Some(0));
        row.message_id = None;
        row.client_msg_id = Some("cmid-1".to_owned());
        assert_eq!(find_message_index(&window, &row), None);
        window[0].client_msg_id = Some("cmid-1".to_owned());
        assert_eq!(find_message_index(&window, &row), Some(0));
    }

    #[test]
    fn sort_keeps_pending_after_synced() {
        let mut window = messages(&[
            row("p", 0, true, SenderKind::Account),
            row("b", 3, false, SenderKind::Agent),
            row("a", 2, false, SenderKind::Agent),
        ]);
        sort_messages(&mut window);
        let texts: Vec<&str> = window.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, vec!["a", "b", "p"]);
    }

    #[test]
    fn conversation_maps_preview_and_unread() {
        let mut conv = pod_core::db::Conversation {
            conversation_id: "c9".to_owned(),
            conversation_type: pod_core::protocol::types::ConversationType::DmAgent,
            title: "备用助手".to_owned(),
            avatar: None,
            last_seq: 12,
            local_floor_seq: 0,
            unread_count: 3,
            last_message_at: 1_767_225_600_000,
            last_preview: Some("你好".to_owned()),
            draft_text: String::new(),
            muted: false,
            pinned_at: None,
            hidden_at: None,
            members: Vec::new(),
            settings: serde_json::Value::Null,
            updated_at: 1_767_225_600_000,
        };
        let view = conversation(&conv);
        assert_eq!(view.id, view_id("c9"));
        assert_eq!(view.title, "备用助手");
        assert_eq!(view.last_message, "你好");
        assert_eq!(view.unread, 3);
        assert_eq!(view.avatar, "备");
        assert_eq!(view.pinned_at, None, "H4：db pinned_at NULL → 视图 None");
        assert!(view.messages.is_empty());

        conv.title = " ".to_owned();
        conv.pinned_at = Some(42);
        let pinned = conversation(&conv);
        assert_eq!(
            pinned.pinned_at,
            Some(42),
            "H4：view::conversation 必须投影 db pinned_at（不丢失置顶 token）"
        );
        let fallback = conversation(&conv);
        assert_eq!(fallback.title, "c9", "空标题退化到会话 id");
        assert_eq!(fallback.avatar, "C");
    }

    #[test]
    fn conversation_maps_group_type_members_and_settings_single_source() {
        use pod_core::protocol::types::{
            ConversationMember, ConversationType, MemberKind, MemberRole,
        };

        let group = pod_core::db::Conversation {
            conversation_id: "g7".to_owned(),
            conversation_type: ConversationType::Group,
            title: "三人小组".to_owned(),
            avatar: None,
            last_seq: 2,
            local_floor_seq: 0,
            unread_count: 0,
            last_message_at: 1_767_225_600_000,
            last_preview: None,
            draft_text: String::new(),
            muted: false,
            pinned_at: None,
            hidden_at: None,
            members: vec![
                ConversationMember {
                    kind: MemberKind::Account,
                    id: "acc0000000001".to_owned(),
                    role: MemberRole::Owner,
                    display_name: "阿岚".to_owned(),
                    avatar: "data:image/jpeg;base64,OWNER".to_owned(),
                    joined_at: 1,
                },
                ConversationMember {
                    kind: MemberKind::Agent,
                    id: "a1".to_owned(),
                    role: MemberRole::Member,
                    display_name: "助手一".to_owned(),
                    avatar: String::new(),
                    joined_at: 2,
                },
            ],
            settings: serde_json::json!({
                "userInvitePolicy": "owner_only",
                "agentInviteEnabled": true,
                "maxMembers": 50
            }),
            updated_at: 1,
        };
        let view = conversation(&group);
        assert_eq!(
            view.kind,
            ConversationKind::Group,
            "必须按 type 判定 group，不按 id 前缀"
        );
        assert_eq!(view.members.len(), 2);
        assert_eq!(view.members[0].role, MemberRole::Owner);
        assert_eq!(
            view.settings.as_ref().map(|settings| settings.max_members),
            Some(50)
        );
        assert_eq!(
            view.settings
                .as_ref()
                .map(|settings| settings.agent_invite_enabled),
            Some(true)
        );
        // 成员/设置来自同一快照；快照变化后重算即变化（无第二份成员表/ memberCount 字段）。
        let mut changed = group.clone();
        changed.members.pop();
        changed.title = "新群名".to_owned();
        let view2 = conversation(&changed);
        assert_eq!(view2.title, "新群名");
        assert_eq!(view2.members.len(), 1);
    }

    // ------------------------------------------------------------------
    // 账号 v2：mention name 快照 / 发送者显示名（S4 §5）
    // ------------------------------------------------------------------

    fn member(
        kind: SenderKind,
        id: &str,
        name: Option<&str>,
    ) -> pod_core::protocol::types::MemberRef {
        // `MemberKind` 与 `SenderKind` 在协议里同构（account/agent/system）。
        use pod_core::protocol::types::MemberKind;
        let kind = match kind {
            SenderKind::Account => MemberKind::Account,
            SenderKind::Agent => MemberKind::Agent,
            _ => MemberKind::Account,
        };
        pod_core::protocol::types::MemberRef {
            kind,
            id: id.to_owned(),
            name: name.map(str::to_owned),
        }
    }

    #[test]
    fn mention_labels_prefer_name_snapshot_and_fall_back_to_id() {
        let items = vec![
            member(SenderKind::Account, "acc0000000001", Some("阿岚")),
            member(SenderKind::Agent, "a1", Some("Pod 助手")),
            // 缺失 name（防御）→ 回退 id（正常链路服务端会回填 name）。
            member(SenderKind::Account, "acc0000000002", None),
            member(SenderKind::Agent, "a2", Some("   ")),
        ];
        assert_eq!(
            mention_labels(&items),
            vec![
                "阿岚".to_owned(),
                "Pod 助手".to_owned(),
                "acc0000000002".to_owned(),
                "a2".to_owned(),
            ]
        );
        assert!(mention_labels(&[]).is_empty());
    }

    #[test]
    fn message_maps_mentions_and_sender_snapshot_without_leaking_ids() {
        let mut row = row("hello @阿岚", 3, false, SenderKind::Account);
        row.mentions = vec![member(SenderKind::Account, "acc0000000001", Some("阿岚"))];
        let view = message(&row);
        assert_eq!(view.author, "阿岚", "sender.name 快照优先");
        assert_eq!(view.mentions, vec!["阿岚".to_owned()]);

        // sender.name 缺失（防御）：不展示 accountId / `a{n}`，退化为可读占位。
        row.sender.name = None;
        let account = message(&row);
        assert_eq!(account.author, "对方");
        assert!(!account.author.contains("acc0"));
        row.sender.kind = SenderKind::Agent;
        assert_eq!(message(&row).author, "Agent");
    }
    /// task-124：群聊里自己的消息（is_mine=true，sender 快照可仍是昵称）在窗口内与
    /// MessageContext 窗口外上下文两条路径都必须 author=「我」，quote_preview.sender
    /// 跟随「我」（不是账号兜底「对方」）；群内他人消息仍用 sender.name 快照。
    #[test]
    fn group_own_message_quote_author_is_me_for_window_and_context() {
        use pod_core::runtime::message_context::ContextMessage;

        let gid = view_id("g99");
        let mut own_row = row("群里自己的原文", 5, true, SenderKind::Account);
        own_row.conversation_id = "g99".to_owned();
        own_row.sender.name = Some("阿岚".to_owned());
        let own = message(&own_row);
        assert_eq!(own.role, Role::User);
        assert_eq!(own.author, "我", "is_mine 优先于 sender.name 快照");
        assert_eq!(own.message_id.as_deref(), Some("m5"));

        let mut reply_row = row("群里的引用回复", 6, false, SenderKind::Agent);
        reply_row.conversation_id = "g99".to_owned();
        reply_row.sender.name = Some("小助手".to_owned());
        reply_row.reply_to_id = Some("m5".to_owned());
        reply_row.reply_to_seq = Some(5);
        let reply = message(&reply_row);

        let mut window = vec![own.clone(), reply.clone()];
        crate::quote::enrich_quotes(&mut window, gid, &std::collections::HashMap::new());
        let preview = window[1].quote_preview.as_ref().expect("窗口内 quote 解析");
        assert!(preview.available);
        assert_eq!(
            preview.sender, "我",
            "窗口内引用自己的群消息 sender 必须是「我」"
        );
        assert!(preview.summary.contains("群里自己的原文"));

        // 群内他人（account）消息：正常用 name 快照，不误标「我」。
        let mut other_row = row("群友消息", 7, false, SenderKind::Account);
        other_row.conversation_id = "g99".to_owned();
        other_row.sender.name = Some("小岚".to_owned());
        assert_eq!(message(&other_row).author, "小岚");

        // 窗口外 context 路径：core 的 ContextMessage.is_mine=true → view::context_message
        // 必须给「我」；再用它解析引用回复，sender 也应是「我」。
        let ctx_own = ContextMessage {
            message_id: "m5".to_owned(),
            conversation_id: "g99".to_owned(),
            seq: 5,
            at_ms: own_row.at_ms,
            sender: own_row.sender.clone(),
            text: own_row.text.clone(),
            attachments: Vec::new(),
            mentions: Vec::new(),
            is_mine: true,
            reply_to_id: None,
            reply_to_seq: None,
        };
        let ctx_view = context_message(&ctx_own);
        assert_eq!(ctx_view.author, "我", "context_message is_mine→我");
        assert_eq!(ctx_view.role, Role::User);
        assert_eq!(ctx_view.message_id.as_deref(), Some("m5"));
        let mut context_window = vec![ctx_view, reply];
        crate::quote::enrich_quotes(&mut context_window, gid, &std::collections::HashMap::new());
        let ctx_preview = context_window[1]
            .quote_preview
            .as_ref()
            .expect("context 窗口 quote 解析");
        assert_eq!(
            ctx_preview.sender, "我",
            "窗口外 context 引用自己的群消息 sender 必须是「我」"
        );
        assert!(ctx_preview.available);
    }
}
