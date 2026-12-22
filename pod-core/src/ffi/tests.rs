//! FFI 层映射测试（纯函数为主；仅 `cargo test --features ffi` 编译/运行）。
//!
//! 覆盖（ffi-contract §8.1 A/B）：
//!
//! - `CoreError → FfiError` 全映射表（保留 `code/status/details`、认证/版本/内部错误）；
//! - `FfiCoreConfig → (CoreConfig, CoreIdentity)`（占位身份 + 覆盖 URL）；
//! - `Event → FfiEvent` v2（完整 `FfiMessage`/`FfiMoment`、`TypingChanged.member`）；
//! - 认证/设备/入网/会话/消息/agent/动态 DTO 映射；
//! - `FfiCore.startWithStores` 生命周期（内存 store + 临时目录：start/ poll / shutdown / Drop）。

use std::sync::Arc;
use std::time::Duration;

use crate::config::DEFAULT_LOG_FILTER;
use crate::crypto::{DeviceKey, RecoverySeed, TokenRecord};
use crate::db::{Conversation, ConversationUpsert, MessagePage, MessageRow, MessageState};
use crate::error::{AuthRequiredReason, CoreError, TransportKind};
use crate::moments::{Moment, MomentAuthor, MomentPage, MomentVisibility};
use crate::net::{
    AccountProfile, DeviceInfo, DeviceRequestStatus, HttpResponse, HttpTransport, MemoryTransport,
    SessionInfo,
};
use crate::protocol::errors::{ErrorDetails, codes};
use crate::protocol::frames::{ClosedReason, DeviceRequestEvent, StateReason, TypingState};
use crate::protocol::types::{
    AttachmentKind, ConversationMember, ConversationType, MemberKind, MemberRef, MemberRole,
    Message, MessageAttachment, Role, Sender, SenderKind,
};
use crate::runtime::{
    AgentAttachState, AgentSummary, AuthOutcome, BackfillOutcome, Core, DeviceEnrollmentInfo,
    EarlierPage, Event, LoginOutcome, SessionState, StoredIdentity,
};
use crate::sync::{
    AppendAll, BackfillReason, BackfillRequest, MemorySink, SseClientConfig, StaticToken, SyncDeps,
    SyncEvent, SyncPhase as ConnectionPhase,
};

use super::convert::{
    LOCAL_ACCOUNT_ID, LOCAL_DEVICE_ID, abi_info, auth_outcome_to_ffi, conversation_to_ffi,
    earlier_page_to_ffi, login_outcome_to_ffi, stored_identity_to_ffi,
};
use super::dto::{
    FfiAccountInfo, FfiAgentSummary, FfiAttachmentInfo, FfiAttachmentProgress, FfiAuthSession,
    FfiBackfillResult, FfiConversationSummary, FfiCoreConfig, FfiDeviceInfo, FfiDownloadClass,
    FfiDownloadOrigin, FfiEvent, FfiGroupSettings, FfiGroupSettingsPatch, FfiLoginResult,
    FfiMemberRef, FfiMessage, FfiMessagePage, FfiMessageSender, FfiMoment, FfiMomentAuthor,
    FfiMomentPage, FfiNewDeviceEnrollment, FfiPendingRequest, FfiSessionState, FfiStoredIdentity,
    FfiSyncPhase,
};
use super::error::{FfiError, FfiLocalErrorKind};
use super::export::{
    FFI_INTERFACE_VERSION, FfiAttachmentDownload, FfiCore, ffi_abi_info,
    write_attachment_atomically,
};
use super::store::{FfiKeyStore, FfiKeyStoreError, FfiSecretNamespace, FfiSecretStore};

#[test]
fn protocol_error_keeps_server_fields() {
    let mapped: FfiError = CoreError::Protocol {
        status: 429,
        code: "rate_limited".to_owned(),
        message: "slow down".to_owned(),
        retryable: true,
        details: None,
    }
    .into();
    assert_eq!(
        mapped,
        FfiError::Protocol {
            code: "rate_limited".to_owned(),
            status: 429,
            server_message: "slow down".to_owned(),
            retryable: true,
            details: None,
        }
    );
}

#[test]
fn protocol_error_serializes_details_as_json_text() {
    let details = ErrorDetails {
        field: Some("nonce".to_owned()),
        ..ErrorDetails::default()
    };
    let mapped: FfiError = CoreError::Protocol {
        status: 400,
        code: "invalid_request".to_owned(),
        message: String::new(),
        retryable: false,
        details: Some(Box::new(details)),
    }
    .into();
    match mapped {
        FfiError::Protocol {
            details: Some(json),
            ..
        } => {
            let parsed: serde_json::Value =
                serde_json::from_str(&json).expect("details 必须是合法 JSON");
            assert_eq!(parsed["field"], "nonce");
        }
        other => panic!("期望 FfiError::Protocol，得到 {other:?}"),
    }
}

#[test]
fn enrollment_conflict_codes_keep_status_and_reason() {
    let details = ErrorDetails {
        reason: Some("rejected".to_owned()),
        ..ErrorDetails::default()
    };
    let mapped: FfiError = CoreError::Protocol {
        status: 409,
        code: "device_request_already_resolved".to_owned(),
        message: "已处理".to_owned(),
        retryable: false,
        details: Some(Box::new(details)),
    }
    .into();
    match mapped {
        FfiError::Protocol {
            code,
            status,
            retryable,
            details: Some(json),
            ..
        } => {
            assert_eq!(code, "device_request_already_resolved");
            assert_eq!(status, 409);
            assert!(!retryable);
            let parsed: serde_json::Value =
                serde_json::from_str(&json).expect("details 必须是合法 JSON");
            assert_eq!(parsed["reason"], "rejected");
        }
        other => panic!("期望 FfiError::Protocol，得到 {other:?}"),
    }
}

#[test]
fn local_errors_keep_domain_kind() {
    assert_eq!(
        FfiError::from(CoreError::Config("bad url".to_owned())),
        FfiError::Local {
            kind: FfiLocalErrorKind::Config,
            detail: "bad url".to_owned(),
        }
    );
    assert_eq!(
        FfiError::from(CoreError::Storage("disk full".to_owned())),
        FfiError::Local {
            kind: FfiLocalErrorKind::Storage,
            detail: "disk full".to_owned(),
        }
    );
    assert_eq!(
        FfiError::from(CoreError::Crypto("keystore invalidated".to_owned())),
        FfiError::Local {
            kind: FfiLocalErrorKind::Crypto,
            detail: "keystore invalidated".to_owned(),
        }
    );
}

#[test]
fn transport_and_control_errors_map_to_stable_tags() {
    assert_eq!(
        FfiError::from(CoreError::Transport {
            kind: TransportKind::Timeout,
            message: "timed out".to_owned(),
            retryable: true,
        }),
        FfiError::Transport {
            kind: "timeout".to_owned(),
            detail: "timed out".to_owned(),
            retryable: true,
        }
    );
    assert_eq!(
        FfiError::from(CoreError::AuthRequired {
            reason: AuthRequiredReason::Closed(ClosedReason::DeviceRevoked),
        }),
        FfiError::AuthRequired {
            reason: "closed:device_revoked".to_owned(),
        }
    );
    assert_eq!(
        FfiError::from(CoreError::AuthRequired {
            reason: AuthRequiredReason::TokenRejected,
        }),
        FfiError::AuthRequired {
            reason: "token_rejected".to_owned(),
        }
    );
    assert_eq!(
        FfiError::from(CoreError::VersionMismatch {
            expected: 4,
            got: 5,
        }),
        FfiError::VersionMismatch {
            expected: 4,
            got: 5,
        }
    );
    assert_eq!(
        FfiError::from(CoreError::NotReady {
            reason: "已停止".to_owned(),
        }),
        FfiError::NotReady {
            reason: "已停止".to_owned(),
        }
    );
    assert_eq!(
        FfiError::from(CoreError::Backpressure("queue full".to_owned())),
        FfiError::Backpressure {
            reason: "queue full".to_owned(),
        }
    );
    assert_eq!(FfiError::from(CoreError::Cancelled), FfiError::Cancelled);
    assert_eq!(
        FfiError::from(CoreError::Internal {
            incident_id: "i-1".to_owned(),
        }),
        FfiError::Internal {
            incident_id: "i-1".to_owned(),
        }
    );
}

#[test]
fn unexpected_callback_error_maps_to_key_store_unavailable() {
    // FfiError 的既有映射保持（兼容 M1 测试）。
    assert_eq!(
        FfiError::from(uniffi::UnexpectedUniFFICallbackError::new("kotlin boom")),
        FfiError::Internal {
            incident_id: "ffi-callback-error".to_owned(),
        }
    );
    // foreign trait 专用错误：回调异常 → Unavailable（不误判为 Invalidated/Corrupt）。
    assert_eq!(
        FfiKeyStoreError::from(uniffi::UnexpectedUniFFICallbackError::new("kotlin boom")),
        FfiKeyStoreError::Unavailable
    );
}

#[test]
fn config_conversion_uses_desktop_placeholder_identity() {
    let config = FfiCoreConfig {
        data_dir: "pod-data".to_owned(),
        server_base_url: "https://pod.example.com".to_owned(),
        log_filter: None,
        worker_threads: Some(2),
        account_id: None,
        device_id: None,
    };
    let (core_config, identity) = config.into_core_parts();
    assert_eq!(core_config.server.base_url, "https://pod.example.com");
    assert_eq!(core_config.log_filter, DEFAULT_LOG_FILTER);
    assert_eq!(core_config.worker_threads, Some(2));
    assert_eq!(identity.account_id, LOCAL_ACCOUNT_ID);
    assert_eq!(identity.device_id, LOCAL_DEVICE_ID);
    assert!(core_config.validate().is_ok());
}

#[test]
fn config_conversion_keeps_explicit_identity_and_filter() {
    let config = FfiCoreConfig {
        data_dir: "/data/pod".to_owned(),
        server_base_url: "https://pod.example.com".to_owned(),
        log_filter: Some("pod_core=debug".to_owned()),
        worker_threads: None,
        account_id: Some("acc0000000001".to_owned()),
        device_id: Some("d7".to_owned()),
    };
    let (core_config, identity) = config.into_core_parts();
    assert_eq!(core_config.log_filter, "pod_core=debug");
    assert_eq!(core_config.worker_threads, None);
    assert_eq!(identity.account_id, "acc0000000001");
    assert_eq!(identity.device_id, "d7");
}

#[test]
fn config_conversion_can_override_server_url() {
    let config = FfiCoreConfig {
        data_dir: "/data/pod".to_owned(),
        server_base_url: "".to_owned(),
        log_filter: None,
        worker_threads: None,
        account_id: None,
        device_id: None,
    };
    let (core_config, _) = config.into_core_parts_with_url("https://pod.invalid".to_owned());
    assert_eq!(core_config.server.base_url, "https://pod.invalid");
    assert!(core_config.validate().is_ok());
}

#[test]
fn abi_info_reports_interface_version_19() {
    let info = abi_info(FFI_INTERFACE_VERSION);
    assert_eq!(info.core_version, crate::VERSION);
    assert_eq!(info.protocol_version, 4);
    assert_eq!(info.interface_version, 19);
    assert_eq!(FFI_INTERFACE_VERSION, 19);
    assert_eq!(ffi_abi_info(), info);
}

// ---------------------------------------------------------------------------
// Backfill（10-Backfill 契约 §3/§4）
// ---------------------------------------------------------------------------

#[test]
fn backfill_outcome_maps_to_ffi_result() {
    assert_eq!(
        FfiBackfillResult::from(BackfillOutcome {
            fetched: 3,
            applied: 2,
            last_seq: 9,
            complete: false,
        }),
        FfiBackfillResult {
            fetched: 3,
            applied: 2,
            last_seq: 9,
            complete: false,
        }
    );
    assert_eq!(
        FfiBackfillResult::from(BackfillOutcome {
            fetched: 0,
            applied: 0,
            last_seq: 5,
            complete: true,
        }),
        FfiBackfillResult {
            fetched: 0,
            applied: 0,
            last_seq: 5,
            complete: true,
        }
    );
}

// ---------------------------------------------------------------------------
// 认证 / 设备 / 入网 DTO
// ---------------------------------------------------------------------------

fn sample_session() -> SessionInfo {
    SessionInfo {
        account_id: "acc0000000001".to_owned(),
        device_id: "d2".to_owned(),
        role: Role::App,
        account: AccountProfile {
            account_id: "acc0000000001".to_owned(),
            nickname: "测试用户".to_owned(),
            avatar: String::new(),
            created_at: 1,
        },
        server_time: 1_700_000_000_000,
    }
}

#[test]
fn login_outcome_maps_to_login_result() {
    let authed = login_outcome_to_ffi(LoginOutcome::Authenticated(sample_session()));
    assert_eq!(
        authed,
        FfiLoginResult::Authenticated {
            session: FfiAuthSession {
                account: FfiAccountInfo {
                    account_id: "acc0000000001".to_owned(),
                    nickname: "测试用户".to_owned(),
                    avatar: None,
                },
                device_id: "d2".to_owned(),
                recovery_seed: None,
            },
        }
    );
    assert_eq!(
        login_outcome_to_ffi(LoginOutcome::DeviceNotRegistered),
        FfiLoginResult::DeviceNotRegistered
    );
}

#[test]
fn auth_outcome_encodes_recovery_seed_and_keeps_avatar() {
    let seed = RecoverySeed::generate();
    let expected = seed.encode();
    assert_eq!(expected.len(), 26, "种子应为 26 字符 Crockford 小写");
    let mut session = sample_session();
    session.account.avatar = "https://cdn.example/a.png".to_owned();
    let mapped = auth_outcome_to_ffi(AuthOutcome {
        session,
        recovery_seed: Some(seed),
    });
    assert_eq!(
        mapped.account.avatar.as_deref(),
        Some("https://cdn.example/a.png")
    );
    assert_eq!(mapped.device_id, "d2");
    assert_eq!(mapped.recovery_seed.as_deref(), Some(expected.as_str()));

    // 无种子（登录/入网完成路径）。
    let no_seed = auth_outcome_to_ffi(AuthOutcome {
        session: sample_session(),
        recovery_seed: None,
    });
    assert_eq!(no_seed.recovery_seed, None);
}

#[test]
fn pending_request_drops_pubkey() {
    let status = DeviceRequestStatus {
        request_id: "dr1".to_owned(),
        state: "pending".to_owned(),
        device_id: "d9".to_owned(),
        new_device_pubkey: "pubkey-should-not-leak".to_owned(),
        device_name: "新手机".to_owned(),
        platform: Some("android".to_owned()),
        fingerprint: "0123456789abcdef".to_owned(),
        roles: vec![Role::App],
        expires_at: 200,
        created_at: 100,
    };
    let mapped = FfiPendingRequest::from(status);
    assert_eq!(
        mapped,
        FfiPendingRequest {
            request_id: "dr1".to_owned(),
            state: "pending".to_owned(),
            device_id: "d9".to_owned(),
            device_name: "新手机".to_owned(),
            platform: Some("android".to_owned()),
            fingerprint: "0123456789abcdef".to_owned(),
            roles: vec!["app".to_owned()],
            created_at: 100,
            expires_at: 200,
        }
    );
    assert!(
        !format!("{mapped:?}").contains("code"),
        "FfiPendingRequest 不再含 code 字段：{mapped:?}"
    );
}

#[test]
fn device_info_and_enrollment_and_stored_identity_map() {
    let device = DeviceInfo {
        device_id: "d1".to_owned(),
        name: "桌面".to_owned(),
        platform: Some("windows".to_owned()),
        created_at: 10,
        last_seen_at: Some(20),
        current: true,
        revoked_at: None,
        roles: vec![Role::App, Role::Harness],
        fingerprint: "fedcba9876543210".to_owned(),
    };
    assert_eq!(
        FfiDeviceInfo::from(device),
        FfiDeviceInfo {
            device_id: "d1".to_owned(),
            name: "桌面".to_owned(),
            platform: Some("windows".to_owned()),
            roles: vec!["app".to_owned(), "harness".to_owned()],
            fingerprint: "fedcba9876543210".to_owned(),
            created_at: 10,
            last_seen_at: Some(20),
            revoked_at: None,
            current: true,
        }
    );

    let enrollment = DeviceEnrollmentInfo {
        request_id: "dr2".to_owned(),
        device_id: "d9".to_owned(),
        device_name: "新手机".to_owned(),
        fingerprint: "0123456789abcdef".to_owned(),
        state: "approved".to_owned(),
        created_at: 100,
        expires_at: 700,
    };
    assert_eq!(
        FfiNewDeviceEnrollment::from(enrollment),
        FfiNewDeviceEnrollment {
            request_id: "dr2".to_owned(),
            device_id: "d9".to_owned(),
            device_name: "新手机".to_owned(),
            fingerprint: "0123456789abcdef".to_owned(),
            state: "approved".to_owned(),
            created_at: 100,
            expires_at: 700,
        }
    );

    let stored = stored_identity_to_ffi(
        StoredIdentity {
            account_id: "acc0000000001".to_owned(),
            device_id: "d2".to_owned(),
            key_id: "AAAAAAAAAAAAAAAAAAAAAA".to_owned(),
        },
        Some("https://pod.example.com".to_owned()),
    );
    assert_eq!(
        stored,
        FfiStoredIdentity {
            account_id: "acc0000000001".to_owned(),
            device_id: "d2".to_owned(),
            key_id: "AAAAAAAAAAAAAAAAAAAAAA".to_owned(),
            server_origin: Some("https://pod.example.com".to_owned()),
        }
    );
}

// ---------------------------------------------------------------------------
// 会话 / 消息
// ---------------------------------------------------------------------------

fn sample_row() -> MessageRow {
    MessageRow {
        id: 7,
        conversation_id: "c1".to_owned(),
        message_id: Some("m1".to_owned()),
        client_msg_id: Some("cm1".to_owned()),
        seq: 1,
        at_ms: 1_700_000_000_000,
        sender: Sender {
            kind: SenderKind::Account,
            id: Some("acc0000000001".to_owned()),
            name: Some("测试用户".to_owned()),
        },
        text: "hello".to_owned(),
        attachments: vec![MessageAttachment {
            kind: AttachmentKind::Chat,
            id: "0123456789abcdef0123456789abcdef".to_owned(),
            name: "a.png".to_owned(),
            size: 42,
            mime: "image/png".to_owned(),
            duration_ms: None,
        }],
        mentions: vec![MemberRef {
            kind: MemberKind::Agent,
            id: "a1".to_owned(),
            name: Some("助手".to_owned()),
        }],
        reply_to_id: Some("m0".to_owned()),
        reply_to_seq: Some(9),
        state: MessageState::Synced,
        is_mine: true,
        created_at: 1_700_000_000_001,
    }
}

fn sample_message() -> FfiMessage {
    FfiMessage {
        row_id: 7,
        conversation_id: "c1".to_owned(),
        message_id: Some("m1".to_owned()),
        client_msg_id: Some("cm1".to_owned()),
        seq: 1,
        at_ms: 1_700_000_000_000,
        sender: FfiMessageSender {
            kind: "account".to_owned(),
            id: Some("acc0000000001".to_owned()),
            name: Some("测试用户".to_owned()),
        },
        text: "hello".to_owned(),
        state: "synced".to_owned(),
        is_mine: true,
        attachments: vec![FfiAttachmentInfo {
            file_id: "0123456789abcdef0123456789abcdef".to_owned(),
            kind: "chat".to_owned(),
            name: "a.png".to_owned(),
            mime: "image/png".to_owned(),
            size: 42,
            duration_ms: None,
        }],
        mentions: vec![FfiMemberRef {
            kind: "agent".to_owned(),
            id: "a1".to_owned(),
            name: Some("助手".to_owned()),
        }],
        reply_to_id: Some("m0".to_owned()),
        reply_to_seq: Some(9),
    }
}

#[test]
fn message_row_projects_full_ffi_message() {
    assert_eq!(FfiMessage::from(sample_row()), sample_message());
}

#[test]
fn message_events_carry_full_message() {
    assert_eq!(
        FfiEvent::from(Event::MessageAppended {
            message: Box::new(sample_row()),
            replay: false,
        }),
        FfiEvent::MessageAppended {
            message: sample_message(),
            replay: false,
        }
    );
    assert_eq!(
        FfiEvent::from(Event::MessageUpdated {
            message: Box::new(sample_row()),
            replay: true,
        }),
        FfiEvent::MessageUpdated {
            message: sample_message(),
            replay: true,
        }
    );
}

fn sample_conversation() -> Conversation {
    Conversation {
        conversation_id: "c1".to_owned(),
        conversation_type: ConversationType::DmUser,
        title: "会话".to_owned(),
        avatar: Some(String::new()),
        last_seq: 9,
        local_floor_seq: 1,
        unread_count: 2,
        last_message_at: 100,
        last_preview: Some("hi".to_owned()),
        draft_text: "draft".to_owned(),
        muted: false,
        pinned_at: None,
        hidden_at: None,
        members: vec![ConversationMember {
            kind: MemberKind::Account,
            id: "acc0000000001".to_owned(),
            role: MemberRole::Owner,
            display_name: "我".to_owned(),
            avatar: String::new(),
            joined_at: 5,
        }],
        settings: serde_json::json!({}),
        updated_at: 200,
    }
}

#[test]
fn conversation_summary_uses_read_seq_and_normalizes_avatar() {
    let mapped = conversation_to_ffi(&sample_conversation(), 4);
    assert_eq!(
        mapped,
        FfiConversationSummary {
            conversation_id: "c1".to_owned(),
            conversation_type: "dm_user".to_owned(),
            title: "会话".to_owned(),
            avatar: None,
            last_seq: 9,
            read_seq: 4,
            unread_count: 2,
            last_preview: Some("hi".to_owned()),
            last_message_at: 100,
            draft_text: "draft".to_owned(),
            muted: false,
            pinned_at: None,
            updated_at: 200,
            members: vec![crate::ffi::dto::FfiConversationMember {
                kind: "account".to_owned(),
                id: "acc0000000001".to_owned(),
                role: "owner".to_owned(),
                display_name: "我".to_owned(),
                avatar: None,
                joined_at: 5,
            }],
            settings: None,
        }
    );
}

