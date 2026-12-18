//! 纯数据类型/纯函数测试（拆分自 `ui/contacts.rs` 内联测试；断言原样保留）。

use pod_core::runtime::{AgentAttachState, DEFAULT_AGENT_NAME};

use super::super::status_short;
use super::agent;
use crate::theme::ThemeTokens;
use crate::ui::contacts::{
    ContactStatus, EMPTY_HINT_DETAIL, contact_rows, detached_agent_hint, empty_hint,
    empty_state_wrap_width, validate_agent_name_input, visibility_label,
};

#[test]
fn empty_agents_produce_no_rows_and_contextual_hint() {
    assert!(contact_rows(&[]).is_empty(), "空列表不能编造占位行");
    assert_eq!(
        empty_hint(false, true),
        "还没有 agent：点「＋ 新建 Agent」创建",
        "已登录空态文案（desktop/01 §3.2 + 1.0.0-rc2 创建入口）"
    );
    assert!(empty_hint(false, false).contains("未登录"));
    assert!(empty_hint(true, true).contains("演示模式"));
    // 空态补充说明必须交代「创建 → 等待桥接接入」的语义。
    assert!(EMPTY_HINT_DETAIL.contains("桥接"));
    assert!(EMPTY_HINT_DETAIL.contains("未接入"));
}

#[test]
fn name_input_validation_matches_1_to_32_chars() {
    assert_eq!(
        validate_agent_name_input("  我的助手  ").expect("合法"),
        "我的助手",
        "提交前必须 trim"
    );
    assert!(validate_agent_name_input(DEFAULT_AGENT_NAME).is_ok());
    assert!(validate_agent_name_input(&"名".repeat(32)).is_ok());

    assert_eq!(
        validate_agent_name_input("   ").expect_err("空白"),
        "名字不能为空"
    );
    let too_long = "名".repeat(33);
    assert!(
        validate_agent_name_input(&too_long)
            .expect_err("超长")
            .contains("最多 32")
    );
    // 非法字符：换行/制表/控制码一律拒绝（会破坏列表与日志）。
    for bad in ["a\nb", "a\tb", "a\u{7}b"] {
        assert!(
            validate_agent_name_input(bad)
                .expect_err("控制字符")
                .contains("控制字符"),
            "输入 {bad:?} 应被拒绝"
        );
    }
}

#[test]
fn detached_agent_hint_only_for_unattached_agent_conversation() {
    let mut detached = agent("a3", "阿岚", "岚", AgentAttachState::Detached);
    detached.conversation_id = Some("c3".to_owned());
    let mut online = agent("a1", "Pod 助手", "🤖", AgentAttachState::AttachedOnline);
    online.conversation_id = Some("c1".to_owned());
    let agents = vec![detached, online];

    let hint = detached_agent_hint(&agents, Some("c3")).expect("未接入应有提示");
    assert!(hint.contains("未接入"), "{hint}");
    assert!(hint.contains("等待桥接"), "{hint}");
    assert!(
        !hint.contains("agent_not_attached"),
        "不向用户暴露错误码：{hint}"
    );
    assert!(
        detached_agent_hint(&agents, Some("c1")).is_none(),
        "已接入 agent 不提示"
    );
    assert!(detached_agent_hint(&agents, Some("c9")).is_none());
    assert!(detached_agent_hint(&agents, None).is_none());
}

#[test]
fn rows_project_name_avatar_and_attach_status() {
    let agents = vec![
        agent("a1", "Pod 助手", "🤖", AgentAttachState::AttachedOnline),
        agent("a2", "", "", AgentAttachState::AttachedOffline),
        agent("a3", "阿岚", "岚", AgentAttachState::Detached),
    ];
    let rows = contact_rows(&agents);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].name, "Pod 助手");
    assert_eq!(rows[0].avatar, "🤖");
    assert_eq!(rows[0].status, ContactStatus::AttachedOnline);
    // 账号 v2（S4 §2.3）：联系人行只显示名字/可见性/状态，不显示 `a{n}`。
    assert!(rows[0].subtitle.contains("私有"));
    assert!(rows[0].subtitle.contains("在线"));
    assert!(
        !rows[0].subtitle.contains("a1"),
        "联系人行不得显示 agent id：{}",
        rows[0].subtitle
    );
    assert!(!rows[0].name.contains("a1"));
    // 名字为空 → 展示名退化「Agent」、头像用名字首字（不把 a{n} 带进 UI）。
    assert_eq!(rows[1].name, "Agent");
    assert_eq!(rows[1].avatar, "A", "空名字/空 avatar 用「Agent」首字兜底");
    assert_eq!(rows[1].status, ContactStatus::AttachedOffline);
    assert!(rows[1].subtitle.contains("桥接离线"));
    assert!(!rows[1].subtitle.contains("a2"));
    assert_eq!(rows[2].status, ContactStatus::Detached);
    assert_eq!(rows[2].subtitle, "私有 · 未接入 · 桥接未接入");
    // 状态不单靠颜色（文案齐全）。
    for status in [
        ContactStatus::AttachedOnline,
        ContactStatus::AttachedOffline,
        ContactStatus::Detached,
    ] {
        assert!(!status.label().is_empty());
        assert!(!status_short(status).is_empty());
    }
    assert!(ContactStatus::AttachedOnline.is_online());
    assert!(!ContactStatus::Detached.is_online());
}

#[test]
fn visibility_labels_cover_r1_values() {
    assert_eq!(visibility_label("private"), "私有");
    assert_eq!(visibility_label("friends"), "好友可见");
    assert_eq!(visibility_label("group"), "群可见");
    assert_eq!(visibility_label(""), "未知可见性");
    assert_eq!(visibility_label("future-value"), "future-value");
}

/// 空态列宽 helper：两侧留白、极窄窗口保底（避免 1 字/行）。
#[test]
fn empty_state_wrap_width_keeps_margins_and_floor() {
    let theme = ThemeTokens::dark();
    let wide = empty_state_wrap_width(&theme, 1024.0);
    assert!(wide <= 1024.0 - theme.sizes.space_l * 2.0 + 0.001);
    let narrow = empty_state_wrap_width(&theme, 202.0);
    assert!(narrow > 0.0 && narrow <= 202.0);
    let tiny = empty_state_wrap_width(&theme, 10.0);
    assert!(
        tiny >= theme.font_body() * 8.0,
        "极窄窗口保底宽度（避免 1 字/行）：{tiny}"
    );
}
