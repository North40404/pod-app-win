//! 设置页「账号与设备」：设备列表 / pending 批准与拒绝 / 吊销设备 / 当前设备重命名。
//!
//! 只含 `impl Worker` 方法块；命令/事件定义在 worker.rs。

use super::*;

/// 四个信任动作（决定文案与操作）。
enum TrustAction {
    Approve { request_id: String },
    Reject { request_id: String },
    Revoke { device_id: String },
    Purge { device_id: String },
}

impl TrustAction {
    fn unauthenticated_text(&self) -> &'static str {
        match self {
            Self::Approve { .. } => "未登录：不能批准设备",
            Self::Reject { .. } => "未登录：不能拒绝设备",
            Self::Revoke { .. } => "未登录：不能吊销设备",
            Self::Purge { .. } => "未登录：不能删除已吊销设备",
        }
    }

    fn action_text(&self) -> &'static str {
        match self {
            Self::Approve { .. } => "批准设备",
            Self::Reject { .. } => "拒绝设备",
            Self::Revoke { .. } => "吊销设备",
            Self::Purge { .. } => "删除已吊销设备",
        }
    }
}

enum TrustActionSuccess {
    Approved {
        request_id: String,
        device_id: String,
        state: String,
    },
    Rejected {
        request_id: String,
    },
    Revoked {
        device_id: String,
    },
    Purged {
        device_id: String,
    },
}

