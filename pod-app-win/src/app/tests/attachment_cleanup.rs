//! task-63：附件清理 preview/cleanup 的纯 reducer 回归（不启动 GUI/worker）。
//! 覆盖：默认 7 天外、preview usage 校准（usage 含 pending，不拿它和 attached buckets 求和）、
//! 成功用响应 removedFiles/removedBytes/usage、失败保留错误、取消/过期回包忽略。
#![allow(clippy::field_reassign_with_default)]

use super::super::state::{
    AttachmentCleanupDialog, AttachmentCleanupPhase, AttachmentCleanupScope,
    attachment_cleanup_bucket_amount, attachment_cleanup_usage_line,
};
use super::super::worker_event_reducer::{SessionViewState, UiEffect, reduce_worker_event};
use crate::attachment_send::format_bytes;
use crate::worker::WorkerEvent;
use pod_core::net::{
    ATTACHMENT_CLEANUP_SCOPES, AttachmentCleanupBucket, AttachmentCleanupPreview,
    AttachmentCleanupResult, AttachmentUsage,
};

fn usage(used_bytes: i64, quota_bytes: i64, file_count: i64) -> AttachmentUsage {
    AttachmentUsage {
        used_bytes,
        quota_bytes,
        file_count,
    }
}

fn preview() -> AttachmentCleanupPreview {
    AttachmentCleanupPreview {
        cutoff_at: 1_797_000_000_000,
        buckets: vec![
            AttachmentCleanupBucket {
                scope: "older_than_7d".to_owned(),
                file_count: 2,
                bytes: 12_345,
            },
            AttachmentCleanupBucket {
                scope: "within_7d".to_owned(),
                file_count: 1,
                bytes: 678,
            },
            AttachmentCleanupBucket {
                scope: "all".to_owned(),
                file_count: 3,
                bytes: 13_023,
            },
        ],
        // 含 pending：used 14,000 > all bucket 13,023；UI 不得断言二者相等。
        usage: usage(14_000, 1_073_741_824, 4),
    }
}

fn notice_text(effects: &[UiEffect]) -> Option<&str> {
    effects.iter().find_map(|effect| match effect {
        UiEffect::Notice { text, .. } => Some(text.as_str()),
        _ => None,
    })
}

#[test]
fn attachment_cleanup_scope_tokens_and_usage_line_match_contract() {
    assert_eq!(
        AttachmentCleanupScope::ALL.map(AttachmentCleanupScope::token),
        ATTACHMENT_CLEANUP_SCOPES,
        "scope token 必须严格匹配 server 契约"
    );
    assert_eq!(
        AttachmentCleanupScope::ALL.map(AttachmentCleanupScope::label),
        ["7 天外", "7 天内", "全部"]
    );
    let preview = preview();
    assert_eq!(
        attachment_cleanup_bucket_amount(&preview, AttachmentCleanupScope::OlderThan7d),
        super::super::state::AttachmentCleanupBucketAmount {
            file_count: 2,
            bytes: 12_345,
        }
    );
    assert_eq!(
        attachment_cleanup_bucket_amount(&preview, AttachmentCleanupScope::Within7d).bytes,
        678
    );
    assert_eq!(
        attachment_cleanup_bucket_amount(&preview, AttachmentCleanupScope::All).file_count,
        3
    );
    assert_eq!(
        attachment_cleanup_usage_line(&preview.usage),
        format!(
            "已用 {} / 配额 {}",
            format_bytes(14_000),
            format_bytes(1_073_741_824)
        ),
        "设置行读 usage（含 pending）而非 buckets"
    );
    assert!(
        attachment_cleanup_usage_line(&AttachmentUsage::default()).contains("读取中或暂不可用"),
        "quota 未读到（<=0）时显示占位，不伪装为 0 配额"
    );
}

