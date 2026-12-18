//! D-01/D-03 会话事件契约的纯状态规则回归（不启动 GUI/worker）。

use std::collections::HashMap;

use super::super::worker_events::{
    read_report_clears_unread, read_report_releases_claim, session_server_for_authenticated,
    should_report_read,
};

#[test]
fn authenticated_session_server_uses_submitted_snapshot_after_form_edit() {
    let submitted = "http://server-a.example";
    let form_after_edit = "http://server-b.example";
    assert_eq!(
        session_server_for_authenticated(Some(submitted), form_after_edit),
        submitted,
        "D-01：认证结果只能按提交时快照落盘，不能读取后来被编辑的 login.server"
    );
    // 没有快照的旧路径才回退到当前表单，并仍 trim。
    assert_eq!(
        session_server_for_authenticated(None, "  http://server-b.example  "),
        form_after_edit
    );
}

#[test]
fn stale_read_report_does_not_clear_newer_unread() {
    let latest_seq = 6;
    let mut unread = 1_u32;
    if read_report_clears_unread(5, latest_seq) {
        unread = 0;
    }
    assert_eq!(
        unread, 1,
        "D-03：read_seq=5 的旧回执不能清掉 seq=6 新消息的 unread"
    );
    if read_report_clears_unread(6, latest_seq) {
        unread = 0;
    }
    assert_eq!(unread, 0, "覆盖到最新 seq 的成功回执仍可正常清未读");
}

#[test]
fn failed_read_report_rolls_back_only_matching_claim_and_enables_retry() {
    let mut reported: HashMap<String, i64> = HashMap::from([("c1".to_owned(), 5)]);
    assert!(
        !should_report_read(5, 5),
        "已发送的同一 seq 不重复上报（包括重选/重复点击）"
    );
    assert!(read_report_releases_claim(reported.get("c1").copied(), 5));
    if read_report_releases_claim(reported.get("c1").copied(), 5) {
        reported.remove("c1");
    }
    assert!(
        should_report_read(5, 0),
        "失败回滚后下次快照可以重报同一 seq"
    );
    // 迟到的旧失败回执不能回滚后来更高 seq 的 claim。
    reported.insert("c1".to_owned(), 6);
    assert!(!read_report_releases_claim(reported.get("c1").copied(), 5));
    assert_eq!(reported.get("c1").copied(), Some(6));
}

#[test]
fn stale_trust_snapshot_does_not_clear_newer_approve_busy() {
    use super::super::TrustRequestKind;
    use super::super::settings_actions::trust_busy_flags;

    let mut inflight = HashMap::new();
    inflight.insert(1, TrustRequestKind::Refresh);
    assert_eq!(trust_busy_flags(&inflight), (true, false));

    // D-04 触发：刷新在途时又点了批准。
    inflight.insert(2, TrustRequestKind::Approve("dr1".to_owned()));
    assert_eq!(trust_busy_flags(&inflight), (true, true));

    // 先到的 TrustState(1) 只清自己的 id，不能提前解封批准按钮。
    inflight.remove(&1);
    assert_eq!(trust_busy_flags(&inflight), (true, true));

    // 批准回执清掉 2 后才全空闲。
    inflight.remove(&2);
    assert_eq!(trust_busy_flags(&inflight), (false, false));
}
