//! P2-F 平台接线纯函数件（关窗分支/键盘发送）+ H2 NotificationGate Windows 适配纯函数测试。
//!
//! 通知规则/文案/去重/节流本体在 pod-core `runtime::notification_gate`（core 表驱动单测）；
//! 这里只锁 Windows 的 host flags/A2 activeId/CoreMeta 投影/gate 消费与文案路由。

use std::collections::HashMap;

use pod_core::db::{MessageRow, MessageState};
use pod_core::protocol::types::{AttachmentKind, MessageAttachment, Sender, SenderKind};
use pod_core::runtime::{
    NotificationAction, NotificationConversation, NotificationGate, NotificationHost,
    NotificationInput, NotificationMessage, POD_SYSTEM_CONVERSATION_ID,
};

use super::super::state::{
    CloseAction, CoreMeta, can_send_draft, close_action, notification_active_conversation_id,
    notification_conversation_for, notification_host, notification_now_ms,
    notification_toast_route,
};
use crate::route::{NavSection, Screen};
use crate::ui_prefs::CloseBehavior;

// ------------------------------------------------------------------
// P2-F 平台接线纯函数单测（不启动 GUI）
// ------------------------------------------------------------------
// 注：多显示器 clamp / 物理像素↔点 / 窗口状态 JSON 迁移的单测在
// `platform::window_state::tests`；托盘事件映射在 `platform::tray::tests`；
// 单实例载荷校验/watcher 在 `platform::single_instance::tests`；深链与注册命令在
// `platform::deep_link::tests`；AUMID 命令与通知线程上限在 `platform::toast::tests`。

/// 关窗分支（`desktop/01` §2.8）：托盘不可用恒退出；否则按设置项。
#[test]
fn close_action_honors_setting_and_tray_availability() {
    use CloseBehavior::{HideToTray, Quit};
    assert_eq!(
        close_action(true, HideToTray),
        CloseAction::HideToTray,
        "默认隐藏到托盘"
    );
    assert_eq!(close_action(true, Quit), CloseAction::Quit, "设置=退出");
    assert_eq!(
        close_action(false, HideToTray),
        CloseAction::Quit,
        "无托盘能力时隐藏后无法恢复 → 降级退出"
    );
    assert_eq!(close_action(false, Quit), CloseAction::Quit);
}

/// 键盘发送前置条件（动作层 `UiAction::SendMessage` → `can_send_draft`）：
/// 与 1.0.0-rc3 一致（草稿 trim 后非空 + 无在途发送）；键盘与点击「发送」共用 `send_draft`。
#[test]
fn keyboard_send_requires_non_empty_draft_and_no_in_flight() {
    assert!(can_send_draft("你好", 0));
    assert!(can_send_draft("  多行\n草稿  ", 0), "首尾空白不影响判定");
    assert!(!can_send_draft("", 0), "空草稿不发送");
    assert!(!can_send_draft("   \n\t ", 0), "纯空白草稿不发送");
    assert!(!can_send_draft("你好", 1), "有在途发送时不再发第二条");
    assert!(!can_send_draft("你好", 3));
}

// ------------------------------------------------------------------
// H2 NotificationGate Windows host adapter
// ------------------------------------------------------------------

fn message_row(
    conversation_id: &str,
    message_id: Option<&str>,
    seq: i64,
    text: &str,
    sender_kind: SenderKind,
    sender_name: Option<&str>,
    attachment_names: &[&str],
) -> MessageRow {
    MessageRow {
        id: seq.max(1),
        conversation_id: conversation_id.to_owned(),
        message_id: message_id.map(str::to_owned),
        client_msg_id: None,
        seq,
        at_ms: 1_766_580_000_000 + seq,
        sender: Sender {
            kind: sender_kind,
            id: None,
            name: sender_name.map(str::to_owned),
        },
        text: text.to_owned(),
        attachments: attachment_names
            .iter()
            .enumerate()
            .map(|(index, name)| MessageAttachment {
                kind: AttachmentKind::Chat,
                id: format!("{:032x}", index + 1),
                name: (*name).to_owned(),
                size: 12,
                mime: "text/plain".to_owned(),
                duration_ms: None,
            })
            .collect(),
        mentions: Vec::new(),
        reply_to_id: None,
        reply_to_seq: None,
        state: MessageState::Synced,
        is_mine: false,
        created_at: 0,
    }
}

