//! 消息纯逻辑单元测试（core/02 §4/§5；不依赖网络、UI、数据库与真实时间）。
//!
//! 覆盖任务验收点：排序 / 去重 / 重新结算 / 失败重投 / 窗口切片，以及乐观发送
//! 状态机、outbox 恢复与缺口补拉决策。

use super::*;
use crate::error::{AuthRequiredReason, CoreError, TransportKind};
use crate::protocol::types::{AttachmentKind, MessageAttachment, Sender, SenderKind};

// ---------------------------------------------------------------------------
// 测试构造器
// ---------------------------------------------------------------------------

fn sender(kind: SenderKind, id: &str) -> Sender {
    Sender {
        kind,
        id: Some(id.to_owned()),
        name: Some(format!("name-{id}")),
    }
}

fn make_dto_with(seq: i64, message_id: &str, conversation_id: &str, who: Sender) -> MessageDto {
    MessageDto {
        message_id: message_id.to_owned(),
        conversation_id: conversation_id.to_owned(),
        seq,
        sender: who,
        text: format!("text-{seq}"),
        at: 1_700_000_000_000 + seq,
        attachments: Vec::new(),
        mentions: Vec::new(),
        reply_to: None,
    }
}

fn make_dto(seq: i64, conversation_id: &str, kind: SenderKind, id: &str) -> MessageDto {
    make_dto_with(seq, &format!("m{seq}"), conversation_id, sender(kind, id))
}

fn confirmed(row_id: LocalRowId, seq: i64, conversation_id: &str) -> Message {
    Message::from_dto(
        row_id,
        &make_dto(seq, conversation_id, SenderKind::Account, "acc0000000002"),
        false,
        seq,
    )
}

fn optimistic(row_id: LocalRowId, client_msg_id: &str, at_ms: i64) -> Message {
    Message::optimistic(
        row_id,
        ClientMsgId::parse(client_msg_id).expect("valid clientMsgId"),
        "c1",
        at_ms,
        "acc0000000001",
        Some("me".to_owned()),
        "hello",
        Vec::new(),
        Vec::new(),
        None,
        None,
        at_ms,
    )
}

fn client_id(raw: &str) -> ClientMsgId {
    ClientMsgId::parse(raw).expect("valid clientMsgId")
}

fn attachment(id: &str) -> MessageAttachment {
    MessageAttachment {
        kind: AttachmentKind::Chat,
        id: id.to_owned(),
        name: "a.txt".to_owned(),
        size: 12,
        mime: "text/plain".to_owned(),
        duration_ms: None,
    }
}

// ---------------------------------------------------------------------------
// model
// ---------------------------------------------------------------------------

#[test]
fn client_msg_id_validation() {
    assert!(ClientMsgId::parse("cmid-0001").is_ok());
    assert!(ClientMsgId::parse("A_b-9").is_ok());
    assert!(ClientMsgId::parse("").is_err());
    assert!(ClientMsgId::parse("bad id!").is_err());
    assert!(ClientMsgId::parse("x".repeat(65)).is_err());
    assert!(ClientMsgId::parse("x".repeat(64)).is_ok());
}

#[test]
fn client_msg_id_generate_is_valid_and_deterministic() {
    let a = ClientMsgId::generate(7, 1_700_000_000_000, 3);
    let b = ClientMsgId::generate(7, 1_700_000_000_000, 3);
    let c = ClientMsgId::generate(8, 1_700_000_000_000, 3);
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert!(is_valid_message_id("m1"));
    assert!(!is_valid_message_id("m"));
    assert!(!is_valid_message_id("1"));
    assert!(!is_valid_message_id("m1a"));
}

#[test]
fn dto_mapping_roundtrip() {
    let mut dto = make_dto_with(
        120,
        "m120",
        "c12",
        sender(SenderKind::Account, "acc0000000002"),
    );
    dto.attachments = vec![attachment("00ff")];
    dto.mentions = vec![MemberRef {
        kind: crate::protocol::types::MemberKind::Agent,
        id: "a7".to_owned(),
        name: Some("助手".to_owned()),
    }];
    dto.reply_to = Some(crate::protocol::types::ReplyRef {
        message_id: "m110".to_owned(),
        seq: 110,
    });

    let message = Message::from_dto(9, &dto, false, 1);
    assert_eq!(message.id, 9);
    assert_eq!(message.message_id.as_deref(), Some("m120"));
    assert_eq!(message.seq, 120);
    assert_eq!(message.attachments, dto.attachments);
    assert_eq!(message.mentions, dto.mentions);
    assert_eq!(message.reply_to_id.as_deref(), Some("m110"));
    assert!(message.is_confirmed());
    assert_eq!(message.validate(), Ok(()));

    let back = message.to_dto().expect("confirmed row");
    assert_eq!(back, dto);
    // 乐观行不能转 DTO。
    assert!(optimistic(1, "cmid-1", 1).to_dto().is_none());
}

