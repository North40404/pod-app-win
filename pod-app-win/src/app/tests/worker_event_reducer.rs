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
    assert!(
        matches!(effects.as_slice(), [UiEffect::RefreshTrust]),
        "H2：notifications_ready false→true 只更新 host.system_enabled 输入，不得当 reset：{effects:?}"
    );
    assert!(
        !effects.iter().any(|effect| matches!(
            effect,
            UiEffect::CompleteAuthentication { .. } | UiEffect::ResetAfterLogout
        )),
        "notifications_ready→true 不是 CompleteAuthentication/ResetAfterLogout 会话边界"
    );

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
        members: Vec::new(),
        settings: None,
        sort_at_ms: 0,
        pinned_at: None,
        muted: false,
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
        raw_title: String::new(),
        muted: false,
        is_group: false,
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
        raw_title: String::new(),
        muted: false,
        is_group: false,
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
            raw_title: String::new(),
            muted: false,
            is_group: false,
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
    // U-15：清空成功后是已加载的空窗口（不是未装载），才能显示空态；不得反复闪加载。
    assert_eq!(
        state.history.state(7).map(|h| (h.has_more, h.loading())),
        Some((false, false))
    );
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
            raw_title: String::new(),
            muted: false,
            is_group: false,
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
            warm_pending: false,
        },
    );
    assert_eq!(state.core_meta[&7].last_seq, 9);
    assert_eq!(state.history.state(7).map(|h| h.has_more), Some(false));
    assert!(
        state.history.state(7).is_some_and(|h| !h.warm_pending),
        "普通空快照保持 loaded-empty（非 warm_pending）"
    );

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
    assert_eq!(
        effects.len(),
        1,
        "ReadUpdated 应恰好产生一个 gate effect：{effects:?}"
    );
    assert!(
        matches!(
            &effects[0],
            UiEffect::NotificationReadUpdated { conversation_id, read_seq, peer }
                if conversation_id == "c7" && *read_seq == 2 && !*peer
        ),
        "所有 ReadUpdated 必须传 gate；{effects:?}"
    );

    state.core_meta.insert(
        7,
        super::super::state::CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 10,
            raw_title: String::new(),
            muted: false,
            is_group: false,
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
                members: Vec::new(),
                settings: None,
                sort_at_ms: 1_700_000_000_000,
                pinned_at: None,
                muted: false,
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

fn profile_state_setup(nickname: &str, avatar: &str) -> SessionViewState {
    let mut state = SessionViewState::default();
    state.frame_time = 20.0;
    state.auth = Some(crate::worker::AuthInfo {
        account_id: "acc0000000001".to_owned(),
        device_id: "d1".to_owned(),
        nickname: nickname.to_owned(),
        avatar: avatar.to_owned(),
        recovery_seed: None,
    });
    state.profile_page = Some(crate::ui::profile::ProfilePage::from_values(
        "acc0000000001",
        nickname,
        avatar,
    ));
    state
}

#[test]
fn profile_updated_applies_only_matching_request_to_auth_and_editor() {
    let mut state = profile_state_setup("旧昵称", "");
    let page = state.profile_page.as_mut().expect("资料页");
    page.nickname = "新昵称".to_owned();
    page.avatar = "data:image/jpeg;base64,NEW".to_owned();
    page.saving = true;
    state.profile_update_request = Some(7);

    let stale = pod_core::net::AccountProfile {
        account_id: "acc0000000001".to_owned(),
        nickname: "过期昵称".to_owned(),
        avatar: "data:image/jpeg;base64,STALE".to_owned(),
        created_at: 1,
    };
    let effects = reduce_worker_event(&mut state, 6, WorkerEvent::ProfileUpdated(stale));
    assert_eq!(state.auth.as_ref().unwrap().nickname, "旧昵称");
    assert_eq!(state.profile_page.as_ref().unwrap().nickname, "新昵称");
    assert!(state.profile_page.as_ref().unwrap().saving);
    assert_eq!(state.profile_update_request, Some(7));
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, UiEffect::PersistProfileSession)),
        "过期回包不得写 session/资料"
    );

    let fresh = pod_core::net::AccountProfile {
        account_id: "acc0000000001".to_owned(),
        nickname: " 新昵称 ".to_owned(),
        avatar: "data:image/jpeg;base64,NEW".to_owned(),
        created_at: 1,
    };
    let effects = reduce_worker_event(&mut state, 7, WorkerEvent::ProfileUpdated(fresh));
    let auth = state.auth.as_ref().unwrap();
    assert_eq!(auth.nickname, "新昵称");
    assert_eq!(auth.avatar, "data:image/jpeg;base64,NEW");
    let page = state.profile_page.as_ref().unwrap();
    assert_eq!(page.nickname, "新昵称");
    assert_eq!(page.original_nickname, "新昵称");
    assert_eq!(page.avatar, "data:image/jpeg;base64,NEW");
    assert_eq!(page.original_avatar, "data:image/jpeg;base64,NEW");
    assert!(!page.saving);
    assert_eq!(page.error, None);
    assert_eq!(state.profile_update_request, None);
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::PersistProfileSession)),
        "成功必须写回 session 元数据"
    );
    assert_eq!(notice_text(&effects), Some("资料已更新"));
}

#[test]
fn profile_update_failed_keeps_auth_and_draft_and_clears_saving() {
    let mut state = profile_state_setup("旧昵称", "");
    let page = state.profile_page.as_mut().expect("资料页");
    page.nickname = "草稿昵称".to_owned();
    page.saving = true;
    state.profile_update_request = Some(9);
    let error = "保存资料失败（invalid_nickname）：昵称需为 1–32 个字符".to_owned();
    let effects = reduce_worker_event(
        &mut state,
        9,
        WorkerEvent::ProfileUpdateFailed(error.clone()),
    );
    assert_eq!(state.auth.as_ref().unwrap().nickname, "旧昵称");
    assert_eq!(state.auth.as_ref().unwrap().avatar, "");
    let page = state.profile_page.as_ref().unwrap();
    assert_eq!(page.nickname, "草稿昵称", "失败保留用户草稿，不回滚输入");
    assert!(!page.saving);
    assert_eq!(page.error.as_deref(), Some(error.as_str()));
    assert_eq!(state.profile_update_request, None);
    assert_eq!(notice_text(&effects), Some(error.as_str()));
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, UiEffect::PersistProfileSession)),
        "失败不得写 session"
    );
}

#[test]
fn profile_updated_with_other_account_is_ignored() {
    let mut state = profile_state_setup("旧昵称", "");
    state.profile_update_request = Some(5);
    let other = pod_core::net::AccountProfile {
        account_id: "acc0000000002".to_owned(),
        nickname: "别的账号".to_owned(),
        avatar: "x".to_owned(),
        created_at: 1,
    };
    let effects = reduce_worker_event(&mut state, 5, WorkerEvent::ProfileUpdated(other));
    assert_eq!(state.auth.as_ref().unwrap().nickname, "旧昵称");
    assert_eq!(state.auth.as_ref().unwrap().avatar, "");
    assert_eq!(state.profile_update_request, None);
    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, UiEffect::PersistProfileSession)),
        "账号不匹配的回包不得写 auth/session"
    );
}

