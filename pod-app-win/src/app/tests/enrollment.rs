//! 新设备入网（M2）UI 状态纯逻辑测试：等待态快照、计时/有效期与状态行文案。

use super::super::state::EnrollmentWait;
use crate::worker::EnrollmentPending;

fn pending(request_id: &str, fingerprint: &str) -> EnrollmentPending {
    EnrollmentPending {
        request_id: request_id.to_owned(),
        device_id: "d2".to_owned(),
        device_name: "Windows 桌面".to_owned(),
        fingerprint: fingerprint.to_owned(),
        account_id: "acc0000000001".to_owned(),
        expires_at: 1_000_000,
    }
}

fn wait() -> EnrollmentWait {
    EnrollmentWait::from_pending(&pending("dr1", "a1b2c3d4e5f67890"), 10.0, None)
}

/// `from_pending` 必须原样保留完整 16 位指纹与设备名/账号/过期时间（展示不截断）。
#[test]
fn wait_snapshot_keeps_full_fingerprint_and_metadata() {
    let wait = wait();
    assert_eq!(wait.fingerprint, "a1b2c3d4e5f67890");
    assert_eq!(wait.fingerprint.len(), 16);
    assert_eq!(wait.request_id, "dr1");
    assert_eq!(wait.device_id, "d2");
    assert_eq!(wait.device_name, "Windows 桌面");
    assert_eq!(wait.account_id, "acc0000000001");
    assert_eq!(wait.expires_at, 1_000_000);
    assert!((wait.started_at - 10.0).abs() <= f64::EPSILON);
}

/// 同一 requestId 的刷新（服务器回填设备名/过期时间）保留原 started_at（已等待时长不归零）；
/// 换了一个新请求则从当前帧重新计时。
#[test]
fn wait_preserves_started_at_for_same_request_only() {
    let first = wait();
    let refreshed = EnrollmentWait::from_pending(
        &EnrollmentPending {
            device_name: "Windows 桌面（服务端回填）".to_owned(),
            expires_at: 2_000_000,
            ..pending("dr1", "a1b2c3d4e5f67890")
        },
        25.0,
        Some(&first),
    );
    assert!(
        (refreshed.started_at - 10.0).abs() <= f64::EPSILON,
        "同请求刷新保留计时起点"
    );
    assert_eq!(refreshed.device_name, "Windows 桌面（服务端回填）");
    assert_eq!(refreshed.expires_at, 2_000_000);

    let other =
        EnrollmentWait::from_pending(&pending("dr2", "ffffffffffffffff"), 25.0, Some(&first));
    assert!(
        (other.started_at - 25.0).abs() <= f64::EPSILON,
        "新请求重新计时"
    );
    assert_eq!(other.request_id, "dr2");
}

/// 已等待时长、有效期剩余与状态行文案（等待中 / 已到有效期 / 服务端未给有效期）。
#[test]
fn elapsed_remaining_and_status_line_cover_wait_states() {
    let wait = wait();
    assert_eq!(wait.elapsed_seconds(12.9), 2);
    assert_eq!(wait.elapsed_seconds(10.0), 0);
    assert_eq!(wait.elapsed_seconds(9.0), 0, "时钟回退不得出现负数");
    assert_eq!(wait.elapsed_seconds(f64::NAN), 0);

    assert_eq!(wait.remaining_seconds(940_000), Some(60));
    assert_eq!(wait.remaining_seconds(1_000_000), Some(0));
    assert_eq!(
        wait.remaining_seconds(1_100_000),
        Some(0),
        "已过期显示 0（不显示负数）"
    );

    let waiting = wait.status_line(12.0, 940_000);
    assert!(waiting.contains("正在等待老设备批准"), "{waiting}");
    assert!(waiting.contains("已等待 2 秒"), "{waiting}");
    assert!(
        waiting.contains("每 2 秒自动查询一次"),
        "应说明自动轮询节奏：{waiting}"
    );
    assert!(waiting.contains("有效期剩余约 1 分 0 秒"), "{waiting}");

    let lapsed = wait.status_line(12.0, 1_100_000);
    assert!(lapsed.contains("已到有效期"), "{lapsed}");
    assert!(!lapsed.contains("剩余约"), "{lapsed}");

    // 服务端未给 expiresAt（0）→ 不显示有效期文案。
    let unknown = EnrollmentWait {
        expires_at: 0,
        ..wait.clone()
    };
    assert_eq!(unknown.remaining_seconds(1), None);
    let line = unknown.status_line(12.0, 1);
    assert!(line.contains("正在等待老设备批准"), "{line}");
    assert!(!line.contains("有效期"), "{line}");
}
