//! SSE 帧解析测试（草案 §5.2 的 7 类帧 + 前向兼容）。
//!
//! 数据来源：`sse/01-frames.json`（黄金帧）与 `sse/02-reconnect-since.json`
//! （补发帧）；`$now` 由 [`pod_core::protocol::fixtures::expand_now`] 展开。
//! 另覆盖未知 `kind`、未知 `closed.reason`、非法 JSON、`data:` 行与心跳行。

#![forbid(unsafe_code)]

use std::collections::BTreeSet;

use pod_core::protocol::KNOWN_FRAME_KINDS;
use pod_core::protocol::fixtures::{Fixtures, expand_now};
use pod_core::protocol::frames::{
    ClosedReason, FORBIDDEN_SSE_LINE_PREFIXES, Frame, FrameParseError, ReconnectPolicy,
    SSE_DATA_PREFIX, SSE_FRAME_SEPARATOR, SSE_HEARTBEAT_PREFIX, is_heartbeat_line, parse_data_line,
    parse_frame,
};
use pod_core::protocol::types::{MemberKind, Role, SenderKind};

/// 固定基准时间（fixtures 中 `$now` 的展开值；与 auth/01 的 `materials.canonicalLogin.at` 一致）。
const NOW_MS: i64 = 1_766_580_000_000;

fn load() -> Fixtures {
    Fixtures::load().unwrap_or_else(|err| panic!("fixtures 加载失败：{err}"))
}

/// 判断 fixtures 里的「期望帧」是否为完整线格式帧。
///
/// fixtures 的 `frames[]` 混合了真实样例与「部分匹配/汇总帧」糖（README §4），
/// 后者（如 `{"kind":"message","count":500,...}`）不能当线格式解析。
fn is_complete_wire_frame(kind: &str, value: &serde_json::Value) -> bool {
    let has = |key: &str| value.get(key).is_some();
    match kind {
        "hello" => [
            "protocol",
            "role",
            "accountId",
            "deviceId",
            "rev",
            "serverTime",
            "replaying",
            "replayMax",
        ]
        .iter()
        .all(|key| has(key)),
        "message" => {
            has("conversationId")
                && !has("count")
                && value
                    .get("message")
                    .and_then(serde_json::Value::as_object)
                    .is_some_and(|message| {
                        message.contains_key("messageId")
                            && message.contains_key("sender")
                            && message.contains_key("at")
                    })
        }
        "read" => ["conversationId", "readSeq", "deviceId", "at"]
            .iter()
            .all(|key| has(key)),
        "typing" => ["conversationId", "member", "state", "expiresAt"]
            .iter()
            .all(|key| has(key)),
        "state" => has("rev") && has("reason"),
        "closed" => has("reason"),
        "friend" => has("sub") && has("at"),
        "device_request" => [
            "event",
            "requestId",
            "state",
            "deviceId",
            "newDevicePubkey",
            "fingerprint",
            "roles",
            "expiresAt",
            "serverTime",
        ]
        .iter()
        .all(|key| has(key)),
        _ => false,
    }
}

#[test]
fn wire_constants_match_frozen_contract() {
    assert_eq!(SSE_DATA_PREFIX, "data:");
    assert_eq!(SSE_HEARTBEAT_PREFIX, ':');
    assert_eq!(SSE_FRAME_SEPARATOR, "\n\n");
    assert_eq!(FORBIDDEN_SSE_LINE_PREFIXES, ["event:", "id:", "retry:"]);
    assert_eq!(KNOWN_FRAME_KINDS.len(), 8);
    assert!(
        KNOWN_FRAME_KINDS.contains(&"friend"),
        "R1 解析器必须容忍 friend"
    );
    assert!(KNOWN_FRAME_KINDS.contains(&"device_request"));
}