#[test]
fn optimistic_row_shape() {
    let message = optimistic(42, "cmid-42", 100);
    assert!(message.is_optimistic());
    assert_eq!(message.seq, 0);
    assert_eq!(message.message_id, None);
    assert_eq!(message.state, MessageState::Pending);
    assert!(message.is_mine);
    assert_eq!(
        message.client_msg_id().map(ClientMsgId::as_str),
        Some("cmid-42")
    );
    assert_eq!(message.validate(), Ok(()));
}

#[test]
fn json_snapshots_roundtrip() {
    let mut message = optimistic(1, "cmid-1", 1);
    message.attachments = vec![attachment("00ff")];
    message.mentions = vec![MemberRef {
        kind: crate::protocol::types::MemberKind::Account,
        id: "acc0000000002".to_owned(),
        name: Some("阿岚".to_owned()),
    }];

    let attachments_json = message.attachments_json().expect("serialize attachments");
    let mentions_json = message.mentions_json().expect("serialize mentions");
    assert_eq!(
        Message::attachments_from_json(&attachments_json).expect("parse"),
        message.attachments
    );
    assert_eq!(
        Message::mentions_from_json(&mentions_json).expect("parse"),
        message.mentions
    );
    assert!(Message::attachments_from_json("not json").is_err());
    assert!(Message::mentions_from_json("{}").is_err());
}

#[test]
fn member_ref_name_is_optional_and_snapshot_only() {
    let without = MemberRef {
        kind: crate::protocol::types::MemberKind::Account,
        id: "acc0000000002".to_owned(),
        name: None,
    };
    let json = serde_json::to_value(&without).expect("serialize");
    assert!(
        json.get("name").is_none(),
        "None 不序列化（旧客户端/fixtures 回环不受影响）：{json}"
    );

    let with_name = MemberRef {
        name: Some("阿岚".to_owned()),
        ..without
    };
    let json = serde_json::to_value(&with_name).expect("serialize");
    assert_eq!(json["name"], "阿岚");
    let parsed: MemberRef = serde_json::from_value(json).expect("deserialize");
    assert_eq!(parsed, with_name);
}

#[test]
fn outgoing_validation() {
    assert_eq!(validate_outgoing("hi", &[]), Ok(()));
    assert_eq!(validate_outgoing("", &[]), Err(MessageError::EmptyMessage));
    assert_eq!(validate_outgoing("", &[attachment("00ff")]), Ok(()));
    assert!(matches!(
        validate_outgoing(&"a".repeat(4_001), &[]),
        Err(MessageError::TextTooLong { .. })
    ));
    let too_many: Vec<MessageAttachment> =
        (0..11).map(|i| attachment(&format!("{i:04x}"))).collect();
    assert!(matches!(
        validate_outgoing("x", &too_many),
        Err(MessageError::TooManyAttachments { .. })
    ));
}

// ---------------------------------------------------------------------------
// order：排序与去重
// ---------------------------------------------------------------------------

#[test]
fn canonical_order_uses_seq_as_only_authority() {
    let messages = vec![
        confirmed(3, 3, "c1"),
        confirmed(1, 1, "c1"),
        confirmed(2, 2, "c1"),
    ];
    // 人为打乱 at_ms，确认 seq 仍是唯一主序。
    let mut shuffled = messages;
    shuffled[0].at_ms = 100;
    shuffled[1].at_ms = 300;
    shuffled[2].at_ms = 50;
    let sorted = sorted(shuffled);
    assert_eq!(
        sorted.iter().map(|m| m.seq).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
}

#[test]
fn optimistic_rows_always_last() {
    let small_at = {
        let mut row = optimistic(101, "cmid-a", 1);
        row.at_ms = 1;
        row
    };
    let large_at = {
        let mut row = optimistic(102, "cmid-b", 2);
        row.at_ms = 2;
        row
    };
    let mut messages = vec![
        small_at,
        confirmed(2, 2, "c1"),
        large_at,
        confirmed(1, 1, "c1"),
    ];
    canonical_order(&mut messages);
    assert_eq!(
        messages.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![1, 2, 101, 102]
    );
}

#[test]
fn optimistic_rows_tiebreak_by_at_then_local_id() {
    let mut a = optimistic(7, "cmid-a", 10);
    a.at_ms = 10;
    let mut b = optimistic(5, "cmid-b", 10);
    b.at_ms = 10;
    assert_eq!(cmp_message(&b, &a), std::cmp::Ordering::Less);
}

#[test]
fn dedupe_drops_same_conversation_seq() {
    let first = confirmed(1, 5, "c1");
    let duplicate = Message::from_dto(
        2,
        &make_dto(5, "c1", SenderKind::Account, "acc0000000003"),
        false,
        2,
    );
    let report = dedupe(vec![duplicate, first.clone()]);
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].id, 1);
    assert_eq!(report.dropped.len(), 1);
    assert_eq!(report.dropped[0].reason, DuplicateReason::SameSeq);
}