fn message_input(row: &MessageRow, conversation: &NotificationConversation) -> NotificationInput {
    NotificationInput::MessageAppended {
        message: NotificationMessage::from(row),
        replay: false,
        conversation: conversation.clone(),
    }
}

fn conversation_meta(protocol_id: &str, title: &str, muted: bool, is_group: bool) -> CoreMeta {
    CoreMeta {
        protocol_id: protocol_id.to_owned(),
        last_seq: 0,
        raw_title: title.to_owned(),
        muted,
        is_group,
    }
}

/// host flags 逐项如实映射；notifications_ready 仅作 system_enabled 输入（非 reset 信号）。
#[test]
fn notification_host_maps_flags_and_monotonic_now() {
    assert_eq!(
        notification_host(true, true, true, true, Some("c1".to_owned())),
        NotificationHost {
            authenticated: true,
            notifications_enabled: true,
            system_enabled: true,
            app_visible: true,
            active_conversation_id: Some("c1".to_owned()),
        }
    );
    assert_eq!(
        notification_host(false, false, false, false, None),
        NotificationHost::default()
    );
    assert_eq!(notification_now_ms(0.0), 0);
    assert_eq!(notification_now_ms(-1.0), 0);
    assert_eq!(notification_now_ms(1.2345), 1_234);
    assert_eq!(notification_now_ms(f64::NAN), 0);
}

/// A2 硬约束：activeId 只有 **Shell + 会话 Tab** 才传 selected 的协议 id / PodSystem 哨兵；
/// Settings/联系人/动态/网盘 Tab（即使 selected 保留旧会话）必须 None，不抑制通知。
#[test]
fn notification_active_id_is_only_shell_conversations_and_uses_pod_system_sentinel() {
    let mut meta = HashMap::new();
    meta.insert(7, conversation_meta("c7", "小助手", false, false));
    meta.insert(
        crate::pod_system::POD_SYSTEM_VIEW_ID,
        conversation_meta(
            crate::pod_system::POD_SYSTEM_ROUTE_ID,
            "Pod系统",
            false,
            false,
        ),
    );
    assert_eq!(
        notification_active_conversation_id(
            Screen::Shell,
            NavSection::Conversations,
            Some(7),
            &meta,
        )
        .as_deref(),
        Some("c7"),
        "当前会话 Tab + Shell：activeId 应为协议 id"
    );
    assert_eq!(
        notification_active_conversation_id(
            Screen::Shell,
            NavSection::Conversations,
            Some(crate::pod_system::POD_SYSTEM_VIEW_ID),
            &meta,
        )
        .as_deref(),
        Some("pod_system"),
        "PodSystem activeId 必须是 core 哨兵 pod_system（不是 route id pod-system）"
    );
    for nav in [
        NavSection::Settings,
        NavSection::Contacts,
        NavSection::Moments,
        NavSection::Drive,
    ] {
        assert_eq!(
            notification_active_conversation_id(Screen::Shell, nav, Some(7), &meta),
            None,
            "{nav:?} Tab 必须 None（Settings/其他 Tab 不抑制通知）"
        );
        assert_eq!(
            notification_active_conversation_id(
                Screen::Shell,
                nav,
                Some(crate::pod_system::POD_SYSTEM_VIEW_ID),
                &meta,
            ),
            None,
            "{nav:?} Tab 即使 selected 是 PodSystem 也不得抑制 DeviceRequest"
        );
    }
    assert_eq!(
        notification_active_conversation_id(
            Screen::Login,
            NavSection::Conversations,
            Some(7),
            &meta
        ),
        None,
        "登录页 activeId 必须 None"
    );
    assert_eq!(
        notification_active_conversation_id(Screen::Shell, NavSection::Conversations, None, &meta),
        None
    );
    // content 的 pod_system → 点击 route id pod-system；普通会话 id 原样。
    assert_eq!(
        notification_toast_route(POD_SYSTEM_CONVERSATION_ID),
        crate::pod_system::POD_SYSTEM_ROUTE_ID
    );
    assert_eq!(notification_toast_route("c7"), "c7");
}