#[test]
fn parses_all_golden_frames_from_fixtures() {
    let fixtures = load();
    let mut parsed = 0_usize;
    let mut kinds = BTreeSet::new();

    for pack_name in ["sse/01-frames", "sse/02-reconnect-since"] {
        let pack = fixtures
            .pack(pack_name)
            .unwrap_or_else(|| panic!("缺少 pack：{pack_name}"));
        for case in &pack.cases {
            for sample in case.frame_samples() {
                let Some(kind) = sample.get("kind").and_then(serde_json::Value::as_str) else {
                    // 心跳/注释行样例（{"raw":": keep-alive"}）没有 kind，跳过。
                    continue;
                };
                assert!(
                    KNOWN_FRAME_KINDS.contains(&kind),
                    "{}：出现未知帧 kind {kind}",
                    case.name
                );
                if kind == "device_request" {
                    assert!(
                        sample.get("code").is_none(),
                        "{}：device_request 黄金帧不得再携带已移除的 code 字段",
                        case.name
                    );
                }
                if !is_complete_wire_frame(kind, sample) {
                    // 汇总/部分匹配糖：不是线格式帧，跳过严格解析。
                    continue;
                }
                let expanded = expand_now(sample, NOW_MS);
                let json = serde_json::to_string(&expanded).expect("帧序列化失败");
                let frame = parse_frame(&json)
                    .unwrap_or_else(|err| panic!("{}（{kind}）解析失败：{err}", case.name));
                assert_eq!(frame.kind(), kind, "{}：kind 不一致", case.name);
                assert!(frame.is_known());
                kinds.insert(kind.to_owned());
                parsed += 1;
            }
        }
    }

    assert!(parsed >= 12, "黄金帧解析数量不足：{parsed}");
    for required in [
        "hello", "message", "read", "typing", "state", "closed", "friend",
    ] {
        assert!(kinds.contains(required), "未覆盖帧类型：{required}");
    }
}

#[test]
fn decodes_hello_and_message_fields() {
    let fixtures = load();
    let sse = fixtures.pack("sse/01-frames").expect("缺少 sse/01-frames");

    let hello_case = sse.case("hello-harness").expect("缺少 hello-harness");
    let hello_sample = expand_now(&hello_case.frames[0], NOW_MS);
    let frame: Frame = serde_json::from_value(hello_sample)
        .unwrap_or_else(|err| panic!("hello 帧解析失败：{err}"));
    match frame {
        Frame::Hello {
            protocol,
            role,
            account_id,
            device_id,
            rev,
            server_time,
            replaying,
            replay_max,
            harness_id,
            agents,
            heartbeat_interval_sec,
            offline_after_sec,
        } => {
            assert_eq!(protocol, 4);
            assert_eq!(role, Role::Harness);
            assert_eq!(account_id, "acc0000000001");
            assert_eq!(device_id, "d3");
            assert_eq!(rev, 100);
            assert_eq!(server_time, NOW_MS);
            assert!(!replaying);
            assert_eq!(replay_max, 500);
            assert_eq!(harness_id.as_deref(), Some("h1"));
            let agents = agents.expect("harness hello 必须带 agents[]");
            assert_eq!(agents.len(), 2);
            assert_eq!(agents[0].agent_id, "a1");
            assert_eq!(heartbeat_interval_sec, Some(30));
            assert_eq!(offline_after_sec, Some(90));
        }
        other => panic!("期望 hello 帧，实际 {other:?}"),
    }

    let message_case = sse.case("message-realtime").expect("缺少 message-realtime");
    let message_frame: Frame = serde_json::from_value(expand_now(&message_case.frames[0], NOW_MS))
        .unwrap_or_else(|err| panic!("message 帧解析失败：{err}"));
    match message_frame {
        Frame::Message {
            conversation_id,
            message,
        } => {
            assert_eq!(conversation_id, "c1");
            assert_eq!(message.message_id, "m8");
            assert_eq!(message.conversation_id, "c1");
            assert_eq!(message.seq, 4);
            assert_eq!(message.sender.kind, SenderKind::Account);
            assert_eq!(message.sender.id.as_deref(), Some("acc0000000002"));
            assert_eq!(message.at, NOW_MS);
            assert!(message.attachments.is_empty());
            assert!(message.mentions.is_empty());
        }
        other => panic!("期望 message 帧，实际 {other:?}"),
    }

    let typing_case = sse.case("typing-start").expect("缺少 typing-start");
    let typing_frame: Frame = serde_json::from_value(expand_now(&typing_case.frames[0], NOW_MS))
        .unwrap_or_else(|err| panic!("typing 帧解析失败：{err}"));
    match typing_frame {
        Frame::Typing {
            conversation_id,
            member,
            expires_at,
            ..
        } => {
            assert_eq!(conversation_id, "c1");
            assert_eq!(member.kind, MemberKind::Account);
            assert_eq!(member.id, "acc0000000002");
            assert_eq!(expires_at, NOW_MS + 5_000);
        }
        other => panic!("期望 typing 帧，实际 {other:?}"),
    }
}

