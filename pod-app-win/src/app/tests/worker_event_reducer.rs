//! 纯 reducer 回归：不启动 GUI/worker，只构造 SessionViewState，验证 (state,event)->effects。
#![allow(clippy::field_reassign_with_default)]

use super::super::TrustRequestKind;
use super::super::worker_event_reducer::{SessionViewState, UiEffect, reduce_worker_event};
use crate::worker::{ConnState, WorkerEvent};

fn notice_text(effects: &[UiEffect]) -> Option<&str> {
    effects.iter().find_map(|effect| match effect {
        UiEffect::Notice { text, .. } => Some(text.as_str()),
        _ => None,
    })
}

#[test]
fn state_online_transition_updates_view_and_requests_trust_refresh() {
    let mut state = SessionViewState::default();
    state.conn_state = ConnState::Syncing;
    state.sync_error = Some("old".to_owned());

    let effects = reduce_worker_event(
        &mut state,
        1,
        WorkerEvent::State {
            state: ConnState::Online,
            detail: Some("在线".to_owned()),
        },
    );

    assert_eq!(state.conn_state, ConnState::Online);
    assert!(state.connected);
    assert_eq!(state.connection, "在线");
    assert!(state.notifications_ready);
    assert_eq!(state.sync_error, None);
    assert!(matches!(effects.as_slice(), [UiEffect::RefreshTrust]));

    // 已在 online 的重复状态不再触发第二次 refresh。
    let effects = reduce_worker_event(
        &mut state,
        2,
        WorkerEvent::State {
            state: ConnState::Online,
            detail: None,
        },
    );
    assert!(effects.is_empty());
}

#[test]
fn auth_failed_clears_submission_snapshot_and_busy() {
    let mut state = SessionViewState::default();
    state.busy = true;
    state.login_cancelling = true;
    state.connected = true;
    state.conn_state = ConnState::Authenticating;
    state.pending_auth_server = Some("http://old".to_owned());
    state.auto_login = Some(super::super::state::AutoLoginStatus {
        label: "acct".to_owned(),
        server: "http://old".to_owned(),
    });

    let effects = reduce_worker_event(
        &mut state,
        7,
        WorkerEvent::AuthFailed("密码错误".to_owned()),
    );

    assert_eq!(state.login_error.as_deref(), Some("密码错误"));
    assert_eq!(state.pending_auth_server, None);
    assert!(!state.busy);
    assert!(!state.login_cancelling);
    assert!(!state.connected);
    assert_eq!(state.conn_state, ConnState::Idle);
    assert_eq!(state.connection, ConnState::Idle.label());
    assert!(state.auto_login.is_none());
    assert!(state.enrollment_wait.is_none());
    assert!(effects.is_empty());
}

#[test]
fn send_settled_counts_and_agent_not_attached_hint_rules() {
    let mut state = SessionViewState::default();
    state.frame_time = 12.5;
    state.send_in_flight = 2;

    let effects = reduce_worker_event(
        &mut state,
        9,
        WorkerEvent::SendSettled {
            client_msg_id: "m1".to_owned(),
            result: Ok(5),
            error_code: None,
        },
    );
    assert_eq!(state.send_in_flight, 1);
    assert_eq!(state.send_count, 1);
    assert_eq!(notice_text(&effects), Some("已发送（seq 5）"));

    let effects = reduce_worker_event(
        &mut state,
        10,
        WorkerEvent::SendSettled {
            client_msg_id: "m2".to_owned(),
            result: Err("agent_not_attached".to_owned()),
            error_code: Some(pod_core::protocol::errors::codes::AGENT_NOT_ATTACHED.to_owned()),
        },
    );
    assert_eq!(state.send_in_flight, 0);
    assert_eq!(state.send_count, 1);
    assert_eq!(notice_text(&effects), Some("agent_not_attached"));
}