#[test]
fn message_pages_keep_last_seq() {
    let page = MessagePage {
        messages: vec![sample_row()],
        has_more: true,
        head_seq: Some(1),
        tail_seq: Some(1),
        last_seq: 9,
        local_floor_seq: 1,
    };
    assert_eq!(
        FfiMessagePage::from(page),
        FfiMessagePage {
            messages: vec![sample_message()],
            has_more: true,
            head_seq: Some(1),
            tail_seq: Some(1),
            last_seq: 9,
            local_floor_seq: 1,
        }
    );

    let earlier = EarlierPage {
        messages: vec![sample_row()],
        has_more: false,
        head_seq: Some(1),
        tail_seq: Some(1),
        local_floor_seq: 1,
        last_seq: 12,
    };
    let mapped = earlier_page_to_ffi(earlier);
    assert_eq!(mapped.last_seq, 12);
    assert_eq!(mapped.messages, vec![sample_message()]);
}

// ---------------------------------------------------------------------------
// 联系人 / 动态
// ---------------------------------------------------------------------------

#[test]
fn agent_summary_maps_attach_state_tags() {
    let base = |attach: AgentAttachState| AgentSummary {
        agent_id: "a1".to_owned(),
        name: "助手".to_owned(),
        avatar: String::new(),
        visibility: "private".to_owned(),
        attach,
        harness_id: Some("h1".to_owned()),
        conversation_id: Some("c2".to_owned()),
    };
    let online = FfiAgentSummary::from(base(AgentAttachState::AttachedOnline));
    assert_eq!(online.attach_state, "attached_online");
    assert_eq!(online.avatar, None);
    assert_eq!(
        FfiAgentSummary::from(base(AgentAttachState::AttachedOffline)).attach_state,
        "attached_offline"
    );
    assert_eq!(
        FfiAgentSummary::from(base(AgentAttachState::Detached)).attach_state,
        "detached"
    );
}

fn sample_moment() -> Moment {
    Moment {
        id: "mo1".to_owned(),
        author: MomentAuthor::account("acc0000000001", "测试用户", ""),
        text: "第一条动态".to_owned(),
        attachments: Vec::new(),
        created_at: 1_700_000_000_000,
        visibility: MomentVisibility::Private,
    }
}

fn sample_ffi_moment() -> FfiMoment {
    FfiMoment {
        moment_id: "mo1".to_owned(),
        author: FfiMomentAuthor {
            kind: "account".to_owned(),
            id: "acc0000000001".to_owned(),
            name: "测试用户".to_owned(),
            avatar: None,
        },
        text: "第一条动态".to_owned(),
        created_at: 1_700_000_000_000,
        visibility: "private".to_owned(),
        attachments: Vec::new(),
    }
}

#[test]
fn moment_maps_full_payload() {
    assert_eq!(FfiMoment::from(sample_moment()), sample_ffi_moment());
    let page = MomentPage {
        items: vec![sample_moment()],
        has_more: true,
        cursor: Some("cursor-1".to_owned()),
    };
    assert_eq!(
        FfiMomentPage::from(page),
        FfiMomentPage {
            items: vec![sample_ffi_moment()],
            has_more: true,
            cursor: Some("cursor-1".to_owned()),
        }
    );
}

#[test]
fn moment_events_carry_full_moment() {
    assert_eq!(
        FfiEvent::from(Event::MomentCreated {
            moment: Box::new(sample_moment()),
        }),
        FfiEvent::MomentCreated {
            moment: sample_ffi_moment(),
        }
    );
    assert_eq!(
        FfiEvent::from(Event::MomentUpdated {
            moment: Box::new(sample_moment()),
        }),
        FfiEvent::MomentUpdated {
            moment: sample_ffi_moment(),
        }
    );
}

// ---------------------------------------------------------------------------
// 生命周期 / 其它事件
// ---------------------------------------------------------------------------

#[test]
fn lifecycle_events_map() {
    assert_eq!(
        FfiEvent::from(Event::SessionStarted {
            account_id: "acc0000000000".to_owned(),
            device_id: "d1".to_owned(),
        }),
        FfiEvent::SessionStarted {
            account_id: "acc0000000000".to_owned(),
            device_id: "d1".to_owned(),
        }
    );
    assert_eq!(
        FfiEvent::from(Event::SessionStateChanged {
            state: SessionState::Authenticated,
            account_id: Some("acc0000000000".to_owned()),
            device_id: None,
        }),
        FfiEvent::SessionStateChanged {
            state: FfiSessionState::Authenticated,
            account_id: Some("acc0000000000".to_owned()),
            device_id: None,
        }
    );
    assert_eq!(
        FfiEvent::from(Event::ConversationsChanged { count: 3 }),
        FfiEvent::ConversationsChanged { count: 3 }
    );
    assert_eq!(
        FfiEvent::from(Event::ConnectionChanged {
            phase: ConnectionPhase::Online,
            reconnect_attempt: 2,
        }),
        FfiEvent::ConnectionChanged {
            phase: FfiSyncPhase::Online,
            reconnect_attempt: 2,
        }
    );
    assert_eq!(
        FfiEvent::from(Event::SyncStateChanged {
            rev: 9,
            reason: StateReason::RevChanged,
        }),
        FfiEvent::SyncStateChanged {
            rev: 9,
            reason: "rev_changed".to_owned(),
        }
    );
    assert_eq!(
        FfiEvent::from(Event::Closed {
            reason: ClosedReason::DeviceRevoked,
            retry_after: Some(Duration::from_millis(1500)),
        }),
        FfiEvent::Closed {
            reason: "device_revoked".to_owned(),
            retry_after_ms: Some(1500),
        }
    );
    assert_eq!(
        FfiEvent::from(Event::AuthRequired {
            reason: AuthRequiredReason::Closed(ClosedReason::DeviceRevoked),
        }),
        FfiEvent::AuthRequired {
            reason: "closed:device_revoked".to_owned(),
        }
    );
    assert_eq!(FfiEvent::from(Event::Shutdown), FfiEvent::Shutdown);
}

#[test]
fn typing_and_backfill_events_keep_member_ref_and_wire_tags() {
    assert_eq!(
        FfiEvent::from(Event::TypingChanged {
            conversation_id: "c1".to_owned(),
            member: MemberRef {
                kind: MemberKind::Account,
                id: "acc0000000000".to_owned(),
                name: Some("用户".to_owned()),
            },
            state: TypingState::Start,
            expires_at: 42,
        }),
        FfiEvent::TypingChanged {
            conversation_id: "c1".to_owned(),
            member: FfiMemberRef {
                kind: "account".to_owned(),
                id: "acc0000000000".to_owned(),
                name: Some("用户".to_owned()),
            },
            typing: true,
            state: "start".to_owned(),
            expires_at: 42,
        }
    );
    assert_eq!(
        FfiEvent::from(Event::BackfillNeeded(BackfillRequest {
            conversation_id: "c1".to_owned(),
            after_seq: 3,
            until_seq: 9,
            reason: BackfillReason::GapOnLiveFrame,
        })),
        FfiEvent::BackfillNeeded {
            conversation_id: "c1".to_owned(),
            after_seq: 3,
            until_seq: 9,
            reason: "gap_live".to_owned(),
        }
    );
    assert_eq!(
        FfiEvent::from(Event::BackfillNeeded(BackfillRequest {
            conversation_id: "c1".to_owned(),
            after_seq: 0,
            until_seq: 5,
            reason: BackfillReason::Reconcile,
        })),
        FfiEvent::BackfillNeeded {
            conversation_id: "c1".to_owned(),
            after_seq: 0,
            until_seq: 5,
            reason: "gap_reconcile".to_owned(),
        },
        "D-BF10 本地对账来源线上串为 gap_reconcile"
    );
    assert_eq!(
        FfiEvent::from(Event::ReadUpdated {
            conversation_id: "c1".to_owned(),
            read_seq: 5,
            unread: 0,
            peer: true,
        }),
        FfiEvent::ReadUpdated {
            conversation_id: "c1".to_owned(),
            read_seq: 5,
            unread: 0,
            peer: true,
        }
    );
    assert_eq!(
        FfiEvent::from(Event::MomentDeleted {
            moment_id: "mo1".to_owned(),
        }),
        FfiEvent::MomentDeleted {
            moment_id: "mo1".to_owned(),
        }
    );
    assert_eq!(
        FfiEvent::from(Event::Error {
            scope: "sync.apply",
            message: "boom".to_owned(),
        }),
        FfiEvent::Error {
            scope: "sync.apply".to_owned(),
            message: "boom".to_owned(),
        }
    );
}

// ---------------------------------------------------------------------------
// M4 §4.1 / Cleanup：device_request 事件（interface 6；事件无 code 字段）
// ---------------------------------------------------------------------------

#[test]
fn device_request_event_maps_all_fields_and_wire_tags() {
    let created = FfiEvent::from(Event::DeviceRequest {
        event: DeviceRequestEvent::Created,
        request_id: "dr1".to_owned(),
        state: "pending".to_owned(),
        device_id: "d9".to_owned(),
        new_device_pubkey: "xA9MdIDOWRFlFNUJcLPvr63O5tE928p2a8XX5_qkx78".to_owned(),
        fingerprint: "6cf8a643171b990c".to_owned(),
        roles: vec![Role::App, Role::Harness],
        expires_at: 1_766_580_600_000,
        server_time: 1_766_580_000_000,
    });
    assert_eq!(
        created,
        FfiEvent::DeviceRequest {
            event: "created".to_owned(),
            request_id: "dr1".to_owned(),
            state: "pending".to_owned(),
            device_id: "d9".to_owned(),
            new_device_pubkey: "xA9MdIDOWRFlFNUJcLPvr63O5tE928p2a8XX5_qkx78".to_owned(),
            fingerprint: "6cf8a643171b990c".to_owned(),
            roles: vec!["app".to_owned(), "harness".to_owned()],
            expires_at: 1_766_580_600_000,
            server_time: 1_766_580_000_000,
        }
    );
    // resolved：state 原样透传。
    let resolved = FfiEvent::from(Event::DeviceRequest {
        event: DeviceRequestEvent::Resolved,
        request_id: "dr1".to_owned(),
        state: "approved".to_owned(),
        device_id: "d9".to_owned(),
        new_device_pubkey: "xA9MdIDOWRFlFNUJcLPvr63O5tE928p2a8XX5_qkx78".to_owned(),
        fingerprint: "6cf8a643171b990c".to_owned(),
        roles: vec![Role::App],
        expires_at: 1_766_580_600_000,
        server_time: 1_766_580_000_001,
    });
    assert_eq!(
        resolved,
        FfiEvent::DeviceRequest {
            event: "resolved".to_owned(),
            request_id: "dr1".to_owned(),
            state: "approved".to_owned(),
            device_id: "d9".to_owned(),
            new_device_pubkey: "xA9MdIDOWRFlFNUJcLPvr63O5tE928p2a8XX5_qkx78".to_owned(),
            fingerprint: "6cf8a643171b990c".to_owned(),
            roles: vec!["app".to_owned()],
            expires_at: 1_766_580_600_000,
            server_time: 1_766_580_000_001,
        }
    );
    // 未知 event 取值原样透传（tolerant，不 panic）。
    let unknown = FfiEvent::from(Event::DeviceRequest {
        event: DeviceRequestEvent::Unknown("expired".to_owned()),
        request_id: "dr2".to_owned(),
        state: "cancelled".to_owned(),
        device_id: "d10".to_owned(),
        new_device_pubkey: "pubkey".to_owned(),
        fingerprint: "0011223344556677".to_owned(),
        roles: Vec::new(),
        expires_at: 1,
        server_time: 2,
    });
    assert_eq!(
        unknown,
        FfiEvent::DeviceRequest {
            event: "expired".to_owned(),
            request_id: "dr2".to_owned(),
            state: "cancelled".to_owned(),
            device_id: "d10".to_owned(),
            new_device_pubkey: "pubkey".to_owned(),
            fingerprint: "0011223344556677".to_owned(),
            roles: Vec::new(),
            expires_at: 1,
            server_time: 2,
        }
    );
    assert!(
        !format!("{created:?}").contains("code"),
        "FfiEvent::DeviceRequest 不再携带 code 字段：{created:?}"
    );
    assert!(
        !format!("{resolved:?}").contains("code"),
        "FfiEvent::DeviceRequest 不再携带 code 字段：{resolved:?}"
    );
    assert!(
        !format!("{unknown:?}").contains("code"),
        "FfiEvent::DeviceRequest 不再携带 code 字段：{unknown:?}"
    );
}

// ---------------------------------------------------------------------------
// FfiCore 生命周期（内存 store + 临时目录；不联网）
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct MemoryStores {
    keys: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
    secrets: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
}

impl FfiKeyStore for MemoryStores {
    fn load(&self, key_id: String) -> Result<Option<Vec<u8>>, FfiKeyStoreError> {
        Ok(self.keys.lock().expect("lock").get(&key_id).cloned())
    }

    fn save(&self, key_id: String, record: Vec<u8>) -> Result<(), FfiKeyStoreError> {
        self.keys.lock().expect("lock").insert(key_id, record);
        Ok(())
    }

    fn delete(&self, key_id: String) -> Result<bool, FfiKeyStoreError> {
        Ok(self.keys.lock().expect("lock").remove(&key_id).is_some())
    }
}

impl FfiSecretStore for MemoryStores {
    fn get(
        &self,
        namespace: FfiSecretNamespace,
        name: String,
    ) -> Result<Option<Vec<u8>>, FfiKeyStoreError> {
        Ok(self
            .secrets
            .lock()
            .expect("lock")
            .get(&format!("{namespace:?}:{name}"))
            .cloned())
    }

    fn put(
        &self,
        namespace: FfiSecretNamespace,
        name: String,
        value: Vec<u8>,
    ) -> Result<(), FfiKeyStoreError> {
        self.secrets
            .lock()
            .expect("lock")
            .insert(format!("{namespace:?}:{name}"), value);
        Ok(())
    }

    fn delete(
        &self,
        namespace: FfiSecretNamespace,
        name: String,
    ) -> Result<bool, FfiKeyStoreError> {
        Ok(self
            .secrets
            .lock()
            .expect("lock")
            .remove(&format!("{namespace:?}:{name}"))
            .is_some())
    }
}

#[test]
fn ffi_core_start_with_stores_lifecycle() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let dir = std::env::temp_dir().join(format!("pod-ffi-m2-{}-{nanos}", std::process::id()));
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: String::new(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let stores = Arc::new(MemoryStores::default());
    let key_store: Arc<dyn FfiKeyStore> = stores.clone();
    let secret_store: Arc<dyn FfiSecretStore> = stores.clone();

    let core = FfiCore::start_with_stores(config, key_store, secret_store).expect("start");
    assert!(core.is_running());
    // 空 URL → 占位且不 configure。
    assert_eq!(core.server_base_url(), "https://pod.invalid");
    assert_eq!(core.stored_identity().expect("stored identity"), None);

    let events = core.poll_events(256);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, FfiEvent::SessionStarted { .. })),
        "启动后应能拉到 SessionStarted：{events:?}"
    );

    // poll 上限为 0 → 空批。
    assert!(core.poll_events(0).is_empty());

    core.shutdown().expect("shutdown");
    assert!(!core.is_running());
    let events = core.poll_events(256);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, FfiEvent::Shutdown)),
        "shutdown 后应能拉到 Shutdown：{events:?}"
    );
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_core_start_with_stores_configures_nonempty_url_and_configure_server() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let dir = std::env::temp_dir().join(format!("pod-ffi-m2-cfg-{}-{nanos}", std::process::id()));
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let stores = Arc::new(MemoryStores::default());
    let key_store: Arc<dyn FfiKeyStore> = stores.clone();
    let secret_store: Arc<dyn FfiSecretStore> = stores.clone();

    let core = FfiCore::start_with_stores(config, key_store, secret_store).expect("start");
    // 非空 URL → startWithStores best-effort configure（本地语义，不联网）。
    assert_eq!(core.server_base_url(), "https://pod.invalid");

    // configureServer 本地语义：不探测 /info，仅校验 + 重建客户端 + 清会话。
    core.configure_server("http://127.0.0.1:9".to_owned())
        .expect("configure_server");
    assert!(
        core.server_base_url().starts_with("http://127.0.0.1:9"),
        "server_url={}",
        core.server_base_url()
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// M4 §2.2：download_attachment_to_path 锁外 I/O / 代次收口 / 阻塞不堵事件泵
// ---------------------------------------------------------------------------

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender as MpscSender};
use std::time::Instant;

/// 启动带已认证 token 的 FfiCore，并 drain 掉 SessionStarted（尚未 configure 传输）。
fn m4_download_core(dir: &std::path::Path) -> Arc<FfiCore> {
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let core = FfiCore::start(config).expect("start");
    {
        let guard = core.test_lock();
        guard.session().set(m4_token_record("https://pod.invalid"));
    }
    let _ = core.poll_events(64);
    core
}

fn body_response(body: &[u8]) -> HttpResponse {
    let mut response = HttpResponse::new(200, body.to_vec());
    response
        .headers
        .push(("content-length".to_owned(), body.len().to_string()));
    response
}

/// 测试用「阻塞型」传输：`execute` 先发「已进入」信号，然后阻塞等待主线程 release，再返回预置响应。
///
/// 下载线程在 `runtime.block_on(handle.download(...))` 里 poll 该 future → 卡在 `recv()`；
/// 主线程据此验证：此期间 `poll_events` / `is_running` / `test_lock()` 仍能拿到 `Core` 锁。
struct BlockingTransport {
    entered: MpscSender<()>,
    release: std::sync::Mutex<Receiver<()>>,
    response: std::sync::Mutex<Option<Result<HttpResponse, CoreError>>>,
}

impl HttpTransport for BlockingTransport {
    fn execute<'a>(
        &'a self,
        _request: crate::net::HttpRequest,
    ) -> crate::net::BoxFuture<'a, Result<HttpResponse, CoreError>> {
        Box::pin(async move {
            let _ = self.entered.send(());
            // 阻塞等待主线程放行（同步 std 阻塞；测试的 block_on 在下载线程上，不占 runtime worker）。
            let release = self.release.lock().expect("release lock");
            let _ = release.recv();
            drop(release);
            self.response
                .lock()
                .expect("response lock")
                .take()
                .unwrap_or_else(|| {
                    Err(CoreError::Internal {
                        incident_id: "blocking-transport-no-response".to_owned(),
                    })
                })
        })
    }
}

/// 一次在后台线程上「卡在传输层」的 `download_attachment_to_path` 调用。
struct BlockedDownload {
    join: std::thread::JoinHandle<Result<u64, FfiError>>,
    entered: Receiver<()>,
    release: MpscSender<()>,
    released: Arc<AtomicBool>,
    timed_out: Arc<AtomicBool>,
}

impl BlockedDownload {
    fn wait_entered(&self) {
        self.entered
            .recv_timeout(Duration::from_secs(5))
            .expect("下载应进入 transport.execute（阻塞中）");
    }

    fn release(&self) {
        if !self.released.swap(true, Ordering::SeqCst) {
            let _ = self.release.send(());
        }
    }

    fn finish(self) -> Result<u64, FfiError> {
        self.join.join().expect("下载线程 panic")
    }
}

/// 安装阻塞传输并在后台线程启动下载；另起 watchdog：3s 内主线程未主动放行则强制放行并置
/// `timed_out=true`（若下载路径仍持 Core 锁，主线程的探测调用会等到 watchdog 放行后返回 → 测试失败
/// 而不是挂死）。
fn spawn_blocked_download(
    core: &Arc<FfiCore>,
    dest: &std::path::Path,
    response: Result<HttpResponse, CoreError>,
) -> BlockedDownload {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let transport = Arc::new(BlockingTransport {
        entered: entered_tx,
        release: std::sync::Mutex::new(release_rx),
        response: std::sync::Mutex::new(Some(response)),
    });
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport as Arc<dyn HttpTransport>)
            .expect("install blocking transport");
    }
    let dest_path = dest.to_string_lossy().into_owned();
    let thread_core = Arc::clone(core);
    let join = std::thread::spawn(move || {
        thread_core.download_attachment_to_path(T_ATTACHMENT_ID.to_owned(), dest_path)
    });

    let released = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    {
        let watchdog_released = Arc::clone(&released);
        let watchdog_timed_out = Arc::clone(&timed_out);
        let watchdog_release = release_tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            if !watchdog_released.swap(true, Ordering::SeqCst) {
                watchdog_timed_out.store(true, Ordering::SeqCst);
                let _ = watchdog_release.send(());
            }
        });
    }
    BlockedDownload {
        join,
        entered: entered_rx,
        release: release_tx,
        released,
        timed_out,
    }
}