#[test]
fn attachment_cleanup_preview_defaults_to_older_than_7d_and_calibrates_usage() {
    let mut state = SessionViewState::default();
    state.frame_time = 5.5;
    state.attachment_uploads.usage = usage(1, 100, 1);
    state.attachment_cleanup = Some(AttachmentCleanupDialog::loading_preview(Some(41)));
    let preview = preview();
    let expected_usage = preview.usage.clone();
    let effects = reduce_worker_event(
        &mut state,
        41,
        WorkerEvent::AttachmentCleanupPreview(Ok(preview.clone())),
    );
    assert!(
        effects.is_empty(),
        "preview 到包不产生副作用（不自动 submit）"
    );
    let dialog = state.attachment_cleanup.as_ref().expect("弹窗保持");
    assert_eq!(dialog.phase, AttachmentCleanupPhase::Selecting);
    assert_eq!(
        dialog.scope,
        AttachmentCleanupScope::OlderThan7d,
        "默认 7 天外"
    );
    assert_eq!(dialog.preview.as_ref(), Some(&preview));
    assert_eq!(dialog.preview_request, None);
    assert_eq!(dialog.selected_bucket().file_count, 2);
    assert_eq!(dialog.selected_bucket().bytes, 12_345);
    assert_eq!(
        state.attachment_uploads.usage, expected_usage,
        "preview 响应 usage 应校准设置里的已用/配额"
    );
    assert_ne!(
        state.attachment_uploads.usage.used_bytes,
        i64::try_from(dialog.selected_bucket().bytes).unwrap(),
        "usage 含 pending，不可与 attached-only bucket 求和/等同"
    );
}

#[test]
fn attachment_cleanup_preview_failure_stays_in_dialog_and_keeps_usage() {
    let mut state = SessionViewState::default();
    state.attachment_uploads.usage = usage(900, 10_000, 2);
    state.attachment_cleanup = Some(AttachmentCleanupDialog::loading_preview(Some(42)));
    let effects = reduce_worker_event(
        &mut state,
        42,
        WorkerEvent::AttachmentCleanupPreview(Err("获取清理预览失败：network down".to_owned())),
    );
    assert!(effects.is_empty());
    let dialog = state
        .attachment_cleanup
        .as_ref()
        .expect("错误弹窗保留可重试");
    assert_eq!(
        dialog.phase,
        AttachmentCleanupPhase::PreviewError("获取清理预览失败：network down".to_owned())
    );
    assert!(dialog.preview.is_none());
    assert_eq!(dialog.preview_request, None);
    assert_eq!(state.attachment_uploads.usage, usage(900, 10_000, 2));
}

#[test]
fn attachment_cleanup_success_uses_response_removed_bytes_and_usage() {
    let mut state = SessionViewState::default();
    state.frame_time = 12.5;
    state.attachment_cleanup = Some(AttachmentCleanupDialog::from_preview(preview()));
    let dialog = state.attachment_cleanup.as_mut().unwrap();
    dialog.phase = AttachmentCleanupPhase::Submitting;
    dialog.submit_request = Some(55);
    // 模拟 preview→confirm 期间 cutoff 漂移：响应只清 1 个/42 B，不是 preview 的 2 个/12345 B。
    let result = AttachmentCleanupResult {
        scope: "older_than_7d".to_owned(),
        removed_files: 1,
        removed_bytes: 42,
        usage: usage(6, 1_073_741_824, 1),
    };
    let effects = reduce_worker_event(
        &mut state,
        55,
        WorkerEvent::AttachmentCleanupResult(Ok(result.clone())),
    );
    assert!(
        state.attachment_cleanup.is_none(),
        "成功必须关闭弹窗（preview 也随内存状态丢弃）"
    );
    assert_eq!(
        state.attachment_uploads.usage, result.usage,
        "用响应 usage 更新显示"
    );
    assert_eq!(
        notice_text(&effects),
        Some(format!("已清理 1 个附件，释放 {}", format_bytes(42)).as_str()),
        "成功提示必须用响应 removedFiles/removedBytes，不用 preview 估算"
    );
    assert_eq!(effects.len(), 1, "成功只发一条 notice");
    match &effects[0] {
        UiEffect::Notice { at, .. } => assert_eq!(*at, 12.5),
        other => panic!("应为 Notice：{other:?}"),
    }
}