fn test_message_row(seq: i64) -> pod_core::db::MessageRow {
    use pod_core::db::MessageState;
    use pod_core::protocol::types::{Sender, SenderKind};
    pod_core::db::MessageRow {
        id: seq,
        conversation_id: "c7".to_owned(),
        message_id: Some(format!("m{seq}")),
        client_msg_id: None,
        seq,
        at_ms: 1_766_580_000_000 + seq,
        sender: Sender {
            kind: SenderKind::Agent,
            id: Some("a1".to_owned()),
            name: Some("助手".to_owned()),
        },
        text: format!("历史 {seq}"),
        attachments: Vec::new(),
        mentions: Vec::new(),
        reply_to_id: None,
        reply_to_seq: None,
        state: MessageState::Synced,
        is_mine: false,
        created_at: 0,
    }
}

#[test]
fn replay_message_appended_does_not_mark_read_or_notify() {
    use super::super::state::CoreMeta;
    use pod_core::runtime::Event;

    let mut state = SessionViewState::default();
    state.selected = Some(7);
    state.conversations = vec![test_conversation(7)];
    state.core_meta.insert(
        7,
        CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 10,
            raw_title: String::new(),
            muted: false,
            is_group: false,
        },
    );
    let message = test_message_row(3);
    let effects = reduce_worker_event(
        &mut state,
        70,
        WorkerEvent::Core(vec![Event::MessageAppended {
            message: Box::new(message),
            replay: true,
        }]),
    );
    assert_eq!(state.conversations[0].messages.len(), 1, "重放仍进入窗口");
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::MarkReadSelected)),
        "warm/older replay 不得触发已读：{effects:?}"
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::MaybeNotify(_))),
        "warm/older replay 不得当新消息通知：{effects:?}"
    );

    // 对照：非 replay 的普通新消息仍照旧产生已读/通知。
    let mut live = test_message_row(11);
    live.text = "新消息".to_owned();
    let effects = reduce_worker_event(
        &mut state,
        71,
        WorkerEvent::Core(vec![Event::MessageAppended {
            message: Box::new(live),
            replay: false,
        }]),
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::MarkReadSelected))
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::MaybeNotify(_)))
    );
}

#[test]
fn older_messages_event_updates_remote_state_retry_and_exhausted() {
    use crate::history::RemoteOlderState;

    let mut state = SessionViewState::default();
    state.selected = Some(7);
    state.conversations = vec![test_conversation(7)];
    state.history.reset(7, 60, false);
    assert!(state.history.state(7).unwrap().remote_available());
    let req = state.history.request_remote(7, 60).expect("显式远端请求");
    assert_eq!(req.before_seq, 60);
    let effects = reduce_worker_event(
        &mut state,
        72,
        WorkerEvent::OlderMessages {
            view_id: 7,
            before_seq: 60,
            fetched: 30,
            head_seq: Some(30),
            server_has_more: true,
        },
    );
    let history = state.history.state(7).unwrap();
    assert!(!history.loading());
    assert!(!history.has_more, "本地 has_more 语义不被 server 标志污染");
    assert_eq!(history.oldest_seq, 30);
    assert_eq!(history.remote_state, RemoteOlderState::HasMore);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::Notice { .. })),
        "server 还有更早时不提示到底：{effects:?}"
    );

    let req = state.history.request_remote(7, 30).expect("下一远端页");
    assert_eq!(req.before_seq, 30);
    let effects = reduce_worker_event(
        &mut state,
        73,
        WorkerEvent::OlderMessagesFailed {
            view_id: 7,
            before_seq: 30,
            error: "加载更早消息失败：boom".to_owned(),
        },
    );
    let history = state.history.state(7).unwrap();
    assert!(!history.loading());
    assert_eq!(history.remote_state, RemoteOlderState::Failed);
    assert!(history.remote_available(), "失败后可再次上滑重试");
    assert_eq!(
        notice_text(&effects),
        Some("加载更早消息失败：boom（可再次上滑重试）")
    );

    let req = state.history.request_remote(7, 30).expect("失败后重试");
    assert_eq!(req.before_seq, 30);
    let effects = reduce_worker_event(
        &mut state,
        74,
        WorkerEvent::OlderMessages {
            view_id: 7,
            before_seq: 30,
            fetched: 0,
            head_seq: None,
            server_has_more: false,
        },
    );
    let history = state.history.state(7).unwrap();
    assert_eq!(history.remote_state, RemoteOlderState::Exhausted);
    assert!(!history.can_load_older());
    assert_eq!(notice_text(&effects), Some("已到最早消息"));
    assert!(
        state.history.request_remote(7, 30).is_none(),
        "exhausted 不再请求"
    );
}

#[test]
fn local_earlier_exhausted_does_not_claim_oldest_when_remote_still_available() {
    let mut state = SessionViewState::default();
    state.selected = Some(7);
    state.conversations = vec![test_conversation(7)];
    state.history.reset(7, 60, true);
    let req = state.history.request(7, 60).expect("本地请求");
    assert_eq!(req.before_seq, 60);
    let effects = reduce_worker_event(
        &mut state,
        75,
        WorkerEvent::EarlierMessages {
            view_id: 7,
            before_seq: 60,
            rows: Vec::new(),
            has_more: false,
            head_seq: None,
        },
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::Notice { .. })),
        "本地耗尽但还可远端回源，不得误报「已到最早」：{effects:?}"
    );
    assert_eq!(
        state.history.state(7).unwrap().remote_state,
        crate::history::RemoteOlderState::Unknown
    );
    assert!(state.history.state(7).unwrap().can_load_older());
}