#[test]
fn download_attachment_to_path_does_not_hold_core_lock_during_blocked_network() {
    let dir = temp_test_dir("m4lockfree");
    let core = m4_download_core(&dir);
    let dest = dir.join("blocked.bin");
    let body = b"blocked-download-payload".to_vec();
    let blocked = spawn_blocked_download(&core, &dest, Ok(body_response(&body)));
    blocked.wait_entered();
    assert!(!dest.exists(), "网络挂起期间不得提前写目标文件");

    // 下载线程此刻阻塞在 transport.execute；若 FFI 仍持 Mutex<Core>，下面每个调用都会等到
    // watchdog（3s）强制放行后才返回 → timed_out=true → 测试失败（不会挂死）。
    let started = Instant::now();
    let events = core.poll_events(64); // 事件泵：内部要拿 Mutex<Core>
    let running = core.is_running(); // 普通短命令：内部要拿 Mutex<Core>
    {
        let guard = core.test_lock(); // 直接拿 Mutex<Core>
        assert!(guard.snapshot().is_ok());
    }
    let elapsed = started.elapsed();
    assert!(
        !blocked.timed_out.load(Ordering::SeqCst),
        "下载阻塞期间其它 FFI 调用被迫等待传输放行：Core 锁仍被下载占用"
    );
    assert!(
        !blocked.released.load(Ordering::SeqCst),
        "探测应发生在传输被放行之前（仍处于网络阻塞中）"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "下载挂起时 pollEvents/isRunning 等短查询应立即返回，实际 {elapsed:?}"
    );
    assert!(running);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, FfiEvent::Error { .. })),
        "挂起期间不应有错误事件：{events:?}"
    );
    assert!(!dest.exists(), "探测期间仍不得写目标文件");

    blocked.release();
    let written = blocked.finish().expect("下载成功");
    assert_eq!(written, body.len() as u64, "返回写入字节数");
    assert_eq!(std::fs::read(&dest).expect("读取目标文件"), body);
    assert!(podpart_files(&dir).is_empty(), "成功后不残留 .podpart");

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn download_attachment_to_path_stale_success_returns_cancelled_without_writing() {
    let dir = temp_test_dir("m4stalesuccess");
    let core = m4_download_core(&dir);
    let dest = dir.join("stale.bin");
    let body = b"stale-success-payload".to_vec();
    let blocked = spawn_blocked_download(&core, &dest, Ok(body_response(&body)));
    blocked.wait_entered();

    // 下载挂起期间：登出 + 重新登录（代次 1 → 2 → 3；新会话 token 有效）。
    {
        let guard = core.test_lock();
        guard.session().clear();
        guard.session().set(m4_token_record("https://pod.invalid"));
        assert!(guard.session().has_token());
    }

    blocked.release();
    let result = blocked.finish();
    assert!(
        matches!(result, Err(FfiError::Cancelled)),
        "旧代次的成功结果必须丢弃为 Cancelled，实际 {result:?}"
    );
    assert!(!dest.exists(), "旧代次结果不得写目标文件");
    assert!(podpart_files(&dir).is_empty(), "不得残留 .podpart/临时文件");
    assert!(
        core.test_lock().session().has_token(),
        "旧代次成功结果不得清新会话 token"
    );
    let events = core.poll_events(64);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            FfiEvent::Error { .. } | FfiEvent::AuthRequired { .. }
        )),
        "旧代次成功结果不得发错误/认证事件：{events:?}"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn download_attachment_to_path_stale_401_after_relogin_returns_cancelled_and_keeps_new_session() {
    let dir = temp_test_dir("m4stale401");
    let core = m4_download_core(&dir);
    let dest = dir.join("stale401.bin");
    let unauthorized = HttpResponse::new(
        401,
        serde_json::to_vec(&serde_json::json!({
            "ok": false,
            "code": "invalid_token",
            "message": "token 已失效"
        }))
        .expect("json"),
    );
    let blocked = spawn_blocked_download(&core, &dest, Ok(unauthorized));
    blocked.wait_entered();

    // 下载挂起期间：登出 + 重新登录（新会话 token 有效；旧下载的 401 属于旧代次）。
    {
        let guard = core.test_lock();
        guard.session().clear();
        guard.session().set(m4_token_record("https://pod.invalid"));
        assert!(guard.session().has_token());
    }

    blocked.release();
    let result = blocked.finish();
    assert!(
        matches!(result, Err(FfiError::Cancelled)),
        "旧代次的 401 必须丢弃为 Cancelled，实际 {result:?}"
    );
    assert!(
        core.test_lock().session().has_token(),
        "旧代次 401 不得清掉新会话 token"
    );
    let events = core.poll_events(64);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            FfiEvent::AuthRequired { .. } | FfiEvent::Error { .. }
        )),
        "旧代次 401 不得发 AuthRequired/Error：{events:?}"
    );
    assert!(!dest.exists(), "旧代次 401 不得写目标文件");

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn download_attachment_to_path_401_same_generation_clears_token_and_emits_auth_required() {
    let dir = temp_test_dir("m4dl401");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
    }
    transport.respond_error(401, "invalid_token", "token 已失效");
    let dest = dir.join("a401.bin");

    let result = core.download_attachment_to_path(
        T_ATTACHMENT_ID.to_owned(),
        dest.to_string_lossy().into_owned(),
    );
    match result {
        Err(FfiError::AuthRequired { reason }) => assert_eq!(reason, "token_rejected"),
        other => panic!("期望 FfiError::AuthRequired(token_rejected)，实际 {other:?}"),
    }
    assert!(
        !core.test_lock().session().has_token(),
        "同代次 401 清内存 token"
    );
    let events = core.poll_events(64);
    assert!(
        events.iter().any(|event| matches!(
            event,
            FfiEvent::AuthRequired { reason } if reason == "token_rejected"
        )),
        "同代次 401 发 AuthRequired 事件：{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, FfiEvent::Error { .. })),
        "401 只走 AuthRequired，不重复 Error 事件：{events:?}"
    );
    assert!(!dest.exists(), "401 不得写目标文件");
    assert!(podpart_files(&dir).is_empty(), "失败不得残留 .podpart");

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn download_attachment_to_path_non_401_error_emits_error_event_and_keeps_token() {
    let dir = temp_test_dir("m4dl500");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
    }
    transport.respond_error(500, "internal", "下载暂时失败");
    let dest = dir.join("a500.bin");

    let result = core.download_attachment_to_path(
        T_ATTACHMENT_ID.to_owned(),
        dest.to_string_lossy().into_owned(),
    );
    match result {
        Err(FfiError::Protocol {
            status,
            code,
            retryable,
            ..
        }) => {
            assert_eq!(status, 500);
            assert_eq!(code, "internal");
            assert!(retryable, "5xx 保留 retryable=true");
        }
        other => panic!("期望 FfiError::Protocol(500 internal)，实际 {other:?}"),
    }
    assert!(
        core.test_lock().session().has_token(),
        "非 401 失败不清 token"
    );
    let events = core.poll_events(64);
    assert!(
        events.iter().any(|event| matches!(
            event,
            FfiEvent::Error { scope, .. } if scope == "net.attachment"
        )),
        "同代次非 401 失败入队 Error(net.attachment)：{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, FfiEvent::AuthRequired { .. })),
        "非 401 不发 AuthRequired：{events:?}"
    );
    assert!(!dest.exists(), "失败不得写目标文件");
    assert!(podpart_files(&dir).is_empty(), "失败不得残留 .podpart");

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// M4：interface 5 导出（deleteAgent / purgeDevice）与 pollEvents 本地对账（D-BF10）
// ---------------------------------------------------------------------------

fn m4_token_record(origin: &str) -> TokenRecord {
    let key = DeviceKey::from_seed([7_u8; 32]);
    TokenRecord::new(
        origin,
        T_ACCOUNT,
        "d1",
        key.key_id().clone(),
        Role::App,
        T_TOKEN,
        1_766_580_000_000,
    )
    .expect("token record")
}

#[test]
fn ffi_delete_agent_and_purge_device_exports_build_requests_and_scope_errors() {
    let dir = temp_test_dir("m4exports");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let core = FfiCore::start(config).expect("start");
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
        guard.session().set(m4_token_record("https://pod.invalid"));
        let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
        upsert.last_seq = 1;
        guard
            .upsert_conversation(&upsert)
            .expect("upsert conversation");
    }
    let _ = core.poll_events(64); // 清掉 SessionStarted

    // deleteAgent("a1") → DELETE /agents/a1 + Bearer；成功无事件（宿主自行刷新联系人）。
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agentId": "a1",
        "deletedAt": 1_766_580_100_000_i64
    }));
    core.delete_agent("a1".to_owned()).expect("deleteAgent");
    let request = transport.last_request().expect("delete request");
    assert_eq!(request.method, crate::net::HttpMethod::Delete);
    assert_eq!(request.url, "https://pod.invalid/agents/a1");
    assert!(request.has_bearer_auth());
    assert!(
        request.body.as_deref().is_none_or(|body| body.is_empty()),
        "DELETE /agents/{{id}} 无请求体"
    );
    assert!(core.poll_events(64).is_empty(), "deleteAgent 成功不发事件");

    // purgeDevice("d2") → POST /auth/devices/d2/purge + 空对象体 + Bearer。
    transport.respond_ok(serde_json::json!({"ok": true, "deviceId": "d2"}));
    core.purge_device("d2".to_owned()).expect("purgeDevice");
    let request = transport.last_request().expect("purge request");
    assert_eq!(request.method, crate::net::HttpMethod::Post);
    assert_eq!(request.url, "https://pod.invalid/auth/devices/d2/purge");
    assert!(request.has_bearer_auth());
    let body: serde_json::Value =
        serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
    assert_eq!(body, serde_json::json!({}), "空对象体");
    assert!(core.poll_events(64).is_empty(), "purgeDevice 成功不发事件");

    // 错误映射：FfiError::Protocol 保留 code/status；Event::Error 带各自 scope。
    transport.respond_error(409, "device_not_revoked", "只能删除已吊销的设备");
    match core.purge_device("d2".to_owned()).expect_err("409") {
        FfiError::Protocol { code, status, .. } => {
            assert_eq!(code, "device_not_revoked");
            assert_eq!(status, 409);
        }
        other => panic!("期望 FfiError::Protocol(409)，实际 {other:?}"),
    }
    transport.respond_error(403, "forbidden_owner", "只有 owner 能删除该 agent");
    match core.delete_agent("a1".to_owned()).expect_err("403") {
        FfiError::Protocol { code, status, .. } => {
            assert_eq!(code, "forbidden_owner");
            assert_eq!(status, 403);
        }
        other => panic!("期望 FfiError::Protocol(403)，实际 {other:?}"),
    }
    let events = core.poll_events(64);
    assert!(
        events.iter().any(|event| matches!(
            event,
            FfiEvent::Error { scope, .. } if scope == "net.devices.purge"
        )),
        "purge 非 401 失败 → FfiEvent::Error(net.devices.purge)：{events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            FfiEvent::Error { scope, .. } if scope == "net.agents.delete"
        )),
        "delete 非 401 失败 → FfiEvent::Error(net.agents.delete)：{events:?}"
    );

    // 空参数：FFI 边界同样先本地校验（Protocol 400 invalid_request；不新增网络请求）。
    let before = transport.request_count();
    match core.purge_device("  ".to_owned()).expect_err("空 deviceId") {
        FfiError::Protocol { status, code, .. } => {
            assert_eq!((status, code.as_str()), (400, "invalid_request"));
        }
        other => panic!("期望 Protocol 400 invalid_request，实际 {other:?}"),
    }
    match core.delete_agent("  ".to_owned()).expect_err("空 agentId") {
        FfiError::Protocol { status, code, .. } => {
            assert_eq!((status, code.as_str()), (400, "invalid_request"));
        }
        other => panic!("期望 Protocol 400 invalid_request，实际 {other:?}"),
    }
    assert_eq!(transport.request_count(), before, "空参数不得联网");

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_poll_events_reconciles_local_gaps_and_returns_backfill_needed() {
    let dir = temp_test_dir("m4reconcile");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "http://127.0.0.1:1".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let core = FfiCore::start(config).expect("start");
    let transport = Arc::new(MemoryTransport::new());
    // 测试自持的 current-thread runtime：只给 start_sync 挂监督任务，不驱动它（不发真实网络）。
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
        guard.session().set(m4_token_record("http://127.0.0.1:1"));
        let deps = SyncDeps::new(
            SseClientConfig::new("http://127.0.0.1:1", Role::App, T_ACCOUNT, "d1"),
            Arc::new(MemorySink::new()),
            Arc::new(AppendAll),
            Arc::new(StaticToken::new(Some(T_TOKEN.to_owned()))),
        );
        guard
            .start_sync(runtime.handle(), deps)
            .expect("start_sync（测试夹具，不驱动 runtime）");
        let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
        upsert.last_seq = 5;
        guard
            .upsert_conversation(&upsert)
            .expect("upsert conversation");
    }
    // 尚未在线：pollEvents 里的 if_due 不执行（离线不制造重试噪声）；只 drain 掉启动事件。
    let events = core.poll_events(64);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, FfiEvent::BackfillNeeded { .. })),
        "未在线（last_phase Offline）时 pollEvents 不合成 BackfillNeeded：{events:?}"
    );

    // 模拟 SSE 监督器事件（ConnectionChanged(Online)）经 sync_sink 入队 → 下一次 pollEvents：
    // 先 apply_pending_sync_events（→ Online），再 reconcile_backfill_gaps_if_due（→ 合成缺口）。
    {
        let guard = core.test_lock();
        guard.sync_sink().emit(SyncEvent::ConnectionChanged {
            phase: ConnectionPhase::Online,
            reconnect_attempt: 0,
        });
    }
    let events = core.poll_events(64);
    assert_eq!(
        events,
        vec![
            FfiEvent::ConnectionChanged {
                phase: FfiSyncPhase::Online,
                reconnect_attempt: 0,
            },
            FfiEvent::BackfillNeeded {
                conversation_id: "c1".to_owned(),
                after_seq: 0,
                until_seq: 5,
                reason: "gap_reconcile".to_owned(),
            },
        ],
        "FFI pollEvents 在 apply 之后本地对账并把 BackfillNeeded(gap_reconcile) 同批返回"
    );

    // 宿主 Backfill worker 执行：FFI backfillConversation → 补回 seq1..=5（replay:true）。
    let messages: Vec<serde_json::Value> = (1..=5)
        .map(|seq| {
            serde_json::json!({
                "messageId": format!("m{seq}"),
                "conversationId": "c1",
                "seq": seq,
                "sender": {"kind": "agent", "id": "a1"},
                "text": format!("第{seq}条"),
                "at": 1_766_580_000_000_i64 + seq,
                "attachments": [],
                "mentions": []
            })
        })
        .collect();
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "conversationId": "c1",
        "messages": messages,
        "hasMore": false,
        "lastSeq": 5
    }));
    let outcome = core
        .backfill_conversation("c1".to_owned(), 0, 5, 100)
        .expect("Backfill worker（FFI）");
    assert_eq!(
        outcome,
        FfiBackfillResult {
            fetched: 5,
            applied: 5,
            last_seq: 5,
            complete: true,
        }
    );
    let events = core.poll_events(64);
    let appended: Vec<i64> = events
        .iter()
        .filter_map(|event| match event {
            FfiEvent::MessageAppended { message, replay } => {
                assert!(*replay, "补回消息事件必须 replay:true");
                Some(message.seq)
            }
            _ => None,
        })
        .collect();
    assert_eq!(appended, vec![1, 2, 3, 4, 5], "补回消息事件序列");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, FfiEvent::BackfillNeeded { .. })),
        "recv_seq 前移后 if_due 不再报缺口：{events:?}"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    drop(runtime);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_core_drop_without_shutdown_stops_cleanly() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let dir = std::env::temp_dir().join(format!("pod-ffi-m2-drop-{}-{nanos}", std::process::id()));
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: String::new(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let stores = Arc::new(MemoryStores::default());
    let key_store: Arc<dyn FfiKeyStore> = stores.clone();
    let secret_store: Arc<dyn FfiSecretStore> = stores.clone();

    // 不调用 shutdown：Drop 应尽力 stop 内核并安全关闭 runtime（不 panic/不挂起）。
    let core = FfiCore::start_with_stores(config, key_store, secret_store).expect("start");
    assert!(core.is_running());
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn backfill_method_zero_range_validation_and_unconfigured_network() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let dir = std::env::temp_dir().join(format!("pod-ffi-bf-{}-{nanos}", std::process::id()));
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: String::new(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let stores = Arc::new(MemoryStores::default());
    let key_store: Arc<dyn FfiKeyStore> = stores.clone();
    let secret_store: Arc<dyn FfiSecretStore> = stores.clone();
    let core = FfiCore::start_with_stores(config, key_store, secret_store).expect("start");

    // 1) until_seq <= after_seq → 立即 Ok（校验先于网络/登录；空范围不联网）。
    let zero = core
        .backfill_conversation("c1".to_owned(), 5, 5, 100)
        .expect("until == after 应立即 complete");
    assert_eq!(
        zero,
        FfiBackfillResult {
            fetched: 0,
            applied: 0,
            last_seq: 5,
            complete: true,
        }
    );
    let reversed = core
        .backfill_conversation("c1".to_owned(), 9, 3, 100)
        .expect("until < after 应立即 complete");
    assert_eq!(
        reversed,
        FfiBackfillResult {
            fetched: 0,
            applied: 0,
            last_seq: 9,
            complete: true,
        }
    );

    // 2) limit 非法（0）→ Protocol 400 invalid_limit（非重试）。
    let err = core
        .backfill_conversation("c1".to_owned(), 0, 10, 0)
        .expect_err("limit=0 应失败");
    assert!(
        matches!(&err, FfiError::Protocol { status: 400, code, retryable: false, .. } if code == "invalid_limit"),
        "期望 Protocol 400 invalid_limit，得到 {err:?}"
    );

    // 3) after_seq 为负 → Protocol 400 invalid_seq（非重试；校验先于网络/登录）。
    let err = core
        .backfill_conversation("c1".to_owned(), -1, 10, 100)
        .expect_err("after_seq<0 应失败");
    assert!(
        matches!(
            &err,
            FfiError::Protocol {
                status: 400,
                code,
                retryable: false,
                ..
            } if code == "invalid_seq"
        ),
        "期望 Protocol 400 invalid_seq，得到 {err:?}"
    );

    // 4) 参数合法但网络未配置（startWithStores 空 URL 不 configure）→ NotReady/AuthRequired。
    let err = core
        .backfill_conversation("c1".to_owned(), 0, 10, 100)
        .expect_err("未配置网络应失败");
    assert!(
        matches!(
            &err,
            FfiError::NotReady { .. } | FfiError::AuthRequired { .. }
        ),
        "期望 NotReady 或 AuthRequired，得到 {err:?}"
    );

    // 5) 已 configure 但未登录 → AuthRequired{login_required}（与发送路径同序；本地语义不联网）。
    core.configure_server("http://127.0.0.1:9".to_owned())
        .expect("configure_server");
    let err = core
        .backfill_conversation("c1".to_owned(), 0, 10, 100)
        .expect_err("未登录应 AuthRequired");
    assert!(
        matches!(&err, FfiError::AuthRequired { reason } if reason == "login_required"),
        "期望 AuthRequired(login_required)，得到 {err:?}"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// M2 收尾：EX-5 platform 导出 / ATT-1 附件路径下载
// ---------------------------------------------------------------------------

const T_ACCOUNT: &str = "acc0000000001";
const T_PASSWORD: &str = "correct-horse-9";
const T_TOKEN: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
const T_REQUEST_TOKEN: &str = "abcdefghijklmnopqrstuv";
const T_ATTACHMENT_ID: &str = "0123456789abcdef0123456789abcdef";

fn test_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos())
}

fn temp_test_dir(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "pod-ffi-{tag}-{}-{}",
        std::process::id(),
        test_nanos()
    ))
}

fn podpart_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(".podpart"))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn assert_storage_error(error: FfiError) {
    match error {
        FfiError::Local {
            kind: FfiLocalErrorKind::Storage,
            ..
        } => {}
        other => panic!("期望 Local(Storage)，实际 {other:?}"),
    }
}

fn ffi_register_json() -> serde_json::Value {
    serde_json::json!({
        "accountId": T_ACCOUNT,
        "deviceId": "d1",
        "role": "app",
        "token": T_TOKEN,
        "account": {"accountId": T_ACCOUNT, "nickname": "FFI 用户"},
        "serverTime": 1_766_580_000_000_i64
    })
}

fn ffi_begin_create_json() -> serde_json::Value {
    serde_json::json!({
        "requestId": "dr1",
        "requestToken": T_REQUEST_TOKEN,
        "deviceId": "d2",
        "fingerprint": "a1b2c3d4e5f67890",
        "roles": ["app"],
        "expiresAt": crate::db::now_ms() + 600_000,
        "serverTime": 1_766_580_000_000_i64
    })
}