#[test]
fn dedupe_prefers_settled_over_optimistic_client_id() {
    let pending = optimistic(1, "cmid-x", 10);
    let settled = {
        let mut message = pending.clone();
        message.id = 2;
        message.seq = 30;
        message.message_id = Some("m30".to_owned());
        message.state = MessageState::Synced;
        message
    };
    let report = dedupe(vec![pending, settled]);
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].id, 2);
    assert_eq!(report.kept[0].state, MessageState::Synced);
    assert_eq!(report.dropped[0].reason, DuplicateReason::SameClientMsgId);
}

#[test]
fn dedupe_drops_same_message_id() {
    let first = confirmed(1, 5, "c1");
    let duplicate = {
        let mut message = first.clone();
        message.id = 2;
        message.seq = 6;
        message
    };
    let report = dedupe(vec![first, duplicate]);
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.dropped[0].reason, DuplicateReason::SameMessageId);
}

// ---------------------------------------------------------------------------
// timeline：收到消息合并 / 结算 / 失败重投
// ---------------------------------------------------------------------------

#[test]
fn apply_incoming_inserts_and_advances_watermark() {
    let mut timeline = ConversationTimeline::new();
    let dto = make_dto(1, "c1", SenderKind::Account, "acc0000000002");
    let outcome = timeline.apply_incoming(1, &dto, "acc0000000001", 0);
    assert_eq!(outcome.action, MergeAction::Insert);
    assert_eq!(outcome.row_id, 1);
    assert_eq!(outcome.synced_seq, 1);
    assert!(outcome.unread);
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline.synced_seq(), 1);
}

#[test]
fn apply_incoming_detects_gap_and_fills_it() {
    let mut timeline = ConversationTimeline::new();
    let outcome = timeline.apply_incoming(
        1,
        &make_dto(3, "c1", SenderKind::Account, "acc0000000002"),
        "acc0000000001",
        0,
    );
    assert_eq!(outcome.action, MergeAction::Insert);
    assert_eq!(
        outcome.gap,
        Some(GapFill {
            after_seq: 0,
            target_seq: 3
        })
    );
    assert_eq!(timeline.synced_seq(), 0, "乱序到达不推进连续水位");

    timeline.apply_incoming(
        2,
        &make_dto(1, "c1", SenderKind::Account, "acc0000000002"),
        "acc0000000001",
        0,
    );
    assert_eq!(timeline.synced_seq(), 1);
    timeline.apply_incoming(
        3,
        &make_dto(2, "c1", SenderKind::Account, "acc0000000002"),
        "acc0000000001",
        0,
    );
    assert_eq!(timeline.synced_seq(), 3, "补洞后一次追平");
}

#[test]
fn apply_incoming_discards_duplicate_below_watermark() {
    let mut timeline = ConversationTimeline::from_messages(vec![confirmed(1, 3, "c1")]);
    let outcome = timeline.apply_incoming(
        9,
        &make_dto(2, "c1", SenderKind::Account, "acc0000000002"),
        "acc0000000001",
        0,
    );
    assert_eq!(outcome.action, MergeAction::Duplicate);
    assert_eq!(outcome.row_id, 0);
    assert!(!outcome.unread);
    assert_eq!(timeline.len(), 1);
}

#[test]
fn apply_incoming_flags_seq_rewrite_for_full_resync() {
    let mut timeline = ConversationTimeline::from_messages(vec![confirmed(1, 5, "c1")]);
    let conflicting = make_dto_with(
        5,
        "m999",
        "c1",
        sender(SenderKind::Account, "acc0000000002"),
    );
    let outcome = timeline.apply_incoming(9, &conflicting, "acc0000000001", 0);
    assert_eq!(
        outcome.action,
        MergeAction::ReplayConflict {
            row_id: 1,
            reason: ReplayConflictReason::SeqRewritten
        }
    );
    assert!(outcome.full_resync, "seq <= 已收水位且 messageId 不同");
    assert_eq!(timeline.len(), 1, "冲突不得覆盖历史（I4）");
}

#[test]
fn apply_incoming_updates_by_message_id_without_moving_row() {
    let mut timeline = ConversationTimeline::from_messages(vec![confirmed(1, 5, "c1")]);
    let mut dto = make_dto_with(5, "m5", "c1", sender(SenderKind::Account, "acc0000000002"));
    dto.text = "edited-on-server".to_owned();
    let original = timeline.find_by_seq(5).expect("row exists").clone();
    let outcome = timeline.apply_incoming(9, &dto, "acc0000000001", 0);
    assert_eq!(outcome.action, MergeAction::Update { row_id: 1 });
    let updated = timeline.find_by_seq(5).expect("row exists");
    assert_eq!(updated.text, "edited-on-server");
    assert_eq!(updated.id, original.id);
    assert_eq!(updated.at_ms, original.at_ms);
    assert_eq!(updated.message_id, original.message_id);
}