fn test_group_conversation(id: u64, title: &str) -> crate::demo::Conversation {
    use pod_core::protocol::types::{ConversationMember, MemberKind, MemberRole};

    let mut conversation = test_conversation(id);
    conversation.title = title.to_owned();
    conversation.kind = crate::demo::ConversationKind::Group;
    conversation.members = vec![
        ConversationMember {
            kind: MemberKind::Account,
            id: "acc0000000001".to_owned(),
            role: MemberRole::Owner,
            display_name: "阿岚".to_owned(),
            avatar: String::new(),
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
    ];
    conversation.settings = Some(pod_core::net::GroupSettings {
        user_invite_policy: "owner_only".to_owned(),
        agent_invite_enabled: true,
        max_members: 50,
    });
    conversation
}

#[test]
fn group_created_closes_dialog_and_selects_new_group_and_snapshot_brings_group_meta() {
    use crate::ui::group::GroupCreateDialog;
    use crate::worker::GroupActionKind;

    let mut state = SessionViewState::default();
    state.nav = crate::route::NavSection::Settings;
    state.group_create = Some(GroupCreateDialog {
        name: "三人小组".to_owned(),
        selected_agents: vec!["a1".to_owned()],
        submitting: true,
        error: None,
    });
    let effects = reduce_worker_event(
        &mut state,
        80,
        WorkerEvent::GroupActionDone {
            action: GroupActionKind::Create,
            group_id: "g3".to_owned(),
            agent_id: None,
        },
    );
    let group_id = crate::view::view_id("g3");
    assert!(state.group_create.is_none(), "成功后关闭发起群聊弹窗");
    assert_eq!(state.nav, crate::route::NavSection::Conversations);
    assert_eq!(state.selected, Some(group_id));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::SelectConversation(id) if *id == group_id)),
        "成功应打开新群聊：{effects:?}"
    );
    assert_eq!(notice_text(&effects), Some("群聊已创建"));

    let group = test_group_conversation(group_id, "三人小组");
    let effects = reduce_worker_event(
        &mut state,
        81,
        WorkerEvent::Conversations(vec![crate::worker::ConversationSnapshot {
            view_id: group_id,
            protocol_id: "g3".to_owned(),
            last_seq: 0,
            raw_title: "三人小组".to_owned(),
            muted: false,
            is_group: true,
            view: group,
        }]),
    );
    let view = state
        .conversations
        .iter()
        .find(|conversation| conversation.id == group_id)
        .expect("群聊快照");
    assert_eq!(view.kind, crate::demo::ConversationKind::Group);
    assert_eq!(view.members.len(), 2, "成员来自 Conversation.members");
    assert_eq!(
        view.settings
            .as_ref()
            .map(|settings| settings.agent_invite_enabled),
        Some(true)
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::LoadMessages(id) if *id == group_id)),
        "新群聊应装载本地消息窗口：{effects:?}"
    );
}

#[test]
fn group_action_errors_fill_dialog_or_info_page_and_done_clears_busy() {
    use crate::ui::group::{GroupCreateDialog, GroupDissolveConfirm, GroupInfoPage};
    use crate::worker::GroupActionKind;

    let mut state = SessionViewState::default();
    state.group_create = Some(GroupCreateDialog {
        name: "三人小组".to_owned(),
        selected_agents: Vec::new(),
        submitting: true,
        error: None,
    });
    let effects = reduce_worker_event(
        &mut state,
        82,
        WorkerEvent::GroupActionFailed {
            action: GroupActionKind::Create,
            group_id: String::new(),
            error: "创建群聊失败：服务端错误 400 invalid_group_name：群名不合法".to_owned(),
        },
    );
    let dialog = state.group_create.as_ref().expect("失败后弹窗保留");
    assert!(!dialog.submitting);
    assert!(
        dialog
            .error
            .as_deref()
            .is_some_and(|error| error.contains("invalid_group_name"))
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::Notice { .. }))
    );
    state.group_create = None;

    let gid = crate::view::view_id("g7");
    state.group_info_page = Some(GroupInfoPage::new(gid, "旧群名"));
    state.group_info_page.as_mut().unwrap().submitting = true;
    let effects = reduce_worker_event(
        &mut state,
        83,
        WorkerEvent::GroupActionFailed {
            action: GroupActionKind::Rename,
            group_id: "g7".to_owned(),
            error: "修改群名失败：服务端错误 403 not_group_owner：只有群主可以操作".to_owned(),
        },
    );
    let page = state.group_info_page.as_ref().unwrap();
    assert!(!page.submitting);
    assert!(
        page.error
            .as_deref()
            .is_some_and(|error| error.contains("not_group_owner"))
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::Notice { .. }))
    );

    let effects = reduce_worker_event(
        &mut state,
        84,
        WorkerEvent::GroupActionDone {
            action: GroupActionKind::Rename,
            group_id: "g7".to_owned(),
            agent_id: None,
        },
    );
    let page = state.group_info_page.as_ref().unwrap();
    assert!(page.error.is_none());
    assert_eq!(notice_text(&effects), Some("群名已更新"));

    state.group_info_page.as_mut().unwrap().submitting = true;
    let _ = reduce_worker_event(
        &mut state,
        85,
        WorkerEvent::GroupActionFailed {
            action: GroupActionKind::AddAgent,
            group_id: "g7".to_owned(),
            error: "邀请 agent 入群失败：403 agent_invite_disabled".to_owned(),
        },
    );
    assert!(
        state
            .group_info_page
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .is_some_and(|error| error.contains("agent_invite_disabled"))
    );

    state.selected = Some(gid);
    state.group_dissolve_confirm = Some(GroupDissolveConfirm {
        view_id: gid,
        group_id: "g7".to_owned(),
        title: "旧群名".to_owned(),
    });
    let effects = reduce_worker_event(
        &mut state,
        86,
        WorkerEvent::GroupActionDone {
            action: GroupActionKind::Dissolve,
            group_id: "g7".to_owned(),
            agent_id: None,
        },
    );
    assert!(state.group_info_page.is_none());
    assert!(state.group_dissolve_confirm.is_none());
    assert_eq!(state.selected, None);
    assert_eq!(notice_text(&effects), Some("群聊已解散"));
}

fn test_contact_group_snapshot(
    protocol_id: &str,
    title: &str,
    hidden: bool,
) -> crate::worker::ContactGroupSnapshot {
    let view_id = crate::view::view_id(protocol_id);
    crate::worker::ContactGroupSnapshot {
        view_id,
        protocol_id: protocol_id.to_owned(),
        hidden,
        view: test_group_conversation(view_id, title),
    }
}

#[test]
fn contact_groups_snapshot_holds_hidden_groups_and_closes_stale_group_info() {
    let mut state = SessionViewState::default();
    let gid = crate::view::view_id("g2");
    state.group_info_page = Some(crate::ui::group::GroupInfoPage::new(gid, "暗号组"));
    let effects = reduce_worker_event(
        &mut state,
        90,
        WorkerEvent::ContactGroups(vec![test_contact_group_snapshot("g2", "暗号组", true)]),
    );
    assert_eq!(state.contact_groups.len(), 1);
    assert!(
        state.contact_groups[0].hidden,
        "隐藏群仍进入群聊栏并带 hidden 标记"
    );
    assert_eq!(state.contact_groups[0].view.title, "暗号组");
    assert!(state.group_info_page.is_some(), "群仍在群聊栏时信息页保留");
    assert!(effects.is_empty());

    state.group_remove_confirm = Some(crate::ui::group::GroupRemoveMemberConfirm {
        view_id: gid,
        group_id: "g2".to_owned(),
        agent_id: "a1".to_owned(),
        member_name: "助手一".to_owned(),
        group_title: "暗号组".to_owned(),
    });
    let _ = reduce_worker_event(&mut state, 91, WorkerEvent::ContactGroups(Vec::new()));
    assert!(state.contact_groups.is_empty());
    assert!(
        state.group_info_page.is_none(),
        "群快照消失后关闭已不存在的群聊信息页"
    );
    assert!(
        state.group_remove_confirm.is_none(),
        "群快照消失后也必须关闭成员移除确认，避免孤立的旧群确认框"
    );
}

