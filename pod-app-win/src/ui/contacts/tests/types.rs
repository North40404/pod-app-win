//! 纯数据类型/纯函数测试（拆分自 `ui/contacts.rs` 内联测试；断言原样保留）。

use pod_core::runtime::{AgentAttachState, DEFAULT_AGENT_NAME};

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
    assert_eq!(rows[0].avatar, "P", "非 image 头像值回退名字首字");
    assert!(rows[0].avatar_image.is_none());
    assert_eq!(rows[0].status, Some(ContactStatus::AttachedOnline));
    // 账号 v2（S4 §2.3）+ U-06：副标题只留可见性（状态只在右侧出现一次），不显示 `a{n}`。
    assert_eq!(rows[0].subtitle, "私有");
    assert!(!rows[0].subtitle.contains("在线"));
    assert!(
        !rows[0].subtitle.contains("a1"),
        "联系人行不得显示 agent id：{}",
        rows[0].subtitle
    );
    assert!(!rows[0].name.contains("a1"));
    // 名字为空 → 展示名退化「Agent」、头像用名字首字（不把 a{n} 带进 UI）。
    assert_eq!(rows[1].name, "Agent");
    assert_eq!(rows[1].avatar, "A", "空名字/空 avatar 用「Agent」首字兜底");
    assert_eq!(rows[1].status, Some(ContactStatus::AttachedOffline));
    assert_eq!(rows[1].subtitle, "私有");
    assert!(!rows[1].subtitle.contains("a2"));
    assert_eq!(rows[2].status, Some(ContactStatus::Detached));
    assert_eq!(rows[2].subtitle, "私有");
    // U-06：状态文案只在右侧出现一次；完整 label（Detached 改「未接入桥接」）。
    assert_eq!(ContactStatus::AttachedOnline.label(), "在线");
    assert_eq!(ContactStatus::AttachedOffline.label(), "已接入 · 桥接离线");
    assert_eq!(ContactStatus::Detached.label(), "未接入桥接");
    for status in [
        ContactStatus::AttachedOnline,
        ContactStatus::AttachedOffline,
        ContactStatus::Detached,
    ] {
        assert!(!status.label().is_empty());
    }

    // 只有 image data URL 才走图片头像；任意文本（含旧 emoji）回退名字首字。
    let image_avatar = "data:image/jpeg;base64,AAAA";
    let image_rows = contact_rows(&[agent(
        "a4",
        "小助手",
        image_avatar,
        AgentAttachState::AttachedOnline,
    )]);
    assert_eq!(image_rows[0].avatar, "小");
    assert_eq!(image_rows[0].avatar_image.as_deref(), Some(image_avatar));
    let self_row = crate::ui::contacts::self_contact_row("我的昵称", image_avatar);
    assert!(self_row.is_self);
    assert_eq!(self_row.name, "我的昵称（我）");
    assert_eq!(self_row.avatar, "我");
    assert_eq!(self_row.status, None);
    assert_eq!(self_row.avatar_image.as_deref(), Some(image_avatar));
    let self_empty = crate::ui::contacts::self_contact_row("  ", "非图片");
    assert_eq!(self_empty.name, "Pod 用户（我）");
    assert_eq!(self_empty.avatar, "P");
    assert!(self_empty.avatar_image.is_none());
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

fn group_snapshot(
    id: &str,
    title: &str,
    members: usize,
    max_members: Option<i64>,
    hidden: bool,
) -> crate::worker::ContactGroupSnapshot {
    use pod_core::protocol::types::{ConversationMember, MemberKind, MemberRole};
    let mut people = Vec::new();
    for index in 0..members {
        let (kind, member_id, role, name) = if index == 0 {
            (
                MemberKind::Account,
                "acc0000000001",
                MemberRole::Owner,
                "阿岚",
            )
        } else {
            (MemberKind::Agent, "a1", MemberRole::Member, "助手一")
        };
        people.push(ConversationMember {
            kind,
            id: member_id.to_owned(),
            role,
            display_name: name.to_owned(),
            avatar: String::new(),
            joined_at: 1,
        });
    }
    let view = crate::demo::Conversation {
        id: crate::view::view_id(id),
        title: title.to_owned(),
        last_message: String::new(),
        unread: 0,
        updated_at: String::new(),
        avatar: "群".to_owned(),
        messages: Vec::new(),
        kind: crate::demo::ConversationKind::Group,
        members: people,
        settings: max_members.map(|max_members| pod_core::net::GroupSettings {
            user_invite_policy: "owner_only".to_owned(),
            agent_invite_enabled: true,
            max_members,
        }),
        sort_at_ms: 0,
        pinned_at: None,
        muted: false,
    };
    crate::worker::ContactGroupSnapshot {
        view_id: crate::view::view_id(id),
        protocol_id: id.to_owned(),
        hidden,
        view,
    }
}

#[test]
fn group_contact_rows_use_members_settings_single_source_and_hidden_mark() {
    let snapshots = vec![
        group_snapshot("g1", "三人小组", 3, Some(50), false),
        group_snapshot("g2", "暗号组", 2, Some(50), true),
        group_snapshot("g3", "无设置群", 1, None, false),
    ];
    let rows = crate::ui::contacts::group_contact_rows(&snapshots);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].protocol_id, "g1");
    assert_eq!(rows[0].name, "三人小组");
    assert_eq!(rows[0].subtitle, "成员 3/50", "n/max 来自 members/settings");
    assert!(!rows[0].hidden);
    assert_eq!(
        rows[1].subtitle, "成员 2/50 · 已隐藏，点击恢复并打开",
        "U-07：隐藏副标题含恢复/打开提示"
    );
    assert!(rows[1].hidden);
    assert_eq!(
        crate::ui::contacts::group_contact_accessible_name(&rows[1]),
        "暗号组，成员 2/50 · 已隐藏，点击恢复并打开",
        "U-07：AccessKit/CUA 可访问名同步隐藏恢复提示"
    );
    assert_eq!(rows[2].subtitle, "成员 1", "settings 缺失时降级，不 panic");
    assert_eq!(crate::ui::contacts::group_contact_rows(&[]).len(), 0);
    assert!(!crate::ui::contacts::EMPTY_GROUPS_HINT.is_empty());

    // 同一快照改 members/settings 后重新投影即变（没有 memberCount 平行字段）。
    let mut changed = snapshots[0].clone();
    changed.view.members.pop();
    changed.view.settings.as_mut().unwrap().max_members = 20;
    let row = &crate::ui::contacts::group_contact_rows(&[changed])[0];
    assert_eq!(row.subtitle, "成员 2/20");
}