#[test]
fn trust_state_only_finishes_its_own_request_id_and_keeps_newer_busy() {
    let mut state = SessionViewState::default();
    state.trust_loading = true;
    state.device_request_busy = true;
    state.device_name_sync_pending = true;
    state.trust_inflight.insert(1, TrustRequestKind::Refresh);
    state
        .trust_inflight
        .insert(2, TrustRequestKind::Approve("dr1".to_owned()));

    let effects = reduce_worker_event(
        &mut state,
        1,
        WorkerEvent::TrustState {
            devices: Vec::new(),
            requests: Vec::new(),
        },
    );

    assert_eq!(state.trust_inflight.len(), 1);
    assert!(state.trust_loading, "旧 TrustState 不能清掉仍在途的批准");
    assert!(state.device_request_busy);
    assert!(
        !state.device_name_sync_pending,
        "成功 TrustState 才消费一次性设备名同步"
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, UiEffect::SyncTrustRequestsToPodSystem))
    );

    // D-07：失败不消费 device_name_sync_pending；也只清自己的 request id。
    state.device_name_sync_pending = true;
    let _ = reduce_worker_event(
        &mut state,
        2,
        WorkerEvent::TrustActionFailed("批准失败".to_owned()),
    );
    assert_eq!(state.trust_error.as_deref(), Some("批准失败"));
    assert!(state.device_name_sync_pending);
    assert!(!state.trust_loading);
    assert!(!state.device_request_busy);
}

#[test]
fn moments_append_requires_matching_load_request_id() {
    let mut state = SessionViewState::default();
    state.moments_cursor = Some("old-cursor".to_owned());
    state.moments_has_more = true;
    state.moments_load_request = Some(42);

    // 过期的分页回包：不能改游标/列表。
    let effects = reduce_worker_event(
        &mut state,
        41,
        WorkerEvent::Moments {
            items: Vec::new(),
            has_more: false,
            cursor: None,
            append: true,
        },
    );
    assert_eq!(state.moments_cursor.as_deref(), Some("old-cursor"));
    assert_eq!(state.moments_load_request, Some(42));
    assert!(effects.iter().any(|e| matches!(e, UiEffect::Info(_))));

    // 当前请求的回包：接受并消费 pending。
    let _ = reduce_worker_event(
        &mut state,
        42,
        WorkerEvent::Moments {
            items: Vec::new(),
            has_more: true,
            cursor: Some("next".to_owned()),
            append: true,
        },
    );
    assert_eq!(state.moments_cursor.as_deref(), Some("next"));
    assert_eq!(state.moments_load_request, None);

    // 全量快照同样淘汰 pending。
    state.moments_load_request = Some(43);
    let _ = reduce_worker_event(
        &mut state,
        44,
        WorkerEvent::Moments {
            items: Vec::new(),
            has_more: false,
            cursor: None,
            append: false,
        },
    );
    assert_eq!(state.moments_load_request, None);
}

#[test]
fn attachment_progress_is_an_effect_and_logout_resets_view_with_effects() {
    let mut state = SessionViewState::default();
    let effects = reduce_worker_event(
        &mut state,
        77,
        WorkerEvent::AttachmentProgress {
            file_id: "f1".to_owned(),
            received: 10,
            total: Some(100),
            request_id: 77,
        },
    );
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        &effects[0],
        UiEffect::DeliverAttachmentProgress {
            file_id,
            received,
            total,
            request_id,
        } if file_id == "f1" && *received == 10 && *total == Some(100) && *request_id == 77
    ));

    state.auth = Some(Default::default());
    state.pending_auth_server = Some("http://x".to_owned());
    state.connected = true;
    state.conn_state = ConnState::Online;
    state.busy = true;
    state.send_in_flight = 3;
    state.trust_loading = true;
    state.device_name_sync_pending = true;
    state.moments_load_request = Some(8);

    let effects = reduce_worker_event(
        &mut state,
        78,
        WorkerEvent::LoggedOut {
            reason: Some("登录已失效".to_owned()),
        },
    );
    assert!(state.auth.is_none());
    assert!(state.pending_auth_server.is_none());
    assert_eq!(state.conn_state, ConnState::Idle);
    assert!(!state.connected);
    assert!(!state.busy);
    assert_eq!(state.send_in_flight, 0);
    assert!(!state.trust_loading);
    assert!(!state.device_name_sync_pending);
    assert_eq!(state.moments_load_request, None);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::ResetAfterLogout))
    );
    assert!(notice_text(&effects).is_some());
}