#[test]
fn group_conversation_success_navigates_to_conversations_and_selects_group() {
    let mut state = SessionViewState::default();
    state.nav = crate::route::NavSection::Contacts;
    state.selected = Some(7);
    let gid = crate::view::view_id("g2");
    state.contact_groups = vec![test_contact_group_snapshot("g2", "暗号组", false)];
    let effects = reduce_worker_event(
        &mut state,
        92,
        WorkerEvent::GroupConversation {
            protocol_id: "g2".to_owned(),
            result: Ok(()),
        },
    );
    assert_eq!(state.screen, crate::route::Screen::Shell);
    assert_eq!(state.nav, crate::route::NavSection::Conversations);
    assert_eq!(state.selected, Some(gid));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::SelectConversation(id) if *id == gid))
    );
    assert_eq!(notice_text(&effects), Some("已打开群聊「暗号组」"));

    let mut state = SessionViewState::default();
    state.nav = crate::route::NavSection::Contacts;
    state.selected = Some(7);
    let effects = reduce_worker_event(
        &mut state,
        93,
        WorkerEvent::GroupConversation {
            protocol_id: "g2".to_owned(),
            result: Err("打开群聊失败：group_not_found".to_owned()),
        },
    );
    assert_eq!(state.nav, crate::route::NavSection::Contacts);
    assert_eq!(state.selected, Some(7));
    assert!(notice_text(&effects).is_some_and(|text| text.contains("可在联系人页重试")));
}

/// U-04：移除成员确认只在确认时入队；成功/失败回执必须清理确认态并结束页内 submitting。
#[test]
fn group_member_remove_confirm_clears_on_done_or_failed_and_failure_keeps_page_error() {
    use crate::ui::group::{GroupInfoPage, GroupRemoveMemberConfirm};
    use crate::worker::GroupActionKind;

    let gid = crate::view::view_id("g7");
    let confirm = || GroupRemoveMemberConfirm {
        view_id: gid,
        group_id: "g7".to_owned(),
        agent_id: "a1".to_owned(),
        member_name: "助手一".to_owned(),
        group_title: "旧群名".to_owned(),
    };
    let mut state = SessionViewState::default();
    state.group_info_page = Some(GroupInfoPage::new(gid, "旧群名"));
    state.group_info_page.as_mut().unwrap().submitting = true;
    state.group_remove_confirm = Some(confirm());

    let effects = reduce_worker_event(
        &mut state,
        94,
        WorkerEvent::GroupActionFailed {
            action: GroupActionKind::RemoveMember,
            group_id: "g7".to_owned(),
            error: "移除群成员失败：403 not_group_owner".to_owned(),
        },
    );
    assert!(state.group_remove_confirm.is_none(), "失败后清确认快照");
    let page = state.group_info_page.as_ref().unwrap();
    assert!(!page.submitting, "失败后解除本页 submitting");
    assert!(
        page.error
            .as_deref()
            .is_some_and(|error| error.contains("not_group_owner")),
        "失败错误回填到群聊信息页"
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::Notice { .. })),
        "页面可见时错误不重复弹 notice"
    );

    state.group_remove_confirm = Some(confirm());
    state.group_info_page.as_mut().unwrap().submitting = true;
    let effects = reduce_worker_event(
        &mut state,
        95,
        WorkerEvent::GroupActionDone {
            action: GroupActionKind::RemoveMember,
            group_id: "g7".to_owned(),
            agent_id: Some("a1".to_owned()),
        },
    );
    assert!(
        state.group_remove_confirm.is_none(),
        "Done 后清确认快照（成功路径）"
    );
    let page = state.group_info_page.as_ref().unwrap();
    assert!(!page.submitting, "Done 后解除 submitting");
    assert!(page.error.is_none(), "Done 后错误清空");
    assert!(
        notice_text(&effects).is_some_and(|text| text.starts_with("已移除「")),
        "成功 notice 仍为已移除：{:?}",
        notice_text(&effects)
    );
}

/// 复审阻断的联合回归：warm_pending 的空 Messages（last_seq>0）不得解锁 U-15 空态；
/// warm 成功带 rows → 列表；真 last_seq=0 空会话与 ConversationCleared → loaded-empty 仍显示。
#[test]
fn warm_pending_empty_messages_does_not_unlock_u15_empty_state() {
    use super::super::state::CoreMeta;
    use crate::ui::chat::should_show_empty_messages;

    let gate = |state: &SessionViewState| -> bool {
        let history = state.history.state(7);
        let message_count = state
            .conversations
            .iter()
            .find(|conversation| conversation.id == 7)
            .map_or(0, |conversation| conversation.messages.len());
        should_show_empty_messages(
            false,
            message_count,
            history.is_some_and(|h| !h.warm_pending),
            history.is_some_and(|h| h.loading()),
        )
    };

    let mut state = SessionViewState::default();
    state.selected = Some(7);
    state.conversations = vec![test_conversation(7)];
    state.core_meta.insert(
        7,
        CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 12,
            raw_title: String::new(),
            muted: false,
            is_group: false,
        },
    );
    // select_conversation → load_messages 已 history.forget，尚未有 Messages。
    state.history.forget(7);
    assert!(!gate(&state), "尚未装载的窗口不得显示空态");

    // 未 warm 的本地库空页（last_seq 仍为 12）：history.state 会是 Some，但必须标 warm_pending。
    let _ = reduce_worker_event(
        &mut state,
        101,
        WorkerEvent::Messages {
            view_id: 7,
            rows: Vec::new(),
            last_seq: 12,
            has_more: true,
            warm_pending: true,
        },
    );
    let pending_history = state.history.state(7).expect("空页也写 history 状态");
    assert!(
        pending_history.warm_pending,
        "warm pending 必须随 Messages 写入 state"
    );
    assert!(!pending_history.loading());
    assert_eq!(state.conversations[0].messages.len(), 0);
    assert!(
        !gate(&state),
        "关键回归：warm_pending + empty Messages 不得显示“还没有消息”"
    );

    // warm 成功后的 Messages 带 rows（warm_pending=false）→ 显示消息列表，不是空态。
    let _ = reduce_worker_event(
        &mut state,
        102,
        WorkerEvent::Messages {
            view_id: 7,
            rows: vec![test_message_row(3)],
            last_seq: 12,
            has_more: false,
            warm_pending: false,
        },
    );
    assert_eq!(state.conversations[0].messages.len(), 1);
    assert!(
        state.history.state(7).is_some_and(|h| !h.warm_pending),
        "warm 完成后的真实窗口清 warm_pending"
    );
    assert!(!gate(&state), "warm 成功带 rows 不显示空态");

    // ConversationCleared 仍保留 loaded-empty（history.reset(0,false)）→ 空态恢复。
    let _ = reduce_worker_event(
        &mut state,
        103,
        WorkerEvent::ConversationCleared {
            view_id: Some(7),
            deleted: 1,
            error: None,
            read_error: None,
        },
    );
    assert_eq!(state.conversations[0].messages.len(), 0);
    assert!(
        state
            .history
            .state(7)
            .is_some_and(|h| !h.warm_pending && !h.loading())
    );
    assert!(gate(&state), "清空后 loaded-empty 必须显示 U-15 空态");

    // 真正 last_seq=0 的空会话（无 warm pending）：loaded-empty 显示空态。
    let mut fresh = SessionViewState::default();
    fresh.selected = Some(7);
    fresh.conversations = vec![test_conversation(7)];
    fresh.core_meta.insert(
        7,
        CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 0,
            raw_title: String::new(),
            muted: false,
            is_group: false,
        },
    );
    let _ = reduce_worker_event(
        &mut fresh,
        104,
        WorkerEvent::Messages {
            view_id: 7,
            rows: Vec::new(),
            last_seq: 0,
            has_more: false,
            warm_pending: false,
        },
    );
    assert!(fresh.history.state(7).is_some_and(|h| !h.warm_pending));
    assert!(gate(&fresh), "last_seq=0 真空会话显示 U-15 空态");
}