#[test]
fn unread_rules_follow_draft_section_4_6() {
    let timeline = ConversationTimeline::new();
    // 他人消息：未读。
    assert!(
        timeline
            .plan_incoming(
                &make_dto(11, "c1", SenderKind::Account, "acc0000000002"),
                "acc0000000001",
                10
            )
            .unread
    );
    // 自己消息：不计未读。
    assert!(
        !timeline
            .plan_incoming(
                &make_dto(11, "c1", SenderKind::Account, "acc0000000001"),
                "acc0000000001",
                10
            )
            .unread
    );
    // 自己 agent 的消息：计入未读（草案 §4.6）。
    assert!(
        timeline
            .plan_incoming(
                &make_dto(11, "c1", SenderKind::Agent, "a7"),
                "acc0000000001",
                10
            )
            .unread
    );
    // system：不计未读。
    assert!(
        !timeline
            .plan_incoming(
                &make_dto(11, "c1", SenderKind::System, "sys"),
                "acc0000000001",
                10
            )
            .unread
    );
    // 已读之后的消息：不计未读。
    assert!(
        !timeline
            .plan_incoming(
                &make_dto(5, "c1", SenderKind::Account, "acc0000000002"),
                "acc0000000001",
                10
            )
            .unread
    );
}

#[test]
fn settlement_preserves_local_row_id() {
    let mut timeline = ConversationTimeline::from_messages(vec![optimistic(42, "cmid-42", 100)]);
    timeline.set_synced_seq(6);
    let dto = make_dto_with(7, "m7", "c1", sender(SenderKind::Account, "acc0000000001"));
    let outcome = timeline
        .apply_settlement(&client_id("cmid-42"), &dto)
        .expect("settle");
    assert_eq!(outcome.message.id, 42, "I1：结算不改本地行 id");
    assert_eq!(outcome.message.seq, 7);
    assert_eq!(outcome.message.at_ms, dto.at);
    assert_eq!(outcome.message.message_id.as_deref(), Some("m7"));
    assert_eq!(outcome.message.state, MessageState::Synced);
    assert_eq!(outcome.replaced_row, None);
    assert_eq!(timeline.synced_seq(), 7);
    assert_eq!(timeline.len(), 1);
}

#[test]
fn settlement_removes_raced_duplicate_row() {
    let mut timeline = ConversationTimeline::from_messages(vec![
        confirmed(50, 7, "c1"),
        optimistic(42, "cmid-42", 100),
    ]);
    let dto = make_dto_with(7, "m7", "c1", sender(SenderKind::Account, "acc0000000001"));
    let outcome = timeline
        .apply_settlement(&client_id("cmid-42"), &dto)
        .expect("settle");
    assert_eq!(outcome.message.id, 42);
    assert_eq!(outcome.replaced_row, Some(50));
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline.messages()[0].id, 42);
}

#[test]
fn settlement_unknown_client_id_errors() {
    let mut timeline = ConversationTimeline::new();
    let dto = make_dto(1, "c1", SenderKind::Account, "acc0000000001");
    assert!(matches!(
        timeline.apply_settlement(&client_id("cmid-missing"), &dto),
        Err(MessageError::UnknownClientMsgId(_))
    ));
}

#[test]
fn failure_and_retry_transitions() {
    let mut timeline = ConversationTimeline::from_messages(vec![optimistic(42, "cmid-42", 100)]);
    let failed = timeline
        .apply_failure(&client_id("cmid-42"), MessageState::Failed)
        .expect("fail");
    assert_eq!(failed.state, MessageState::Failed);
    let retried = timeline
        .apply_retry(&client_id("cmid-42"))
        .expect("retry same clientMsgId");
    assert_eq!(retried.state, MessageState::Pending);

    timeline
        .apply_failure(&client_id("cmid-42"), MessageState::Abandoned)
        .expect("abandon");
    assert!(matches!(
        timeline.apply_retry(&client_id("cmid-42")),
        Err(MessageError::NeedsNewClientMsgId)
    ));
    assert_eq!(
        retry_decision(MessageState::Abandoned),
        RetryDecision::NewClientMsgId
    );
    assert_eq!(
        retry_decision(MessageState::Failed),
        RetryDecision::ReuseClientMsgId
    );
}

#[test]
fn history_page_inserts_without_unread_and_calibrates_watermark() {
    let mut timeline = ConversationTimeline::new();
    let page = vec![
        (1, make_dto(71, "c1", SenderKind::Account, "acc0000000002")),
        (2, make_dto(72, "c1", SenderKind::Account, "acc0000000002")),
        (3, make_dto(73, "c1", SenderKind::Account, "acc0000000002")),
    ];
    let outcome = timeline.apply_history(page.clone(), Some(73), "acc0000000001");
    assert_eq!(outcome.inserted, 3);
    assert_eq!(outcome.updated, 0);
    assert_eq!(timeline.synced_seq(), 73);
    // 尾页之后到达的实时消息不再被判定为缺口。
    let live = timeline.apply_incoming(
        4,
        &make_dto(74, "c1", SenderKind::Account, "acc0000000002"),
        "acc0000000001",
        0,
    );
    assert_eq!(live.action, MergeAction::Insert);
    assert_eq!(live.gap, None);
    // 重复回放同一页：按 messageId 更新，不新增行。
    let again = timeline.apply_history(page, Some(73), "acc0000000001");
    assert_eq!(again.inserted, 0);
    assert_eq!(again.updated, 3);
    assert_eq!(timeline.len(), 4);
}

