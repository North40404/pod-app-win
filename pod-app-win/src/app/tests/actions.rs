//! task-58：点击发送的 app 层守卫回归（与 `PodApp::send_draft` 共用 `send_draft_decision`）。
//! 发送键始终可点；空文本/未Ready/发送中都不应产生任何入队副作用。

use super::super::actions::{SendDraftDecision, send_draft_decision};
use crate::attachment_send::{UploadItemState, UploadItemView, attachment_send_gate};

fn uploading_item() -> UploadItemView {
    UploadItemView {
        upload_id: 1,
        view_id: crate::view::view_id("c1"),
        protocol_id: "c1".to_owned(),
        display_name: "报告.txt".to_owned(),
        total_bytes: 100,
        bytes_sent: 0,
        state: UploadItemState::Uploading,
        attachment: None,
        expires_at_ms: None,
        attempt: 1,
        error_code: None,
        error_message: None,
        retryable: false,
    }
}

#[test]
fn send_draft_guard_empty_text_is_noop_without_notice_or_enqueue() {
    assert_eq!(
        send_draft_decision("", 0, false, false, None, 0),
        SendDraftDecision::NoOp,
        "空文本 + 无 Ready 附件：静默 no-op（无 notice、无入队）"
    );
    assert_eq!(
        send_draft_decision("  \n\t ", 0, false, false, None, 0),
        SendDraftDecision::NoOp,
        "纯空白与空文本同判"
    );
    // 旧顺序：空文本前置 no-op 优先于 Pod系统/门 Blocked（不产生 notice，也不发送）。
    assert_eq!(
        send_draft_decision(
            "",
            0,
            false,
            false,
            Some("附件仍在上传，全部就绪后才能发送"),
            0
        ),
        SendDraftDecision::NoOp,
        "空文本 no-op 优先，不因 gate Blocked 给 notice"
    );
}

#[test]
fn send_draft_guard_unready_attachment_returns_gate_reason_notice() {
    let gate = attachment_send_gate(&[uploading_item()], 1_000);
    assert!(
        !gate.can_send("你好", 0),
        "未 Ready 时旧键盘 can_send 门为 false"
    );
    let reason = gate.block_reason().expect("上传中应给出 gate block reason");
    assert_eq!(reason, "附件仍在上传，全部就绪后才能发送");
    let decision = send_draft_decision(
        "你好",
        gate.ready_attachments().len(),
        false,
        false,
        Some(reason),
        0,
    );
    assert_eq!(
        decision,
        SendDraftDecision::Notice("附件仍在上传，全部就绪后才能发送"),
        "发送键可点 → send_draft 应对未 Ready 附件 set_notice(reason) 且不入队"
    );
}

#[test]
fn send_draft_guard_in_flight_click_is_noop_and_does_not_duplicate_enqueue() {
    assert_eq!(
        send_draft_decision("你好", 0, false, false, None, 1),
        SendDraftDecision::NoOp,
        "send_in_flight=1：点击发送不再入队（旧 in-flight 守卫）"
    );
    assert_eq!(
        send_draft_decision("你好", 0, false, false, None, 3),
        SendDraftDecision::NoOp,
    );
    assert_eq!(
        send_draft_decision("你好", 0, false, false, None, 0),
        SendDraftDecision::Proceed,
        "无阻塞且不在飞：唯一允许进入入队路径的 Proceed"
    );
}

/// task-115：actions.rs 的 mark_read_selected 入口守卫（transient quote jump → 不 markRead）。
#[test]
fn quote_jump_blocks_mark_read_action_path() {
    use super::super::actions::quote_jump_blocks_mark_read;
    assert!(quote_jump_blocks_mark_read(true));
    assert!(!quote_jump_blocks_mark_read(false));
}

/// task-126：消息「复制文本」动作——非空白原文写系统剪贴板（egui OutputCommand::CopyText，
/// 由 eframe 后端落地），并返回可见提示「已复制」；空白不写、无提示。复制值保持 message.text
/// 原样（含换行/星号；不含 quote/sender/time 由 UI 层只传 text 保证）。
#[test]
fn copy_message_text_action_writes_exact_clipboard_and_copied_notice() {
    use super::super::actions::copy_message_text_action;
    let ctx = egui::Context::default();
    let text = "第一行原文\n第二行 **保留星号**";
    assert_eq!(
        copy_message_text_action(&ctx, text),
        Some("已复制"),
        "非空白文本→写剪贴板并返回可见提示已复制"
    );
    let output = ctx.run_ui(egui::RawInput::default(), |_ui| {});
    let copied: Vec<&str> = output
        .platform_output
        .commands
        .iter()
        .filter_map(|command| match command {
            egui::OutputCommand::CopyText(value) => Some(value.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        copied,
        vec![text],
        "剪贴板写入值必须精确等于 message.text 原文"
    );
    output.drop_without_applying_deltas();

    assert_eq!(
        copy_message_text_action(&ctx, " \n\t "),
        None,
        "空白不得复制/提示"
    );
    let output = ctx.run_ui(egui::RawInput::default(), |_ui| {});
    assert!(
        !output
            .platform_output
            .commands
            .iter()
            .any(|command| matches!(command, egui::OutputCommand::CopyText(_))),
        "空白文本不得产生 CopyText 命令"
    );
    output.drop_without_applying_deltas();
}