#[test]
fn ffi_set_device_platform_export_updates_begin_body() {
    let dir = temp_test_dir("plat");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let core = FfiCore::start(config).expect("start");
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
    }

    // setDevicePlatform(" Android ") → 归一 android；None/空合法；再设回 android。
    core.set_device_platform(Some(" Android ".to_owned()))
        .expect("set platform");
    core.set_device_platform(None).expect("clear platform");
    core.set_device_platform(Some("android".to_owned()))
        .expect("set platform again");

    transport.respond_ok(ffi_begin_create_json());
    let info = core
        .begin_device_enrollment(T_ACCOUNT.to_owned(), T_PASSWORD.to_owned())
        .expect("begin");
    assert_eq!(info.request_id, "dr1");
    let request = transport.last_request().expect("begin request");
    let body: serde_json::Value =
        serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
    assert_eq!(
        body["device"]["platform"], "android",
        "FFI set_device_platform 必须影响 begin body：{body}"
    );
    assert!(
        body["device"].get("name").is_none(),
        "beginDeviceEnrollment 不再上送设备名（服务端按 platform 分配默认名）：{body}"
    );
    assert!(request.url.starts_with("https://pod.invalid/"));

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn write_attachment_atomically_writes_overwrites_and_cleans_up() {
    let dir = temp_test_dir("attwrite");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let dest = dir.join("attachment.bin");
    let dest_text = dest.to_string_lossy().into_owned();

    assert_eq!(
        write_attachment_atomically(&dest_text, b"hello").expect("write"),
        5
    );
    assert_eq!(std::fs::read(&dest).expect("read"), b"hello");
    assert!(
        podpart_files(&dir).is_empty(),
        "成功后不得残留 .podpart：{:?}",
        podpart_files(&dir)
    );

    let second = b"new content, longer than before";
    assert_eq!(
        write_attachment_atomically(&dest_text, second).expect("overwrite"),
        second.len() as u64
    );
    assert_eq!(std::fs::read(&dest).expect("read"), second);
    assert!(
        podpart_files(&dir).is_empty(),
        "覆盖后不得残留 .podpart：{:?}",
        podpart_files(&dir)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn write_attachment_atomically_rejects_bad_dest_without_partial_files() {
    let dir = temp_test_dir("attbad");
    std::fs::create_dir_all(&dir).expect("mkdir");

    // 空 dest。
    assert_storage_error(write_attachment_atomically("", b"x").expect_err("empty dest"));
    // 父目录不存在。
    let missing = dir.join("no-such").join("out.bin");
    assert_storage_error(
        write_attachment_atomically(missing.to_str().expect("path"), b"x")
            .expect_err("missing parent"),
    );
    assert!(!missing.exists(), "父目录不存在时不得创建目录/文件");
    // 父路径是文件（不是目录）。
    let plain = dir.join("plain.txt");
    std::fs::write(&plain, b"x").expect("write plain");
    let under_file = plain.join("out.bin");
    assert_storage_error(
        write_attachment_atomically(under_file.to_str().expect("path"), b"x")
            .expect_err("parent is file"),
    );
    // 目标是已存在目录。
    let target_dir = dir.join("target.dir");
    std::fs::create_dir_all(&target_dir).expect("mkdir target");
    assert_storage_error(
        write_attachment_atomically(target_dir.to_str().expect("path"), b"x")
            .expect_err("dest is directory"),
    );
    assert!(target_dir.is_dir(), "目标目录不得被破坏");
    assert!(
        podpart_files(&dir).is_empty(),
        "失败不得残留 .podpart：{:?}",
        podpart_files(&dir)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn download_attachment_to_path_invalid_id_and_network_preconditions() {
    let dir = temp_test_dir("attpre");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: String::new(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let stores = Arc::new(MemoryStores::default());
    let key_store: Arc<dyn FfiKeyStore> = stores.clone();
    let secret_store: Arc<dyn FfiSecretStore> = stores.clone();
    let core = FfiCore::start_with_stores(config, key_store, secret_store).expect("start");
    let dest = dir.join("out.bin");
    let dest_text = dest.to_string_lossy().into_owned();

    // 1) 非法 file_id → Protocol 400 invalid_request（校验先于 dest/网络）；不得落盘/残留临时文件。
    let error = core
        .download_attachment_to_path("not-a-file-id".to_owned(), dest_text.clone())
        .expect_err("invalid file id");
    match &error {
        FfiError::Protocol {
            status,
            code,
            retryable,
            ..
        } => {
            assert_eq!((*status, code.as_str()), (400, "invalid_request"));
            assert!(!retryable);
        }
        other => panic!("期望 Protocol 400 invalid_request，实际 {other:?}"),
    }
    assert!(!dest.exists(), "非法 file_id 不得落盘");
    assert!(podpart_files(&dir).is_empty(), "不得残留 .podpart");

    // file_id 校验先于 dest：非法 file_id + 空 dest 仍报 Protocol 400。
    let error = core
        .download_attachment_to_path("not-a-file-id".to_owned(), String::new())
        .expect_err("invalid file id with empty dest");
    assert!(
        matches!(&error, FfiError::Protocol { status: 400, code, .. } if code == "invalid_request"),
        "file_id 校验应先于 dest：{error:?}"
    );

    // 2) 合法 file_id + 未配置网络 → NotReady；不落盘。
    let error = core
        .download_attachment_to_path(T_ATTACHMENT_ID.to_owned(), dest_text.clone())
        .expect_err("unconfigured network");
    assert!(
        matches!(&error, FfiError::NotReady { .. }),
        "未配置网络应 NotReady：{error:?}"
    );
    assert!(!dest.exists());
    assert!(podpart_files(&dir).is_empty());

    // 3) 已 configure 未登录 → AuthRequired{login_required}（本地缺 token，不实际联网）；不落盘。
    core.configure_server("http://127.0.0.1:9".to_owned())
        .expect("configure_server");
    let error = core
        .download_attachment_to_path(T_ATTACHMENT_ID.to_owned(), dest_text.clone())
        .expect_err("not logged in");
    assert!(
        matches!(&error, FfiError::AuthRequired { reason } if reason == "login_required"),
        "已 configure 未登录应 AuthRequired(login_required)：{error:?}"
    );
    assert!(!dest.exists(), "失败不得产生目标文件/半成品");
    assert!(podpart_files(&dir).is_empty(), "失败不得残留 .podpart");

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn download_attachment_to_path_end_to_end_with_mock_transport() {
    let dir = temp_test_dir("attmock");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let core = FfiCore::start(config).expect("start");
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
        transport.respond_ok(ffi_register_json());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        rt.block_on(guard.register(T_PASSWORD, Some("FFI 用户"), None))
            .expect("register");
    }

    // 1) 成功：GET /attachments/{id} → 同目录临时文件 → rename → 返回字节数；内容一致。
    let body = b"attachment-bytes\x00\x01\xff-payload".to_vec();
    let mut response = HttpResponse::new(200, body.clone());
    response
        .headers
        .push(("content-length".to_owned(), body.len().to_string()));
    transport.respond_raw(response);
    let parent = dir.join("cache").join("attachments");
    std::fs::create_dir_all(&parent).expect("mkdir cache");
    let dest = parent.join(T_ATTACHMENT_ID);
    let written = core
        .download_attachment_to_path(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
        )
        .expect("download to path");
    assert_eq!(
        written,
        body.len() as u64,
        "返回写入字节数（host 用于核对 attachment.size）"
    );
    assert_eq!(std::fs::read(&dest).expect("read dest"), body);
    assert!(podpart_files(&parent).is_empty(), "成功后不得残留 .podpart");
    let request = transport.last_request().expect("download request");
    assert_eq!(request.method, crate::net::HttpMethod::Get);
    assert_eq!(
        request.url,
        format!("https://pod.invalid/attachments/{T_ATTACHMENT_ID}")
    );
    assert!(request.has_bearer_auth(), "下载需带当前登录 token");

    // 2) Content-Length 与实际不一致 → Transport{http, retryable:true}；不落盘、不留半成品；
    //    同时入队既有 Event::Error("net.attachment")（host 避免双提示）。
    let mut bad = HttpResponse::new(200, b"abc".to_vec());
    bad.headers
        .push(("content-length".to_owned(), "9".to_owned()));
    transport.respond_raw(bad);
    let dest2 = parent.join("second.bin");
    let error = core
        .download_attachment_to_path(
            T_ATTACHMENT_ID.to_owned(),
            dest2.to_string_lossy().into_owned(),
        )
        .expect_err("content-length mismatch");
    match &error {
        FfiError::Transport {
            kind,
            retryable: true,
            ..
        } => assert_eq!(kind, "http"),
        other => panic!("期望 Transport(http, retryable)，实际 {other:?}"),
    }
    assert!(!dest2.exists(), "大小不符不得产生目标文件/半成品");
    assert!(podpart_files(&parent).is_empty(), "失败不得残留 .podpart");
    let events = core.poll_events(64);
    assert!(
        events.iter().any(|event| matches!(
            event,
            FfiEvent::Error { scope, .. } if scope == "net.attachment"
        )),
        "大小错误应同时入队 Error(net.attachment)：{events:?}"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 会话隐藏 / 清空（interface 8）
// ---------------------------------------------------------------------------

/// 启动仅本地的 FfiCore 测试实例（未 configure 网络），返回实例与临时目录。
fn local_ffi_core(tag: &str) -> (Arc<FfiCore>, std::path::PathBuf) {
    let dir = temp_test_dir(tag);
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let core = FfiCore::start(config).expect("start");
    (core, dir)
}

fn seed_ffi_conversation(core: &mut Core, conversation_id: &str) {
    let mut upsert = ConversationUpsert::new(conversation_id, ConversationType::DmUser);
    upsert.title = format!("会话 {conversation_id}");
    core.upsert_conversation(&upsert)
        .expect("seed FFI conversation");
}

/// 由另一账号落一条新尾消息（更新预览、未读与 last_seq）。
fn seed_ffi_incoming_message(core: &mut Core, conversation_id: &str, seq: i64, text: &str) {
    let message = Message {
        message_id: format!("{conversation_id}-m{seq}"),
        conversation_id: conversation_id.to_owned(),
        seq,
        sender: Sender {
            kind: SenderKind::Account,
            id: Some("acc0000000002".to_owned()),
            name: None,
        },
        text: text.to_owned(),
        at: seq * 1_000,
        attachments: Vec::new(),
        mentions: Vec::new(),
        reply_to: None,
    };
    core.apply_sync_event(SyncEvent::MessageAppended {
        conversation_id: conversation_id.to_owned(),
        message,
        replay: false,
    })
    .expect("seed FFI incoming message");
}

fn ffi_conversation_ids(summaries: &[FfiConversationSummary]) -> Vec<&str> {
    summaries
        .iter()
        .map(|summary| summary.conversation_id.as_str())
        .collect()
}

#[test]
fn ffi_hide_unhide_filters_conversations_and_including_hidden_returns_all() {
    let (core, dir) = local_ffi_core("hideunhide");
    {
        let mut guard = core.test_lock();
        seed_ffi_conversation(&mut guard, "c1");
        seed_ffi_conversation(&mut guard, "c2");
    }
    let _ = core.poll_events(64);

    let visible_before = core.conversations(10).expect("conversations");
    assert_eq!(ffi_conversation_ids(&visible_before), vec!["c1", "c2"]);
    let all_before = core
        .conversations_including_hidden(10)
        .expect("conversations including hidden");
    assert_eq!(all_before, visible_before, "无隐藏会话时两个列表一致");

    core.hide_conversation("c1".to_owned(), 5_000)
        .expect("hide conversation");
    let events = core.poll_events(64);
    assert!(
        events.iter().any(|event| matches!(
            event,
            FfiEvent::ConversationsChanged { count } if *count == 1
        )),
        "hideConversation 经既有 ConversationsChanged 通知刷新：{events:?}"
    );
    let visible = core.conversations(10).expect("conversations");
    assert_eq!(
        ffi_conversation_ids(&visible),
        vec!["c2"],
        "隐藏后默认快照不再包含 c1"
    );
    let all = core
        .conversations_including_hidden(10)
        .expect("conversations including hidden");
    assert_eq!(all.len(), 2, "隐藏会话仍可从含隐藏列表查到");
    let hidden = all
        .iter()
        .find(|summary| summary.conversation_id == "c1")
        .expect("隐藏会话 c1");
    let before_c1 = visible_before
        .iter()
        .find(|summary| summary.conversation_id == "c1")
        .expect("隐藏前 c1");
    assert_eq!(hidden, before_c1, "隐藏仅影响可见列表，摘要内容不变");

    match core.conversations_including_hidden(0).expect_err("limit=0") {
        FfiError::Protocol { status, code, .. } => {
            assert_eq!((status, code.as_str()), (400, "invalid_request"))
        }
        other => panic!("期望 Protocol 400 invalid_request，实际 {other:?}"),
    }

    core.unhide_conversation("c1".to_owned())
        .expect("unhide conversation");
    let visible = core.conversations(10).expect("conversations");
    assert_eq!(
        ffi_conversation_ids(&visible),
        vec!["c1", "c2"],
        "unhideConversation 后恢复默认快照"
    );
    assert_eq!(
        core.conversations_including_hidden(10)
            .expect("conversations including hidden"),
        visible
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_conversations_follow_core_pinned_order_and_hidden_partition() {
    let (core, dir) = local_ffi_core("pinnedorder");
    {
        let mut guard = core.test_lock();
        seed_ffi_conversation(&mut guard, "c1");
        seed_ffi_conversation(&mut guard, "c2");
        seed_ffi_conversation(&mut guard, "c3");
        seed_ffi_conversation(&mut guard, "c4");
        // All last_message_at are 0: pinned_at DESC first (c3, c1), then id ASC (c2, c4).
        guard
            .test_set_conversation_pinned("c1", Some(100))
            .expect("pin c1");
        guard
            .test_set_conversation_pinned("c3", Some(300))
            .expect("pin c3");
    }
    let _ = core.poll_events(64);

    let visible = core.conversations(10).expect("conversations");
    assert_eq!(
        ffi_conversation_ids(&visible),
        vec!["c3", "c1", "c2", "c4"],
        "FFI conversations must use core pinned canonical order"
    );
    assert_eq!(visible[0].pinned_at, Some(300));
    assert_eq!(visible[1].pinned_at, Some(100));
    assert_eq!(visible[2].pinned_at, None);

    core.hide_conversation("c1".to_owned(), 5_000)
        .expect("hide pinned c1");
    let visible = core.conversations(10).expect("conversations after hide");
    assert_eq!(
        ffi_conversation_ids(&visible),
        vec!["c3", "c2", "c4"],
        "hidden pinned rows must not leak into the visible FFI list"
    );
    let all = core
        .conversations_including_hidden(10)
        .expect("conversations including hidden");
    assert_eq!(
        ffi_conversation_ids(&all),
        vec!["c3", "c2", "c4", "c1"],
        "hidden partition follows the visible block regardless of pinned_at"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_clear_conversation_messages_returns_count_and_clears_preview_unread() {
    let (core, dir) = local_ffi_core("clearone");
    {
        let mut guard = core.test_lock();
        seed_ffi_conversation(&mut guard, "c1");
        seed_ffi_conversation(&mut guard, "c2");
        seed_ffi_incoming_message(&mut guard, "c1", 1, "第一条");
        seed_ffi_incoming_message(&mut guard, "c1", 2, "第二条");
        seed_ffi_incoming_message(&mut guard, "c2", 1, "另一会话");
    }
    let _ = core.poll_events(64);

    let before = core.conversations(10).expect("conversations");
    let c1_before = before
        .iter()
        .find(|summary| summary.conversation_id == "c1")
        .expect("会话 c1");
    assert_eq!(c1_before.last_seq, 2);
    assert_eq!(c1_before.unread_count, 2);
    assert_eq!(c1_before.last_preview.as_deref(), Some("第二条"));
    assert_eq!(
        core.messages_latest("c1".to_owned(), 10)
            .expect("messages latest")
            .messages
            .len(),
        2
    );

    let deleted = core
        .clear_conversation_messages("c1".to_owned())
        .expect("clear conversation messages");
    assert_eq!(deleted, 2, "FFI 边界返回删除的消息数（usize → u32）");
    assert!(
        core.poll_events(64).iter().any(|event| matches!(
            event,
            FfiEvent::ConversationsChanged { count } if *count == 2
        )),
        "清空消息发出既有 ConversationsChanged 事件"
    );

    let after = core.conversations(10).expect("conversations");
    let c1_after = after
        .iter()
        .find(|summary| summary.conversation_id == "c1")
        .expect("清空消息后会话仍在");
    assert_eq!(c1_after.last_seq, 2, "清空保留会话与水位");
    assert_eq!(c1_after.last_preview, None, "清空预览");
    assert_eq!(c1_after.unread_count, 0, "清空未读");
    let page = core
        .messages_latest("c1".to_owned(), 10)
        .expect("messages latest");
    assert!(page.messages.is_empty(), "本机会话消息已删除");
    assert_eq!(page.last_seq, 2);
    assert_eq!(page.local_floor_seq, 2, "floor 推进到高水位");

    let c2_after = after
        .iter()
        .find(|summary| summary.conversation_id == "c2")
        .expect("会话 c2");
    assert_eq!(c2_after.unread_count, 1, "其它会话未读不受影响");
    assert_eq!(c2_after.last_preview.as_deref(), Some("另一会话"));
    assert_eq!(
        core.messages_latest("c2".to_owned(), 10)
            .expect("messages latest")
            .messages
            .len(),
        1,
        "其它会话消息不受影响"
    );

    assert_eq!(
        core.clear_conversation_messages("c1".to_owned())
            .expect("clear empty conversation"),
        0,
        "无可删消息时返回 0"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_clear_all_conversation_messages_returns_count_and_clears_all_previews_unread() {
    let (core, dir) = local_ffi_core("clearall");
    {
        let mut guard = core.test_lock();
        seed_ffi_conversation(&mut guard, "c1");
        seed_ffi_conversation(&mut guard, "c2");
        seed_ffi_incoming_message(&mut guard, "c1", 1, "第一条");
        seed_ffi_incoming_message(&mut guard, "c1", 2, "第二条");
        seed_ffi_incoming_message(&mut guard, "c2", 1, "另一会话");
        guard.hide_conversation("c2", 5_000).expect("hide c2");
    }
    let _ = core.poll_events(64);

    let before = core
        .conversations_including_hidden(10)
        .expect("conversations including hidden");
    assert_eq!(before.len(), 2);
    let c1_before = before
        .iter()
        .find(|summary| summary.conversation_id == "c1")
        .expect("会话 c1");
    assert_eq!(c1_before.unread_count, 2);
    assert_eq!(c1_before.last_preview.as_deref(), Some("第二条"));
    let c2_before = before
        .iter()
        .find(|summary| summary.conversation_id == "c2")
        .expect("会话 c2");
    assert_eq!(c2_before.unread_count, 1);
    assert_eq!(c2_before.last_preview.as_deref(), Some("另一会话"));

    let deleted = core
        .clear_all_conversation_messages()
        .expect("clear all conversation messages");
    assert_eq!(deleted, 3, "返回全部会话删除的消息数");
    assert!(
        core.poll_events(64).iter().any(|event| matches!(
            event,
            FfiEvent::ConversationsChanged { count } if *count == 1
        )),
        "清空全部后 ConversationsChanged 只计可见会话"
    );

    let visible = core.conversations(10).expect("conversations");
    assert_eq!(
        ffi_conversation_ids(&visible),
        vec!["c1"],
        "清空不改隐藏状态"
    );
    let after = core
        .conversations_including_hidden(10)
        .expect("conversations including hidden");
    assert_eq!(after.len(), 2, "会话本身保留");
    for summary in &after {
        let expected_last_seq = match summary.conversation_id.as_str() {
            "c1" => 2,
            "c2" => 1,
            other => panic!("未预期的会话 {other}"),
        };
        assert_eq!(
            summary.last_seq, expected_last_seq,
            "清空保留水位：{}",
            summary.conversation_id
        );
        assert_eq!(summary.unread_count, 0, "清空全部未读");
        assert_eq!(summary.last_preview, None, "清空全部预览");
        let page = core
            .messages_latest(summary.conversation_id.clone(), 10)
            .expect("messages latest");
        assert!(
            page.messages.is_empty(),
            "清空全部消息：{}",
            summary.conversation_id
        );
        assert_eq!(page.last_seq, expected_last_seq);
    }

    assert_eq!(
        core.clear_all_conversation_messages()
            .expect("clear all empty"),
        0,
        "无可删消息时返回 0"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// interface 9：附件下载流式进度 / 取消（FfiAttachmentDownload）
// ---------------------------------------------------------------------------

/// 测试用流式传输：`progress(0, total)` → 每个 chunk 前等待一个 `gate` permit 再回调进度。
struct StreamingAttachmentTransport {
    calls: Arc<AtomicUsize>,
    chunks: Vec<Vec<u8>>,
    total: Option<u64>,
    gate: Arc<tokio::sync::Semaphore>,
    progress_tx: MpscSender<u64>,
}

fn streaming_attachment_transport(
    chunks: Vec<Vec<u8>>,
    total: Option<u64>,
) -> (
    Arc<StreamingAttachmentTransport>,
    Receiver<u64>,
    Arc<tokio::sync::Semaphore>,
) {
    let (progress_tx, progress_rx) = mpsc::channel();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    (
        Arc::new(StreamingAttachmentTransport {
            calls: Arc::new(AtomicUsize::new(0)),
            chunks,
            total,
            gate: Arc::clone(&gate),
            progress_tx,
        }),
        progress_rx,
        gate,
    )
}

impl HttpTransport for StreamingAttachmentTransport {
    fn execute<'a>(
        &'a self,
        _request: crate::net::HttpRequest,
    ) -> crate::net::BoxFuture<'a, Result<HttpResponse, CoreError>> {
        Box::pin(async {
            Err(CoreError::Internal {
                incident_id: "streaming-transport-execute-unused".to_owned(),
            })
        })
    }

    fn execute_with_download_progress<'a>(
        &'a self,
        _request: crate::net::HttpRequest,
        progress: &'a (dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> crate::net::BoxFuture<'a, Result<HttpResponse, CoreError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            progress(0, self.total);
            let _ = self.progress_tx.send(0);
            let mut received = 0_u64;
            let mut body = Vec::new();
            for chunk in &self.chunks {
                let permit = self.gate.acquire().await.expect("streaming gate");
                permit.forget(); // 消费许可（drop 会把 permit 还回信号量，导致下一 chunk 直接放行）
                received += chunk.len() as u64;
                body.extend_from_slice(chunk);
                progress(received, self.total);
                let _ = self.progress_tx.send(received);
            }
            let mut response = HttpResponse::new(200, body);
            if let Some(total) = self.total {
                response
                    .headers
                    .push(("content-length".to_owned(), total.to_string()));
            }
            Ok(response)
        })
    }
}

fn install_attachment_transport(core: &Arc<FfiCore>, transport: Arc<StreamingAttachmentTransport>) {
    let mut guard = core.test_lock();
    guard
        .install_transport(transport as Arc<dyn HttpTransport>)
        .expect("install streaming transport");
}

fn wait_download_result_with_timeout(
    download: &Arc<FfiAttachmentDownload>,
) -> Result<u64, FfiError> {
    let (tx, rx) = mpsc::channel();
    let download = Arc::clone(download);
    std::thread::spawn(move || {
        let _ = tx.send(download.wait_result());
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("waitResult 5s 超时")
}

fn recv_attachment_progress(rx: &Receiver<u64>, expected: u64) {
    let received = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("等待传输层进度超时");
    assert_eq!(received, expected, "传输层进度序号");
}

#[test]
fn ffi_attachment_download_progress_known_total_then_success() {
    let dir = temp_test_dir("attprogknown9");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, gate) =
        streaming_attachment_transport(vec![b"abcd".to_vec(), b"efgh".to_vec()], Some(8));
    install_attachment_transport(&core, transport);
    let dest = dir.join("progress-known.bin");
    let download = core
        .start_attachment_download_to_path(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
        )
        .expect("start attachment download");

    recv_attachment_progress(&progress_rx, 0);
    let p0 = download.progress();
    assert_eq!(
        p0,
        FfiAttachmentProgress {
            received: 0,
            total: Some(8)
        }
    );
    assert!(!dest.exists(), "下载未完成不得提前写目标");

    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 4);
    let p1 = download.progress();
    assert_eq!(
        p1,
        FfiAttachmentProgress {
            received: 4,
            total: Some(8)
        }
    );
    assert!(!dest.exists(), "下载中不得提前写目标");

    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 8);
    assert_eq!(wait_download_result_with_timeout(&download), Ok(8));
    let p2 = download.progress();
    assert_eq!(
        p2,
        FfiAttachmentProgress {
            received: 8,
            total: Some(8)
        }
    );
    assert!(
        p0.received <= p1.received && p1.received <= p2.received,
        "进度单调"
    );
    assert_eq!(p2.received, 8, "最终进度等于 waitResult 返回字节数");
    assert_eq!(std::fs::read(&dest).expect("read dest"), b"abcdefgh");
    assert!(podpart_files(&dir).is_empty(), "成功后不得残留 .podpart");

    // waitResult 可重复读取；成功提交后的 cancel 不改已提交结果。
    download.cancel();
    assert_eq!(wait_download_result_with_timeout(&download), Ok(8));

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_attachment_download_progress_unknown_total_reports_none() {
    let dir = temp_test_dir("attprogunknown9");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, gate) =
        streaming_attachment_transport(vec![b"abc".to_vec(), b"de".to_vec()], None);
    install_attachment_transport(&core, transport);
    let dest = dir.join("progress-unknown.bin");
    let download = core
        .start_attachment_download_to_path(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
        )
        .expect("start attachment download");

    recv_attachment_progress(&progress_rx, 0);
    assert_eq!(
        download.progress(),
        FfiAttachmentProgress {
            received: 0,
            total: None
        }
    );
    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 3);
    assert_eq!(
        download.progress(),
        FfiAttachmentProgress {
            received: 3,
            total: None
        }
    );
    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 5);
    assert_eq!(
        download.progress(),
        FfiAttachmentProgress {
            received: 5,
            total: None
        }
    );
    assert_eq!(wait_download_result_with_timeout(&download), Ok(5));
    assert_eq!(download.progress().received, 5);
    assert_eq!(download.progress().total, None, "total 未知保持 None");
    assert_eq!(std::fs::read(&dest).expect("read dest"), b"abcde");
    assert!(podpart_files(&dir).is_empty());

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_attachment_download_cancel_before_wait_result_returns_cancelled_without_file() {
    let dir = temp_test_dir("attcancel9");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, gate) =
        streaming_attachment_transport(vec![b"abcd".to_vec(), b"efgh".to_vec()], Some(8));
    install_attachment_transport(&core, transport);
    let dest = dir.join("cancel.bin");
    let download = core
        .start_attachment_download_to_path(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
        )
        .expect("start attachment download");
    recv_attachment_progress(&progress_rx, 0);
    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 4);
    assert!(!dest.exists());

    download.cancel();
    download.cancel(); // 幂等
    assert_eq!(
        wait_download_result_with_timeout(&download),
        Err(FfiError::Cancelled)
    );
    assert_eq!(
        wait_download_result_with_timeout(&download),
        Err(FfiError::Cancelled),
        "waitResult 可重复读取 Cancelled"
    );
    assert!(!dest.exists(), "取消后不写目标文件");
    assert!(podpart_files(&dir).is_empty(), "取消后不留 .podpart");
    let events = core.poll_events(64);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            FfiEvent::Error { .. } | FfiEvent::AuthRequired { .. }
        )),
        "取消不进入错误事件路径：{events:?}"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_attachment_download_cancel_wakes_existing_wait_result_with_cancelled() {
    let dir = temp_test_dir("attcancelwait9");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, gate) =
        streaming_attachment_transport(vec![b"abcd".to_vec(), b"efgh".to_vec()], Some(8));
    install_attachment_transport(&core, transport);
    let dest = dir.join("cancel-wait.bin");
    let download = core
        .start_attachment_download_to_path(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
        )
        .expect("start attachment download");
    recv_attachment_progress(&progress_rx, 0);
    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 4);

    // 先在线程里阻塞 waitResult，再由主线程 cancel：等待中取消同样返回 Cancelled。
    let waiting = Arc::clone(&download);
    let (tx, rx) = mpsc::channel();
    let join = std::thread::spawn(move || {
        let _ = tx.send(waiting.wait_result());
    });
    std::thread::sleep(Duration::from_millis(50));
    download.cancel();
    let result = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("cancel 后 waitResult 应返回");
    assert_eq!(result, Err(FfiError::Cancelled));
    join.join().expect("waitResult 线程 panic");
    assert!(!dest.exists(), "取消后不写目标文件");
    assert!(podpart_files(&dir).is_empty(), "取消后不留 .podpart");

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_attachment_download_error_keeps_existing_error_path() {
    let dir = temp_test_dir("attprogerr9");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
    }
    transport.respond_error(404, "attachment_not_found", "附件不存在");
    let dest = dir.join("missing.bin");
    let download = core
        .start_attachment_download_to_path(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
        )
        .expect("start attachment download");
    let result = wait_download_result_with_timeout(&download);
    match &result {
        Err(FfiError::Protocol { status, code, .. }) => {
            assert_eq!((*status, code.as_str()), (404, "attachment_not_found"));
        }
        other => panic!("期望 Protocol 404 attachment_not_found，实际 {other:?}"),
    }
    assert_eq!(
        wait_download_result_with_timeout(&download),
        result,
        "waitResult 可重复读取同一错误"
    );
    assert!(!dest.exists(), "失败不得写目标文件");
    assert!(podpart_files(&dir).is_empty(), "失败不得残留 .podpart");
    assert!(
        core.test_lock().session().has_token(),
        "非 401 失败不清 token"
    );
    let events = core.poll_events(64);
    assert!(
        events.iter().any(|event| matches!(
            event,
            FfiEvent::Error { scope, .. } if scope == "net.attachment"
        )),
        "非 401 失败经既有 note_net_error 入队 Error(net.attachment)：{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, FfiEvent::AuthRequired { .. })),
        "非 401 失败不发 AuthRequired：{events:?}"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_attachment_download_generation_change_returns_cancelled_without_writing() {
    let dir = temp_test_dir("attproggen9");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, gate) =
        streaming_attachment_transport(vec![b"abcd".to_vec(), b"efgh".to_vec()], Some(8));
    install_attachment_transport(&core, transport);
    let dest = dir.join("stale-generation.bin");
    let download = core
        .start_attachment_download_to_path(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
        )
        .expect("start attachment download");
    recv_attachment_progress(&progress_rx, 0);
    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 4);

    // 下载中登出并重新登录：代次变化，旧句柄的成功字节必须丢弃为 Cancelled。
    {
        let guard = core.test_lock();
        guard.session().clear();
        guard.session().set(m4_token_record("https://pod.invalid"));
        assert!(guard.session().has_token());
    }
    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 8);
    assert_eq!(
        wait_download_result_with_timeout(&download),
        Err(FfiError::Cancelled)
    );
    assert!(!dest.exists(), "旧代次字节不得写目标文件");
    assert!(
        podpart_files(&dir).is_empty(),
        "旧代次成功不得残留 .podpart"
    );
    assert!(
        core.test_lock().session().has_token(),
        "旧代次成功不得清新会话 token"
    );
    let events = core.poll_events(64);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            FfiEvent::Error { .. } | FfiEvent::AuthRequired { .. }
        )),
        "旧代次成功不得发错误/认证事件：{events:?}"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_start_attachment_download_matches_old_precondition_errors() {
    let (core, dir) = local_ffi_core("attstartpre9");
    let dest = dir.join("precondition.bin");
    let dest_text = dest.to_string_lossy().into_owned();

    let old_invalid = core
        .download_attachment_to_path("not-a-file-id".to_owned(), dest_text.clone())
        .expect_err("old invalid file id");
    let new_invalid = core
        .start_attachment_download_to_path("not-a-file-id".to_owned(), dest_text.clone())
        .err()
        .expect("new invalid file id");
    assert_eq!(new_invalid, old_invalid, "非法 fileId 前置错误与旧方法一致");

    let old_unconfigured = core
        .download_attachment_to_path(T_ATTACHMENT_ID.to_owned(), dest_text.clone())
        .expect_err("old unconfigured network");
    let new_unconfigured = core
        .start_attachment_download_to_path(T_ATTACHMENT_ID.to_owned(), dest_text.clone())
        .err()
        .expect("new unconfigured network");
    assert_eq!(new_unconfigured, old_unconfigured);
    assert!(matches!(&new_unconfigured, FfiError::NotReady { .. }));

    core.configure_server("http://127.0.0.1:9".to_owned())
        .expect("configure_server");
    let old_not_logged_in = core
        .download_attachment_to_path(T_ATTACHMENT_ID.to_owned(), dest_text.clone())
        .expect_err("old not logged in");
    let new_not_logged_in = core
        .start_attachment_download_to_path(T_ATTACHMENT_ID.to_owned(), dest_text.clone())
        .err()
        .expect("new not logged in");
    assert_eq!(new_not_logged_in, old_not_logged_in);
    assert!(
        matches!(&new_not_logged_in, FfiError::AuthRequired { reason } if reason == "login_required"),
        "已 configure 未登录应 AuthRequired(login_required)：{new_not_logged_in:?}"
    );
    assert!(!dest.exists(), "前置校验失败不得写盘");
    assert!(podpart_files(&dir).is_empty());

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_download_attachment_to_path_remains_unchanged_without_progress() {
    let dir = temp_test_dir("attoldreg9");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
    }
    let body = b"old-method-still-works".to_vec();
    transport.respond_raw(body_response(&body));
    let dest = dir.join("old-method.bin");
    let written = core
        .download_attachment_to_path(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
        )
        .expect("old download_attachment_to_path");
    assert_eq!(written, body.len() as u64);
    assert_eq!(std::fs::read(&dest).expect("read dest"), body);
    assert!(podpart_files(&dir).is_empty());

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 回归（生命周期耦合 L-01）：FfiCore 被 drop（runtime 关闭）时，挂起的 interface-9 下载
/// 必须被终止成 Cancelled 并唤醒 wait_result，不能让等待线程和下载 gate token 永久卡死。
#[test]
fn ffi_attachment_download_wakes_wait_result_with_cancelled_when_core_is_dropped() {
    let dir = temp_test_dir("attdropcore9");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, _gate) =
        streaming_attachment_transport(vec![b"abcd".to_vec()], Some(4));
    install_attachment_transport(&core, transport);
    let dest = dir.join("dropped-core.bin");
    let download = core
        .start_attachment_download_to_path(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
        )
        .expect("start attachment download while blocked before first chunk");
    recv_attachment_progress(&progress_rx, 0);

    let (tx, rx) = mpsc::channel();
    let waiting = Arc::clone(&download);
    let waiter = std::thread::spawn(move || {
        let _ = tx.send(waiting.wait_result());
    });
    std::thread::sleep(Duration::from_millis(50));

    // 模拟 Android client.stop/destroy：task future 随 runtime 一起被丢弃。
    drop(core);
    let outcome = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("drop FfiCore 后 wait_result 必须被唤醒，不能永久等 Condvar");
    assert_eq!(outcome, Err(FfiError::Cancelled));
    waiter.join().expect("wait_result thread panic");
    assert!(!dest.exists(), "runtime 丢弃下载 task 后不得提交目标文件");
    assert!(podpart_files(&dir).is_empty(), "不得残留 .podpart");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// interface 10：updateProfile（PATCH /auth/me；2026-12-19）
// ---------------------------------------------------------------------------

#[test]
fn ffi_update_profile_patches_profile_and_keeps_cached_account_on_error() {
    let dir = temp_test_dir("profileffi");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let core = FfiCore::start(config).expect("start");
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
        guard.session().set(m4_token_record("https://pod.invalid"));
    }
    let _ = core.poll_events(64);

    transport.respond_ok(serde_json::json!({
        "ok": true,
        "account": {
            "accountId": T_ACCOUNT,
            "nickname": "FFI 新昵称",
            "avatar": "data:image/png;base64,AAAA",
            "createdAt": 1_766_580_000_000_i64,
        }
    }));
    let info = core
        .update_profile(
            Some("FFI 新昵称".to_owned()),
            Some("data:image/png;base64,AAAA".to_owned()),
        )
        .expect("updateProfile");
    assert_eq!(
        info,
        FfiAccountInfo {
            account_id: T_ACCOUNT.to_owned(),
            nickname: "FFI 新昵称".to_owned(),
            avatar: Some("data:image/png;base64,AAAA".to_owned()),
        }
    );
    let request = transport.last_request().expect("update profile request");
    assert_eq!(request.method, crate::net::HttpMethod::Patch);
    assert_eq!(request.url, "https://pod.invalid/auth/me");
    assert!(request.has_bearer_auth());
    let body: serde_json::Value =
        serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
    assert_eq!(body["nickname"], "FFI 新昵称");
    assert_eq!(body["avatar"], "data:image/png;base64,AAAA");

    let cached = { core.test_lock().account_profile().cloned() };
    assert_eq!(
        cached.as_ref().map(|profile| profile.nickname.as_str()),
        Some("FFI 新昵称"),
        "FFI 成功后本地 AccountProfile 同步更新"
    );
    transport.respond_error(400, codes::INVALID_NICKNAME, "昵称不合法");
    let error = core
        .update_profile(Some("无效".to_owned()), None)
        .expect_err("400");
    assert!(matches!(
        error,
        FfiError::Protocol { status: 400, ref code, .. } if code == codes::INVALID_NICKNAME
    ));
    let after = { core.test_lock().account_profile().cloned() };
    assert_eq!(
        after, cached,
        "失败的 updateProfile 不得改本地 AccountProfile"
    );

    // 空 patch 在本地 400 invalid_request（不联网）。
    let before_count = transport.request_count();
    let error = core.update_profile(None, None).expect_err("empty patch");
    assert!(matches!(
        error,
        FfiError::Protocol { status: 400, ref code, .. } if code == "invalid_request"
    ));
    assert_eq!(transport.request_count(), before_count);

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// interface 11：updateAgent 头像参数（PATCH /agents/{id}；2026-12-19）
// ---------------------------------------------------------------------------

#[test]
fn ffi_update_agent_sends_avatar_and_returns_summary_avatar() {
    let dir = temp_test_dir("agentavatarffi");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: None,
        device_id: None,
    };
    let core = FfiCore::start(config).expect("start");
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
        guard.session().set(m4_token_record("https://pod.invalid"));
    }
    let _ = core.poll_events(64);
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "agent": {
            "agentId": "a1",
            "ownerAccountId": T_ACCOUNT,
            "name": "旧助手",
            "avatar": "data:image/png;base64,AAAA",
            "visibility": "private",
            "createdAt": 1_766_580_000_000_i64,
            "deletedAt": null,
            "online": false,
            "attachment": null
        }
    }));
    let summary = core
        .update_agent(
            "a1".to_owned(),
            None,
            Some("data:image/png;base64,AAAA".to_owned()),
            None,
        )
        .expect("updateAgent avatar");
    assert_eq!(summary.agent_id, "a1");
    assert_eq!(
        summary.avatar.as_deref(),
        Some("data:image/png;base64,AAAA")
    );
    let request = transport.last_request().expect("agent avatar request");
    assert_eq!(request.method, crate::net::HttpMethod::Patch);
    assert_eq!(request.url, "https://pod.invalid/agents/a1");
    assert!(request.has_bearer_auth());
    let body: serde_json::Value =
        serde_json::from_slice(request.body.as_deref().expect("body")).expect("json");
    assert_eq!(body["avatar"], "data:image/png;base64,AAAA");
    assert!(body.get("name").is_none(), "avatar-only 不带 name");
    assert!(
        body.get("visibility").is_none(),
        "avatar-only 不带 visibility"
    );

    // 服务端 invalid_avatar 原样透传 FfiError.Protocol；不新增本地校验。
    transport.respond_error(400, codes::INVALID_AVATAR, "头像格式不正确");
    let error = core
        .update_agent("a1".to_owned(), None, Some("x".repeat(65536)), None)
        .expect_err("invalid avatar");
    assert!(matches!(
        error,
        FfiError::Protocol { status: 400, ref code, .. } if code == codes::INVALID_AVATAR
    ));

    // 三项都 None：本地 invalid_request，不联网。
    let before = transport.request_count();
    let error = core
        .update_agent("a1".to_owned(), None, None, None)
        .expect_err("empty patch");
    assert!(matches!(
        error,
        FfiError::Protocol { status: 400, ref code, .. } if code == "invalid_request"
    ));
    assert_eq!(transport.request_count(), before);

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// interface 12：同步窗口 / warm-start 的 FFI 导出（task-4；2026-12-19）
// ---------------------------------------------------------------------------