/// 附件待发区快照整体替换；登出（重置）立即清空所有会话待发附件。
#[test]
fn attachment_uploads_snapshot_replaces_state_and_logout_clears_it() {
    use crate::attachment_send::{AttachmentUploadState, UploadItemState, UploadItemView};
    use pod_core::protocol::types::{AttachmentKind, MessageAttachment};

    let mut state = SessionViewState::default();
    let upload_state = AttachmentUploadState {
        items: vec![UploadItemView {
            upload_id: 7,
            view_id: 3,
            protocol_id: "c3".to_owned(),
            display_name: "report.txt".to_owned(),
            total_bytes: 100,
            bytes_sent: 100,
            state: UploadItemState::Ready,
            attachment: Some(MessageAttachment {
                kind: AttachmentKind::Chat,
                id: "a".repeat(32),
                name: "report.txt".to_owned(),
                size: 100,
                mime: "text/plain".to_owned(),
                duration_ms: None,
            }),
            expires_at_ms: Some(9_999_999_999_999),
            attempt: 1,
            error_code: None,
            error_message: None,
            retryable: false,
        }],
        ..Default::default()
    };
    let effects = reduce_worker_event(&mut state, 9, WorkerEvent::AttachmentUploads(upload_state));
    assert!(effects.is_empty());
    assert_eq!(state.attachment_uploads.items.len(), 1);
    assert_eq!(state.attachment_uploads.items[0].upload_id, 7);

    let effects = reduce_worker_event(&mut state, 10, WorkerEvent::LoggedOut { reason: None });
    assert!(
        state.attachment_uploads.items.is_empty(),
        "登出必须清空待发附件"
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::ResetAfterLogout))
    );
}

/// H2：ConversationSnapshot → CoreMeta 必须带 DB 原始 raw_title/muted/is_group；不得用
/// view.title 的 conversationId 回退值给 gate，供 NotificationConversation 投影。
#[test]
fn conversations_snapshot_projects_raw_title_muted_and_is_group_for_notification_gate() {
    let mut state = SessionViewState::default();
    let mut view = test_conversation(7);
    view.title = "c7".to_owned(); // 模拟空标题被 view::conversation 回退成协议 id
    let snapshot = crate::worker::ConversationSnapshot {
        view_id: 7,
        protocol_id: "c7".to_owned(),
        last_seq: 12,
        raw_title: " 原始群名 ".to_owned(),
        muted: true,
        is_group: true,
        view,
    };
    let _ = reduce_worker_event(&mut state, 60, WorkerEvent::Conversations(vec![snapshot]));
    let meta = state.core_meta.get(&7).expect("CoreMeta");
    assert_eq!(
        meta.raw_title, " 原始群名 ",
        "raw_title 必须来自 snapshot 原值"
    );
    assert!(meta.muted, "muted 必须投影到 CoreMeta");
    assert!(meta.is_group, "is_group 必须投影到 CoreMeta");
    let conversation = super::super::state::notification_conversation_for(Some(meta), 3);
    assert_eq!(conversation.title, " 原始群名 ");
    assert!(conversation.muted);
    assert!(conversation.is_group);
    assert_eq!(conversation.unread_count, 3);

    // 空 raw_title 保持空，不得被 view.title 的 c7 兜底污染（gate 应回退 sender/新消息）。
    let snapshot = crate::worker::ConversationSnapshot {
        view_id: 7,
        protocol_id: "c7".to_owned(),
        last_seq: 12,
        raw_title: String::new(),
        muted: false,
        is_group: false,
        view: test_conversation(7),
    };
    let _ = reduce_worker_event(&mut state, 61, WorkerEvent::Conversations(vec![snapshot]));
    let meta = state.core_meta.get(&7).expect("CoreMeta");
    assert_eq!(meta.raw_title, "");
    assert_eq!(
        super::super::state::notification_conversation_for(Some(meta), 0).title,
        "",
        "不得把 view.title 回退 id 当 raw title"
    );
}

/// H2：所有 ReadUpdated（含 peer=true）都必须转给 gate 的 NotificationReadUpdated effect。
#[test]
fn read_updated_peer_true_is_still_forwarded_to_notification_gate() {
    use pod_core::runtime::Event;

    let mut state = SessionViewState::default();
    let effects = reduce_worker_event(
        &mut state,
        65,
        WorkerEvent::Core(vec![Event::ReadUpdated {
            conversation_id: "c7".to_owned(),
            read_seq: 5,
            unread: 3,
            peer: true,
        }]),
    );
    assert!(
        matches!(
            effects.as_slice(),
            [UiEffect::NotificationReadUpdated { conversation_id, read_seq, peer }]
                if conversation_id == "c7" && *read_seq == 5 && *peer
        ),
        "peer=true ReadUpdated 也必须传 gate（gate 再返回 None）：{effects:?}"
    );
}

/// H2：reducer 只保留既有 replay/is_mine/Synced 的 MaybeNotify 粗筛；seq<=0、SYSTEM、muted
/// 等资格由 NotificationGate 最终判定——这些候选仍应送达 MaybeNotify effect（不能静默丢在 reducer）。
#[test]
fn seq_zero_and_system_message_appended_still_reach_notification_gate_effect() {
    use pod_core::protocol::types::SenderKind;
    use pod_core::runtime::Event;

    let mut state = SessionViewState::default();
    let mut system = test_message_row(7);
    system.sender.kind = SenderKind::System;
    system.sender.name = None;
    let effects = reduce_worker_event(
        &mut state,
        70,
        WorkerEvent::Core(vec![Event::MessageAppended {
            message: Box::new(system),
            replay: false,
        }]),
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, UiEffect::MaybeNotify(_))),
        "SYSTEM 候选必须送达 gate 再被拒：{effects:?}"
    );

    let zero = test_message_row(0);
    let effects = reduce_worker_event(
        &mut state,
        71,
        WorkerEvent::Core(vec![Event::MessageAppended {
            message: Box::new(zero),
            replay: false,
        }]),
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, UiEffect::MaybeNotify(_))),
        "seq<=0 候选必须送达 gate 再被拒：{effects:?}"
    );
}