/// CoreMeta 投影：raw_title（不能用 view 空标题回退的 id）、muted、is_group 与 unread。
#[test]
fn notification_conversation_uses_meta_raw_title_muted_group_and_unread() {
    let meta = conversation_meta("g5", " 三人小组 ", true, true);
    assert_eq!(
        notification_conversation_for(Some(&meta), 4),
        NotificationConversation {
            is_group: true,
            title: " 三人小组 ".to_owned(),
            unread_count: 4,
            muted: true,
        }
    );
    let blank = conversation_meta("g6", "", false, false);
    assert_eq!(
        notification_conversation_for(Some(&blank), 0).title,
        "",
        "raw_title 空串必须保留，不得拿协议 id / view.title 兜底"
    );
    assert_eq!(
        notification_conversation_for(None, 9),
        NotificationConversation::default(),
        "meta 缺失按设计用 Default（cache miss）"
    );
}

/// Windows 投影经 core gate：群前缀、空白折叠、120 截断由 core 产出；
/// MUTED 抑制不消费；seq<=0 / SYSTEM 不通知；附件-only / 空文本走共享标准文案。
#[test]
fn notification_message_gate_consumes_windows_projection_and_shared_copy() {
    let host = notification_host(true, true, true, false, None);
    let meta = conversation_meta("g1", "三人小组", false, true);
    let conv = notification_conversation_for(Some(&meta), 2);
    let row = message_row(
        "g1",
        Some("m5"),
        5,
        "第一行\n   第二行",
        SenderKind::Account,
        Some("Alice"),
        &[],
    );
    let mut gate = NotificationGate::new();
    let NotificationAction::Show(content) =
        gate.dispatch(message_input(&row, &conv), &host, 10_000)
    else {
        panic!("群聊新消息应 Show");
    };
    assert_eq!(content.conversation_id, "g1");
    assert_eq!(content.title, "三人小组");
    assert_eq!(
        content.body, "Alice：第一行 第二行",
        "群前缀 + 空白折叠由 core 产出"
    );
    assert_eq!(content.unread_count, 3, "unread_count(2)+1");
    assert_eq!(content.when_ms, row.at_ms);
    assert_eq!(
        gate.dispatch(message_input(&row, &conv), &host, 20_000),
        NotificationAction::None,
        "同 messageId key 去重（即使已过节流窗）"
    );

    // muted 在去重/节流之前直接 None，且不消费 seen/last：解禁后同一条可再 Show。
    let muted = NotificationConversation {
        muted: true,
        ..conv.clone()
    };
    let mut gate = NotificationGate::new();
    assert_eq!(
        gate.dispatch(message_input(&row, &muted), &host, 10_000),
        NotificationAction::None,
        "muted 必须抑制"
    );
    assert!(
        matches!(
            gate.dispatch(message_input(&row, &conv), &host, 10_000),
            NotificationAction::Show(_)
        ),
        "muted 抑制不消费：解禁后同一消息可通知"
    );

    let mut gate = NotificationGate::new();
    let zero = message_row(
        "c1",
        Some("m0"),
        0,
        "seq0",
        SenderKind::Account,
        Some("Alice"),
        &[],
    );
    let c1 = conversation_meta("c1", "小助手", false, false);
    let c1 = notification_conversation_for(Some(&c1), 0);
    assert_eq!(
        gate.dispatch(message_input(&zero, &c1), &host, 10_000),
        NotificationAction::None,
        "seq<=0 不得通知"
    );
    let system = message_row(
        "c1",
        Some("m-sys"),
        2,
        "系统通知",
        SenderKind::System,
        None,
        &[],
    );
    assert_eq!(
        gate.dispatch(message_input(&system, &c1), &host, 20_000),
        NotificationAction::None,
        "sender SYSTEM 不得通知"
    );

    // 附件-only：text 空白 → 共享附件摘要；raw title 为空 → sender 兜底（不是 conversation id）。
    let blank = NotificationConversation::default();
    let attachment = message_row(
        "c1",
        Some("m-attach"),
        3,
        " \n\t ",
        SenderKind::Account,
        Some("小助手"),
        &["photo.jpg"],
    );
    let mut gate = NotificationGate::new();
    let NotificationAction::Show(content) =
        gate.dispatch(message_input(&attachment, &blank), &host, 10_000)
    else {
        panic!("附件-only 应 Show");
    };
    assert_eq!(content.title, "小助手");
    assert_eq!(content.body, "[附件] photo.jpg");

    let empty = message_row(
        "c1",
        Some("m-empty"),
        4,
        "  \n\t ",
        SenderKind::Account,
        Some("小助手"),
        &[],
    );
    let mut gate = NotificationGate::new();
    let NotificationAction::Show(content) =
        gate.dispatch(message_input(&empty, &blank), &host, 10_000)
    else {
        panic!("空文本应走共享 fallback Show");
    };
    assert_eq!(content.body, "收到一条新消息");
}