#[test]
fn ffi_sync_window_exports_pending_warm_start_and_older_history_outcomes() {
    let dir = temp_test_dir("windowffi");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: Some(T_ACCOUNT.to_owned()),
        device_id: Some("d1".to_owned()),
    };
    let core = FfiCore::start(config).expect("start");
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
        guard.session().set(m4_token_record("https://pod.invalid"));
        let sync: crate::net::SyncResponse = serde_json::from_value(serde_json::json!({
            "ok": true,
            "rev": 77,
            "doc": {
                "rev": 77,
                "conversations": [{
                    "conversationId": "c1",
                    "type": "dm_agent",
                    "title": "sync window",
                    "lastSeq": 1000,
                    "updatedAt": 1_766_580_000_000_i64,
                    "members": []
                }],
                "cursors": [{"conversationId": "c1", "readSeq": 1000}]
            }
        }))
        .expect("sync response json");
        guard
            .finish_refresh_sync(0, Ok(sync))
            .expect("fresh full sync seeds warm_pending");
        let _ = guard.drain_events();
    }

    let pending = core.pending_warm_starts().expect("pendingWarmStarts");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].conversation_id, "c1");
    assert_eq!(pending[0].target_seq, 1000);
    assert_eq!(pending[0].generation, 1);
    assert_eq!(pending[0].server_retained_from_seq, None);
    assert_eq!(pending[0].remote_has_more, None, "-1 哨兵 → None");
    assert!(pending[0].updated_at > 0);

    let message = |id: &str, seq: i64| {
        serde_json::json!({
            "messageId": id,
            "conversationId": "c1",
            "seq": seq,
            "sender": {"kind": "agent", "id": "a2"},
            "text": format!("w |{seq}"),
            "at": 1_766_580_000_000_i64 + seq,
            "attachments": [],
            "mentions": []
        })
    };
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "conversationId": "c1",
        "messages": [message("m999", 999), message("m1000", 1000)],
        "hasMore": true,
        "lastSeq": 1000,
        "retainedFromSeq": 1
    }));
    let warm = core
        .warm_start_conversation("c1".to_owned())
        .expect("warmStartConversation");
    assert_eq!(warm.conversation_id, "c1");
    assert_eq!(warm.fetched, 2);
    assert_eq!(warm.applied, 2);
    assert_eq!(warm.head_seq, Some(999));
    assert_eq!(warm.last_seq, 1000);
    assert_eq!(warm.recv_seq, 1000);
    assert_eq!(warm.synced_seq, 1000);
    assert_eq!(warm.local_floor_seq, 998);
    assert!(!warm.stale);
    assert!(
        core.pending_warm_starts()
            .expect("pending after warm")
            .is_empty()
    );
    let warm_request = transport.last_request().expect("warm request");
    assert!(warm_request.url.contains("/conversations/c1/messages?"));
    assert!(warm_request.url.contains("limit=200"));

    transport.respond_ok(serde_json::json!({
        "ok": true,
        "conversationId": "c1",
        "messages": [message("m997", 997), message("m998", 998)],
        "hasMore": true,
        "lastSeq": 1000,
        "retainedFromSeq": 1
    }));
    let older = core
        .load_older_messages("c1".to_owned(), 999, 2)
        .expect("loadOlderMessages");
    assert_eq!(older.conversation_id, "c1");
    assert_eq!(older.fetched, 2);
    assert_eq!(older.applied, 2);
    assert_eq!(older.head_seq, Some(997));
    assert_eq!(older.tail_seq, Some(998));
    assert_eq!(older.local_floor_seq, 996);
    assert!(older.server_has_more);
    assert_eq!(older.retained_from_seq, Some(1));
    let older_request = transport.last_request().expect("older request");
    assert!(older_request.url.contains("beforeSeq=999"));
    assert!(older_request.url.contains("limit=2"));

    // 已不是 warm_pending：warmStartConversation 必须 Err，不能重复写。
    let err = core
        .warm_start_conversation("c1".to_owned())
        .expect_err("not warm pending");
    assert!(matches!(err, FfiError::NotReady { .. }));

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_pending_warm_maps_remote_tristate_and_retention_fields() {
    let row = crate::db::WindowStateRow {
        conversation_id: "c1".to_owned(),
        state: 1,
        target_seq: 1000,
        generation: 7,
        server_retained_from_seq: 0,
        remote_has_more: -1,
        updated_at: 123,
    };
    let unknown = super::dto::FfiPendingWarm::from(row.clone());
    assert_eq!(
        unknown.server_retained_from_seq, None,
        "0 是未知，不伪装成下界"
    );
    assert_eq!(unknown.remote_has_more, None, "-1 哨兵是未知");
    let mut known = row;
    known.server_retained_from_seq = 901;
    known.remote_has_more = 1;
    let mapped = super::dto::FfiPendingWarm::from(known.clone());
    assert_eq!(mapped.server_retained_from_seq, Some(901));
    assert_eq!(mapped.remote_has_more, Some(true));
    known.remote_has_more = 0;
    assert_eq!(
        super::dto::FfiPendingWarm::from(known).remote_has_more,
        Some(false)
    );
}

// ---------------------------------------------------------------------------
// interface 13：群聊一期 FFI 导出（task-19；2026-12-20）
// ---------------------------------------------------------------------------

const FFI_GROUP_TIME: i64 = 1_766_580_000_000;

