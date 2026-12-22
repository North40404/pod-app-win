//! 群聊一期 host 动作：创建/改名/设置/邀请自己的 agent/移除 agent/解散群聊。
//!
//! 状态只在 `Conversation.members` / `Conversation.settings`（core 写、ConversationsChanged
//! 快照刷新）；本模块只负责 UI 草稿/in-flight 状态和向 worker 入队。权限、上限、命名等
//! 规则最终由服务端判定，不在客户端复制规则表。

use pod_core::protocol::types::MemberKind;

use super::*;
use crate::ui::group::{
    GroupCreateDialog, GroupDissolveConfirm, GroupInfoPage, GroupRemoveMemberConfirm,
    group_create_payload, group_member_display_name,
};

impl PodApp {
    /// 打开「发起群聊」对话框（需要登录/非演示模式），并确保自有 agent 列表已开始加载。
    pub fn open_group_create(&mut self) {
        let now = self.frame_time;
        if self.demo_mode {
            self.set_notice("演示模式没有真实账号：无法发起群聊", now);
            return;
        }
        if !self.authenticated() {
            self.set_notice("未登录：登录后才能发起群聊", now);
            return;
        }
        self.group_create = Some(GroupCreateDialog::new());
        self.ensure_agents_loaded(now);
    }

    /// 关闭「发起群聊」对话框（提交中不关闭，等回执）。
    pub fn close_group_create(&mut self) {
        if self
            .group_create
            .as_ref()
            .is_some_and(|dialog| dialog.submitting)
        {
            return;
        }
        self.group_create = None;
    }

    /// 提交「发起群聊」：群名 + 已勾选的自有 agent（空群允许，最终由服务端校验）。
    pub fn submit_group_create(&mut self) {
        let Some(dialog) = self.group_create.as_ref() else {
            return;
        };
        if dialog.submitting {
            return;
        }
        let (name, agent_ids) = match group_create_payload(dialog) {
            Ok(payload) => payload,
            Err(error) => {
                if let Some(dialog) = self.group_create.as_mut() {
                    dialog.error = Some(error);
                }
                return;
            }
        };
        let command = UiCommand::CreateGroup {
            name: name.clone(),
            agent_ids,
        };
        if !self.enqueue(command) {
            if let Some(dialog) = self.group_create.as_mut() {
                dialog.submitting = false;
                dialog.error = Some("本地数据服务不可用：无法发起群聊".to_owned());
            }
            return;
        }
        if let Some(dialog) = self.group_create.as_mut() {
            dialog.submitting = true;
            dialog.error = None;
        }
        let now = self.frame_time;
        self.set_notice(format!("正在创建群聊「{name}」…"), now);
    }

    /// 群聊视图：先看可见会话，再看联系人群聊栏（含「本机隐藏但活跃」的群）。
    fn group_view(&self, view_id: ConversationId) -> Option<&Conversation> {
        self.conversations
            .iter()
            .find(|conversation| conversation.id == view_id)
            .or_else(|| {
                self.contact_groups
                    .iter()
                    .find(|snapshot| snapshot.view_id == view_id)
                    .map(|snapshot| &snapshot.view)
            })
    }

    /// 从联系人页群聊行进入：可见直接选中；隐藏则走 worker `unhide_conversation` 并等快照。
    pub fn open_group_conversation(&mut self, protocol_id: &str) {
        let now = self.frame_time;
        if self.demo_mode {
            self.set_notice("演示模式没有真实会话（登录真实服务器后可打开）", now);
            return;
        }
        if !self.authenticated() {
            self.set_notice("未登录：无法打开群聊", now);
            return;
        }
        let view_id = view::view_id(protocol_id);
        if self
            .conversations
            .iter()
            .any(|conversation| conversation.id == view_id)
        {
            self.nav = NavSection::Conversations;
            self.select_conversation(view_id);
            return;
        }
        if self.enqueue(UiCommand::OpenGroupConversation {
            protocol_id: protocol_id.to_owned(),
        }) {
            self.set_notice("正在打开群聊并恢复显示…", now);
        }
    }