#[test]
fn attachment_cleanup_failure_keeps_dialog_for_retry_and_usage_unchanged() {
    let mut state = SessionViewState::default();
    let preview = preview();
    let old_usage = preview.usage.clone();
    state.attachment_uploads.usage = old_usage.clone();
    state.attachment_cleanup = Some(AttachmentCleanupDialog::from_preview(preview));
    let dialog = state.attachment_cleanup.as_mut().unwrap();
    dialog.scope = AttachmentCleanupScope::Within7d;
    dialog.phase = AttachmentCleanupPhase::Submitting;
    dialog.submit_request = Some(56);
    let effects = reduce_worker_event(
        &mut state,
        56,
        WorkerEvent::AttachmentCleanupResult(Err("清理服务器附件失败：network down".to_owned())),
    );
    assert!(effects.is_empty(), "失败不显示成功 notice");
    let dialog = state
        .attachment_cleanup
        .as_ref()
        .expect("失败保留弹窗供重试/取消");
    assert_eq!(
        dialog.phase,
        AttachmentCleanupPhase::SubmitError("清理服务器附件失败：network down".to_owned())
    );
    assert_eq!(
        dialog.scope,
        AttachmentCleanupScope::Within7d,
        "重试保留所选 scope"
    );
    assert_eq!(dialog.submit_request, None);
    assert!(
        dialog.preview.is_some(),
        "失败仍保留本次 preview 以显示范围"
    );
    assert_eq!(state.attachment_uploads.usage, old_usage);
}

#[test]
fn attachment_cleanup_stale_or_cancelled_responses_are_ignored() {
    let mut state = SessionViewState::default();
    state.attachment_uploads.usage = usage(1, 100, 1);
    state.attachment_cleanup = Some(AttachmentCleanupDialog::loading_preview(Some(41)));
    // 旧 preview request id 的回包：不得进入 Selecting，也不得校准 usage。
    let _ = reduce_worker_event(
        &mut state,
        40,
        WorkerEvent::AttachmentCleanupPreview(Ok(preview())),
    );
    let dialog = state.attachment_cleanup.as_ref().unwrap();
    assert_eq!(dialog.phase, AttachmentCleanupPhase::LoadingPreview);
    assert_eq!(state.attachment_uploads.usage, usage(1, 100, 1));
    // 已取消（无弹窗）：晚到 preview 回包必须无副作用。
    state.attachment_cleanup = None;
    let _ = reduce_worker_event(
        &mut state,
        41,
        WorkerEvent::AttachmentCleanupPreview(Ok(preview())),
    );
    assert!(state.attachment_cleanup.is_none());
    assert_eq!(state.attachment_uploads.usage, usage(1, 100, 1));
    // 旧 cleanup request id 的回包：不得关闭新的 Submitting 弹窗/覆盖 usage。
    state.attachment_cleanup = Some(AttachmentCleanupDialog::from_preview(preview()));
    let dialog = state.attachment_cleanup.as_mut().unwrap();
    dialog.phase = AttachmentCleanupPhase::Submitting;
    dialog.submit_request = Some(55);
    let old_usage = state.attachment_uploads.usage.clone();
    let _ = reduce_worker_event(
        &mut state,
        54,
        WorkerEvent::AttachmentCleanupResult(Ok(AttachmentCleanupResult {
            scope: "older_than_7d".to_owned(),
            removed_files: 9,
            removed_bytes: 999,
            usage: usage(0, 100, 0),
        })),
    );
    let dialog = state.attachment_cleanup.as_ref().expect("新提交仍在飞");
    assert_eq!(dialog.phase, AttachmentCleanupPhase::Submitting);
    assert_eq!(state.attachment_uploads.usage, old_usage);
}
