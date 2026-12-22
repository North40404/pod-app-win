//! 联系人页（自有 agent）：列表刷新 / 创建 / 更新（可见性由服务端确认）。
//!
//! 只含 `impl Worker` 方法块；`Worker` 结构、公开命令/事件与共享状态仍在 `worker.rs`。

use super::*;

impl Worker {
    // ------------------------------------------------------------------
    // 联系人页（自有 agent；1.0.0 UI-A）
    // ------------------------------------------------------------------

    /// 拉取自有 agent 列表（`GET /agents`）并推快照给 UI。
    ///
    /// 未登录/内核不可用时只提示不改状态（联系人页显示空态/错误条由 UI 自己决定）；
    /// 单次网络操作走 `run_op` 的 10s 总时限与取消/退出中断。
    pub(super) fn handle_refresh_agents(&mut self) {
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::AgentsFailed(
                "未登录：登录后自动刷新 contacts 的 agent 列表".to_owned(),
            ));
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
                async { core.list_agents().await },
            )
        };
        match outcome {
            Ok(Ok(agents)) => self.emit(WorkerEvent::Agents(agents)),
            Ok(Err(error)) => self.emit(WorkerEvent::AgentsFailed(format!(
                "读取 agent 列表失败：{error}"
            ))),
            Err(interrupt) => self.emit(WorkerEvent::AgentsFailed(interrupt_text(
                interrupt,
                "读取 agent 列表",
            ))),
        }
    }

    /// 新建自有 agent（`POST /agents`，协议 05 §3.1；1.0.0-rc2 客户端创建入口）。
    ///
    /// 成功顺序固定：先推 [`WorkerEvent::AgentCreated`]（弹窗据此关闭并提示），再走
    /// [`Self::handle_refresh_agents`] 推一次新的 `Agents` 快照（列表以服务端为准刷新）。
    /// 失败把服务端 `code`/`message` 一起带回 UI（[`create_agent_failure_text`]）。
    pub(super) fn handle_create_agent(&mut self, name: String, visibility: Option<String>) {
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::AgentCreateFailed(
                "未登录：登录后才能新建 agent".to_owned(),
            ));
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
                async { core.create_agent(&name, visibility.as_deref()).await },
            )
        };
        match outcome {
            Ok(Ok(agent)) => {
                self.emit(WorkerEvent::AgentCreated(agent));
                // 以服务端为准刷新列表（新 agent 的 attachment/online 由服务端给出）。
                self.handle_refresh_agents();
            }
            Ok(Err(error)) => self.emit(WorkerEvent::AgentCreateFailed(create_agent_failure_text(
                &error,
            ))),
            Err(interrupt) => self.emit(WorkerEvent::AgentCreateFailed(interrupt_text(
                interrupt,
                "新建 agent",
            ))),
        }
    }

    /// 编辑自有 agent（`PATCH /agents/{id}`，协议 05 §3.3；1.0.0-rc3 行尾 ⚙）。
    ///
    /// 成功顺序固定：先推 [`WorkerEvent::AgentUpdated`]（弹窗据此关闭并把行就地刷新），
    /// 再走 [`Self::handle_refresh_agents`] 推一次新的 `Agents` 快照（以服务端为准）。
    /// 失败把服务端 `code`/`message` 一起带回 UI（[`update_agent_failure_text`]）。
    pub(super) fn handle_update_agent(
        &mut self,
        agent_id: String,
        name: String,
        avatar: Option<String>,
        visibility: Option<String>,
    ) {
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::AgentUpdateFailed {
                agent_id,
                error: "未登录：登录后才能编辑 agent".to_owned(),
            });
            return;
        }
        // 编辑总是带名字（改名随时可用）；空名在本地就失败，不浪费一次网络往返。
        if name.trim().is_empty() {
            self.emit(WorkerEvent::AgentUpdateFailed {
                agent_id,
                error: "保存 agent 失败（invalid_agent_name）：名字需为 1–32 个字符且不能为空"
                    .to_owned(),
            });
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
                    core.update_agent(
                        &agent_id,
                        Some(&name),
                        avatar.as_deref(),
                        visibility.as_deref(),
                    )
                    .await
                },
            )
        };
        match outcome {
            Ok(Ok(agent)) => {
                self.emit(WorkerEvent::AgentUpdated(agent));
                // 以服务端为准刷新列表（名字/可见性由服务端确认）。
                self.handle_refresh_agents();
            }
            Ok(Err(error)) => {
                let error = update_agent_failure_text(&error);
                self.emit(WorkerEvent::AgentUpdateFailed { agent_id, error });
            }
            Err(interrupt) => {
                let error = interrupt_text(interrupt, "编辑 agent");
                self.emit(WorkerEvent::AgentUpdateFailed { agent_id, error });
            }
        }
    }

    /// 删除自有 agent（`DELETE /agents/{id}`，M4 §3.2 修订口径）。
    ///
    /// **只**软删服务端 agent：不 detach、不删本地会话/历史消息、不通知/不动 harness、
    /// 不动设备/凭证/桥接。成功顺序固定：先推 [`WorkerEvent::AgentDeleted`]，再走
    /// [`Self::handle_refresh_agents`] 推一次新的 `Agents` 快照（列表以服务端为准刷新）；
    /// 失败把服务端 `code`/`message` 翻译后带回 UI（[`delete_agent_failure_text`]）。
    pub(super) fn handle_delete_agent(&mut self, agent_id: String) {
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::AgentDeleteFailed {
                agent_id,
                error: "未登录：登录后才能删除联系人".to_owned(),
            });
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
                async { core.delete_agent(&agent_id).await },
            )
        };
        match outcome {
            Ok(Ok(())) => {
                self.emit(WorkerEvent::AgentDeleted { agent_id });
                // 以服务端为准刷新列表（被删 agent 从 GET /agents 消失）。
                self.handle_refresh_agents();
            }
            Ok(Err(error)) => {
                let error = delete_agent_failure_text(&error);
                self.emit(WorkerEvent::AgentDeleteFailed { agent_id, error });
            }
            Err(interrupt) => {
                let error = interrupt_text(interrupt, "删除联系人");
                self.emit(WorkerEvent::AgentDeleteFailed { agent_id, error });
            }
        }
    }
}