    /// 打开群聊信息页（独立全屏子页；可从聊天或联系人页群聊行齿轮进入）。
    pub fn open_group_info(&mut self, view_id: ConversationId) {
        let now = self.frame_time;
        let Some(conversation) = self.group_view(view_id) else {
            self.set_notice("找不到该会话", now);
            return;
        };
        if conversation.kind != ConversationKind::Group {
            self.set_notice("只有群聊有群聊信息", now);
            return;
        }
        let title = conversation.title.clone();
        self.group_info_page = Some(GroupInfoPage::new(view_id, &title));
        self.group_remove_confirm = None;
        // owner 在信息页里要看到可邀请的自有 agent；其他页面可能还没拉过。
        self.ensure_agents_loaded(now);
    }

    /// 关闭群聊信息页，回到聊天。
    pub fn close_group_info(&mut self) {
        self.group_info_page = None;
        self.group_remove_confirm = None;
    }

    fn group_protocol_id(&self, view_id: ConversationId) -> Option<String> {
        self.core_meta
            .get(&view_id)
            .map(|meta| meta.protocol_id.clone())
            .filter(|id| !id.trim().is_empty())
            .or_else(|| {
                self.contact_groups
                    .iter()
                    .find(|snapshot| snapshot.view_id == view_id)
                    .map(|snapshot| snapshot.protocol_id.clone())
                    .filter(|id| !id.trim().is_empty())
            })
    }

    fn set_group_page_error(&mut self, view_id: ConversationId, error: String) {
        if let Some(page) = self.group_info_page.as_mut()
            && page.view_id == view_id
        {
            page.submitting = false;
            page.error = Some(error);
        }
    }

    /// 群聊信息页 Owner：修改群名（`PATCH /groups/{gid}`）。
    pub fn submit_group_rename(&mut self, view_id: ConversationId) {
        let Some(page) = self.group_info_page.as_ref() else {
            return;
        };
        if page.view_id != view_id || page.submitting {
            return;
        }
        let name = page.name_draft.trim().to_owned();
        if name.is_empty() {
            self.set_group_page_error(view_id, "请输入群名".to_owned());
            return;
        }
        let Some(group_id) = self.group_protocol_id(view_id) else {
            self.set_group_page_error(view_id, "找不到该群聊".to_owned());
            return;
        };
        let same_as_current = self
            .group_view(view_id)
            .is_some_and(|conversation| conversation.title.trim() == name);
        if same_as_current {
            let now = self.frame_time;
            self.set_notice("群名未修改", now);
            return;
        }
        if !self.enqueue(UiCommand::RenameGroup { group_id, name }) {
            self.set_group_page_error(view_id, "本地数据服务不可用：无法修改群名".to_owned());
            return;
        }
        if let Some(page) = self.group_info_page.as_mut() {
            page.submitting = true;
            page.error = None;
        }
    }

    /// 群聊信息页 Owner：切换 agent 邀请开关（只上送这一字段）。
    pub fn submit_group_agent_invite(&mut self, view_id: ConversationId, enabled: bool) {
        let Some(page) = self.group_info_page.as_ref() else {
            return;
        };
        if page.view_id != view_id || page.submitting {
            return;
        }
        let Some(group_id) = self.group_protocol_id(view_id) else {
            self.set_group_page_error(view_id, "找不到该群聊".to_owned());
            return;
        };
        let patch = pod_core::net::GroupSettingsPatch {
            user_invite_policy: None,
            agent_invite_enabled: Some(enabled),
        };
        if !self.enqueue(UiCommand::UpdateGroupSettings { group_id, patch }) {
            self.set_group_page_error(view_id, "本地数据服务不可用：无法更新群聊设置".to_owned());
            return;
        }
        if let Some(page) = self.group_info_page.as_mut() {
            page.submitting = true;
            page.error = None;
        }
    }

    /// 群聊信息页 Owner：邀请自己尚未入群的 agent。
    pub fn submit_group_add_agent(&mut self, view_id: ConversationId, agent_id: &str) {
        let Some(page) = self.group_info_page.as_ref() else {
            return;
        };
        if page.view_id != view_id || page.submitting {
            return;
        }
        let Some(group_id) = self.group_protocol_id(view_id) else {
            self.set_group_page_error(view_id, "找不到该群聊".to_owned());
            return;
        };
        if !self.enqueue(UiCommand::AddGroupAgent {
            group_id,
            agent_id: agent_id.to_owned(),
        }) {
            self.set_group_page_error(view_id, "本地数据服务不可用：无法邀请 agent".to_owned());
            return;
        }
        if let Some(page) = self.group_info_page.as_mut() {
            page.submitting = true;
            page.error = None;
        }
    }