/// H4：apply_conversations_view 严格按 core 快照顺序重建普通会话，**不做任何 host 重排**；
/// 输入即使不是时间序也必须原样保持（权威顺序只有 core list）。
#[test]
fn h4_conversations_snapshot_preserves_core_order_without_host_resort() {
    let mut state = SessionViewState::default();
    let snapshot = |id: u64, sort: i64| crate::worker::ConversationSnapshot {
        view_id: id,
        protocol_id: format!("c{id}"),
        last_seq: 0,
        raw_title: format!("c{id}"),
        muted: false,
        is_group: false,
        view: crate::demo::Conversation {
            sort_at_ms: sort,
            ..test_conversation(id)
        },
    };
    // 故意乱序（最低时间在前、最高在中）：host 必须保持 core 给的原顺序（不 sort_by）。
    let _ = reduce_worker_event(
        &mut state,
        80,
        WorkerEvent::Conversations(vec![snapshot(3, 100), snapshot(1, 900), snapshot(2, 500)]),
    );
    let order: Vec<u64> = state.conversations.iter().map(|c| c.id).collect();
    assert_eq!(
        order,
        vec![3, 1, 2],
        "普通行顺序必须原样来自 core 快照；host 不得按 last_message/sort_at_ms 重排"
    );
}

/// H4：Conversations 全快照 + PodSystem pinned-aware 单行插入；pinned 组永不被打扰，
/// PodSystem 不在 pinned 前；新快照到来时按新 core 顺序重建（旧 Pod 移除再插入）。
#[test]
fn h4_conversations_snapshot_merges_pod_system_pinned_aware() {
    use pod_core::protocol::frames::DeviceRequestEvent;

    let mut state = SessionViewState::default();
    state.auth = Some(Default::default());
    let field = |server_time: i64| crate::pod_system::DeviceRequestEventFields {
        event: DeviceRequestEvent::Created,
        request_id: "dr1".to_owned(),
        state: "pending".to_owned(),
        device_id: "d2".to_owned(),
        new_device_pubkey: "pubkey".to_owned(),
        fingerprint: "0123456789abcdef".to_owned(),
        roles: Vec::new(),
        expires_at: i64::MAX / 2,
        server_time,
    };
    state.pod_system.apply_event(field(800), 1_000);

    let snapshot =
        |id: u64, sort: i64, pinned_at: Option<i64>| crate::worker::ConversationSnapshot {
            view_id: id,
            protocol_id: format!("c{id}"),
            last_seq: 0,
            raw_title: format!("c{id}"),
            muted: false,
            is_group: false,
            view: crate::demo::Conversation {
                sort_at_ms: sort,
                pinned_at,
                ..test_conversation(id)
            },
        };
    // core 已按 canonical order：pinned p(1000) → c1(500) → c2(300)。
    let _ = reduce_worker_event(
        &mut state,
        81,
        WorkerEvent::Conversations(vec![
            snapshot(10, 1_000, Some(50)),
            snapshot(1, 500, None),
            snapshot(2, 300, None),
        ]),
    );
    let order: Vec<u64> = state.conversations.iter().map(|c| c.id).collect();
    assert_eq!(
        order,
        vec![10, crate::pod_system::POD_SYSTEM_VIEW_ID, 1, 2],
        "system(800) 应插在 c1(500) 前且永在 pinned p 后（§3.1）"
    );
    assert_eq!(
        state.conversations[0].pinned_at,
        Some(50),
        "ConversationSnapshot.view.pinned_at 必须经 reducer 保留到列表视图"
    );
    let pod = state
        .conversations
        .iter()
        .find(|c| c.kind == crate::demo::ConversationKind::PodSystem)
        .expect("PodSystem merged");
    assert!(pod.pinned_at.is_none(), "PodSystem 永不置顶");
    assert_eq!(
        state
            .conversations
            .iter()
            .filter(|c| c.kind != crate::demo::ConversationKind::PodSystem)
            .map(|c| c.id)
            .collect::<Vec<_>>(),
        vec![10, 1, 2],
        "普通行相对顺序保持 core 原样"
    );

    // core 新顺序（c1 收到新消息 900，仍 pin 后）：全快照重建后 system 800 应在 c1 后。
    let _ = reduce_worker_event(
        &mut state,
        82,
        WorkerEvent::Conversations(vec![
            snapshot(10, 1_000, Some(50)),
            snapshot(1, 900, None),
            snapshot(2, 300, None),
        ]),
    );
    let order: Vec<u64> = state.conversations.iter().map(|c| c.id).collect();
    assert_eq!(
        order,
        vec![10, 1, crate::pod_system::POD_SYSTEM_VIEW_ID, 2],
        "新 core 快照重排：system(800) 在 c1(900) 后；不得重复旧 system"
    );
    assert_eq!(
        state
            .conversations
            .iter()
            .filter(|c| c.kind == crate::demo::ConversationKind::PodSystem)
            .count(),
        1
    );
}

#[test]
fn conversation_preference_changed_updates_view_and_meta_then_snapshot_clears_in_flight() {
    use super::super::state::CoreMeta;
    use pod_core::runtime::Event;

    let mut state = SessionViewState::default();
    state.selected = Some(7);
    state.conversations = vec![test_conversation(7)];
    state.core_meta.insert(
        7,
        CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 5,
            raw_title: "会话".to_owned(),
            muted: false,
            is_group: false,
        },
    );
    state.preference_in_flight = true;
    let effects = reduce_worker_event(
        &mut state,
        1,
        WorkerEvent::Core(vec![Event::ConversationPreferenceChanged {
            conversation_id: "c7".to_owned(),
            pinned_at: Some(123),
            muted: true,
        }]),
    );
    assert!(
        effects.is_empty(),
        "H5 pref 只更新状态，不弹 toast/不 cancel 已显示通知: {effects:?}"
    );
    assert_eq!(state.conversations[0].pinned_at, Some(123));
    assert!(state.conversations[0].muted);
    let meta = state.core_meta.get(&7).expect("meta");
    assert!(meta.muted, "H2 gate 的 CoreMeta.muted 必须与 pref 同源更新");
    assert!(
        super::super::state::notification_conversation_for(Some(meta), 2).muted,
        "NotificationConversation 投影必须为 muted（gate 据此抑制后续消息）"
    );
    assert!(
        state.preference_in_flight,
        "pref 先到、全快照未到：在途仍禁重复点击"
    );
    let view = state.conversations[0].clone();
    let _ = reduce_worker_event(
        &mut state,
        2,
        WorkerEvent::Conversations(vec![crate::worker::ConversationSnapshot {
            view_id: 7,
            protocol_id: "c7".to_owned(),
            last_seq: 5,
            raw_title: "会话".to_owned(),
            muted: true,
            is_group: false,
            view,
        }]),
    );
    assert!(!state.preference_in_flight, "Conversations 全快照后清在途");
    assert!(state.conversations[0].muted);
}

