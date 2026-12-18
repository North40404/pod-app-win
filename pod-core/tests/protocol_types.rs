//! 协议 §4 DTO 的解析 / 容错 / 回环测试。
//!
//! 覆盖：Message/Sender/MemberRef/MessageAttachment/Conversation 及
//! SendMessageResponse / MessagePage / ReadResponse / CreateConversationResponse /
//! ConversationListResponse；未知字段容忍；未知枚举值保留；seed 真实数据回环。

#![forbid(unsafe_code)]

use serde_json::{Value, json};

use pod_core::protocol::fixtures::{Fixtures, expand_now};
use pod_core::protocol::types::{
    AttachmentKind, Conversation, ConversationListResponse, ConversationSummary, ConversationType,
    CreateConversationResponse, MemberKind, Message, MessagePage, ReadResponse,
    SendMessageResponse, SenderKind,
};

const NOW_MS: i64 = 1_766_580_000_000;

fn load() -> Fixtures {
    Fixtures::load().unwrap_or_else(|err| panic!("fixtures 加载失败：{err}"))
}

fn message_json() -> Value {
    json!({
        "messageId": "m1",
        "conversationId": "c1",
        "seq": 1,
        "sender": { "kind": "account", "id": "acc0000000001", "name": "阿岚" },
        "text": "晚上好",
        "at": NOW_MS,
        "attachments": [{
            "kind": "chat",
            "id": "0123456789abcdef0123456789abcdef",
            "name": "a.bin",
            "size": 12,
            "mime": "application/octet-stream"
        }],
        "mentions": [{ "kind": "agent", "id": "a1" }],
        "replyTo": { "messageId": "m0", "seq": 1 }
    })
}

#[test]
fn parses_full_message_dto() {
    let message: Message = serde_json::from_value(message_json())
        .unwrap_or_else(|err| panic!("Message 解析失败：{err}"));
    assert_eq!(message.message_id, "m1");
    assert_eq!(message.conversation_id, "c1");
    assert_eq!(message.seq, 1);
    assert_eq!(message.sender.kind, SenderKind::Account);
    assert_eq!(message.sender.id.as_deref(), Some("acc0000000001"));
    assert_eq!(message.sender.name.as_deref(), Some("阿岚"));
    assert_eq!(message.at, NOW_MS);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].kind, AttachmentKind::Chat);
    assert_eq!(message.attachments[0].size, 12);
    assert_eq!(message.mentions[0].kind, MemberKind::Agent);
    let reply = message.reply_to.as_ref().expect("replyTo 应存在");
    assert_eq!(reply.message_id, "m0");
    assert_eq!(reply.seq, 1);
}

#[test]
fn unknown_fields_are_tolerated() {
    let mut value = message_json();
    value["futureField"] = json!({ "nested": true });
    value["sender"]["futureSenderField"] = json!(1);
    let message: Message =
        serde_json::from_value(value).unwrap_or_else(|err| panic!("未知字段不应导致失败：{err}"));
    assert_eq!(message.message_id, "m1");
    assert_eq!(message.text, "晚上好");
}

#[test]
fn unknown_enum_values_are_preserved() {
    let kind: SenderKind = serde_json::from_value(json!("future_kind"))
        .unwrap_or_else(|err| panic!("未知 sender.kind 不应失败：{err}"));
    assert!(!kind.is_known());
    assert_eq!(kind.as_str(), "future_kind");
    assert_eq!(
        serde_json::to_value(&kind).expect("序列化失败"),
        json!("future_kind")
    );

    let conversation_type: ConversationType = serde_json::from_value(json!("dm_bot"))
        .unwrap_or_else(|err| panic!("未知会话类型不应失败：{err}"));
    assert!(!conversation_type.is_known());
    assert_eq!(conversation_type.as_str(), "dm_bot");
}