/// 前台抑制严格按 host.app_visible + activeId：A2 的 Settings/其他 Tab 是 None → 不抑制；
/// 当前会话可见才抑制且抑制不消费（窗口隐藏后同一消息可 Show）；visible other 也 Show。
#[test]
fn notification_gate_foreground_suppression_respects_a2_active_id() {
    let meta = conversation_meta("c1", "小助手", false, false);
    let mut all = HashMap::new();
    all.insert(7, meta.clone());
    let conv = notification_conversation_for(Some(&meta), 0);
    let row = message_row(
        "c1",
        Some("m9"),
        9,
        "你好",
        SenderKind::Account,
        Some("Alice"),
        &[],
    );
    let active_current = notification_active_conversation_id(
        Screen::Shell,
        NavSection::Conversations,
        Some(7),
        &all,
    );
    assert_eq!(active_current.as_deref(), Some("c1"));
    let visible_current = notification_host(true, true, true, true, active_current.clone());
    let mut gate = NotificationGate::new();
    assert_eq!(
        gate.dispatch(message_input(&row, &conv), &visible_current, 10_000),
        NotificationAction::None,
        "Shell+会话 Tab 且可见当前会话 → 抑制"
    );
    let hidden_current = notification_host(true, true, true, false, active_current);
    assert!(
        matches!(
            gate.dispatch(message_input(&row, &conv), &hidden_current, 10_000),
            NotificationAction::Show(_)
        ),
        "被前台抑制不消费：窗口隐藏后同一消息应 Show"
    );

    // Settings Tab：即使 selected 仍是 c7，activeId 必须 None → 窗口可见也展示。
    let settings_active =
        notification_active_conversation_id(Screen::Shell, NavSection::Settings, Some(7), &all);
    assert_eq!(settings_active, None);
    let visible_settings = notification_host(true, true, true, true, settings_active);
    let mut gate = NotificationGate::new();
    assert!(
        matches!(
            gate.dispatch(message_input(&row, &conv), &visible_settings, 10_000),
            NotificationAction::Show(_)
        ),
        "Settings/其他 Tab 不抑制消息通知（A2 硬约束）"
    );

    let visible_other = notification_host(true, true, true, true, Some("c2".to_owned()));
    let mut gate = NotificationGate::new();
    assert!(
        matches!(
            gate.dispatch(message_input(&row, &conv), &visible_other, 10_000),
            NotificationAction::Show(_)
        ),
        "可见但 active 是别的会话 → 展示"
    );
    let visible_pod = notification_host(
        true,
        true,
        true,
        true,
        Some(POD_SYSTEM_CONVERSATION_ID.to_owned()),
    );
    let mut gate = NotificationGate::new();
    assert!(
        matches!(
            gate.dispatch(message_input(&row, &conv), &visible_pod, 10_000),
            NotificationAction::Show(_)
        ),
        "消息前台抑制只比较会话协议 id；pod_system active 不抑制普通会话消息"
    );
}

