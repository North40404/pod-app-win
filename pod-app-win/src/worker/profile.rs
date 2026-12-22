//! 本人资料更新（`PATCH /auth/me`）：昵称 / 头像。
//!
//! 成功：把新 `AccountProfile` 原样交回 UI（`ProfileUpdated`），UI 更新当前 auth 与 session
//! 元数据；失败不清空/不修改当前资料，只返回可读错误文案。

use super::*;

impl Worker {
    /// 处理 `UiCommand::UpdateProfile`（`nickname`/`avatar` 至少一个；`None` = 不改）。
    ///
    /// 头像空串是合法清空值；`None` 与 `Some("")` 语义不同。
    pub(super) fn handle_update_profile(
        &mut self,
        nickname: Option<String>,
        avatar: Option<String>,
    ) {
        if self.core.is_none() || !self.logged_in {
            self.emit(WorkerEvent::ProfileUpdateFailed(
                "保存资料失败：未登录，无法修改个人资料".to_owned(),
            ));
            return;
        }
        if nickname.is_none() && avatar.is_none() {
            self.emit(WorkerEvent::ProfileUpdateFailed(
                "保存资料失败（invalid_request）：至少需要修改昵称或头像".to_owned(),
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
                    core.update_profile(nickname.as_deref(), avatar.as_deref())
                        .await
                },
            )
        };
        match outcome {
            Ok(Ok(profile)) => {
                self.emit(WorkerEvent::ProfileUpdated(profile));
            }
            Ok(Err(error)) => {
                self.emit(WorkerEvent::ProfileUpdateFailed(profile_failure_text(
                    &error,
                )));
            }
            Err(interrupt) => {
                self.emit(WorkerEvent::ProfileUpdateFailed(interrupt_text(
                    interrupt,
                    "更新资料",
                )));
            }
        }
    }
}

/// 资料更新失败文案：保留服务端机读码，常见字段错误翻成可操作提示。
pub(super) fn profile_failure_text(error: &CoreError) -> String {
    match error.code() {
        Some(code) if code == codes::INVALID_NICKNAME => {
            format!("保存资料失败（{code}）：昵称需为 1–32 个字符且不能包含换行/控制字符")
        }
        Some(code) if code == codes::INVALID_AVATAR => {
            format!("保存资料失败（{code}）：头像无效或超过 65535 字节上限")
        }
        Some(code) if code == codes::INVALID_REQUEST => {
            format!("保存资料失败（{code}）：至少需要修改昵称或头像")
        }
        Some(code) if code == codes::FORBIDDEN_ROLE => {
            format!("保存资料失败（{code}）：当前登录角色不能修改个人资料")
        }
        _ => format!("保存资料失败：{error}"),
    }
}