#[test]
fn parses_response_envelopes() {
    let send: SendMessageResponse = serde_json::from_value(json!({
        "ok": true,
        "duplicate": false,
        "message": message_json(),
        "futureEnvelopeField": "ignored"
    }))
    .unwrap_or_else(|err| panic!("SendMessageResponse 解析失败：{err}"));
    assert!(send.ok);
    assert!(!send.duplicate);
    assert_eq!(send.message.seq, 1);

    let page: MessagePage = serde_json::from_value(json!({
        "ok": true,
        "conversationId": "c1",
        "messages": [message_json()],
        "hasMore": true,
        "headSeq": 1,
        "tailSeq": 1,
        "lastSeq": 80
    }))
    .unwrap_or_else(|err| panic!("MessagePage 解析失败：{err}"));
    assert!(page.has_more);
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.head_seq, Some(1));
    assert_eq!(page.last_seq, 80);

    let empty_page: MessagePage = serde_json::from_value(json!({
        "ok": true,
        "conversationId": "c1",
        "messages": [],
        "hasMore": false,
        "headSeq": null,
        "tailSeq": null,
        "lastSeq": 80
    }))
    .expect("空页应可解析");
    assert!(empty_page.head_seq.is_none());
    assert!(empty_page.messages.is_empty());

    let read: ReadResponse = serde_json::from_value(json!({
        "ok": true,
        "conversationId": "c1",
        "readSeq": 120,
        "lastSeq": 480,
        "unread": 3
    }))
    .unwrap_or_else(|err| panic!("ReadResponse 解析失败：{err}"));
    assert_eq!(read.read_seq, 120);
    assert_eq!(read.unread, 3);

    let create: CreateConversationResponse = serde_json::from_value(json!({
        "ok": true,
        "created": true,
        "conversation": {
            "conversationId": "c3",
            "type": "dm_agent",
            "title": "备用助手",
            "avatar": "",
            "lastSeq": 0,
            "lastMessage": null,
            "unread": 0,
            "readSeq": 0,
            "members": [
                { "kind": "account", "id": "acc0000000001", "role": "member", "displayName": "阿岚" },
                { "kind": "agent", "id": "a2", "role": "member", "displayName": "备用助手" }
            ]
        }
    }))
    .unwrap_or_else(|err| panic!("CreateConversationResponse 解析失败：{err}"));
    assert!(create.created);
    assert_eq!(
        create.conversation.conversation_type,
        ConversationType::DmAgent
    );
    assert!(create.conversation.last_message.is_none());
    assert_eq!(create.conversation.members.len(), 2);

    let list: ConversationListResponse = serde_json::from_value(json!({
        "ok": true,
        "conversations": [],
        "nextCursor": null
    }))
    .expect("ConversationListResponse 应可解析");
    assert!(list.conversations.is_empty());
    assert!(list.next_cursor.is_none());
}

#[test]
fn seed_messages_round_trip() {
    let fixtures = load();
    let seed = fixtures.pack("seed/base").expect("缺少 seed/base");
    let messages = seed.raw["messages"]
        .as_array()
        .expect("seed.messages 必须是数组");
    assert!(!messages.is_empty());

    for value in messages {
        let expanded = expand_now(value, NOW_MS);
        let message: Message = serde_json::from_value(expanded.clone())
            .unwrap_or_else(|err| panic!("seed 消息 DTO 解析失败：{err}（{expanded}）"));
        assert!(!message.message_id.is_empty());
        assert!(message.seq >= 1);
        assert!(message.sender.kind.is_known());
        assert!(message.at > 0);

        let serialized = serde_json::to_value(&message).expect("Message 序列化失败");
        assert_eq!(
            serialized, expanded,
            "Message 回环（serde 双向）与 fixtures 不一致（字段名/可空性）"
        );
    }
}

#[test]
fn seed_conversations_parse() {
    let fixtures = load();
    let seed = fixtures.pack("seed/base").expect("缺少 seed/base");
    let conversations = seed.raw["conversations"]
        .as_array()
        .expect("seed.conversations 必须是数组");
    assert_eq!(conversations.len(), 2);

    for value in conversations {
        let expanded = expand_now(value, NOW_MS);
        let conversation: Conversation = serde_json::from_value(expanded)
            .unwrap_or_else(|err| panic!("seed 会话 DTO 解析失败：{err}"));
        assert!(!conversation.conversation_id.is_empty());
        assert!(conversation.conversation_type.is_known());
        assert!(!conversation.members.is_empty());
        assert!(conversation.last_seq >= 1);

        // ConversationSummary 与 Conversation 同形（草案 §4.7）。
        let summary: &ConversationSummary = &conversation;
        assert_eq!(summary.conversation_id, conversation.conversation_id);
        assert_eq!(summary.members.len(), conversation.members.len());
    }
}