/// DeviceRequest 走同一 gate/host flags：开关、notifications_ready、可见前台 PodSystem 抑制；
/// 抑制前先记录 requestId（重复 created 不再弹）；静默 created-only；文案来自 core；
/// pod_system → route id pod-system；Settings Tab activeId=None 不抑制。
#[test]
fn notification_gate_device_request_uses_same_host_flags_and_shared_copy() {
    let request =
        |event: &str, request_id: &str, server_time_ms: i64| NotificationInput::DeviceRequest {
            event: event.to_owned(),
            request_id: request_id.to_owned(),
            server_time_ms,
        };
    // 开关关闭：不 Show；但先在 gate 记 seen → 之后开开关重复 created 不再弹。
    let mut gate = NotificationGate::new();
    let disabled = notification_host(true, false, true, false, None);
    assert_eq!(
        gate.dispatch(request("created", "dr1", 1_000), &disabled, 1),
        NotificationAction::None,
        "notifications_enabled=false 抑制 DeviceRequest"
    );
    let enabled = notification_host(true, true, true, false, None);
    assert_eq!(
        gate.dispatch(request("created", "dr1", 1_000), &enabled, 2),
        NotificationAction::None,
        "DeviceRequest 在抑制判断前记录 seen：开开关后同 requestId 不再弹"
    );

    // notifications_ready=false 映射 system_enabled=false：抑制且记录 seen。
    let mut gate = NotificationGate::new();
    let not_ready = notification_host(true, true, false, false, None);
    assert_eq!(
        gate.dispatch(request("created", "dr-ready", 1_000), &not_ready, 1),
        NotificationAction::None,
        "notifications_ready=false 时 DeviceRequest 也抑制"
    );
    assert_eq!(
        gate.dispatch(request("created", "dr-ready", 1_000), &enabled, 2),
        NotificationAction::None,
        "抑制前记录 seen：ready 后重复 created 不补弹"
    );

    // 前台 PodSystem 可见：仅 activeId == pod_system 抑制；Settings 映射 None 不抑制。
    let pod_meta = conversation_meta(
        crate::pod_system::POD_SYSTEM_ROUTE_ID,
        "Pod系统",
        false,
        false,
    );
    let mut meta = HashMap::new();
    meta.insert(crate::pod_system::POD_SYSTEM_VIEW_ID, pod_meta);
    let pod_active = notification_active_conversation_id(
        Screen::Shell,
        NavSection::Conversations,
        Some(crate::pod_system::POD_SYSTEM_VIEW_ID),
        &meta,
    );
    assert_eq!(pod_active.as_deref(), Some(POD_SYSTEM_CONVERSATION_ID));
    let visible_pod = notification_host(true, true, true, true, pod_active.clone());
    let mut gate = NotificationGate::new();
    assert_eq!(
        gate.dispatch(request("created", "dr-pod", 1_000), &visible_pod, 1),
        NotificationAction::None,
        "前台可见 PodSystem → DeviceRequest 抑制"
    );
    assert_eq!(
        gate.dispatch(request("created", "dr-pod", 1_000), &enabled, 2),
        NotificationAction::None,
        "前台 PodSystem 抑制前已记 seen：切走/重复 created 仍不补弹（设计 4.5 顺序）"
    );
    let settings_active = notification_active_conversation_id(
        Screen::Shell,
        NavSection::Settings,
        Some(crate::pod_system::POD_SYSTEM_VIEW_ID),
        &meta,
    );
    assert_eq!(
        settings_active, None,
        "Settings Tab 即使 selected=PodSystem 也 None"
    );
    let visible_settings = notification_host(true, true, true, true, settings_active);
    let mut gate = NotificationGate::new();
    assert!(
        matches!(
            gate.dispatch(
                request("created", "dr-settings", 1_000),
                &visible_settings,
                1
            ),
            NotificationAction::Show(_)
        ),
        "Settings Tab activeId=None → 前台可见也显示设备请求通知"
    );

    // 正常 Show：canonical 静态文案，when=serverTime.max(0)，unread=0；route 映射。
    let mut gate = NotificationGate::new();
    let NotificationAction::Show(content) =
        gate.dispatch(request("created", "dr-show", 1_234), &enabled, 9_999)
    else {
        panic!("正常 created 应 Show");
    };
    assert_eq!(content.conversation_id, POD_SYSTEM_CONVERSATION_ID);
    assert_eq!(content.title, "Pod系统");
    assert_eq!(content.body, "有新设备请求待批准，请核对指纹");
    assert_eq!(content.unread_count, 0);
    assert_eq!(content.when_ms, 1_234);
    assert_eq!(
        notification_toast_route(&content.conversation_id),
        crate::pod_system::POD_SYSTEM_ROUTE_ID,
        "device content pod_system → toast 点击 route pod-system"
    );
    assert_eq!(
        gate.dispatch(request("created", "dr-show", 1_234), &enabled, 20_000),
        NotificationAction::None,
        "同 requestId 重复 created 不再弹"
    );

    // resolved 不记录 seen、不弹；之后同 requestId created 仍可 Show。
    let mut gate = NotificationGate::new();
    assert_eq!(
        gate.dispatch(request("resolved", "dr-late", 1_234), &enabled, 1),
        NotificationAction::None,
        "resolved 不产生通知"
    );
    assert!(
        matches!(
            gate.dispatch(request("created", "dr-late", 1_234), &enabled, 2),
            NotificationAction::Show(_)
        ),
        "resolved 不记 seen：之后同 requestId 的 created 仍可 Show"
    );
}