#[test]
fn download_terminal_effects_carry_request_id_for_scoped_progress_clear() {
    let mut state = SessionViewState::default();
    for (event, expected) in [
        (
            WorkerEvent::AttachmentDownloadCancelled {
                file_id: "f1".to_owned(),
                request_id: 41,
            },
            41,
        ),
        (
            WorkerEvent::AttachmentSaved {
                file_id: "f1".to_owned(),
                path: "C:/x".to_owned(),
                request_id: 42,
            },
            42,
        ),
        (
            WorkerEvent::AttachmentDownloadFailed {
                file_id: "f1".to_owned(),
                error: "boom".to_owned(),
                request_id: 43,
            },
            43,
        ),
    ] {
        let effects = reduce_worker_event(&mut state, 0, event);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                UiEffect::ClearDownloadProgress {
                    file_id,
                    request_id,
                } if file_id == "f1" && *request_id == expected
            )),
            "结束回执的清理 effect 必须携带原 request_id={expected}：{effects:?}"
        );
    }
}

#[test]
fn device_request_settled_finishes_matching_approve_action_only() {
    let mut state = SessionViewState::default();
    state.device_request_busy = true;
    state
        .trust_inflight
        .insert(3, TrustRequestKind::Approve("dr2".to_owned()));
    state
        .trust_inflight
        .insert(4, TrustRequestKind::Reject("dr3".to_owned()));

    let effects = reduce_worker_event(
        &mut state,
        3,
        WorkerEvent::DeviceRequestSettled {
            request_id: "dr2".to_owned(),
            state: "approved".to_owned(),
        },
    );

    assert_eq!(state.trust_inflight.len(), 1);
    assert!(state.device_request_busy, "另一个 reject 还在途");
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, UiEffect::HandleDeviceRequestSettled { .. }))
    );
}

fn test_conversation(id: u64) -> crate::demo::Conversation {
    crate::demo::Conversation {
        id,
        title: format!("c{id}"),
        last_message: String::new(),
        unread: 0,
        updated_at: String::new(),
        avatar: String::new(),
        messages: Vec::new(),
        kind: crate::demo::ConversationKind::Normal,
        sort_at_ms: 0,
    }
}

#[test]
fn authenticated_uses_submitted_server_snapshot_and_returns_effect() {
    let mut state = SessionViewState::default();
    state.pending_auth_server = Some("http://submitted".to_owned());
    state.login_server = "http://edited".to_owned();
    state.busy = true;
    state.login_cancelling = true;
    state.login_error = Some("old".to_owned());

    let effects = reduce_worker_event(
        &mut state,
        55,
        WorkerEvent::Authenticated(Default::default()),
    );
    assert!(state.auth.is_some());
    assert!(!state.busy);
    assert!(!state.login_cancelling);
    assert!(state.login_error.is_none());
    assert!(state.pending_auth_server.is_none());
    assert!(state.device_name_sync_pending);
    assert!(matches!(
        effects.as_slice(),
        [UiEffect::CompleteAuthentication { submitted_server, .. }]
            if submitted_server == "http://submitted"
    ));
}

#[test]
fn conversations_snapshot_fills_meta_selects_and_requests_messages_read() {
    let mut state = SessionViewState::default();
    let snapshot = crate::worker::ConversationSnapshot {
        view_id: 7,
        protocol_id: "c7".to_owned(),
        last_seq: 12,
        view: test_conversation(7),
    };
    let effects = reduce_worker_event(&mut state, 60, WorkerEvent::Conversations(vec![snapshot]));
    assert_eq!(state.core_meta.get(&7).map(|meta| meta.last_seq), Some(12));
    assert_eq!(state.selected, Some(7));
    assert_eq!(state.conversations.len(), 1);
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, UiEffect::LoadMessages(7)))
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, UiEffect::MarkReadSelected))
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, UiEffect::ConsumePendingRoute))
    );
}