impl Worker {
    /// 拉取设备列表 + pending 列表并推快照。
    pub(super) fn handle_refresh_trust(&mut self) {
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::TrustActionFailed(
                "未登录：登录后才能读取信任设备".to_owned(),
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
                async {
                    let devices = core.list_devices().await?;
                    let requests = core.list_device_requests().await?;
                    Ok::<_, pod_core::error::CoreError>((devices, requests))
                },
            )
        };
        match outcome {
            Ok(Ok((devices, requests))) => {
                self.emit(WorkerEvent::TrustState { devices, requests });
            }
            Ok(Err(error)) => self.emit(WorkerEvent::TrustActionFailed(format!(
                "读取信任设备失败：{error}"
            ))),
            Err(interrupt) => self.emit(WorkerEvent::TrustActionFailed(interrupt_text(
                interrupt,
                "读取信任设备",
            ))),
        }
    }

    /// 批准 pending；成功后重新拉快照。
    pub(super) fn handle_approve_device_request(&mut self, request_id: String) {
        self.run_trust_action(TrustAction::Approve { request_id });
    }

    /// 拒绝 pending；成功后重新拉快照。
    pub(super) fn handle_reject_device_request(&mut self, request_id: String) {
        self.run_trust_action(TrustAction::Reject { request_id });
    }

    /// 吊销指定设备；成功后重新拉快照。
    pub(super) fn handle_revoke_device(&mut self, device_id: String) {
        self.run_trust_action(TrustAction::Revoke { device_id });
    }

    /// 删除已吊销设备（`POST /auth/devices/{deviceId}/purge`，M4 §3.1；硬删）。
    ///
    /// 仅本账号、已吊销且非当前设备；成功后 `Notice("已删除已吊销设备 {device_id}")` 并刷新
    /// 信任快照（设备列表 + pending）；失败映射 409 `device_not_revoked` /
    /// 400 `cannot_purge_current_device` / 404 `device_not_found` 为可读文案。
    pub(super) fn handle_purge_device(&mut self, device_id: String) {
        self.run_trust_action(TrustAction::Purge { device_id });
    }

    /// 四个信任动作的共用模板：未登录 guard → 同网络 runtime `run_op` → 错误/打断文案
    /// → 成功事件 + 刷新信任快照。动作与失败映射由 [TrustAction] 分派。
    fn run_trust_action(&mut self, action: TrustAction) {
        let unauth = action.unauthenticated_text();
        let action_text = action.action_text();
        let purge_failure = matches!(&action, TrustAction::Purge { .. });
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::TrustActionFailed(unauth.to_owned()));
            return;
        }
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                return;
            };
            match action {
                TrustAction::Approve { request_id } => run_op(
                    &self.net,
                    &self.signal,
                    self.config.command_timeout,
                    self.config.cancel_poll,
                    false,
                    async { core.approve_device_request(&request_id).await },
                )
                .map(|result| {
                    result.map(|response| TrustActionSuccess::Approved {
                        request_id,
                        device_id: response.device_id,
                        state: response.state,
                    })
                }),
                TrustAction::Reject { request_id } => run_op(
                    &self.net,
                    &self.signal,
                    self.config.command_timeout,
                    self.config.cancel_poll,
                    false,
                    async { core.reject_device_request(&request_id).await },
                )
                .map(|result| result.map(|()| TrustActionSuccess::Rejected { request_id })),
                TrustAction::Revoke { device_id } => run_op(
                    &self.net,
                    &self.signal,
                    self.config.command_timeout,
                    self.config.cancel_poll,
                    false,
                    async { core.revoke_device(&device_id).await },
                )
                .map(|result| result.map(|()| TrustActionSuccess::Revoked { device_id })),
                TrustAction::Purge { device_id } => run_op(
                    &self.net,
                    &self.signal,
                    self.config.command_timeout,
                    self.config.cancel_poll,
                    false,
                    async { core.purge_device(&device_id).await },
                )
                .map(|result| result.map(|()| TrustActionSuccess::Purged { device_id })),
            }
        };
        match outcome {
            Ok(Ok(success)) => {
                match success {
                    TrustActionSuccess::Approved {
                        request_id,
                        device_id,
                        state,
                    } => {
                        self.emit(WorkerEvent::DeviceRequestSettled {
                            request_id,
                            state: "approved".to_owned(),
                        });
                        self.emit(WorkerEvent::Notice(format!(
                            "已批准设备 {device_id}（{state}）"
                        )));
                    }
                    TrustActionSuccess::Rejected { request_id } => {
                        self.emit(WorkerEvent::DeviceRequestSettled {
                            request_id,
                            state: "rejected".to_owned(),
                        });
                        self.emit(WorkerEvent::Notice("已拒绝该设备请求".to_owned()));
                    }
                    TrustActionSuccess::Revoked { device_id } => {
                        self.emit(WorkerEvent::Notice(format!("已吊销设备 {device_id}")));
                    }
                    TrustActionSuccess::Purged { device_id } => {
                        self.emit(WorkerEvent::Notice(format!("已删除已吊销设备 {device_id}")));
                    }
                }
                self.handle_refresh_trust();
            }
            Ok(Err(error)) => {
                let text = if purge_failure {
                    purge_device_failure_text(&error)
                } else {
                    format!("{action_text}失败：{error}")
                };
                self.emit(WorkerEvent::TrustActionFailed(text));
            }
            Err(interrupt) => self.emit(WorkerEvent::TrustActionFailed(interrupt_text(
                interrupt,
                action_text,
            ))),
        }
    }

    /// 重命名**当前设备**（`PATCH /auth/devices/{deviceId}`，唯一改名渠道；可重名）。
    ///
    /// 成功：先推 [`WorkerEvent::DeviceRenamed`]（服务端返回的权威 `DeviceInfo`，UI 据此更新
    /// 本地显示缓存并关闭弹窗），再刷新信任快照（设备列表）；失败：推
    /// [`WorkerEvent::DeviceRenameFailed`]（保留弹窗与输入，映射 `invalid_device_name` 等错误）。
    /// 仅当前设备可改名由服务端强制（其它设备 → `forbidden_device`）；UI 仅对当前设备给入口。
    pub(super) fn handle_rename_device(&mut self, device_id: String, name: String) {
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::DeviceRenameFailed {
                error: "未登录：不能重命名设备".to_owned(),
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
                async { core.rename_device(&device_id, &name).await },
            )
        };
        match outcome {
            Ok(Ok(device)) => {
                self.emit(WorkerEvent::DeviceRenamed { device });
                self.handle_refresh_trust();
            }
            Ok(Err(error)) => self.emit(WorkerEvent::DeviceRenameFailed {
                error: rename_device_failure_text(&error),
            }),
            Err(interrupt) => self.emit(WorkerEvent::DeviceRenameFailed {
                error: interrupt_text(interrupt, "重命名设备"),
            }),
        }
    }
}