fn ffi_group_settings_json(
    user_invite_policy: &str,
    agent_invite_enabled: bool,
) -> serde_json::Value {
    serde_json::json!({
        "userInvitePolicy": user_invite_policy,
        "agentInviteEnabled": agent_invite_enabled,
        "maxMembers": 50
    })
}

fn ffi_group_members_json(agent_ids: &[&str]) -> Vec<serde_json::Value> {
    let mut members = vec![serde_json::json!({
        "kind": "account",
        "id": T_ACCOUNT,
        "role": "owner",
        "displayName": "阿岚",
        "avatar": "",
        "joinedAt": FFI_GROUP_TIME
    })];
    for agent_id in agent_ids {
        members.push(serde_json::json!({
            "kind": "agent",
            "id": agent_id,
            "role": "member",
            "displayName": format!("助手{agent_id}"),
            "avatar": "",
            "joinedAt": FFI_GROUP_TIME + 1
        }));
    }
    members
}

fn ffi_group_response(
    title: &str,
    agent_ids: &[&str],
    settings: &serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "group": {
            "conversationId": "g1",
            "type": "group",
            "title": title,
            "avatar": "",
            "members": ffi_group_members_json(agent_ids),
            "createdAt": FFI_GROUP_TIME,
            "updatedAt": FFI_GROUP_TIME + 100,
            "lastSeq": 0,
            "unread": 0,
            "readSeq": 0,
            "settings": settings
        }
    })
}

fn ffi_group_body(request: &crate::net::HttpRequest) -> serde_json::Value {
    serde_json::from_slice(request.body.as_deref().expect("group request body")).expect("json")
}

#[test]
fn ffi_group_admin_flow_exports_settings_joined_at_and_six_endpoints() {
    let dir = temp_test_dir("groupffi");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(1),
        account_id: Some(T_ACCOUNT.to_owned()),
        device_id: Some("d1".to_owned()),
    };
    let core = FfiCore::start(config).expect("start");
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
        guard.session().set(m4_token_record("https://pod.invalid"));
    }
    let _ = core.poll_events(64);
    let default_settings = ffi_group_settings_json("owner_only", true);

    // 1) createGroup: POST /groups，settings patch 不含 maxMembers；返回群 settings+joinedAt。
    transport.respond_ok(ffi_group_response(
        "三人小组",
        &["a13", "a14"],
        &default_settings,
    ));
    let created = core
        .create_group(
            "三人小组".to_owned(),
            vec!["a13".to_owned(), "a14".to_owned()],
            Some(FfiGroupSettingsPatch {
                user_invite_policy: Some("owner_only".to_owned()),
                agent_invite_enabled: Some(true),
            }),
        )
        .expect("createGroup");
    assert_eq!(created.conversation_id, "g1");
    assert_eq!(created.conversation_type, "group");
    assert_eq!(created.title, "三人小组");
    assert_eq!(
        created.settings,
        Some(FfiGroupSettings {
            user_invite_policy: "owner_only".to_owned(),
            agent_invite_enabled: true,
            max_members: 50,
        })
    );
    assert_eq!(created.members.len(), 3);
    assert_eq!(created.members[0].joined_at, FFI_GROUP_TIME);
    assert_eq!(created.members[1].joined_at, FFI_GROUP_TIME + 1);
    let request = transport.last_request().expect("create request");
    assert_eq!(request.method, crate::net::HttpMethod::Post);
    assert_eq!(request.url, "https://pod.invalid/groups");
    let body = ffi_group_body(&request);
    assert_eq!(body["name"], "三人小组");
    assert_eq!(body["agentIds"], serde_json::json!(["a13", "a14"]));
    assert_eq!(body["settings"]["userInvitePolicy"], "owner_only");
    assert_eq!(body["settings"]["agentInviteEnabled"], true);
    assert!(
        body["settings"].get("maxMembers").is_none(),
        "create 不得带 maxMembers"
    );
    let events = core.poll_events(64);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, FfiEvent::ConversationsChanged { .. }))
    );

    // 2) renameGroup: PATCH /groups/g1。
    transport.respond_ok(ffi_group_response(
        "新群名",
        &["a13", "a14"],
        &default_settings,
    ));
    let renamed = core
        .rename_group("g1".to_owned(), "新群名".to_owned())
        .expect("renameGroup");
    assert_eq!(renamed.title, "新群名");
    assert_eq!(renamed.settings, created.settings);
    let request = transport.last_request().expect("rename request");
    assert_eq!(request.method, crate::net::HttpMethod::Patch);
    assert_eq!(request.url, "https://pod.invalid/groups/g1");
    assert_eq!(
        ffi_group_body(&request),
        serde_json::json!({"name": "新群名"})
    );
    let _ = core.poll_events(64);

    // 3) updateGroupSettings: PATCH /groups/g1/settings，返回三字段快照并写本地。
    let all_members = ffi_group_settings_json("all_members", false);
    transport.respond_ok(serde_json::json!({"ok": true, "settings": all_members}));
    let settings = core
        .update_group_settings(
            "g1".to_owned(),
            FfiGroupSettingsPatch {
                user_invite_policy: Some("all_members".to_owned()),
                agent_invite_enabled: Some(false),
            },
        )
        .expect("updateGroupSettings");
    assert_eq!(settings.user_invite_policy, "all_members");
    assert!(!settings.agent_invite_enabled);
    assert_eq!(settings.max_members, 50);
    let request = transport.last_request().expect("settings request");
    assert_eq!(request.method, crate::net::HttpMethod::Patch);
    assert_eq!(request.url, "https://pod.invalid/groups/g1/settings");
    assert_eq!(
        ffi_group_body(&request),
        serde_json::json!({"userInvitePolicy": "all_members", "agentInviteEnabled": false})
    );
    let listed = core
        .conversations(20)
        .expect("conversations after settings");
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].settings,
        Some(FfiGroupSettings {
            user_invite_policy: "all_members".to_owned(),
            agent_invite_enabled: false,
            max_members: 50,
        }),
        "settings 必须来自本地 Conversation.settings 单一来源"
    );
    let _ = core.poll_events(64);

    // 4) addGroupAgent: POST /groups/g1/members。
    transport.respond_ok(ffi_group_response(
        "新群名",
        &["a13", "a14", "a15"],
        &all_members,
    ));
    let added = core
        .add_group_agent("g1".to_owned(), "a15".to_owned())
        .expect("addGroupAgent");
    assert_eq!(added.members.len(), 4);
    assert_eq!(added.members[3].id, "a15");
    assert_eq!(added.members[3].joined_at, FFI_GROUP_TIME + 1);
    let request = transport.last_request().expect("add member request");
    assert_eq!(request.method, crate::net::HttpMethod::Post);
    assert_eq!(request.url, "https://pod.invalid/groups/g1/members");
    assert_eq!(
        ffi_group_body(&request),
        serde_json::json!({"agentId": "a15"})
    );
    let _ = core.poll_events(64);

    // 5) removeGroupMember: DELETE /groups/g1/members/agent/a15（无 body）。
    transport.respond_ok(ffi_group_response("新群名", &["a13", "a14"], &all_members));
    let removed = core
        .remove_group_member("g1".to_owned(), "agent".to_owned(), "a15".to_owned())
        .expect("removeGroupMember");
    assert_eq!(removed.members.len(), 3);
    assert!(removed.members.iter().all(|member| member.id != "a15"));
    let request = transport.last_request().expect("remove member request");
    assert_eq!(request.method, crate::net::HttpMethod::Delete);
    assert_eq!(
        request.url,
        "https://pod.invalid/groups/g1/members/agent/a15"
    );
    assert!(request.body.is_none(), "DELETE 成员无 body");
    let _ = core.poll_events(64);

    // 6) dissolveGroup: POST /groups/g1/dissolve（无 body）→ 本地可见列表移除。
    transport.respond_ok(serde_json::json!({"ok": true}));
    core.dissolve_group("g1".to_owned()).expect("dissolveGroup");
    let request = transport.last_request().expect("dissolve request");
    assert_eq!(request.method, crate::net::HttpMethod::Post);
    assert_eq!(request.url, "https://pod.invalid/groups/g1/dissolve");
    assert!(request.body.is_none(), "dissolve 无 body");
    assert!(
        core.conversations(20)
            .expect("conversations after dissolve")
            .is_empty()
    );
    let events = core.poll_events(64);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, FfiEvent::ConversationsChanged { .. }))
    );
    assert_eq!(transport.pending_responses(), 0, "mock 响应全部消费");

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi_group_settings_are_projected_only_for_group_and_members_keep_joined_at() {
    let mut conversation = sample_conversation();
    conversation.conversation_type = ConversationType::Group;
    conversation.settings = serde_json::json!({
        "userInvitePolicy": "all_members",
        "agentInviteEnabled": true,
        "maxMembers": 50
    });
    conversation.members[0].joined_at = 1_234;
    let mapped = conversation_to_ffi(&conversation, 0);
    assert_eq!(
        mapped.settings,
        Some(FfiGroupSettings {
            user_invite_policy: "all_members".to_owned(),
            agent_invite_enabled: true,
            max_members: 50,
        })
    );
    assert_eq!(mapped.members[0].joined_at, 1_234);

    // 非 group：即使 settings_json 残留 group 形状也不投影（单一来源 + 仅 group Some）。
    let mut dm_with_stale_settings = sample_conversation();
    dm_with_stale_settings.settings = conversation.settings.clone();
    assert_eq!(
        conversation_to_ffi(&dm_with_stale_settings, 0).settings,
        None
    );

    // group 的 settings 为 null/非对象（异常旧数据）→ None，不 panic、不造默认快照。
    let mut broken_group = conversation;
    broken_group.settings = serde_json::Value::Null;
    assert_eq!(conversation_to_ffi(&broken_group, 0).settings, None);
}

// ---------------------------------------------------------------------------
// task-51：FFI draft 计数泄漏回归（ready→send 失败→释放名额→重试成功）
// ---------------------------------------------------------------------------