/// FLOW-PERF-06 证明性回归（红→绿）：Conversations 快照保留已加载消息窗口，并应
/// **move 旧 Vec**（同分配地址/容量）— 不是把每条 Message 正文 clone 一份。
#[test]
fn conversations_snapshot_moves_loaded_messages_without_clone() {
    let mut state = SessionViewState::default();
    state.selected = Some(7);
    let mut old = test_conversation(7);
    old.messages = vec![
        crate::demo::Message::local("a".to_owned()),
        crate::demo::Message::local("b".to_owned()),
        crate::demo::Message::local("c".to_owned()),
    ];
    let ptr = old.messages.as_ptr();
    let cap = old.messages.capacity();
    state.conversations = vec![old];

    let snapshot = crate::worker::ConversationSnapshot {
        view_id: 7,
        protocol_id: "c7".to_owned(),
        last_seq: 12,
        view: test_conversation(7),
    };
    let effects = reduce_worker_event(&mut state, 60, WorkerEvent::Conversations(vec![snapshot]));

    let restored = state
        .conversations
        .iter()
        .find(|conversation| conversation.id == 7)
        .expect("快照后应有会话 7");
    assert_eq!(
        restored
            .messages
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b", "c"],
        "已加载消息窗口应原样保留"
    );
    assert_eq!(
        restored.messages.as_ptr(),
        ptr,
        "快照应 move 旧 messages Vec（不 clone 正文）"
    );
    assert_eq!(restored.messages.capacity(), cap);
    assert_eq!(state.selected, Some(7), "选中会话保持不变");
    assert_eq!(
        state.core_meta.get(&7).map(|meta| meta.last_seq),
        Some(12),
        "快照的 meta 照常刷新"
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::LoadMessages(_))),
        "已有非空窗口不应触发 LoadMessages"
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::MarkReadSelected))
    );
}

#[test]
fn conversation_hidden_and_cleared_update_pure_view_state() {
    use super::super::state::CoreMeta;

    let mut state = SessionViewState::default();
    state.selected = Some(7);
    state.conversations = vec![test_conversation(7), test_conversation(8)];
    state.conversations[0].unread = 4;
    state.history.reset(7, 10, true);
    state.history.reset(8, 10, true);
    state.core_meta.insert(
        7,
        CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 10,
        },
    );

    let effects = reduce_worker_event(
        &mut state,
        61,
        WorkerEvent::ConversationHidden {
            view_id: 7,
            error: None,
        },
    );
    assert!(effects.iter().any(|e| matches!(e, UiEffect::SelectConversation(id) if *id == crate::pod_system::POD_SYSTEM_VIEW_ID)));
    assert_eq!(notice_text(&effects), Some("已隐藏会话"));

    state.selected = Some(7);
    let effects = reduce_worker_event(
        &mut state,
        62,
        WorkerEvent::ConversationCleared {
            view_id: Some(7),
            deleted: 3,
            error: None,
            read_error: None,
        },
    );
    assert_eq!(
        state
            .conversations
            .iter()
            .find(|c| c.id == 7)
            .unwrap()
            .unread,
        0
    );
    assert!(state.history.state(7).is_none());
    assert_eq!(notice_text(&effects), Some("已清空本机聊天记录（3 条）"));
}

#[test]
fn messages_snapshot_updates_last_seq_and_earlier_failure_returns_notice() {
    use super::super::state::CoreMeta;

    let mut state = SessionViewState::default();
    state.conversations = vec![test_conversation(7)];
    state.core_meta.insert(
        7,
        CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 3,
        },
    );
    let _ = reduce_worker_event(
        &mut state,
        63,
        WorkerEvent::Messages {
            view_id: 7,
            rows: Vec::new(),
            last_seq: 9,
            has_more: true,
        },
    );
    assert_eq!(state.core_meta[&7].last_seq, 9);
    assert_eq!(state.history.state(7).map(|h| h.has_more), Some(false));

    let effects = reduce_worker_event(
        &mut state,
        64,
        WorkerEvent::EarlierMessagesFailed {
            view_id: 7,
            before_seq: 4,
            error: "boom".to_owned(),
        },
    );
    assert_eq!(notice_text(&effects), Some("boom（可再次上滑重试）"));
}

#[test]
fn core_read_updated_changes_unread_and_read_reported_respects_seq_rule() {
    use pod_core::runtime::Event;

    let mut state = SessionViewState::default();
    state.conversations = vec![test_conversation(7)];
    state.conversations[0].unread = 1;
    let effects = reduce_worker_event(
        &mut state,
        65,
        WorkerEvent::Core(vec![Event::ReadUpdated {
            conversation_id: "c7".to_owned(),
            read_seq: 2,
            unread: 5,
            peer: false,
        }]),
    );
    assert_eq!(state.conversations[0].unread, 5);
    assert!(effects.is_empty());

    state.core_meta.insert(
        7,
        super::super::state::CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 10,
        },
    );
    state.conversations[0].unread = 9;
    let _ = reduce_worker_event(
        &mut state,
        66,
        WorkerEvent::ReadReported {
            view_id: 7,
            read_seq: 5,
            error: None,
        },
    );
    assert_eq!(state.conversations[0].unread, 9, "旧 read_seq 不得清未读");
    let _ = reduce_worker_event(
        &mut state,
        67,
        WorkerEvent::ReadReported {
            view_id: 7,
            read_seq: 10,
            error: None,
        },
    );
    assert_eq!(state.conversations[0].unread, 0);
}