#[test]
fn message_context_loaded_enriches_quote_cache_and_main_window_with_after_error_banner() {
    use super::super::state::CoreMeta;

    let mut state = SessionViewState::default();
    state.selected = Some(7);
    state.conversations = vec![test_conversation(7)];
    state.core_meta.insert(
        7,
        CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 6,
            raw_title: String::new(),
            muted: false,
            is_group: false,
        },
    );
    let mut reply_row = test_message_row(6);
    reply_row.reply_to_id = Some("m5".to_owned());
    reply_row.reply_to_seq = Some(5);
    let mut reply = crate::view::message(&reply_row);
    reply.quote_preview = Some(crate::quote::QuotePreview {
        sender: String::new(),
        time: String::new(),
        summary: "原文不可用".to_owned(),
        available: false,
        can_jump: true,
    });
    state.conversations[0].messages = vec![reply];
    state.quote_jump = Some(crate::quote::QuoteJump {
        view_id: 7,
        target_message_id: "m5".to_owned(),
        target_seq: 5,
        loading: true,
        ..Default::default()
    });
    let effects = reduce_worker_event(
        &mut state,
        10,
        WorkerEvent::MessageContextLoaded {
            view_id: 7,
            target_message_id: "m5".to_owned(),
            target_seq: 5,
            messages: vec![
                crate::view::message(&test_message_row(5)),
                crate::view::message(&test_message_row(6)),
            ],
            target_found: true,
            after_loaded: false,
            after_error_code: Some("transport_timeout".to_owned()),
        },
    );
    assert!(effects.is_empty());
    let jump = state.quote_jump.as_ref().expect("transient jump");
    assert!(!jump.loading);
    assert_eq!(jump.messages.len(), 2);
    assert_eq!(jump.after_error_code.as_deref(), Some("transport_timeout"));
    assert!(!jump.after_loaded);
    assert!(state.quote_cache.contains_key(&(7, "m5".to_owned())));
    let main_reply = &state.conversations[0].messages[0];
    assert!(
        main_reply
            .quote_preview
            .as_ref()
            .is_some_and(|preview| preview.available),
        "jump 返回原文后，主窗口引用块应更新为摘要"
    );
    assert_eq!(
        main_reply
            .quote_preview
            .as_ref()
            .map(|p| p.summary.as_str()),
        Some("历史 5")
    );
    assert_eq!(state.highlight_message_seq, Some(5));
}

#[test]
fn message_context_missing_or_failed_closes_jump_and_notices() {
    let mut state = SessionViewState::default();
    state.selected = Some(7);
    state.quote_jump = Some(crate::quote::QuoteJump {
        view_id: 7,
        target_message_id: "m5".to_owned(),
        target_seq: 5,
        loading: true,
        ..Default::default()
    });
    let effects = reduce_worker_event(
        &mut state,
        11,
        WorkerEvent::MessageContextLoaded {
            view_id: 7,
            target_message_id: "m5".to_owned(),
            target_seq: 5,
            messages: Vec::new(),
            target_found: false,
            after_loaded: false,
            after_error_code: None,
        },
    );
    assert!(state.quote_jump.is_none(), "target_found=false 不打开 jump");
    assert_eq!(notice_text(&effects), Some("引用原文不可用"));

    state.quote_jump = Some(crate::quote::QuoteJump {
        view_id: 7,
        target_message_id: "m5".to_owned(),
        target_seq: 5,
        loading: true,
        ..Default::default()
    });
    let effects = reduce_worker_event(
        &mut state,
        12,
        WorkerEvent::MessageContextFailed {
            view_id: 7,
            target_message_id: "m5".to_owned(),
            target_seq: 5,
            error: "网络超时".to_owned(),
        },
    );
    assert!(state.quote_jump.is_none());
    assert!(notice_text(&effects).is_some_and(|text| text.contains("引用原文加载失败")));
}

/// task-115：transient quote jump 只读——收到的非 mine synced 新消息/更新消息、以及
/// Conversations 全快照都不得产生 MarkReadSelected；unread / reported_read 不变。
/// 退出 jump 后同一路径恢复既有 markRead。
#[test]
fn quote_jump_suppresses_mark_read_from_incoming_and_conversations_snapshot() {
    use super::super::state::CoreMeta;
    use pod_core::runtime::Event;

    let mut state = SessionViewState::default();
    state.selected = Some(7);
    let mut conversation = test_conversation(7);
    conversation.unread = 3;
    conversation.messages = vec![crate::view::message(&test_message_row(5))];
    state.conversations = vec![conversation];
    state.core_meta.insert(
        7,
        CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 5,
            raw_title: "会话".to_owned(),
            muted: false,
            is_group: false,
        },
    );
    state.quote_jump = Some(crate::quote::QuoteJump {
        view_id: 7,
        target_message_id: "m2".to_owned(),
        target_seq: 2,
        loading: true,
        ..Default::default()
    });
    let reported_before = state.reported_read.clone();

    // incoming 非 mine/synced MessageAppended：record 窗口，但不 markRead。
    let effects = reduce_worker_event(
        &mut state,
        1,
        WorkerEvent::Core(vec![Event::MessageAppended {
            message: Box::new(test_message_row(6)),
            replay: false,
        }]),
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::MarkReadSelected)),
        "quote_jump 期间 incoming 不得 MarkReadSelected：{effects:?}"
    );
    assert_eq!(
        state.conversations[0].unread, 3,
        "incoming 不是已读清理，unread 保留"
    );
    assert_eq!(
        state.reported_read, reported_before,
        "不得推进 reported_read"
    );

    // MessageUpdated（非 replay 非 mine synced）同样抑制。
    let effects = reduce_worker_event(
        &mut state,
        2,
        WorkerEvent::Core(vec![Event::MessageUpdated {
            message: Box::new(test_message_row(7)),
            replay: false,
        }]),
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::MarkReadSelected)),
        "quote_jump 期间 MessageUpdated 不得 MarkReadSelected：{effects:?}"
    );
    assert_eq!(state.conversations[0].unread, 3);
    assert_eq!(state.reported_read, reported_before);

    // Conversations 全快照：以前无条件 MarkReadSelected；现在 quote_jump active 必须抑制。
    let mut snapshot_view = state.conversations[0].clone();
    snapshot_view.unread = 3;
    snapshot_view.messages.clear(); // 全快照本身不含 messages；reducer 应保留 previous_messages
    let effects = reduce_worker_event(
        &mut state,
        3,
        WorkerEvent::Conversations(vec![crate::worker::ConversationSnapshot {
            view_id: 7,
            protocol_id: "c7".to_owned(),
            last_seq: 7,
            raw_title: "会话".to_owned(),
            muted: false,
            is_group: false,
            view: snapshot_view,
        }]),
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::MarkReadSelected)),
        "quote_jump 期间 Conversations 全快照不得 MarkReadSelected：{effects:?}"
    );
    assert_eq!(state.conversations[0].unread, 3);
    assert_eq!(state.reported_read, reported_before);
    assert_eq!(
        state.conversations[0].messages.len(),
        3,
        "previous_messages 仍保留"
    );
    assert!(state.quote_jump.is_some(), "jump 状态不被快照清掉");

    // 对照：退出 transient 后，同一 incoming 路径恢复 MarkReadSelected（未删既有行为）。
    state.quote_jump = None;
    let effects = reduce_worker_event(
        &mut state,
        4,
        WorkerEvent::Core(vec![Event::MessageAppended {
            message: Box::new(test_message_row(8)),
            replay: false,
        }]),
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, UiEffect::MarkReadSelected)),
        "退出 jump 后正常 incoming 仍应 markRead：{effects:?}"
    );
}