#[test]
fn attachment_send_failure_releases_draft_slots_but_keeps_failed_row_retryable() {
    let dir = temp_test_dir("task51draft");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(2),
        account_id: None,
        device_id: None,
    };
    let core = FfiCore::start(config).expect("start");
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
        guard.session().set(m4_token_record("https://pod.invalid"));
        let mut upsert = ConversationUpsert::new("c1", ConversationType::DmAgent);
        upsert.title = "task51".to_owned();
        guard.upsert_conversation(&upsert).expect("upsert c1");
    }
    let _ = core.poll_events(64);

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let path = std::env::temp_dir().join(format!("pod-ffi-task51-{nanos}.bin"));
    std::fs::write(&path, b"hello world!").unwrap();
    let now = crate::db::now_ms();
    for i in 0..10u64 {
        transport.respond_ok(serde_json::json!({
            "ok": true,
            "file": {
                "id": format!("{:032x}", 100 + i),
                "name": format!("f{i}.pdf"),
                "size": 12,
                "mime": "application/pdf",
                "status": "pending",
                "createdAt": now,
                "expiresAt": now + 3_600_000_i64
            },
            "usage": {"usedBytes": 100, "quotaBytes": 100000, "fileCount": 1}
        }));
    }
    let requests: Vec<super::dto::FfiAttachmentUploadRequest> = (0..10u64)
        .map(|i| super::dto::FfiAttachmentUploadRequest {
            conversation_id: "c1".to_owned(),
            source_path: path.to_string_lossy().into_owned(),
            display_name: format!("f{i}.pdf"),
            declared_size: Some(12),
        })
        .collect();
    let views = core.start_attachment_uploads(requests).expect("start 10");
    let ids: Vec<u64> = views.iter().map(|view| view.upload_id).collect();
    assert_eq!(ids.len(), 10);

    let mut ready: std::collections::HashMap<u64, FfiAttachmentInfo> =
        std::collections::HashMap::new();
    let started = std::time::Instant::now();
    while ready.len() < 10 && started.elapsed() < Duration::from_secs(5) {
        for event in core.poll_events(500) {
            if let FfiEvent::AttachmentUploadUpdated { upload } = event
                && upload.state == "ready"
                && ids.contains(&upload.upload_id)
            {
                ready.insert(
                    upload.upload_id,
                    upload.attachment.expect("ready attachment"),
                );
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(ready.len(), 10, "10 uploads must become ready");
    let attachments: Vec<FfiAttachmentInfo> = ids
        .iter()
        .map(|id| ready.get(id).expect("ready attachment").clone())
        .collect();

    // 10 Ready → 发送失败（503）：本地乐观行应已提交，草稿名额应在 prepare 后释放。
    transport.respond_error(503, "service_unavailable", "temporary");
    let err = core
        .send_text_with_attachments(
            "c1".to_owned(),
            "attached".to_owned(),
            "task51-cid".to_owned(),
            None,
            attachments.clone(),
        )
        .expect_err("send must fail 503");
    assert!(
        matches!(err, FfiError::Protocol { status: 503, .. }),
        "err={err:?}"
    );

    // 失败发送不要 DELETE pending，失败消息仍存在本地（用 refs 重试）。
    assert!(
        transport
            .requests()
            .iter()
            .all(|request| request.method != crate::net::HttpMethod::Delete),
        "send failure must not DELETE pending attachment"
    );
    let failed_page = core.messages_latest("c1".to_owned(), 10).expect("latest");
    assert_eq!(failed_page.messages.len(), 1);
    assert_eq!(failed_page.messages[0].state, "failed");
    assert_eq!(failed_page.messages[0].attachments.len(), 10);

    // 失败后仍能 add 1（旧 10 已不占 per-conv ≤10）——这就是 reviewer 的确定性回归。
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "file": {
            "id": "cccccccccccccccccccccccccccccccc",
            "name": "extra.pdf",
            "size": 12,
            "mime": "application/pdf",
            "status": "pending",
            "createdAt": now,
            "expiresAt": now + 3_600_000_i64
        },
        "usage": {"usedBytes": 200, "quotaBytes": 100000, "fileCount": 2}
    }));
    let extra = core
        .start_attachment_uploads(vec![super::dto::FfiAttachmentUploadRequest {
            conversation_id: "c1".to_owned(),
            source_path: path.to_string_lossy().into_owned(),
            display_name: "extra.pdf".to_owned(),
            declared_size: Some(12),
        }])
        .expect("after failed send, one more draft must fit");
    assert_eq!(extra.len(), 1);
    // 等 extra upload 先吃掉它自己的响应，避免与下面 retry send 的 mock 响应竞争队列。
    let extra_id = extra[0].upload_id;
    let extra_deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut extra_ready = false;
    while !extra_ready && std::time::Instant::now() < extra_deadline {
        for event in core.poll_events(500) {
            if let FfiEvent::AttachmentUploadUpdated { upload } = event
                && upload.upload_id == extra_id
                && upload.state == "ready"
            {
                extra_ready = true;
            }
        }
        if !extra_ready {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(
        extra_ready,
        "extra upload should reach ready before retry response"
    );

    // 失败消息用同 clientMsgId 重试 → 成功；不重新上传旧附件（附件走本地 row refs）。
    let wire_attachments: Vec<serde_json::Value> = attachments
        .iter()
        .map(|a| {
            serde_json::json!({
                "kind": "chat", "id": a.file_id, "name": a.name, "size": a.size, "mime": a.mime
            })
        })
        .collect();
    transport.respond_ok(serde_json::json!({
        "ok": true,
        "message": {
            "messageId": "m1",
            "conversationId": "c1",
            "seq": 1,
            "sender": {"kind": "account", "id": T_ACCOUNT, "name": "阿岚"},
            "text": "attached",
            "at": now + 1,
            "attachments": wire_attachments,
            "mentions": []
        }
    }));
    let sent = core
        .send_text_with_attachments(
            "c1".to_owned(),
            "attached".to_owned(),
            "task51-cid".to_owned(),
            None,
            attachments,
        )
        .expect("same clientMsgId retry should success");
    assert_eq!(sent.state, "synced");
    assert_eq!(sent.seq, 1);
    let page = core.messages_latest("c1".to_owned(), 10).expect("latest");
    assert_eq!(
        page.messages.len(),
        1,
        "retry must not insert duplicate row"
    );
    assert_eq!(page.messages[0].state, "synced");

    core.shutdown().expect("shutdown");
    drop(core);
    std::fs::remove_file(&path).ok();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// task-61：FFI 15 attachment cleanup preview / cleanup DTO 映射 + strict scope
// ---------------------------------------------------------------------------

#[test]
fn ffi15_attachment_cleanup_preview_and_cleanup_map_dto_and_usage_cache() {
    let dir = temp_test_dir("task61cleanup");
    let config = FfiCoreConfig {
        data_dir: dir.to_string_lossy().into_owned(),
        server_base_url: "https://pod.invalid".to_owned(),
        log_filter: None,
        worker_threads: Some(2),
        account_id: None,
        device_id: None,
    };
    let core = FfiCore::start(config).expect("start");
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install mock transport");
        guard.session().set(m4_token_record("https://pod.invalid"));
    }
    let _ = core.poll_events(64);

    transport.respond_ok(serde_json::json!({
        "ok": true,
        "cutoffAt": 1_797_000_000_000_i64,
        "buckets": [
            {"scope": "older_than_7d", "fileCount": 2, "bytes": 12345},
            {"scope": "within_7d", "fileCount": 1, "bytes": 678},
            {"scope": "all", "fileCount": 3, "bytes": 13023}
        ],
        "usage": {"usedBytes": 13023, "quotaBytes": 1073741824_i64, "fileCount": 3}
    }));
    let preview = core.attachment_cleanup_preview().expect("cleanup preview");
    assert_eq!(preview.cutoff_at, 1_797_000_000_000_i64);
    assert_eq!(preview.buckets.len(), 3);
    assert_eq!(preview.buckets[0].scope, "older_than_7d");
    assert_eq!(preview.buckets[0].file_count, 2);
    assert_eq!(preview.buckets[0].bytes, 12345);
    assert_eq!(preview.buckets[1].scope, "within_7d");
    assert_eq!(preview.buckets[2].scope, "all");
    assert_eq!(preview.usage.used_bytes, 13023);
    assert_eq!(preview.usage.quota_bytes, 1_073_741_824);
    assert_eq!(preview.usage.file_count, 3);
    assert_eq!(
        core.attachment_usage().expect("usage").used_bytes,
        13023,
        "preview usage 回写 core attachment usage cache"
    );
    let request = transport.last_request().expect("preview request");
    assert_eq!(request.method, crate::net::HttpMethod::Get);
    assert_eq!(
        request.url,
        "https://pod.invalid/attachments/cleanup-preview"
    );
    assert!(request.has_bearer_auth());
    assert!(request.body.as_deref().is_none_or(|body| body.is_empty()));

    transport.respond_ok(serde_json::json!({
        "ok": true,
        "scope": "within_7d",
        "removedFiles": 1,
        "removedBytes": 678,
        "usage": {"usedBytes": 12345, "quotaBytes": 1073741824_i64, "fileCount": 2}
    }));
    let result = core
        .cleanup_attachments("within_7d".to_owned())
        .expect("cleanup");
    assert_eq!(result.scope, "within_7d");
    assert_eq!(result.removed_files, 1);
    assert_eq!(result.removed_bytes, 678);
    assert_eq!(result.usage.used_bytes, 12345);
    assert_eq!(result.usage.file_count, 2);
    assert_eq!(core.attachment_usage().expect("usage").used_bytes, 12345);
    let request = transport.last_request().expect("cleanup request");
    assert_eq!(request.method, crate::net::HttpMethod::Post);
    assert_eq!(request.url, "https://pod.invalid/attachments/cleanup");
    assert!(request.has_bearer_auth());
    let body: serde_json::Value =
        serde_json::from_slice(request.body.as_deref().expect("cleanup body")).unwrap();
    assert_eq!(body, serde_json::json!({"scope": "within_7d"}));

    let before = transport.request_count();
    let err = core
        .cleanup_attachments("OLDER_THAN_7D".to_owned())
        .expect_err("invalid scope must fail locally");
    assert!(
        matches!(&err, FfiError::Protocol { status: 400, code, .. } if code == "invalid_request"),
        "err={err:?}"
    );
    assert_eq!(
        transport.request_count(),
        before,
        "invalid scope must not reach network"
    );
    assert_eq!(
        core.attachment_usage().expect("usage").used_bytes,
        12345,
        "invalid scope must not change usage cache"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// interface 16：DownloadScheduler FFI（single-flight / 多订阅 / 队列 / auto deferred）
// ---------------------------------------------------------------------------

fn ffi16_file_id(n: u64) -> String {
    format!("{:032x}", 0x16a000_u64 + n)
}

fn wait_until_secs(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 等待 predicate 连续稳定成立 settle 时长（用于「目标已删且没有稍后出现的 .podpart」这类
/// 初始即为真的条件，避免 release hook 后 commit 尚未开始时立即返回的测试竞态）。
fn wait_until_stable(
    timeout: Duration,
    settle: Duration,
    mut predicate: impl FnMut() -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    let mut stable_since: Option<Instant> = None;
    loop {
        if predicate() {
            let start = *stable_since.get_or_insert_with(Instant::now);
            if start.elapsed() >= settle {
                return true;
            }
        } else {
            stable_since = None;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn ffi16_same_key_multi_subscription_single_http_and_ack_boundary() {
    let dir = temp_test_dir("ffi16join");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, gate) =
        streaming_attachment_transport(vec![b"hello".to_vec()], Some(5));
    install_attachment_transport(&core, transport.clone());
    let dest1 = dir.join("join-a.bin");
    let dest2 = dir.join("join-b.bin");
    let h1 = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest1.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start h1");
    recv_attachment_progress(&progress_rx, 0);
    assert!(h1.transfer_id() != 0);
    assert!(h1.subscription_id() != 0);

    let h2 = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest2.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start h2 join");
    assert_eq!(
        h1.transfer_id(),
        h2.transfer_id(),
        "same key joins one transfer"
    );
    assert_ne!(h1.subscription_id(), h2.subscription_id());
    assert_eq!(
        transport.calls.load(Ordering::SeqCst),
        1,
        "single-flight: one HTTP download for two subscriptions"
    );

    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 5);
    assert_eq!(wait_download_result_with_timeout(&h1), Ok(5));
    assert_eq!(wait_download_result_with_timeout(&h2), Ok(5));
    assert_eq!(std::fs::read(&dest1).expect("read dest1"), b"hello");
    assert_eq!(std::fs::read(&dest2).expect("read dest2"), b"hello");

    // B2：成功订阅未 ack 前，permit 不能释放：另一个 ChatAttach 请求必须排队，不能开第二个 HTTP。
    let h3 = core
        .start_attachment_download_with_class(
            ffi16_file_id(51),
            dir.join("join-c.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("queue h3");
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        transport.calls.load(Ordering::SeqCst),
        1,
        "both success subscriptions pending ack => permit still held"
    );

    h1.ack_processed();
    h1.ack_processed(); // 幂等 no-op
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        transport.calls.load(Ordering::SeqCst),
        1,
        "one pending ack still holds the transfer permit"
    );
    h2.ack_processed();
    assert!(
        wait_until_secs(Duration::from_secs(3), || {
            transport.calls.load(Ordering::SeqCst) >= 2
        }),
        "all acks release permit => next queued transfer dispatches"
    );
    h3.cancel();
    assert_eq!(
        wait_download_result_with_timeout(&h3),
        Err(FfiError::Cancelled)
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi16_cancel_one_subscription_keeps_other_subscription_running() {
    let dir = temp_test_dir("ffi16cancelone");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, gate) =
        streaming_attachment_transport(vec![b"hello".to_vec()], Some(5));
    install_attachment_transport(&core, transport.clone());
    let dest1 = dir.join("cancel-one-a.bin");
    let dest2 = dir.join("cancel-one-b.bin");
    let h1 = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest1.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start h1");
    recv_attachment_progress(&progress_rx, 0);
    let h2 = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest2.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start h2");
    assert_eq!(h1.transfer_id(), h2.transfer_id());

    h1.cancel();
    assert_eq!(
        wait_download_result_with_timeout(&h1),
        Err(FfiError::Cancelled)
    );
    assert_eq!(
        transport.calls.load(Ordering::SeqCst),
        1,
        "cancel one of two subscriptions must not abort in-flight network"
    );
    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 5);
    assert_eq!(wait_download_result_with_timeout(&h2), Ok(5));
    assert!(
        !dest1.exists(),
        "canceled subscription must not write its dest"
    );
    assert_eq!(std::fs::read(&dest2).expect("read dest2"), b"hello");
    h2.ack_processed();

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi16_interactive_queue_full_and_auto_deferred_recovery() {
    let dir = temp_test_dir("ffi16queue");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, _gate) =
        streaming_attachment_transport(vec![b"hi".to_vec()], Some(2));
    install_attachment_transport(&core, transport.clone());
    let inflight = core
        .start_attachment_download_with_class(
            ffi16_file_id(100),
            dir.join("q-inflight.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::Explicit,
        )
        .expect("inflight");
    recv_attachment_progress(&progress_rx, 0);
    assert!(inflight.transfer_id() != 0);

    let mut waiting = Vec::new();
    for n in 1..=16u64 {
        let handle = core
            .start_attachment_download_with_class(
                ffi16_file_id(100 + n),
                dir.join(format!("q-wait-{n}.bin"))
                    .to_string_lossy()
                    .into_owned(),
                FfiDownloadClass::Interactive,
                FfiDownloadOrigin::Explicit,
            )
            .expect("interactive waiting within cap16");
        assert!(handle.transfer_id() != 0);
        waiting.push(handle);
    }
    let err = core
        .start_attachment_download_with_class(
            ffi16_file_id(300),
            dir.join("q-over.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::Explicit,
        )
        .err()
        .expect("17th explicit interactive must be Backpressure");
    assert!(
        matches!(err, FfiError::Backpressure { .. }),
        "queue full must map to Backpressure: {err:?}"
    );

    // AutoPrefetch 在 waiting cap 满时不抛错，而是进 deferred FIFO；返回 handle、未分配 transfer。
    let deferred = core
        .start_attachment_download_with_class(
            ffi16_file_id(301),
            dir.join("q-auto-deferred.bin")
                .to_string_lossy()
                .into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::AutoPrefetch,
        )
        .expect("auto deferred must not throw Backpressure");
    assert_eq!(deferred.transfer_id(), 0, "deferred not admitted yet");
    assert_eq!(deferred.subscription_id(), 0);
    assert_eq!(deferred.progress().received, 0);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);

    // 一个 waiting 被取消 → 空出 waiting slot → helper 自动把 deferred 准入为 waiting。
    waiting[0].cancel();
    assert_eq!(
        wait_download_result_with_timeout(&waiting[0]),
        Err(FfiError::Cancelled)
    );
    assert!(
        wait_until_secs(Duration::from_secs(2), || deferred.transfer_id() != 0),
        "cancel waiting frees slot => deferred auto admitted"
    );
    assert!(deferred.transfer_id() != 0);
    assert_eq!(
        deferred.progress().received,
        0,
        "admitted as waiting, no HTTP yet"
    );
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    deferred.cancel();
    assert_eq!(
        wait_download_result_with_timeout(&deferred),
        Err(FfiError::Cancelled)
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi16_auto_waterline_ten_images_defers_and_recovers() {
    let dir = temp_test_dir("ffi16ten");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, gate) =
        streaming_attachment_transport(vec![b"img".to_vec()], Some(3));
    install_attachment_transport(&core, transport.clone());
    let inflight = core
        .start_attachment_download_with_class(
            ffi16_file_id(400),
            dir.join("img-0.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::Explicit,
        )
        .expect("image0 inflight");
    recv_attachment_progress(&progress_rx, 0);

    let mut auto_waiting = Vec::new();
    for n in 1..=8u64 {
        let handle = core
            .start_attachment_download_with_class(
                ffi16_file_id(400 + n),
                dir.join(format!("img-{n}.bin"))
                    .to_string_lossy()
                    .into_owned(),
                FfiDownloadClass::Interactive,
                FfiDownloadOrigin::AutoPrefetch,
            )
            .expect("auto waiting <=8");
        assert!(handle.transfer_id() != 0);
        auto_waiting.push(handle);
    }
    let deferred = core
        .start_attachment_download_with_class(
            ffi16_file_id(409),
            dir.join("img-9.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::AutoPrefetch,
        )
        .expect("10th image auto deferred (no QueueFull)");
    assert_eq!(deferred.transfer_id(), 0);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);

    // 第 1 张完成并 ack → 释放 permit → 下一张自动 waiting 进入 in-flight；
    // 再取消一个 auto waiting → 空 waiting slot → deferred（第 10 张）被准入。
    gate.add_permits(1);
    recv_attachment_progress(&progress_rx, 3);
    assert_eq!(wait_download_result_with_timeout(&inflight), Ok(3));
    inflight.ack_processed();
    assert!(
        wait_until_secs(Duration::from_secs(3), || {
            transport.calls.load(Ordering::SeqCst) >= 2
        }),
        "after first image ack, waiting auto image dispatches"
    );
    auto_waiting[0].cancel();
    assert_eq!(
        wait_download_result_with_timeout(&auto_waiting[0]),
        Err(FfiError::Cancelled)
    );
    assert!(
        wait_until_secs(Duration::from_secs(2), || deferred.transfer_id() != 0),
        "10th image auto deferred admitted after waiting slot freed"
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi16_auto_prefetch_non_interactive_is_invalid_before_active_join() {
    let dir = temp_test_dir("ffi16origin");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, _gate) =
        streaming_attachment_transport(vec![b"x".to_vec()], Some(1));
    install_attachment_transport(&core, transport.clone());
    let dest = dir.join("origin-chat.bin");
    let live = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("chat attach inflight");
    recv_attachment_progress(&progress_rx, 0);

    for class in [FfiDownloadClass::ChatAttach, FfiDownloadClass::DriveBulk] {
        let err = core
            .start_attachment_download_with_class(
                T_ATTACHMENT_ID.to_owned(),
                dest.to_string_lossy().into_owned(),
                class,
                FfiDownloadOrigin::AutoPrefetch,
            )
            .err()
            .expect("AutoPrefetch+non-interactive must fail even for active key");
        assert!(
            matches!(&err, FfiError::Protocol { status: 400, code, .. } if code == "invalid_request"),
            "expected invalid_request, got {err:?}"
        );
    }
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    live.cancel();
    assert_eq!(
        wait_download_result_with_timeout(&live),
        Err(FfiError::Cancelled)
    );

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// FFI-05：commit lane 单写者 / 锁外慢盘 / postcheck-dispose 线性化
// ---------------------------------------------------------------------------

fn install_commit_block_hook(
    core: &Arc<FfiCore>,
) -> (Receiver<()>, MpscSender<()>, Arc<AtomicBool>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let entered = std::sync::Mutex::new(entered_tx);
    let release = std::sync::Mutex::new(release_rx);
    core.set_download_commit_hook_for_test(Some(Arc::new(move |_dest: &str| {
        let _ = entered.lock().expect("entered lock").send(());
        let _ = release.lock().expect("release lock").recv();
    })));
    (entered_rx, release_tx, Arc::new(AtomicBool::new(false)))
}

#[test]
fn ffi05_slow_commit_does_not_block_poll_events_or_send() {
    let dir = temp_test_dir("ffi05slow");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
        let mut upsert = ConversationUpsert::new("ffi05-c1", ConversationType::DmAgent);
        upsert.title = "ffi05".to_owned();
        guard
            .upsert_conversation(&upsert)
            .expect("upsert conversation");
    }
    let body = b"ffi05-body".to_vec();
    transport.respond_raw(body_response(&body));
    let (entered_rx, release_tx, _) = install_commit_block_hook(&core);
    let dest = dir.join("slow-commit.bin");
    let download = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start download");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("commit hook entered");

    let poll_started = Instant::now();
    let _ = core.poll_events(16);
    assert!(
        poll_started.elapsed() < Duration::from_secs(1),
        "poll_events must not wait for a slow rename/commit hook"
    );

    transport.respond_error(500, "internal_error", "send-during-blocked-commit");
    let send_started = Instant::now();
    let send_result = core.send_text(
        "ffi05-c1".to_owned(),
        "send-during-commit".to_owned(),
        "ffi05-cmid".to_owned(),
        None,
    );
    assert!(
        send_started.elapsed() < Duration::from_secs(2),
        "send_text must not block on the commit lane hook"
    );
    assert!(
        matches!(&send_result, Err(FfiError::Protocol { status: 500, .. })),
        "send should reach mocked transport and return its 500: {send_result:?}"
    );

    release_tx.send(()).expect("release commit hook");
    assert_eq!(
        wait_download_result_with_timeout(&download),
        Ok(body.len() as u64)
    );
    assert_eq!(std::fs::read(&dest).expect("read dest"), body);
    assert!(podpart_files(&dir).is_empty());
    download.ack_processed();
    core.set_download_commit_hook_for_test(None);

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi05_dispose_first_cancels_and_deletes_committed_file() {
    let dir = temp_test_dir("ffi05dispfirst");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
    }
    transport.respond_raw(body_response(b"dispose-first"));
    let (entered_rx, release_tx, _) = install_commit_block_hook(&core);
    let dest = dir.join("dispose-first.bin");
    let download = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start download");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("commit hook entered");

    // dispose 先拿 state 锁：epoch++ → waitResult 立即 Cancelled；随后放行 hook，
    // commit 即便已落盘，postcheck 在 state 锁内发现 epoch 变化 → 删目标。
    core.shutdown().expect("shutdown while commit blocked");
    assert_eq!(
        wait_download_result_with_timeout(&download),
        Err(FfiError::Cancelled),
        "dispose first must win"
    );
    release_tx.send(()).expect("release commit hook");
    assert!(
        wait_until_stable(Duration::from_secs(3), Duration::from_millis(150), || {
            !dest.exists() && podpart_files(&dir).is_empty()
        }),
        "postcheck after dispose must remove committed target and leave no .podpart"
    );
    assert!(
        !dest.exists(),
        "dispose-first stale commit must not leave file"
    );
    assert!(podpart_files(&dir).is_empty());

    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi05_logout_during_blocked_commit_cancels_and_deletes() {
    let dir = temp_test_dir("ffi05logout");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
    }
    transport.respond_raw(body_response(b"logout-first"));
    let (entered_rx, release_tx, _) = install_commit_block_hook(&core);
    let dest = dir.join("logout-first.bin");
    let download = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start download");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("commit hook entered");

    // 登出网络在 mock 下调成 500：本地登出/下载 dispose 仍必须发生（logout 文档语义）。
    transport.respond_error(500, "logout_failed", "mock logout error");
    let logout_result = core.logout();
    assert!(
        logout_result.is_err(),
        "mock logout network failure returns Err (but local dispose still runs)"
    );
    assert_eq!(
        wait_download_result_with_timeout(&download),
        Err(FfiError::Cancelled),
        "logout dispose must cancel in-flight subscription immediately"
    );
    release_tx.send(()).expect("release commit hook");
    assert!(
        wait_until_stable(Duration::from_secs(3), Duration::from_millis(150), || {
            !dest.exists() && podpart_files(&dir).is_empty()
        }),
        "logout-first stale commit must be removed after hook release"
    );
    assert!(!dest.exists());
    assert!(podpart_files(&dir).is_empty());

    core.set_download_commit_hook_for_test(None);
    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi05_finish_first_success_is_not_killed_by_later_dispose() {
    let dir = temp_test_dir("ffi05finishfirst");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
    }
    let body = b"finish-first-body".to_vec();
    transport.respond_raw(body_response(&body));
    let dest = dir.join("finish-first.bin");
    let download = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start download");
    let first = wait_download_result_with_timeout(&download);
    assert_eq!(first, Ok(body.len() as u64));
    assert_eq!(std::fs::read(&dest).expect("read dest"), body);

    // outcome 已设置（commit+postcheck 在 state 锁内完成）之后 dispose：first-win 不清掉成功。
    core.shutdown().expect("shutdown after finish");
    assert_eq!(
        wait_download_result_with_timeout(&download),
        Ok(body.len() as u64),
        "finish-first success must not be overwritten by later dispose"
    );
    assert_eq!(std::fs::read(&dest).expect("dest kept"), body);
    download.ack_processed();

    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi05_generation_change_after_commit_precheck_deletes_target() {
    let dir = temp_test_dir("ffi05genpost");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
    }
    transport.respond_raw(body_response(b"stale-after-commit"));
    let (entered_rx, release_tx, _) = install_commit_block_hook(&core);
    let dest = dir.join("gen-stale-after-commit.bin");
    let download = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start download");
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("commit hook entered");

    // 无 dispose epoch 变化，只换认证代次：postcheck 必须在 state 锁内判 stale 并删文件。
    {
        let guard = core.test_lock();
        guard.session().clear();
        guard.session().set(m4_token_record("https://pod.invalid"));
    }
    release_tx.send(()).expect("release commit hook");
    assert_eq!(
        wait_download_result_with_timeout(&download),
        Err(FfiError::Cancelled)
    );
    assert!(
        wait_until_secs(Duration::from_secs(2), || {
            !dest.exists() && podpart_files(&dir).is_empty()
        }),
        "generation postcheck failure must remove target / temp"
    );
    assert!(!dest.exists());
    assert!(podpart_files(&dir).is_empty());

    core.set_download_commit_hook_for_test(None);
    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi05_commit_lane_is_single_writer_for_concurrent_transfers() {
    let dir = temp_test_dir("ffi05single");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
    }
    // 并发 transport 不保证 response/transfer 对应；单写者测试用同一 payload，只验证串行性。
    transport.respond_raw(body_response(b"aaaa"));
    transport.respond_raw(body_response(b"aaaa"));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    {
        let active = Arc::clone(&active);
        let max_active = Arc::clone(&max_active);
        core.set_download_commit_hook_for_test(Some(Arc::new(move |_dest: &str| {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(40));
            active.fetch_sub(1, Ordering::SeqCst);
        })));
    }
    let dest1 = dir.join("single-a.bin");
    let dest2 = dir.join("single-b.bin");
    let d1 = core
        .start_attachment_download_with_class(
            ffi16_file_id(501),
            dest1.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start d1");
    let d2 = core
        .start_attachment_download_with_class(
            ffi16_file_id(502),
            dest2.to_string_lossy().into_owned(),
            FfiDownloadClass::DriveBulk,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start d2");
    assert_eq!(wait_download_result_with_timeout(&d1), Ok(4));
    assert_eq!(wait_download_result_with_timeout(&d2), Ok(4));
    assert_eq!(
        max_active.load(Ordering::SeqCst),
        1,
        "commit lane must serialize all commits (single writer)"
    );
    assert_eq!(std::fs::read(&dest1).expect("read dest1"), b"aaaa");
    assert_eq!(std::fs::read(&dest2).expect("read dest2"), b"aaaa");
    d1.ack_processed();
    d2.ack_processed();
    core.set_download_commit_hook_for_test(None);

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// task-73：review 阻断修复（ack 串线 / deferred 吸收 / cancel 竞态 / dispose 唤醒 / abort permit）
// ---------------------------------------------------------------------------

#[test]
fn task73_ack_notify_is_per_transfer_for_two_classes_out_of_order() {
    let dir = temp_test_dir("task73ack");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
    }
    for _ in 0..4 {
        transport.respond_raw(body_response(b"aaaa"));
    }
    let a_id = ffi16_file_id(701);
    let b_id = ffi16_file_id(702);
    let a2_id = ffi16_file_id(703);
    let b2_id = ffi16_file_id(704);
    let a = core
        .start_attachment_download_with_class(
            a_id.clone(),
            dir.join("ack-a.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start A ChatAttach");
    let b = core
        .start_attachment_download_with_class(
            b_id.clone(),
            dir.join("ack-b.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::DriveBulk,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start B DriveBulk");
    let a2 = core
        .start_attachment_download_with_class(
            a2_id.clone(),
            dir.join("ack-a2.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("queue A2");
    let b2 = core
        .start_attachment_download_with_class(
            b2_id.clone(),
            dir.join("ack-b2.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::DriveBulk,
            FfiDownloadOrigin::Explicit,
        )
        .expect("queue B2");
    assert_eq!(wait_download_result_with_timeout(&a), Ok(4));
    assert_eq!(wait_download_result_with_timeout(&b), Ok(4));
    assert!(
        wait_until_secs(Duration::from_secs(3), || {
            core.download_ack_waiters_for_test() == 2
        }),
        "A/B success finish_success must both be waiting on ack"
    );
    assert_eq!(transport.request_count(), 2, "only A and B in flight");

    // 乱序：先 ack B。只允许 B 的 finish_success 被唤醒；A 的仍等自己的 ack。
    b.ack_processed();
    assert!(
        wait_until_secs(Duration::from_secs(3), || transport.request_count() == 3),
        "B ack releases B permit => B2 starts"
    );
    let requests = transport.requests();
    assert!(
        requests.iter().any(|request| request.url.contains(&b2_id)),
        "B2 should dispatch on B ack"
    );
    assert!(
        !requests.iter().any(|request| request.url.contains(&a2_id)),
        "A2 must NOT dispatch when only B acked (per-transfer notify)"
    );
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        transport.request_count(),
        3,
        "no cross-talk: count remains 3 until A ack"
    );

    a.ack_processed();
    assert!(
        wait_until_secs(Duration::from_secs(3), || transport.request_count() == 4),
        "A ack releases A permit => A2 starts"
    );
    assert!(
        transport
            .requests()
            .iter()
            .any(|request| request.url.contains(&a2_id))
    );
    assert_eq!(wait_download_result_with_timeout(&a2), Ok(4));
    assert_eq!(wait_download_result_with_timeout(&b2), Ok(4));
    a2.ack_processed();
    b2.ack_processed();

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn task73_explicit_same_key_absorbs_deferred_auto_with_one_http() {
    let dir = temp_test_dir("task73absorb");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, gate) =
        streaming_attachment_transport(vec![b"hello".to_vec()], Some(5));
    install_attachment_transport(&core, transport.clone());
    let _filler = core
        .start_attachment_download_with_class(
            ffi16_file_id(800),
            dir.join("absorb-filler.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::Explicit,
        )
        .expect("filler in-flight");
    recv_attachment_progress(&progress_rx, 0);

    let mut auto_waiting = Vec::new();
    for n in 1..=8u64 {
        auto_waiting.push(
            core.start_attachment_download_with_class(
                ffi16_file_id(800 + n),
                dir.join(format!("absorb-auto-{n}.bin"))
                    .to_string_lossy()
                    .into_owned(),
                FfiDownloadClass::Interactive,
                FfiDownloadOrigin::AutoPrefetch,
            )
            .expect("auto waiting"),
        );
    }
    // d1 在队头；target 排在后面。旧实现 drain 被 d1 的 AutoPrefetchDeferred 挡住，
    // 不会触及 target，于是 explicit 先完成后再重试 target → 第二次 HTTP。
    let d1 = core
        .start_attachment_download_with_class(
            ffi16_file_id(809),
            dir.join("absorb-d1.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::AutoPrefetch,
        )
        .expect("deferred d1");
    assert_eq!(d1.transfer_id(), 0);
    let target_id = ffi16_file_id(810);
    let auto_target = core
        .start_attachment_download_with_class(
            target_id.clone(),
            dir.join("absorb-auto-target.bin")
                .to_string_lossy()
                .into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::AutoPrefetch,
        )
        .expect("deferred target auto");
    assert_eq!(auto_target.transfer_id(), 0);

    // Explicit Download/Save（ChatAttach）启动 new transfer；需吸收同 key deferred Decode，
    // auto waiter 仍得到结果但不能再发一次 HTTP。
    let explicit_target = core
        .start_attachment_download_with_class(
            target_id.clone(),
            dir.join("absorb-explicit-target.bin")
                .to_string_lossy()
                .into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("explicit target");
    assert_ne!(explicit_target.transfer_id(), 0);
    assert_eq!(
        auto_target.transfer_id(),
        explicit_target.transfer_id(),
        "same-key deferred auto must be absorbed into the explicit transfer"
    );
    assert_ne!(
        auto_target.subscription_id(),
        0,
        "absorbed auto subscription must be a real scheduler subscription"
    );
    recv_attachment_progress(&progress_rx, 0);
    assert_eq!(
        transport.calls.load(Ordering::SeqCst),
        2,
        "only filler + explicit target HTTP; absorbed auto must not add a second request"
    );

    gate.add_permits(2);
    assert_eq!(wait_download_result_with_timeout(&explicit_target), Ok(5));
    assert_eq!(wait_download_result_with_timeout(&auto_target), Ok(5));
    assert_eq!(
        std::fs::read(dir.join("absorb-explicit-target.bin")).expect("explicit dest"),
        b"hello"
    );
    assert_eq!(
        std::fs::read(dir.join("absorb-auto-target.bin")).expect("auto dest"),
        b"hello"
    );
    explicit_target.ack_processed();
    auto_target.ack_processed();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        transport.calls.load(Ordering::SeqCst),
        2,
        "after ack no deferred retry may duplicate the absorbed key"
    );
    assert_eq!(d1.transfer_id(), 0, "other deferred entry remains queued");
    let _ = auto_waiting;

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn task73_cancel_after_deferred_admission_is_not_stale_noop() {
    let dir = temp_test_dir("task73cancelrace");
    let core = m4_download_core(&dir);
    let (transport, progress_rx, _gate) =
        streaming_attachment_transport(vec![b"xy".to_vec()], Some(2));
    install_attachment_transport(&core, transport.clone());
    let _filler = core
        .start_attachment_download_with_class(
            ffi16_file_id(820),
            dir.join("cancel-filler.bin").to_string_lossy().into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::Explicit,
        )
        .expect("filler inflight");
    recv_attachment_progress(&progress_rx, 0);

    let mut waiting = Vec::new();
    for n in 1..=8u64 {
        waiting.push(
            core.start_attachment_download_with_class(
                ffi16_file_id(820 + n),
                dir.join(format!("cancel-auto-{n}.bin"))
                    .to_string_lossy()
                    .into_owned(),
                FfiDownloadClass::Interactive,
                FfiDownloadOrigin::AutoPrefetch,
            )
            .expect("auto waiting"),
        );
    }
    let target = core
        .start_attachment_download_with_class(
            ffi16_file_id(829),
            dir.join("cancel-target-deferred.bin")
                .to_string_lossy()
                .into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::AutoPrefetch,
        )
        .expect("target deferred");
    assert_eq!(target.transfer_id(), 0);

    // 在 target.cancel() 读 state 锁之前，先由 hook cancel 一个 waiting auto → drain 同步把
    // target 从 deferred 准入为 waiting subscription。若 cancel 用旧 binding_copy，它会拿
    // deferred_id→remove None→no-op；锁内重读 binding 才能取消刚准入的 subscription。
    let fired = Arc::new(AtomicBool::new(false));
    let waiting_handle = Arc::clone(&waiting[0]);
    let fired_hook = Arc::clone(&fired);
    core.set_download_cancel_before_lock_hook_for_test(Some(Arc::new(move || {
        if !fired_hook.swap(true, Ordering::SeqCst) {
            waiting_handle.cancel();
        }
    })));
    target.cancel();
    assert!(fired.load(Ordering::SeqCst), "cancel race hook should run");
    assert_ne!(
        target.transfer_id(),
        0,
        "drain admitted target during cancel's pre-lock window"
    );
    assert_eq!(
        wait_download_result_with_timeout(&target),
        Err(FfiError::Cancelled),
        "cancel must cancel newly admitted subscription, not no-op on stale deferred id"
    );
    assert_eq!(
        wait_download_result_with_timeout(&waiting[0]),
        Err(FfiError::Cancelled)
    );
    core.set_download_cancel_before_lock_hook_for_test(None);

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn task73_dispose_wakes_finish_success_waiting_on_ack() {
    let dir = temp_test_dir("task73disposeack");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
    }
    let body = b"wait-ack-body".to_vec();
    transport.respond_raw(body_response(&body));
    let dest = dir.join("wait-ack.bin");
    let download = core
        .start_attachment_download_with_class(
            T_ATTACHMENT_ID.to_owned(),
            dest.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start download");
    assert_eq!(
        wait_download_result_with_timeout(&download),
        Ok(body.len() as u64)
    );
    assert!(
        wait_until_secs(Duration::from_secs(2), || {
            core.download_ack_waiters_for_test() == 1
        }),
        "success task should be blocked waiting for ack"
    );
    core.shutdown().expect("shutdown while ack waiter blocked");
    assert!(
        wait_until_secs(Duration::from_secs(2), || {
            core.download_ack_waiters_for_test() == 0
        }),
        "dispose must notify per-transfer ack waiter and let finish_success exit"
    );
    assert_eq!(
        download.wait_result(),
        Ok(body.len() as u64),
        "finish-first outcome remains success after dispose"
    );

    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn task73_task_aborted_returns_permits_and_dispatches_next_waiting_transfer() {
    let dir = temp_test_dir("task73abort");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
    }
    transport.respond_raw(body_response(b"aaaa"));
    transport.respond_raw(body_response(b"aaaa"));
    let first = Arc::new(AtomicBool::new(true));
    let first_hook = Arc::clone(&first);
    core.set_download_commit_hook_for_test(Some(Arc::new(move |_dest: &str| {
        if first_hook.swap(false, Ordering::SeqCst) {
            panic!("task73 abort hook");
        }
    })));
    let a_dest = dir.join("abort-a.bin");
    let b_dest = dir.join("abort-b.bin");
    let a = core
        .start_attachment_download_with_class(
            ffi16_file_id(901),
            a_dest.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start A");
    let b = core
        .start_attachment_download_with_class(
            ffi16_file_id(902),
            b_dest.to_string_lossy().into_owned(),
            FfiDownloadClass::ChatAttach,
            FfiDownloadOrigin::Explicit,
        )
        .expect("queue B behind A");
    assert_eq!(
        wait_download_result_with_timeout(&a),
        Err(FfiError::Cancelled),
        "panic task aborted must wake A with Cancelled"
    );
    assert_eq!(
        wait_download_result_with_timeout(&b),
        Ok(4),
        "task_aborted must spawn permits returned by on_finished; B must run"
    );
    assert!(!a_dest.exists(), "aborted A must not write target");
    assert_eq!(std::fs::read(&b_dest).expect("B dest"), b"aaaa");
    assert!(
        !first.load(Ordering::SeqCst),
        "first commit hook should have fired"
    );
    b.ack_processed();
    core.set_download_commit_hook_for_test(None);

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn task73_task_aborted_spawns_permit_and_drains_deferred_auto() {
    let dir = temp_test_dir("task73abortdrain");
    let core = m4_download_core(&dir);
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
    }
    transport.respond_raw(body_response(b"zz"));
    transport.respond_raw(body_response(b"zz"));
    let first = Arc::new(AtomicBool::new(true));
    let first_hook = Arc::clone(&first);
    core.set_download_commit_hook_for_test(Some(Arc::new(move |_dest: &str| {
        if first_hook.swap(false, Ordering::SeqCst) {
            panic!("task73 abort drain hook");
        }
    })));
    let filler = core
        .start_attachment_download_with_class(
            ffi16_file_id(910),
            dir.join("abort-drain-filler.bin")
                .to_string_lossy()
                .into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::Explicit,
        )
        .expect("start filler in-flight");
    let mut auto_waiting = Vec::new();
    for n in 1..=8u64 {
        auto_waiting.push(
            core.start_attachment_download_with_class(
                ffi16_file_id(910 + n),
                dir.join(format!("abort-drain-auto-{n}.bin"))
                    .to_string_lossy()
                    .into_owned(),
                FfiDownloadClass::Interactive,
                FfiDownloadOrigin::AutoPrefetch,
            )
            .expect("auto waiting"),
        );
    }
    let target = core
        .start_attachment_download_with_class(
            ffi16_file_id(919),
            dir.join("abort-drain-deferred-target.bin")
                .to_string_lossy()
                .into_owned(),
            FfiDownloadClass::Interactive,
            FfiDownloadOrigin::AutoPrefetch,
        )
        .expect("deferred target");
    assert_eq!(target.transfer_id(), 0);

    assert_eq!(
        wait_download_result_with_timeout(&filler),
        Err(FfiError::Cancelled),
        "panic aborted filler must wake wait_result Cancelled"
    );
    assert!(
        wait_until_secs(Duration::from_secs(3), || transport.request_count() >= 2),
        "task_aborted must spawn the waiting auto permit returned by on_finished"
    );
    assert!(
        wait_until_secs(Duration::from_secs(3), || target.transfer_id() != 0),
        "task_aborted must drain deferred auto into the freed auto-waiting slot"
    );
    assert!(!first.load(Ordering::SeqCst));
    core.set_download_commit_hook_for_test(None);
    let _ = auto_waiting;

    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi17_sync_scheduler_round_trips_all_effect_groups_and_bumps_interface() {
    use super::dto::{FfiPendingWarm, FfiWarmStartOutcome};
    use super::sync_scheduler::{
        FfiBackfillDeferReason, FfiBackfillFailReason, FfiSyncEffect, FfiSyncFailure,
        FfiSyncFailureKind, FfiSyncJobKind, FfiSyncTrigger,
    };

    let (core, dir) = local_ffi_core("ffi17_scheduler");
    assert_eq!(FFI_INTERFACE_VERSION, 19);

    // Reset starts offline: no action, no wake.
    assert_eq!(core.sync_scheduler_next(0).action, None);
    assert_eq!(core.sync_scheduler_next(0).wake_at_ms, None);

    // Backfill action -> NotReady defer -> RefreshSucceeded promotes -> completed.
    core.sync_scheduler_on_trigger(FfiSyncTrigger::Online);
    core.sync_scheduler_enqueue_backfill("c1".to_owned(), 0, 10);
    let action = core
        .sync_scheduler_next(100)
        .action
        .expect("backfill action");
    assert_eq!(action.kind, FfiSyncJobKind::Backfill);
    assert_eq!(action.conversation_id, "c1");
    assert_eq!(
        (action.after_seq, action.until_seq, action.limit),
        (0, 10, 100)
    );
    assert_eq!((action.round, action.attempt), (1, 1));
    assert_eq!(action.generation, None);

    let effects = core.sync_scheduler_report_backfill_error(
        action.job_id,
        100,
        FfiSyncFailure {
            kind: FfiSyncFailureKind::NotReady,
            http_status: None,
            retryable: None,
            code: Some("warming".to_owned()),
        },
    );
    assert!(matches!(
        &effects[0],
        FfiSyncEffect::BackfillDeferred { conversation_id, reason: FfiBackfillDeferReason::NotReady, code: Some(code) }
            if conversation_id == "c1" && code == "warming"
    ));
    assert_eq!(core.sync_scheduler_next(100).action, None);

    core.sync_scheduler_on_trigger(FfiSyncTrigger::RefreshSucceeded);
    let action = core
        .sync_scheduler_next(101)
        .action
        .expect("promoted action");
    assert_eq!((action.round, action.attempt), (1, 1));
    let effects = core.sync_scheduler_report_backfill(
        action.job_id,
        102,
        FfiBackfillResult {
            fetched: 2,
            applied: 2,
            last_seq: 10,
            complete: true,
        },
    );
    assert!(matches!(
        &effects[0],
        FfiSyncEffect::BackfillCompleted { conversation_id, rounds: 1, fetched: 2, applied: 2, last_seq: 10 }
            if conversation_id == "c1"
    ));

    // Warm candidate -> NotReady timer (500ms) -> Online clears it immediately -> success.
    core.sync_scheduler_update_warm_candidates(vec![FfiPendingWarm {
        conversation_id: "w1".to_owned(),
        target_seq: 10,
        generation: 7,
        server_retained_from_seq: None,
        remote_has_more: None,
        updated_at: 0,
    }]);
    core.sync_scheduler_hint_warm_start("w1".to_owned(), true);
    let warm = core.sync_scheduler_next(200).action.expect("warm action");
    assert_eq!(warm.kind, FfiSyncJobKind::WarmStart);
    assert_eq!(warm.generation, Some(7));
    assert_eq!((warm.round, warm.attempt, warm.limit), (0, 0, 0));
    let effects = core.sync_scheduler_report_warm_error(
        warm.job_id,
        200,
        FfiSyncFailure {
            kind: FfiSyncFailureKind::NotReady,
            http_status: None,
            retryable: None,
            code: None,
        },
    );
    assert!(effects.is_empty());
    let poll = core.sync_scheduler_next(699);
    assert!(poll.action.is_none());
    assert_eq!(poll.wake_at_ms, Some(700));
    core.sync_scheduler_on_trigger(FfiSyncTrigger::Online);
    let warm = core
        .sync_scheduler_next(201)
        .action
        .expect("notready cleared action");
    assert_eq!(warm.generation, Some(7));
    let effects = core.sync_scheduler_report_warm(
        warm.job_id,
        201,
        FfiWarmStartOutcome {
            conversation_id: "w1".to_owned(),
            fetched: 1,
            applied: 1,
            head_seq: Some(10),
            last_seq: 10,
            recv_seq: 10,
            synced_seq: 10,
            local_floor_seq: 0,
            stale: false,
        },
    );
    assert!(matches!(
        &effects[0],
        FfiSyncEffect::WarmCompleted { conversation_id, fetched: 1, applied: 1, last_seq: 10 }
            if conversation_id == "w1"
    ));

    // New generation -> terminal -> no action; then reset clears everything and shutdown auto-resets.
    core.sync_scheduler_update_warm_candidates(vec![FfiPendingWarm {
        conversation_id: "w1".to_owned(),
        target_seq: 10,
        generation: 8,
        server_retained_from_seq: None,
        remote_has_more: None,
        updated_at: 0,
    }]);
    let warm = core
        .sync_scheduler_next(300)
        .action
        .expect("new generation action");
    assert_eq!(warm.generation, Some(8));
    let effects = core.sync_scheduler_report_warm_error(
        warm.job_id,
        300,
        FfiSyncFailure {
            kind: FfiSyncFailureKind::Protocol,
            http_status: Some(404),
            retryable: Some(false),
            code: Some("conversation_not_found".to_owned()),
        },
    );
    assert!(matches!(
        &effects[0],
        FfiSyncEffect::WarmTerminal { conversation_id, generation: 8, code: Some(code) }
            if conversation_id == "w1" && code == "conversation_not_found"
    ));
    assert_eq!(core.sync_scheduler_next(300).action, None);
    // A fatal terminal backfill still reports BackfillFailed, and reset makes old jobs no-ops.
    core.sync_scheduler_enqueue_backfill("c2".to_owned(), 0, 10);
    let action = core
        .sync_scheduler_next(301)
        .action
        .expect("c2 backfill action");
    let effects = core.sync_scheduler_report_backfill_error(
        action.job_id,
        301,
        FfiSyncFailure {
            kind: FfiSyncFailureKind::Protocol,
            http_status: Some(400),
            retryable: Some(false),
            code: Some("bad_request".to_owned()),
        },
    );
    assert!(matches!(
        &effects[0],
        FfiSyncEffect::BackfillFailed { conversation_id, reason: FfiBackfillFailReason::Fatal, code: Some(code) }
            if conversation_id == "c2" && code == "bad_request"
    ));
    core.sync_scheduler_reset();
    let poll = core.sync_scheduler_next(301);
    assert!(poll.action.is_none());
    assert!(poll.wake_at_ms.is_none());
    core.sync_scheduler_on_trigger(FfiSyncTrigger::Online);
    core.sync_scheduler_enqueue_backfill("c3".to_owned(), 0, 10);
    let action = core
        .sync_scheduler_next(302)
        .action
        .expect("post-reset action");
    assert!(action.job_id > warm.job_id);
    // shutdown auto-reset: state is gone and next is empty.
    core.shutdown().expect("shutdown");
    assert_eq!(core.sync_scheduler_next(302).action, None);

    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

fn ffi19_message(
    id: &str,
    conv: &str,
    seq: i64,
    sender_kind: &str,
    reply: Option<(&str, i64)>,
) -> serde_json::Value {
    let mut value = serde_json::json!({
        "messageId": id,
        "conversationId": conv,
        "seq": seq,
        "sender": if sender_kind == "system" { serde_json::json!({"kind":"system"}) } else { serde_json::json!({"kind": sender_kind, "id": "a1"}) },
        "text": format!("text-{id}"),
        "at": 1_766_580_000_000_i64 + seq,
        "attachments": [],
        "mentions": []
    });
    if let Some((target, target_seq)) = reply {
        value["replyTo"] = serde_json::json!({"messageId": target, "seq": target_seq});
    }
    value
}

#[test]
fn ffi19_pin_mute_setters_emit_pref_then_changed_and_preserve_canonical_order() {
    let (core, dir) = local_ffi_core("ffi19prefs");
    {
        let mut guard = core.test_lock();
        seed_ffi_conversation(&mut guard, "c1");
        seed_ffi_conversation(&mut guard, "c2");
    }
    let _ = core.poll_events(64);
    core.set_conversation_pinned("c1".to_owned(), true, 100)
        .expect("pin c1");
    let events = core.poll_events(64);
    let pref = events.iter().position(|e| matches!(e, FfiEvent::ConversationPreferenceChanged { conversation_id, pinned_at: Some(100), muted: false } if conversation_id == "c1")).expect("pin pref event");
    let changed = events
        .iter()
        .position(|e| matches!(e, FfiEvent::ConversationsChanged { .. }))
        .expect("pin changed event");
    assert!(
        pref < changed,
        "pref must precede ConversationsChanged: {events:?}"
    );
    let visible = core.conversations(10).expect("conversations");
    assert_eq!(visible[0].conversation_id, "c1");
    assert_eq!(visible[0].pinned_at, Some(100));
    // 幂等 pin 不 bump。
    core.set_conversation_pinned("c1".to_owned(), true, 999)
        .expect("idempotent pin");
    let _ = core.poll_events(64);
    let visible = core
        .conversations(10)
        .expect("conversations after idempotent pin");
    assert_eq!(visible[0].pinned_at, Some(100));
    // mute c2 -> pref(muted=true) then changed; summary muted true；幂等同值仍发事件。
    core.set_conversation_muted("c2".to_owned(), true)
        .expect("mute c2");
    let events = core.poll_events(64);
    assert!(events.iter().any(|e| matches!(e, FfiEvent::ConversationPreferenceChanged { conversation_id, pinned_at: None, muted: true } if conversation_id == "c2")), "mute pref: {events:?}");
    let c2 = core
        .conversations(10)
        .expect("conversations")
        .into_iter()
        .find(|c| c.conversation_id == "c2")
        .expect("c2");
    assert!(c2.muted);
    assert_eq!(c2.unread_count, 0);
    core.set_conversation_muted("c2".to_owned(), true)
        .expect("idempotent mute");
    let events = core.poll_events(64);
    assert!(events.iter().any(|e| matches!(e, FfiEvent::ConversationPreferenceChanged { conversation_id, muted: true, .. } if conversation_id == "c2")));
    assert!(
        core.set_conversation_pinned("pod_system".to_owned(), true, 1)
            .is_err()
    );
    assert!(
        core.set_conversation_muted("pod_system".to_owned(), true)
            .is_err()
    );
    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ffi19_context_window_two_phase_and_message_reply_seq_roundtrip() {
    let (core, dir) = local_ffi_core("ffi19ctx");
    let transport = Arc::new(MemoryTransport::new());
    {
        let mut guard = core.test_lock();
        guard
            .install_transport(transport.clone() as Arc<dyn HttpTransport>)
            .expect("install transport");
        guard.session().set(m4_token_record("https://pod.invalid"));
        seed_ffi_conversation(&mut guard, "c1");
    }
    let _ = core.poll_events(64);
    transport.respond_ok(serde_json::json!({
        "conversationId": "c1",
        "messages": [
            ffi19_message("m1", "c1", 1, "account", None),
            ffi19_message("m2", "c1", 2, "agent", Some(("m1", 1)))
        ],
        "lastSeq": 2
    }));
    transport.respond_ok(serde_json::json!({
        "conversationId": "c1",
        "messages": [ffi19_message("m3", "c1", 3, "account", None)],
        "lastSeq": 3
    }));
    let window = core
        .read_message_context("c1".to_owned(), "m2".to_owned(), 2, 50)
        .expect("read context sync FFI");
    assert!(window.target_found);
    assert!(window.after_loaded);
    assert_eq!(window.after_error_code, None);
    assert_eq!(
        window.messages.iter().map(|m| m.seq).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    let target = window.messages.iter().find(|m| m.seq == 2).expect("target");
    assert_eq!(target.message_id, "m2");
    assert_eq!(target.sender.kind, "agent");
    assert_eq!(target.reply_to_id.as_deref(), Some("m1"));
    assert_eq!(target.reply_to_seq, Some(1));
    assert!(!target.is_mine);
    let requests = transport.take_requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].url.contains("beforeSeq=3"));
    assert!(requests[1].url.contains("afterSeq=2"));
    // FfiMessage.reply_to_seq 投影（不是通知/摘要）。
    let source: Message =
        serde_json::from_value(ffi19_message("m9", "c1", 9, "account", Some(("m1", 1))))
            .expect("message dto");
    {
        let mut guard = core.test_lock();
        guard
            .apply_sync_event(SyncEvent::MessageAppended {
                conversation_id: "c1".to_owned(),
                message: source,
                replay: false,
            })
            .expect("seed m9");
    }
    let page = core
        .messages_latest("c1".to_owned(), 50)
        .expect("latest ffi page");
    let m9 = page
        .messages
        .iter()
        .find(|m| m.message_id.as_deref() == Some("m9"))
        .expect("m9 ffi message");
    assert_eq!(m9.reply_to_id.as_deref(), Some("m1"));
    assert_eq!(m9.reply_to_seq, Some(1));
    core.shutdown().expect("shutdown");
    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}