// ---------------------------------------------------------------------------
// optimistic：状态机 / 结算 / 失败分类 / 退避
// ---------------------------------------------------------------------------

#[test]
fn optimistic_state_machine_table() {
    assert_eq!(
        next_message_state(MessageState::Pending, SendEvent::Settle),
        Ok(MessageState::Synced)
    );
    assert_eq!(
        next_message_state(MessageState::Pending, SendEvent::Fail),
        Ok(MessageState::Failed)
    );
    assert_eq!(
        next_message_state(MessageState::Pending, SendEvent::Abandon),
        Ok(MessageState::Abandoned)
    );
    assert_eq!(
        next_message_state(MessageState::Failed, SendEvent::Retry),
        Ok(MessageState::Pending)
    );
    assert_eq!(
        next_message_state(MessageState::Failed, SendEvent::Settle),
        Ok(MessageState::Synced)
    );
    assert_eq!(
        next_message_state(MessageState::Abandoned, SendEvent::Settle),
        Ok(MessageState::Synced)
    );
    assert!(matches!(
        next_message_state(MessageState::Abandoned, SendEvent::Retry),
        Err(MessageError::NeedsNewClientMsgId)
    ));
    assert!(matches!(
        next_message_state(MessageState::Synced, SendEvent::Retry),
        Err(MessageError::InvalidTransition { .. })
    ));
}

#[test]
fn settle_optimistic_pure_writes_back_seq_at_message_id() {
    let optimistic_row = optimistic(42, "cmid-42", 100);
    let mut dto = make_dto_with(7, "m7", "c1", sender(SenderKind::Account, "acc0000000001"));
    dto.text = "hello".to_owned();
    let settled = settle_optimistic(&optimistic_row, &dto).expect("settle");
    assert_eq!(settled.id, 42);
    assert_eq!(settled.seq, 7);
    assert_eq!(settled.at_ms, dto.at);
    assert_eq!(settled.message_id.as_deref(), Some("m7"));
    assert_eq!(
        settled.client_msg_id.as_ref(),
        optimistic_row.client_msg_id.as_ref()
    );
    assert_eq!(settled.state, MessageState::Synced);

    // 会话不一致 / 已结算都要拒绝。
    let wrong_conversation =
        make_dto_with(7, "m7", "c2", sender(SenderKind::Account, "acc0000000001"));
    assert!(matches!(
        settle_optimistic(&optimistic_row, &wrong_conversation),
        Err(MessageError::ConversationMismatch { .. })
    ));
    assert!(matches!(
        settle_optimistic(&settled, &dto),
        Err(MessageError::AlreadySettled)
    ));
}

#[test]
fn fail_and_retry_optimistic_pure() {
    let optimistic_row = optimistic(42, "cmid-42", 100);
    let failed = fail_optimistic(&optimistic_row, MessageState::Failed).expect("fail");
    assert_eq!(failed.state, MessageState::Failed);
    let abandoned = fail_optimistic(&optimistic_row, MessageState::Abandoned).expect("abandon");
    assert_eq!(abandoned.state, MessageState::Abandoned);
    assert!(matches!(
        fail_optimistic(&optimistic_row, MessageState::Pending),
        Err(MessageError::InvalidTransition { .. })
    ));
    assert_eq!(
        retry_optimistic(&failed).expect("retry").state,
        MessageState::Pending
    );
    assert!(matches!(
        retry_optimistic(&abandoned),
        Err(MessageError::NeedsNewClientMsgId)
    ));
}

#[test]
fn backoff_is_in_range_and_deterministic() {
    let delay1 = backoff_delay_ms(1, 42);
    assert!((800..=1_200).contains(&delay1), "attempt1={delay1}");
    let delay3 = backoff_delay_ms(3, 42);
    assert!((3_200..=4_800).contains(&delay3), "attempt3={delay3}");
    let delay_max = backoff_delay_ms(20, 42);
    assert!(
        (48_000..=72_000).contains(&delay_max),
        "attempt20={delay_max}"
    );
    assert_eq!(backoff_delay_ms(1, 42), delay1);
    let other_seed = backoff_delay_ms(1, 7);
    assert!((800..=1_200).contains(&other_seed));
    assert_eq!(stable_seed("cmid-42"), stable_seed("cmid-42"));
}

#[test]
fn classify_server_codes() {
    assert_eq!(
        classify_code(403, "not_member"),
        FailureCategory::Permission
    );
    assert_eq!(
        classify_code(403, "conversation_read_only"),
        FailureCategory::Permission
    );
    assert_eq!(
        classify_code(400, "empty_message"),
        FailureCategory::Content
    );
    assert_eq!(
        classify_code(400, "text_too_long"),
        FailureCategory::Content
    );
    assert_eq!(
        classify_code(409, "idempotency_conflict"),
        FailureCategory::IdempotencyConflict
    );
    assert_eq!(
        classify_code(404, "conversation_not_found"),
        FailureCategory::ConversationGone
    );
    assert_eq!(
        classify_code(409, "agent_not_attached"),
        FailureCategory::ConversationGone
    );
    assert_eq!(classify_code(500, "internal"), FailureCategory::ServerBusy);
    assert_eq!(
        classify_code(503, "unavailable"),
        FailureCategory::ServerBusy
    );
    assert_eq!(
        classify_code(429, "rate_limited"),
        FailureCategory::ServerBusy
    );
    assert_eq!(
        classify_code(401, "invalid_token"),
        FailureCategory::AuthRequired
    );
    assert_eq!(
        classify_code(400, "unknown_future_code"),
        FailureCategory::Terminal
    );
}