#[test]
fn unknown_frame_kind_is_ignored_not_panicked() {
    let frame = parse_frame(r#"{"kind":"future_frame","payload":{"x":1}}"#)
        .expect("未知 kind 不得解析失败");
    assert_eq!(frame.kind(), "unknown");
    assert!(!frame.is_known());
    assert!(matches!(frame, Frame::Unknown));
}

#[test]
fn unknown_closed_reason_is_preserved_and_treated_terminal() {
    let frame = parse_frame(r#"{"kind":"closed","reason":"future_reason","retryAfterMs":10}"#)
        .expect("未知 closed.reason 不得解析失败");
    let Frame::Closed {
        reason,
        retry_after_ms,
    } = frame
    else {
        panic!("期望 closed 帧");
    };
    assert_eq!(reason, ClosedReason::Unknown("future_reason".to_owned()));
    assert_eq!(reason.as_str(), "future_reason");
    assert!(!reason.is_known());
    assert_eq!(retry_after_ms, Some(10));
    assert_eq!(reason.reconnect_policy(), ReconnectPolicy::Terminal);
}

#[test]
fn closed_reason_policies_match_core_02() {
    assert_eq!(
        ClosedReason::from_wire("token_rotated").reconnect_policy(),
        ReconnectPolicy::ReconnectIfNewToken
    );
    assert_eq!(
        ClosedReason::from_wire("token_replaced").reconnect_policy(),
        ReconnectPolicy::ReconnectIfNewToken
    );
    for reason in ["slow_consumer", "connection_limit", "server_shutdown"] {
        assert_eq!(
            ClosedReason::from_wire(reason).reconnect_policy(),
            ReconnectPolicy::Backoff,
            "{reason} 应退避重连"
        );
    }
    for reason in [
        "banned",
        "account_deleted",
        "device_revoked",
        "token_revoked",
        "password_changed",
        "account_recovered",
        "logout",
        "harness_deleted",
    ] {
        assert_eq!(
            ClosedReason::from_wire(reason).reconnect_policy(),
            ReconnectPolicy::Terminal,
            "{reason} 应为终态"
        );
    }
}

#[test]
fn malformed_json_is_an_error() {
    let err = parse_frame("{not json").expect_err("非法 JSON 必须失败");
    assert!(matches!(err, FrameParseError::Json(_)));
}

#[test]
fn parses_data_lines_and_ignores_heartbeat() {
    let frame = parse_data_line(r#"data: {"kind":"state","rev":101,"reason":"rev_changed"}"#)
        .expect("data 行应可解析");
    assert!(matches!(frame, Frame::State { rev: 101, .. }));

    // 容忍尾部 CR（跨 chunk / CRLF 行结束）
    let frame = parse_data_line("data: {\"kind\":\"closed\",\"reason\":\"logout\"}\r")
        .expect("CR 结尾的 data 行应可解析");
    assert_eq!(frame.kind(), "closed");

    assert!(is_heartbeat_line(": keep-alive"));
    assert!(is_heartbeat_line("  : keep-alive"));
    assert!(parse_data_line(": keep-alive").is_err());
    assert!(parse_data_line("").is_err());
}

#[test]
fn frame_and_closed_enums_cover_fixture_contract() {
    let fixtures = load();
    let sse = fixtures.pack("sse/01-frames").expect("缺少 sse/01-frames");

    let closed_reasons = sse.raw_array("closedReasons");
    assert_eq!(closed_reasons.len(), 13, "closed.reason 必须为 13 项");
    for value in closed_reasons {
        let raw = value.as_str().expect("closedReasons 元素必须是字符串");
        let reason = ClosedReason::from_wire(raw);
        assert!(
            reason.is_known(),
            "fixtures 枚举未覆盖 closed.reason：{raw}"
        );
        assert_eq!(reason.as_str(), raw);
    }

    let friend_subs = sse.raw_array("friendSubs");
    assert_eq!(friend_subs.len(), 8, "friend.sub 必须为 8 项");
    for value in friend_subs {
        let raw = value.as_str().expect("friendSubs 元素必须是字符串");
        let sub = pod_core::protocol::frames::FriendSub::from_wire(raw);
        assert!(sub.is_known(), "fixtures 枚举未覆盖 friend.sub：{raw}");
        assert_eq!(sub.as_str(), raw);
    }
}