/// task-117：remote jump context 成功返回 target_found=true 但 target sender=SYSTEM 时，
/// Host H-4 第二道必须视为原文不可用：不缓存、不打开 transient、主窗口 quote 仍不可用。
#[test]
fn message_context_loaded_system_target_is_unavailable_and_does_not_open_jump() {
    use super::super::state::CoreMeta;

    let mut state = SessionViewState::default();
    state.selected = Some(7);
    let mut conversation = test_conversation(7);
    conversation.messages = vec![crate::view::message(&test_message_row(6))];
    state.conversations = vec![conversation];
    state.core_meta.insert(
        7,
        CoreMeta {
            protocol_id: "c7".to_owned(),
            last_seq: 6,
            raw_title: String::new(),
            muted: false,
            is_group: false,
        },
    );
    state.quote_jump = Some(crate::quote::QuoteJump {
        view_id: 7,
        target_message_id: "m5".to_owned(),
        target_seq: 5,
        loading: true,
        ..Default::default()
    });
    let mut target = crate::view::message(&test_message_row(5));
    target.role = crate::demo::Role::System;
    let effects = reduce_worker_event(
        &mut state,
        20,
        WorkerEvent::MessageContextLoaded {
            view_id: 7,
            target_message_id: "m5".to_owned(),
            target_seq: 5,
            messages: vec![target],
            target_found: true,
            after_loaded: true,
            after_error_code: None,
        },
    );
    assert!(
        state.quote_jump.is_none(),
        "SYSTEM target 不得打开 transient jump 页"
    );
    assert!(
        !state.quote_cache.contains_key(&(7, "m5".to_owned())),
        "SYSTEM target 不得进入 quote cache 供摘要使用"
    );
    assert_eq!(
        notice_text(&effects),
        Some("引用原文不可用"),
        "SYSTEM target 给原文不可用 notice"
    );
    assert!(state.highlight_message_seq.is_none());
}

/// task-124：群聊窗口外 quote jump 的 context 路径。群会话 is_group=true 不改变
/// MessageContextLoaded/quote cache/enrich 流程；context 中自己消息 author=「我」，
/// 主窗口与 transient jump 的 quote_preview.sender 都应为「我」（用户反馈的「对方」回归）。
#[test]
fn group_quote_context_jump_enriches_own_quote_sender_as_me() {
    use super::super::state::CoreMeta;

    let gid = crate::view::view_id("g99");
    let mut state = SessionViewState::default();
    state.selected = Some(gid);
    let mut conversation = test_conversation(gid);
    conversation.kind = crate::demo::ConversationKind::Group;
    conversation.title = "引用回归群".to_owned();
    state.conversations = vec![conversation];
    state.core_meta.insert(
        gid,
        CoreMeta {
            protocol_id: "g99".to_owned(),
            last_seq: 6,
            raw_title: "引用回归群".to_owned(),
            muted: false,
            is_group: true,
        },
    );

    let mut own_row = test_message_row(5);
    own_row.conversation_id = "g99".to_owned();
    own_row.sender.kind = pod_core::protocol::types::SenderKind::Account;
    own_row.sender.id = Some("acc0000000001".to_owned());
    own_row.sender.name = Some("阿岚".to_owned());
    own_row.text = "群里自己的原文".to_owned();
    own_row.is_mine = true;

    let mut reply_row = test_message_row(6);
    reply_row.conversation_id = "g99".to_owned();
    reply_row.sender.kind = pod_core::protocol::types::SenderKind::Agent;
    reply_row.sender.name = Some("小助手".to_owned());
    reply_row.reply_to_id = Some("m5".to_owned());
    reply_row.reply_to_seq = Some(5);

    let mut reply = crate::view::message(&reply_row);
    reply.quote_preview = Some(crate::quote::QuotePreview {
        sender: String::new(),
        time: String::new(),
        summary: "原文不可用".to_owned(),
        available: false,
        can_jump: true,
    });
    state.conversations[0].messages = vec![reply];
    state.quote_jump = Some(crate::quote::QuoteJump {
        view_id: gid,
        target_message_id: "m5".to_owned(),
        target_seq: 5,
        loading: true,
        ..Default::default()
    });

    let effects = reduce_worker_event(
        &mut state,
        20,
        WorkerEvent::MessageContextLoaded {
            view_id: gid,
            target_message_id: "m5".to_owned(),
            target_seq: 5,
            messages: vec![
                crate::view::message(&own_row),
                crate::view::message(&reply_row),
            ],
            target_found: true,
            after_loaded: false,
            after_error_code: None,
        },
    );
    assert!(effects.is_empty());
    let jump = state
        .quote_jump
        .as_ref()
        .expect("群聊 transient quote jump");
    assert_eq!(jump.view_id, gid);
    assert!(!jump.loading);
    assert_eq!(jump.messages.len(), 2);
    assert_eq!(
        jump.messages[0].author, "我",
        "context 自己消息 author 应为我"
    );
    assert_eq!(
        jump.messages[1]
            .quote_preview
            .as_ref()
            .map(|preview| preview.sender.as_str()),
        Some("我"),
        "transient jump quote sender 应为「我」，不能是「对方」"
    );
    assert!(state.quote_cache.contains_key(&(gid, "m5".to_owned())));
    assert_eq!(state.highlight_message_seq, Some(5));
    let main_reply = &state.conversations[0].messages[0];
    let main_preview = main_reply
        .quote_preview
        .as_ref()
        .expect("主窗口 quote preview");
    assert!(main_preview.available);
    assert_eq!(main_preview.sender, "我");
    assert!(main_preview.summary.contains("群里自己的原文"));
    assert!(state.core_meta.get(&gid).is_some_and(|meta| meta.is_group));
}