#[test]
fn classify_core_errors_for_send_path() {
    let network = CoreError::Transport {
        kind: TransportKind::Timeout,
        message: "timeout".to_owned(),
        retryable: true,
    };
    assert_eq!(
        classify_core_error(&network).category,
        FailureCategory::Network
    );
    let cancelled = CoreError::Transport {
        kind: TransportKind::Cancelled,
        message: "cancelled".to_owned(),
        retryable: false,
    };
    assert_eq!(
        classify_core_error(&cancelled).category,
        FailureCategory::Cancelled
    );
    let protocol = CoreError::Protocol {
        status: 409,
        code: "idempotency_conflict".to_owned(),
        message: "conflict".to_owned(),
        retryable: false,
        details: None,
    };
    assert_eq!(
        classify_core_error(&protocol).category,
        FailureCategory::IdempotencyConflict
    );
    let auth = CoreError::AuthRequired {
        reason: AuthRequiredReason::TokenRejected,
    };
    assert_eq!(
        classify_core_error(&auth).category,
        FailureCategory::AuthRequired
    );
}

#[test]
fn decide_failure_matrix() {
    let now = 1_000_000;

    let network = SendFailure::network("timeout");
    match decide_failure(&network, 0, 0, now, 42) {
        FailureAction::Retry {
            attempt,
            delay_ms,
            next_attempt_at,
        } => {
            assert_eq!(attempt, 1);
            assert!((800..=1_200).contains(&delay_ms));
            assert_eq!(next_attempt_at, now + delay_ms);
        }
        other => panic!("expected retry, got {other:?}"),
    }

    assert_eq!(
        decide_failure(&network, MAX_ATTEMPTS, 0, now, 42),
        FailureAction::Abandon
    );
    assert_eq!(
        decide_failure(&network, 0, MAX_OFFLINE_MS + 1, now, 42),
        FailureAction::Abandon
    );

    let permission = SendFailure::from_server(403, "not_member", None);
    assert_eq!(
        decide_failure(&permission, 0, 0, now, 42),
        FailureAction::Fail
    );

    let idempotency = SendFailure::from_server(409, "idempotency_conflict", None);
    assert_eq!(
        decide_failure(&idempotency, 0, 0, now, 42),
        FailureAction::Fail
    );

    let auth = classify_core_error(&CoreError::AuthRequired {
        reason: AuthRequiredReason::TokenRejected,
    });
    assert_eq!(decide_failure(&auth, 0, 0, now, 42), FailureAction::Pause);

    let mut rate_limited = SendFailure::from_server(429, "rate_limited", None);
    rate_limited.retry_after_ms = Some(5_000);
    match decide_failure(&rate_limited, 0, 0, now, 42) {
        FailureAction::Retry { delay_ms, .. } => assert_eq!(delay_ms, 5_000),
        other => panic!("expected retry with server delay, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// outbox：队列 / 恢复 / 失败重投
// ---------------------------------------------------------------------------

fn outbox_entry(client: &str, created_at: i64) -> OutboxEntry {
    OutboxEntry::new(
        client_id(client),
        "c1",
        "hello",
        Vec::new(),
        Vec::new(),
        None,
        100,
        created_at,
    )
}

#[test]
fn outbox_entry_state_transitions() {
    let mut entry = outbox_entry("cmid-1", 1);
    assert_eq!(entry.state, OutboxState::Queued);
    assert!(entry.is_due(0));
    assert!(entry.mark_sending(10));
    assert_eq!(entry.state, OutboxState::Sending);
    assert!(!entry.mark_sending(11), "发送中不可重复进入");
    assert!(entry.recover_after_restart(20));
    assert_eq!(entry.state, OutboxState::Retry);
    assert_eq!(entry.attempts, 1);
    assert!(!entry.recover_after_restart(21), "非 sending 不恢复");
    assert!(entry.schedule_retry(30, 5_000));
    assert_eq!(entry.attempts, 2);
    assert_eq!(entry.next_attempt_at, 5_030);
    assert!(entry.mark_failed(Some("internal".to_owned()), Some("busy".to_owned())));
    assert!(entry.is_terminal());
    assert!(!entry.schedule_retry(40, 1), "终态不可再排期");
    assert_eq!(entry.last_error_code.as_deref(), Some("internal"));
}

#[test]
fn in_memory_outbox_crud_and_due() {
    let mut store = InMemoryOutbox::new();
    let mut later = outbox_entry("cmid-later", 2);
    later.next_attempt_at = 10_000;
    let mut sooner = outbox_entry("cmid-sooner", 1);
    sooner.next_attempt_at = 5_000;
    store.put(&later).expect("put");
    store.put(&sooner).expect("put");
    assert_eq!(store.len(), 2);

    let due = store.due(9_000, OUTBOX_DUE_LIMIT).expect("due");
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].client_msg_id.as_str(), "cmid-sooner");

    assert_eq!(
        store
            .find(&client_id("cmid-later"))
            .expect("find")
            .map(|e| e.attempts),
        Some(0)
    );
    // UPSERT 语义：同键覆盖而不是新增。
    let mut updated = later.clone();
    updated.attempts = 3;
    store.put(&updated).expect("put");
    assert_eq!(store.len(), 2);
    assert_eq!(
        store
            .find(&client_id("cmid-later"))
            .expect("find")
            .map(|e| e.attempts),
        Some(3)
    );
    let removed = store.remove(&client_id("cmid-later")).expect("remove");
    assert_eq!(removed.map(|entry| entry.attempts), Some(3));
    assert!(
        store
            .find(&client_id("cmid-later"))
            .expect("find")
            .is_none()
    );
}

#[test]
fn outbox_queue_enqueue_begin_settle() {
    let mut queue = OutboxQueue::new(InMemoryOutbox::new());
    let entry = outbox_entry("cmid-1", 1);
    queue.enqueue(&entry).expect("enqueue");

    let sending = queue
        .begin_sending(&client_id("cmid-1"), 10)
        .expect("begin")
        .expect("entry exists");
    assert_eq!(sending.state, OutboxState::Sending);
    let settled = queue
        .settle(&client_id("cmid-1"), 20)
        .expect("settle")
        .expect("entry exists");
    assert_eq!(settled.state, OutboxState::Done);
    assert!(queue.get(&client_id("cmid-1")).expect("get").is_some());
}

#[test]
fn outbox_queue_record_failure_retry_then_permission_fail() {
    let mut queue = OutboxQueue::new(InMemoryOutbox::new());
    queue.enqueue(&outbox_entry("cmid-1", 1)).expect("enqueue");

    let (entry, action) = queue
        .record_failure(
            &client_id("cmid-1"),
            &SendFailure::network("timeout"),
            0,
            10,
        )
        .expect("record")
        .expect("entry exists");
    assert!(action.is_retry());
    assert_eq!(entry.state, OutboxState::Retry);
    assert_eq!(entry.attempts, 1);

    let denied = SendFailure::from_server(403, "not_member", None);
    let (entry, action) = queue
        .record_failure(&client_id("cmid-1"), &denied, 0, 20)
        .expect("record")
        .expect("entry exists");
    assert_eq!(action, FailureAction::Fail);
    assert_eq!(entry.state, OutboxState::Failed);
    assert_eq!(entry.last_error_code.as_deref(), Some("not_member"));
}

#[test]
fn outbox_queue_recovers_in_flight_after_restart() {
    let mut queue = OutboxQueue::new(InMemoryOutbox::new());
    queue.enqueue(&outbox_entry("cmid-1", 1)).expect("enqueue");
    queue.enqueue(&outbox_entry("cmid-2", 2)).expect("enqueue");
    queue
        .begin_sending(&client_id("cmid-1"), 10)
        .expect("begin")
        .expect("entry exists");
    assert_eq!(queue.sending_count().expect("count"), 1);

    let recovered = queue.recover_after_restart(30).expect("recover");
    assert_eq!(recovered, 1);
    let entry = queue
        .get(&client_id("cmid-1"))
        .expect("get")
        .expect("entry exists");
    assert_eq!(entry.state, OutboxState::Retry);
    assert_eq!(entry.attempts, 1);
    assert_eq!(entry.next_attempt_at, 30);
}

// ---------------------------------------------------------------------------
// window：首屏 / 上滑 / 缺口
// ---------------------------------------------------------------------------

fn window_fixture() -> Vec<Message> {
    let mut messages: Vec<Message> = (1..=5).map(|seq| confirmed(seq, seq, "c1")).collect();
    messages.push(optimistic(101, "cmid-a", 10));
    messages.push(optimistic(102, "cmid-b", 20));
    canonical_order(&mut messages);
    messages
}

#[test]
fn page_query_limits_and_anchors() {
    assert_eq!(clamp_page_limit(0), 1);
    assert_eq!(clamp_page_limit(50), 50);
    assert_eq!(clamp_page_limit(10_000), MAX_PAGE_LIMIT);
    assert_eq!(default_page_limit(), DEFAULT_PAGE_LIMIT);

    let older = PageQuery::older(120, 50);
    assert_eq!(older.direction(), PageDirection::Older);
    assert_eq!(older.before_seq(), Some(120));
    assert_eq!(older.after_seq(), None);
    assert_eq!(page_query_params(older), (Some(120), None, 50));

    let newer = PageQuery::newer(7, 500);
    assert_eq!(newer.direction(), PageDirection::Newer);
    assert_eq!(newer.limit(), MAX_PAGE_LIMIT);
    let (before, after, limit) = page_query_params(newer);
    assert_eq!((before, after, limit), (None, Some(7), MAX_PAGE_LIMIT));

    let latest = PageQuery::latest(0);
    assert!(latest.is_latest());
    assert_eq!(latest.limit(), 1);
}

#[test]
fn first_screen_keeps_latest_page_and_all_optimistic() {
    let messages = window_fixture();
    let (confirmed_part, optimistic_part) = split_optimistic(&messages);
    assert_eq!(confirmed_part.len(), 5);
    assert_eq!(optimistic_part.len(), 2);

    let window = first_screen(&messages, 2);
    assert_eq!(window.len(), 4, "最新 2 条已确认 + 2 条乐观行");
    assert_eq!(window[0].seq, 4);
    assert_eq!(window[1].seq, 5);
    assert!(window[2].is_optimistic() && window[3].is_optimistic());
    assert_eq!(first_screen_range(&messages, 2).to_vec(&messages).len(), 4);
}

#[test]
fn older_and_newer_window_slices() {
    let messages = window_fixture();
    let older = older_range(&messages, 5, 2);
    assert_eq!(
        older
            .slice(&messages)
            .iter()
            .map(|m| m.seq)
            .collect::<Vec<_>>(),
        vec![3, 4]
    );
    assert!(older_range(&messages, 1, 2).is_empty());
    assert!(
        older_range(&messages, 3, 50)
            .slice(&messages)
            .iter()
            .all(|m| m.seq < 3)
    );

    let newer = newer_range(&messages, 2, 2);
    assert_eq!(
        newer
            .slice(&messages)
            .iter()
            .map(|m| m.seq)
            .collect::<Vec<_>>(),
        vec![3, 4]
    );
    let beyond = newer_range(&messages, 10, 50);
    assert!(beyond.is_empty());
}

#[test]
fn gap_detection_and_page_estimate() {
    assert_eq!(gap_from_incoming(0, 1), None);
    assert_eq!(gap_from_incoming(5, 6), None);
    assert_eq!(
        gap_from_incoming(0, 3),
        Some(GapFill {
            after_seq: 0,
            target_seq: 3
        })
    );
    assert_eq!(
        gap_from_incoming(5, 7),
        Some(GapFill {
            after_seq: 5,
            target_seq: 7
        })
    );
    let gap = GapFill {
        after_seq: 5,
        target_seq: 7,
    };
    assert_eq!(gap.missing(), 1);
    assert_eq!(gap_pages_needed(gap, 50), 1);
    let wide = GapFill {
        after_seq: 0,
        target_seq: 121,
    };
    assert_eq!(gap_pages_needed(wide, 50), 3);
}

#[test]
fn older_load_plan_matrix() {
    // 窗口为空 / 已到头部。
    assert_eq!(
        plan_older_load(OlderLoadInput {
            window_min_seq: None,
            local_floor_seq: 0,
            has_gap: false,
            head_seq: None,
        }),
        OlderLoad::Exhausted
    );
    assert_eq!(
        plan_older_load(OlderLoadInput {
            window_min_seq: Some(1),
            local_floor_seq: 1,
            has_gap: false,
            head_seq: None,
        }),
        OlderLoad::Exhausted
    );
    // 本地还有更早历史：纯本地。
    assert_eq!(
        plan_older_load(OlderLoadInput {
            window_min_seq: Some(80),
            local_floor_seq: 50,
            has_gap: false,
            head_seq: None,
        }),
        OlderLoad::Local
    );
    // 有洞：先回源填洞。
    assert_eq!(
        plan_older_load(OlderLoadInput {
            window_min_seq: Some(80),
            local_floor_seq: 50,
            has_gap: true,
            head_seq: None,
        }),
        OlderLoad::FillGap { after_seq: 50 }
    );
    // 本地已到 floor：回源更早一页。
    assert_eq!(
        plan_older_load(OlderLoadInput {
            window_min_seq: Some(51),
            local_floor_seq: 50,
            has_gap: false,
            head_seq: None,
        }),
        OlderLoad::FetchOlder { before_seq: 51 }
    );
    // 本地无更早数据：直接回源。
    assert_eq!(
        plan_older_load(OlderLoadInput {
            window_min_seq: Some(20),
            local_floor_seq: 0,
            has_gap: false,
            head_seq: None,
        }),
        OlderLoad::FetchOlder { before_seq: 20 }
    );
    // 已知服务端头部：不再回源。
    assert_eq!(
        plan_older_load(OlderLoadInput {
            window_min_seq: Some(20),
            local_floor_seq: 0,
            has_gap: false,
            head_seq: Some(20),
        }),
        OlderLoad::Exhausted
    );
}

#[test]
fn page_contains_seq_helper() {
    let page = vec![
        make_dto(71, "c1", SenderKind::Account, "acc0000000002"),
        make_dto(72, "c1", SenderKind::Account, "acc0000000002"),
    ];
    assert!(page_contains_seq(&page, 72));
    assert!(!page_contains_seq(&page, 73));
}