    /// 群聊信息页 Owner：请求移除自有 agent（U-04）——只记录 DangerConfirm 快照，**不入队**。
    pub fn request_group_remove_agent(&mut self, view_id: ConversationId, agent_id: &str) {
        let Some(page) = self.group_info_page.as_ref() else {
            return;
        };
        if page.view_id != view_id || page.submitting {
            return;
        }
        let Some(group_id) = self.group_protocol_id(view_id) else {
            self.set_group_page_error(view_id, "找不到该群聊".to_owned());
            return;
        };
        let Some(conversation) = self.group_view(view_id) else {
            self.set_group_page_error(view_id, "找不到该会话".to_owned());
            return;
        };
        let Some(member) = conversation
            .members
            .iter()
            .find(|member| member.kind == MemberKind::Agent && member.id == agent_id)
        else {
            self.set_group_page_error(view_id, "找不到该群成员".to_owned());
            return;
        };
        let member_name = group_member_display_name(member);
        let group_title = conversation.title.clone();
        self.group_dissolve_confirm = None;
        self.group_remove_confirm = Some(GroupRemoveMemberConfirm {
            view_id,
            group_id,
            agent_id: agent_id.to_owned(),
            member_name,
            group_title,
        });
    }

    /// 确认移除群成员：只由 DangerConfirm 的确认按钮调用，确认后才真正入队。
    pub fn confirm_group_remove_agent(&mut self) {
        let Some(confirm) = self.group_remove_confirm.take() else {
            return;
        };
        self.submit_group_remove_agent(confirm.view_id, &confirm.agent_id);
    }

    /// 群聊信息页 Owner：移除群里的自有 agent（一期只移除 agent；只有确认后才入队）。
    pub fn submit_group_remove_agent(&mut self, view_id: ConversationId, agent_id: &str) {
        let Some(page) = self.group_info_page.as_ref() else {
            return;
        };
        if page.view_id != view_id || page.submitting {
            return;
        }
        let Some(group_id) = self.group_protocol_id(view_id) else {
            self.set_group_page_error(view_id, "找不到该群聊".to_owned());
            return;
        };
        if !self.enqueue(UiCommand::RemoveGroupMember {
            group_id,
            member_kind: "agent".to_owned(),
            member_id: agent_id.to_owned(),
        }) {
            self.set_group_page_error(view_id, "本地数据服务不可用：无法移除 agent".to_owned());
            return;
        }
        if let Some(page) = self.group_info_page.as_mut() {
            page.submitting = true;
            page.error = None;
        }
    }

    /// 打开群聊解散的普通二次确认（聊天 `…` 菜单 / 群聊信息页共用）。
    pub fn request_group_dissolve(&mut self, view_id: ConversationId) {
        let Some(group_id) = self.group_protocol_id(view_id) else {
            let now = self.frame_time;
            self.set_notice("找不到该群聊", now);
            return;
        };
        let Some(conversation) = self.group_view(view_id) else {
            let now = self.frame_time;
            self.set_notice("找不到该会话", now);
            return;
        };
        if conversation.kind != ConversationKind::Group {
            return;
        }
        let title = conversation.title.clone();
        self.group_remove_confirm = None;
        self.group_dissolve_confirm = Some(GroupDissolveConfirm {
            view_id,
            group_id,
            title,
        });
    }

    /// 确认解散：只由 owner 的确认按钮触发；最终权限由服务端判定。
    pub fn confirm_group_dissolve(&mut self) {
        let Some(confirm) = self.group_dissolve_confirm.take() else {
            return;
        };
        if self
            .group_info_page
            .as_ref()
            .is_some_and(|page| page.view_id == confirm.view_id)
            && let Some(page) = self.group_info_page.as_mut()
        {
            page.submitting = true;
            page.error = None;
        }
        let queued = self.enqueue(UiCommand::DissolveGroup {
            group_id: confirm.group_id.clone(),
        });
        if !queued
            && let Some(page) = self.group_info_page.as_mut()
            && page.view_id == confirm.view_id
        {
            page.submitting = false;
            page.error = Some("本地数据服务不可用：无法解散群聊".to_owned());
        }
    }
}