#[test]
fn agent_conversation_success_routes_shell_and_selects_conversation() {
    let mut state = SessionViewState::default();
    let effects = reduce_worker_event(
        &mut state,
        68,
        WorkerEvent::AgentConversation {
            agent_id: "a1".to_owned(),
            result: Ok("c7".to_owned()),
        },
    );
    assert_eq!(state.screen, crate::route::Screen::Shell);
    assert_eq!(state.nav, crate::route::NavSection::Conversations);
    assert_eq!(state.selected, Some(7));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, UiEffect::SelectConversation(7)))
    );
    assert_eq!(notice_text(&effects), Some("已打开「Agent」的会话"));
}

/// 量化 SessionViewState 深拷贝成本（非门禁；手工 --ignored 运行）。
#[test]
#[ignore]
fn bench_state_clone_cost_scenarios() {
    use crate::demo::{Conversation, ConversationKind, Message};
    use std::hint::black_box;
    use std::time::Instant;

    fn scenario(conversations: usize, messages: usize) -> SessionViewState {
        let mut state = SessionViewState::default();
        state.auth = None;
        state.connected = true;
        state.conn_state = ConnState::Online;
        state.selected = Some(0);
        state.conversations = (0..conversations)
            .map(|c| Conversation {
                id: c as u64,
                title: format!("会话 {c}"),
                last_message: "最后一条消息预览".to_owned(),
                unread: 0,
                updated_at: "12-18 12:00".to_owned(),
                avatar: "会".to_owned(),
                messages: (0..messages)
                    .map(|i| {
                        let mut message = Message::local(format!(
                            "第 {i} 条典型长度的聊天消息：用于测量 reducer 深拷贝成本，包含中文字符和少量标点。 "
                        ));
                        message.seq = i as i64;
                        message
                    })
                    .collect(),
                kind: ConversationKind::Normal,
                sort_at_ms: 1_700_000_000_000,
            })
            .collect();
        state
    }

    fn mean_us<F: FnMut()>(iters: usize, mut f: F) -> f64 {
        for _ in 0..3 {
            f();
        }
        let start = Instant::now();
        for _ in 0..iters {
            f();
        }
        start.elapsed().as_secs_f64() * 1_000_000.0 / iters as f64
    }

    println!("Message size = {} bytes", std::mem::size_of::<Message>());
    for (conversations, messages, iters, clones_per_event) in [
        (20usize, 40usize, 200usize, 2usize),
        (50, 200, 30, 2),
        (100, 200, 6, 2),
        (1, 1000, 30, 2),
    ] {
        let state = scenario(conversations, messages);
        let total_messages = conversations * messages;
        let clone_us = mean_us(iters, || {
            let copy = black_box(&state).clone();
            drop(black_box(copy));
        });
        let reduce_us = mean_us(iters, || {
            let mut copy = black_box(&state).clone();
            let effects = reduce_worker_event(
                &mut copy,
                1,
                WorkerEvent::State {
                    state: ConnState::Online,
                    detail: None,
                },
            );
            black_box(effects);
            drop(black_box(copy));
        });
        let mut carrier = scenario(conversations, messages);
        let mut scratch = SessionViewState::default();
        let handoff_us = mean_us(iters, || {
            scratch = std::mem::take(&mut carrier);
            carrier = std::mem::take(&mut scratch);
            black_box(&carrier);
        });
        let mut in_place = scenario(conversations, messages);
        let reduce_after_us = mean_us(iters.max(5000), || {
            let effects = reduce_worker_event(
                black_box(&mut in_place),
                1,
                WorkerEvent::State {
                    state: ConnState::Online,
                    detail: None,
                },
            );
            black_box(effects);
        });
        println!(
            "conversations={conversations} messages/conversation={messages} total_messages={total_messages} | clone={clone_us:.1}us | clone+reduce(State)={reduce_us:.1}us | old from_app+apply_to={:.1}us | new take handoff both ways={handoff_us:.1}us | after-fix in-place reduce(State)={reduce_after_us:.1}us",
            clone_us * clones_per_event as f64
        );
    }
}
