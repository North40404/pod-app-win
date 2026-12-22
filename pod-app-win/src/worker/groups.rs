//! 群聊一期 worker 命令接线：create/rename/settings/add/remove/dissolve。
//!
//! core 是结构与权限的唯一权威：本模块只 `run_op` 调 core 公共 async 方法，成功/失败发
//! `GroupActionDone/Failed`；成功后的会话快照只等 core 既有 `ConversationsChanged` →
//! `pump_core_events` → `send_conversations_snapshot`。这里不保存成员/设置的第二份状态，
//! 不复制 owner 判断/人数上限/agent 归属校验。

use super::*;

/// 群聊操作的可读动词（错误文案/日志用）。
fn group_action_verb(action: GroupActionKind) -> &'static str {
    match action {
        GroupActionKind::Create => "创建群聊",
        GroupActionKind::Rename => "修改群名",
        GroupActionKind::UpdateSettings => "更新群聊设置",
        GroupActionKind::AddAgent => "邀请 agent 入群",
        GroupActionKind::RemoveMember => "移除群成员",
        GroupActionKind::Dissolve => "解散群聊",
    }
}

/// 群聊失败文案：保留服务端 `code` / `message`（`CoreError` Display 已包含）。
fn group_failure_text(action: GroupActionKind, error: &CoreError) -> String {
    format!("{}失败：{error}", group_action_verb(action))
}

impl Worker {
    /// 未登录/本地内核不可用 → 发 `GroupActionFailed`；返回 false。
    fn group_operation_ready(&self, action: GroupActionKind, group_id: &str) -> bool {
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id: group_id.to_owned(),
                error: format!("{}失败：未登录或本地内核不可用", group_action_verb(action)),
            });
            return false;
        }
        true
    }

    /// 群聊一期：`POST /groups` → `Core::create_group`。
    pub(super) fn handle_create_group(&mut self, name: String, agent_ids: Vec<String>) {
        let action = GroupActionKind::Create;
        if !self.group_operation_ready(action, "") {
            return;
        }
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                async { core.create_group(&name, &agent_ids, None).await },
            )
        };
        match outcome {
            Ok(Ok(conversation)) => {
                let group_id = conversation.conversation_id.clone();
                if let Some(ids) = self.active_group_ids.as_mut() {
                    ids.insert(group_id.clone());
                }
                self.emit(WorkerEvent::GroupActionDone {
                    action,
                    group_id,
                    agent_id: None,
                });
            }
            Ok(Err(error)) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id: String::new(),
                error: group_failure_text(action, &error),
            }),
            Err(interrupt) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id: String::new(),
                error: interrupt_text(interrupt, group_action_verb(action)),
            }),
        }
    }

    /// 群聊一期：`PATCH /groups/{gid}` → `Core::rename_group`。
    pub(super) fn handle_rename_group(&mut self, group_id: String, name: String) {
        let action = GroupActionKind::Rename;
        if !self.group_operation_ready(action, &group_id) {
            return;
        }
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                async { core.rename_group(&group_id, &name).await },
            )
        };
        match outcome {
            Ok(Ok(conversation)) => self.emit(WorkerEvent::GroupActionDone {
                action,
                group_id: conversation.conversation_id,
                agent_id: None,
            }),
            Ok(Err(error)) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id,
                error: group_failure_text(action, &error),
            }),
            Err(interrupt) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id,
                error: interrupt_text(interrupt, group_action_verb(action)),
            }),
        }
    }

    /// 群聊一期：`PATCH /groups/{gid}/settings` → `Core::update_group_settings`。
    pub(super) fn handle_update_group_settings(
        &mut self,
        group_id: String,
        patch: pod_core::net::GroupSettingsPatch,
    ) {
        let action = GroupActionKind::UpdateSettings;
        if !self.group_operation_ready(action, &group_id) {
            return;
        }
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                async { core.update_group_settings(&group_id, patch).await },
            )
        };
        match outcome {
            Ok(Ok(_settings)) => self.emit(WorkerEvent::GroupActionDone {
                action,
                group_id,
                agent_id: None,
            }),
            Ok(Err(error)) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id,
                error: group_failure_text(action, &error),
            }),
            Err(interrupt) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id,
                error: interrupt_text(interrupt, group_action_verb(action)),
            }),
        }
    }

    /// 群聊一期：`POST /groups/{gid}/members` → `Core::add_group_agent`。
    pub(super) fn handle_add_group_agent(&mut self, group_id: String, agent_id: String) {
        let action = GroupActionKind::AddAgent;
        let target = Some(agent_id.clone());
        if !self.group_operation_ready(action, &group_id) {
            return;
        }
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                async { core.add_group_agent(&group_id, &agent_id).await },
            )
        };
        match outcome {
            Ok(Ok(conversation)) => self.emit(WorkerEvent::GroupActionDone {
                action,
                group_id: conversation.conversation_id,
                agent_id: target,
            }),
            Ok(Err(error)) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id,
                error: group_failure_text(action, &error),
            }),
            Err(interrupt) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id,
                error: interrupt_text(interrupt, group_action_verb(action)),
            }),
        }
    }

    /// 群聊一期：`DELETE /groups/{gid}/members/{kind}/{id}` → `Core::remove_group_member`。
    pub(super) fn handle_remove_group_member(
        &mut self,
        group_id: String,
        member_kind: String,
        member_id: String,
    ) {
        let action = GroupActionKind::RemoveMember;
        let target = Some(member_id.clone());
        if !self.group_operation_ready(action, &group_id) {
            return;
        }
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                async {
                    core.remove_group_member(&group_id, &member_kind, &member_id)
                        .await
                },
            )
        };
        match outcome {
            Ok(Ok(conversation)) => self.emit(WorkerEvent::GroupActionDone {
                action,
                group_id: conversation.conversation_id,
                agent_id: target,
            }),
            Ok(Err(error)) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id,
                error: group_failure_text(action, &error),
            }),
            Err(interrupt) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id,
                error: interrupt_text(interrupt, group_action_verb(action)),
            }),
        }
    }

    /// 群聊一期：`POST /groups/{gid}/dissolve` → `Core::dissolve_group`。
    pub(super) fn handle_dissolve_group(&mut self, group_id: String) {
        let action = GroupActionKind::Dissolve;
        if !self.group_operation_ready(action, &group_id) {
            return;
        }
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                async { core.dissolve_group(&group_id).await },
            )
        };
        match outcome {
            Ok(Ok(())) => {
                if let Some(ids) = self.active_group_ids.as_mut() {
                    ids.remove(&group_id);
                }
                self.emit(WorkerEvent::GroupActionDone {
                    action,
                    group_id,
                    agent_id: None,
                })
            }
            Ok(Err(error)) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id,
                error: group_failure_text(action, &error),
            }),
            Err(interrupt) => self.emit(WorkerEvent::GroupActionFailed {
                action,
                group_id,
                error: interrupt_text(interrupt, group_action_verb(action)),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_failure_text_keeps_server_code_and_verb() {
        let error = CoreError::Protocol {
            status: 403,
            code: "not_group_owner".to_owned(),
            message: "只有群主可以操作".to_owned(),
            retryable: false,
            details: None,
        };
        let text = group_failure_text(GroupActionKind::Rename, &error);
        assert!(text.contains("修改群名失败"), "{text}");
        assert!(text.contains("not_group_owner"), "{text}");
        assert!(text.contains("只有群主可以操作"), "{text}");
    }
}