/// ReadUpdated 的 peer/read_seq → Cancel 语义与 Reset 边界（gate 侧）；
/// Windows 的 reducer 必须把所有 ReadUpdated（含 peer）转成 gate effect，且不能因
/// notifications_ready 变真而 reset（见 worker_event_reducer 测试）。
#[test]
fn notification_gate_read_cancel_does_not_clear_dedupe_and_reset_allows_same_seq_again() {
    let host = notification_host(true, true, true, false, None);
    let meta = conversation_meta("c1", "小助手", false, false);
    let conv = notification_conversation_for(Some(&meta), 0);
    let row = message_row(
        "c1",
        Some("m5"),
        5,
        "你好",
        SenderKind::Account,
        Some("Alice"),
        &[],
    );
    let mut gate = NotificationGate::new();
    assert!(matches!(
        gate.dispatch(message_input(&row, &conv), &host, 10_000),
        NotificationAction::Show(_)
    ));
    assert_eq!(
        gate.dispatch(
            NotificationInput::ReadUpdated {
                conversation_id: "c1".to_owned(),
                read_seq: 5,
                peer: true,
            },
            &host,
            10_001,
        ),
        NotificationAction::None,
        "peer=true 不影响本机通知取消"
    );
    assert_eq!(
        gate.dispatch(
            NotificationInput::ReadUpdated {
                conversation_id: "c1".to_owned(),
                read_seq: 4,
                peer: false,
            },
            &host,
            10_002,
        ),
        NotificationAction::None,
        "read_seq < last_notified_seq 不取消"
    );
    assert_eq!(
        gate.dispatch(
            NotificationInput::ReadUpdated {
                conversation_id: "c1".to_owned(),
                read_seq: 5,
                peer: false,
            },
            &host,
            10_003,
        ),
        NotificationAction::Cancel {
            conversation_id: "c1".to_owned(),
        }
    );
    assert_eq!(
        gate.dispatch(message_input(&row, &conv), &host, 20_000),
        NotificationAction::None,
        "ReadUpdated 不清 dedupe：同 messageId 仍不得再通知"
    );
    gate.reset();
    assert!(
        matches!(
            gate.dispatch(message_input(&row, &conv), &host, 30_000),
            NotificationAction::Show(_)
        ),
        "Reset 清空 dedupe 后同 seq 可再次 Show（新会话/重登边界）"
    );
    assert_eq!(
        gate.dispatch(NotificationInput::Reset, &host, 30_001),
        NotificationAction::None,
        "NotificationInput::Reset 等价 reset 且返回 None"
    );
}
