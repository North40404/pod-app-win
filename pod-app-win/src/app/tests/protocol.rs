//! 连接/协议枚举的展示辅助（不启动 GUI）。

use pod_core::protocol::frames::ClosedReason;

use crate::worker::ConnState;

#[test]
fn connection_state_labels_are_non_empty() {
    for state in [
        ConnState::Idle,
        ConnState::Connecting,
        ConnState::Authenticating,
        ConnState::Syncing,
        ConnState::Online,
        ConnState::Reconnecting,
        ConnState::Offline,
        ConnState::Error,
    ] {
        assert!(!state.label().is_empty());
    }
}

#[test]
fn closed_reason_display_and_flag_helpers() {
    assert_eq!(ClosedReason::ServerShutdown.as_str(), "server_shutdown");
}
