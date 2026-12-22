//! 弹窗/危险操作状态层：一次性找回码、清空本机数据、清空缓存、忘记密钥、
//! 新建·编辑 Agent 的开关与确认处理，以及浮层 Esc 关闭策略。
//!
//! 绘制仍在 [`crate::ui`]（`ui::recovery` / `ui::settings` / `ui::contacts`），
//! 本模块只维护状态与命中确认后的命令入队。

use super::state::*;
use super::*;

impl PodApp {
    /// 请求「忘记本机密钥」（进入二次确认；设置页危险操作）。
    pub fn request_forget_key(&mut self) {
        self.forget_key_pending = true;
    }

    /// 取消「忘记本机密钥」确认。
    pub fn cancel_forget_key(&mut self) {
        self.forget_key_pending = false;
    }

    /// 确认「忘记本机密钥」：worker 删除 DPAPI 文件 + 解绑，并清除会话记录（下次需重新注册）。
    pub fn confirm_forget_key(&mut self) {
        if !self.forget_key_pending {
            return;
        }
        self.forget_key_pending = false;
        let now = self.frame_time;
        if self.enqueue(UiCommand::ForgetDeviceKey) {
            self.set_notice("正在删除本机设备密钥…", now);
        }
    }

    // ==================================================================
    // 一次性找回码模态（S4 §3.4）与清空本机数据（S4 §7.3）
    // ==================================================================

    /// 注册/找回成功后弹出一次性恢复种子模态（必须确认才关闭；关闭即丢弃明文）。
    ///
    /// 来源是 worker `Authenticated` 事件里的 `AuthInfo.recovery_seed`：只在本进程内存里
    /// 存在到用户点「我已保存」；不落盘、不写日志、不再次显示（v0.4 §3）。
    pub fn show_recovery_modal(&mut self, auth: &AuthInfo, source: RecoveryCodeSource) {
        let Some(seed) = auth.recovery_seed.as_ref().map(|seed| seed.display()) else {
            // 客户端未生成（防御）：不弹空模态，不伪造恢复种子。
            info!(
                "app",
                "注册/找回结果未带恢复种子（不弹一次性模态；account={}）",
                crate::logging::mask_account_id(&auth.account_id)
            );
            return;
        };
        self.recovery_modal = Some(RecoveryCodeModal {
            recovery_code: seed,
            account_id: auth.account_id.clone(),
            source,
            copied: false,
            confirm: dialog::NumericConfirm::generate(),
        });
        // 安全：日志只记录「有一次恢复种子展示」，绝不记录种子本身。
        info!(
            "app",
            "一次性恢复种子模态已展示（account={}，来源={source:?}；种子不落盘/不写日志）",
            crate::logging::mask_account_id(&auth.account_id)
        );
    }

    /// 复制一次性找回码到剪贴板（只读内存值；不落盘）。
    pub fn copy_recovery_code(&mut self) {
        let Some(modal) = self.recovery_modal.as_ref() else {
            return;
        };
        let code = modal.recovery_code.clone();
        self.egui_ctx.copy_text(code);
        if let Some(modal) = self.recovery_modal.as_mut() {
            modal.copied = true;
        }
        let now = self.frame_time;
        self.set_notice(
            "已复制恢复种子（只显示这一次，请立即妥善保存；勿截图外传）",
            now,
        );
    }

    /// 复制一次性模态里的 accountId（加好友用；accountId 不是凭证）。
    pub fn copy_recovery_account_id(&mut self) {
        let Some(modal) = self.recovery_modal.as_ref() else {
            return;
        };
        let account_id = modal.account_id.clone();
        self.egui_ctx.copy_text(account_id);
        let now = self.frame_time;
        self.set_notice("已复制账号 ID（用于加好友；不用于登录凭证）", now);
    }

    /// 确认「我已保存」：关闭模态并**立即丢弃内存明文**（此后本进程不再持有找回码）。
    ///
    /// 返回是否真正关闭（`false` = 没有模态）。业务上这是唯一关闭途径（Esc/点遮罩无效）。
    pub fn confirm_recovery_code(&mut self) -> bool {
        let Some(modal) = self.recovery_modal.take() else {
            return false;
        };
        info!(
            "app",
            "一次性找回码模态已确认并丢弃（account={}，来源={:?}）",
            crate::logging::mask_account_id(&modal.account_id),
            modal.source
        );
        true
    }

    /// 请求「清空本机数据」（危险操作二次确认；生成 6 位随机数字）。
    ///
    /// 确认后：停 worker → 删除 `data_dir` + DPAPI 密钥 → 清 `settings.json` 会话 → 回登录页。
    /// **不可恢复**（服务器端账号仍在；本机可用 accountId + 找回码找回，或重新注册）。
    pub fn request_clear_local_data(&mut self) {
        if self.demo_mode {
            let now = self.frame_time;
            self.set_notice("演示模式不支持清空本机数据（未写入真实账号数据）", now);
            return;
        }
        self.clear_local_data = Some(ClearLocalDataDialog {
            confirm: dialog::NumericConfirm::generate(),
            error: None,
        });
    }

    /// 取消「清空本机数据」确认。
    pub fn cancel_clear_local_data(&mut self) {
        self.clear_local_data = None;
    }

    /// 确认「清空本机数据」：校验 6 位数字 → 停 worker → 平台层删除 → 清会话 → 回登录页。
    ///
    /// 删除动作全部在 [`platform::wipe`]（平台/存储层）；本方法只负责顺序与 UI 状态。
    /// 失败也不会 panic：逐项汇总为状态条提示（用户可关闭 Pod 后重试/手工删除）。
    pub fn confirm_clear_local_data(&mut self) {
        let Some(dialog) = self.clear_local_data.as_ref() else {
            return;
        };
        if !dialog.confirm.matches() {
            if let Some(dialog) = self.clear_local_data.as_mut() {
                dialog.error = Some(format!(
                    "确认码不一致：请输入界面上显示的 6 位数字（{}）",
                    dialog.confirm.code
                ));
            }
            return;
        }
        self.clear_local_data = None;
        let now = self.frame_time;

        // 1) 停 worker（释放本地库/缓存文件句柄与网络连接）。join 失败也继续删（进程退出兜底）。
        let stopped = if let Some(mut worker) = self.worker.take() {
            worker.shutdown()
        } else {
            true
        };
        info!(
            "app",
            "清空本机数据：worker 已停止（join={stopped}），开始删除 data_dir={}",
            self.data_dir.display()
        );

        // 2) 平台/存储层删除（data_dir + DPAPI 设备密钥）。
        let report = platform::wipe::clear_local_data(&self.data_dir);

        // 3) 清 settings.json 会话记录（偏好保留）+ 复位 UI 登录态（回登录页）。
        self.clear_session_record();
        // 设备名显示缓存随「清空本机数据」回 None（之后显示默认「Pod桌面端」）；
        // 主动登出/忘记密钥/吊销不清（本地有值继续显示）。
        self.ui_settings.device_name = None;
        self.persist_ui_settings();
        self.reset_after_logout();
        self.register_blocked = None;
        self.login.mode = LoginMode::Register;
        self.login.password.clear();
        self.login.invite_code.clear();
        self.login.recover = RecoverForm::default();
        self.key_persistent = Some(false);
        self.key_detail = "本机数据已清空：设备密钥已删除，需要重新注册".to_owned();

        // 4) 重开 worker（全新 dataDir；core 本地身份为空 → 可以注册）。
        self.init_core();

        self.set_notice(report.summary(), now);
        info!(
            "app",
            "清空本机数据完成（data_dir 删除={}，密钥删除={}，错误 {} 条）",
            report.removed_data_dir,
            report.removed_key_files,
            report.errors.len()
        );
    }

    /// 请求清空本地缓存（进入二次确认态，不直接删除）。
    pub fn request_clear_cache(&mut self) {
        self.cache_clear_pending = true;
    }

    /// 取消清空缓存确认。
    pub fn cancel_clear_cache(&mut self) {
        self.cache_clear_pending = false;
    }

    /// 二次确认后清空本地文件缓存（`<data_dir>/cache/files`、`cache/tmp`、`cache/attachments`；
    /// **不动** `profile.db`）。
    ///
    /// 只清「可重新下载的字节缓存」与临时文件：会话/消息/已读游标等业务数据全部保留
    /// （`core/02` §11；失败逐目录跳过并汇总提示，不 panic）。
    pub fn confirm_clear_cache(&mut self) {
        self.cache_clear_pending = false;
        // 附件异步下载：清缓存前先 +1 代次（共享 Arc<AtomicU64>）→ worker 丢弃在途旧结果，
        // 不再回写刚清掉的缓存（worker 自己的旧下载结果按代次静默丢弃）。
        self.bump_download_epoch();
        let cache_dir = self.data_dir.join("cache");
        let mut removed = 0usize;
        let mut failed = Vec::new();
        for name in ["files", "tmp"] {
            let dir = cache_dir.join(name);
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => failed.push(format!("{}：{error}", dir.display())),
            }
        }
        // 附件缓存走 attachments 模块的统一入口（目录不存在视为成功）。
        let attachments_dir = cache_dir.join("attachments");
        if attachments_dir.exists() {
            match attachments::clear_cache(&attachments_dir) {
                Ok(()) => removed += 1,
                Err(error) => failed.push(format!("{}：{error}", attachments_dir.display())),
            }
        }
        // UI 侧纹理/状态一并释放（图片会按需重新下载到缓存）。
        attachments::reset();
        self.viewer = None;
        let stats = self.cache_stats();
        let now = self.frame_time;
        let text = if failed.is_empty() {
            format!(
                "已清空本地缓存（{removed} 个目录）；当前缓存 {}",
                stats.label()
            )
        } else {
            format!("部分缓存未能清空：{}", failed.join("；"))
        };
        self.set_notice(text, now);
    }

    /// 打开「＋ 新建 Agent」弹窗（1.0.0-rc2；未登录/演示模式只提示，不弹）。
    pub fn open_agent_create(&mut self) {
        if self.demo_mode {
            let now = self.frame_time;
            self.set_notice("演示模式不能创建 agent（登录真实服务器后可用）", now);
            return;
        }
        if !self.authenticated() {
            let now = self.frame_time;
            self.set_notice("未登录：登录后才能新建 agent", now);
            return;
        }
        self.agent_create = Some(contacts::AgentCreateDialog::new());
    }

    /// 关闭「＋ 新建 Agent」弹窗（取消/ESC/点击遮罩）。
    pub fn close_agent_create(&mut self) {
        self.agent_create = None;
    }

    /// 提交「＋ 新建 Agent」：本地校验通过后入队 `UiCommand::CreateAgent`。
    ///
    /// 在途时弹窗按钮置灰（`submitting`），结果由 [`WorkerEvent::AgentCreated`] /
    /// [`WorkerEvent::AgentCreateFailed`] 回填（成功关闭 + 列表刷新；失败弹窗内错误条）。
    pub fn submit_agent_create(&mut self) {
        let Some(dialog) = self.agent_create.as_ref() else {
            return;
        };
        if dialog.submitting {
            return;
        }
        let name = match contacts::validate_agent_name_input(&dialog.name) {
            Ok(name) => name,
            Err(error) => {
                if let Some(dialog) = self.agent_create.as_mut() {
                    dialog.error = Some(error);
                }
                return;
            }
        };
        let visibility = dialog.visibility.clone();
        if !self.enqueue(UiCommand::CreateAgent {
            name: name.clone(),
            visibility: Some(visibility),
        }) {
            if let Some(dialog) = self.agent_create.as_mut() {
                dialog.error = Some("本地数据服务不可用：无法创建 agent".to_owned());
            }
            return;
        }
        if let Some(dialog) = self.agent_create.as_mut() {
            dialog.submitting = true;
            dialog.error = None;
        }
        let now = self.frame_time;
        self.set_notice(format!("正在创建 agent「{name}」…"), now);
    }

    /// 打开「编辑 Agent」弹窗（1.0.0-rc3：行尾 ⚙；未登录/演示模式只提示，不弹）。
    pub fn open_agent_edit(&mut self, agent_id: &str) {
        if self.demo_mode {
            let now = self.frame_time;
            self.set_notice("演示模式没有真实 agent（登录真实服务器后可编辑）", now);
            return;
        }
        if !self.authenticated() {
            let now = self.frame_time;
            self.set_notice("未登录：登录后才能编辑 agent", now);
            return;
        }
        // 提交中不重开弹窗（避免在途更新丢失回填目标）。
        if self
            .agent_edit
            .as_ref()
            .is_some_and(|dialog| dialog.submitting)
        {
            return;
        }
        let Some(agent) = self
            .agents
            .iter()
            .find(|agent| agent.agent_id == agent_id)
            .cloned()
        else {
            let now = self.frame_time;
            self.set_notice(
                "找不到该 agent（列表可能已过期；可在设置→诊断开启手动刷新后更新列表）",
                now,
            );
            return;
        };
        self.avatar_crop = None;
        self.agent_edit = Some(contacts::AgentEditDialog::from_agent(&agent));
    }

    /// 关闭「编辑 Agent」弹窗（取消/ESC/点击遮罩）。
    pub fn close_agent_edit(&mut self) {
        self.agent_edit = None;
        self.avatar_crop = None;
    }

    /// 提交「编辑 Agent」：本地校验通过后入队 `UiCommand::UpdateAgent`（`PATCH /agents/{id}`）。
    ///
    /// 在途时按钮置灰（`submitting`），结果由 [`WorkerEvent::AgentUpdated`] /
    /// [`WorkerEvent::AgentUpdateFailed`] 回填（成功关闭弹窗 + 刷新列表行；失败弹窗内错误条）。
    pub fn submit_agent_edit(&mut self) {
        let Some(dialog) = self.agent_edit.as_ref() else {
            return;
        };
        if dialog.submitting {
            return;
        }
        let (name, avatar, visibility) = match contacts::agent_edit_payload(dialog) {
            Ok(payload) => payload,
            Err(error) => {
                if let Some(dialog) = self.agent_edit.as_mut() {
                    dialog.error = Some(error);
                }
                return;
            }
        };
        let agent_id = dialog.agent_id.clone();
        if !self.enqueue(UiCommand::UpdateAgent {
            agent_id: agent_id.clone(),
            name: name.clone(),
            avatar,
            visibility,
        }) {
            if let Some(dialog) = self.agent_edit.as_mut() {
                dialog.error = Some("本地数据服务不可用：无法保存 agent".to_owned());
            }
            return;
        }
        if let Some(dialog) = self.agent_edit.as_mut() {
            dialog.submitting = true;
            dialog.error = None;
        }
        let now = self.frame_time;
        self.set_notice(format!("正在保存「{name}」的修改…"), now);
    }

    /// 提交「删除联系人」普通二次确认：入队 `UiCommand::DeleteAgent`（仅软删该联系人；
    /// 不 detach/不动桥接/不删历史消息与本地会话）。
    ///
    /// 仅在编辑弹窗的 `confirm_delete` 步骤接受调用；在途由 `deleting` 置灰（防重复），
    /// 结果由 `AgentDeleted`（关闭弹窗 + 列表刷新）或 `AgentDeleteFailed`（弹窗内错误条）回填。
    pub fn submit_agent_delete(&mut self) {
        let Some(dialog) = self.agent_edit.as_ref() else {
            return;
        };
        if !dialog.confirm_delete || dialog.deleting || dialog.submitting {
            return;
        }
        let agent_id = dialog.agent_id.clone();
        if !self.enqueue(UiCommand::DeleteAgent { agent_id }) {
            if let Some(dialog) = self.agent_edit.as_mut() {
                dialog.deleting = false;
                dialog.error = Some("本地数据服务不可用：无法删除联系人".to_owned());
            }
            return;
        }
        if let Some(dialog) = self.agent_edit.as_mut() {
            dialog.deleting = true;
            dialog.error = None;
        }
        let now = self.frame_time;
        self.set_notice("正在删除联系人…", now);
    }

    /// 关闭当前最上层弹窗/浮层（Esc→[`input::UiAction::CancelOrClose`]；没有弹窗时什么都不做，
    /// 绝不退出程序）。层级顺序：[`OVERLAY_STACK`]。
    ///
    /// **一次性找回码模态不响应 Esc**：S4 §3.4 要求必须点「我已保存」才能关闭
    /// （[`overlay_escape_closes`] 对它是 `false`）。
    pub(super) fn cancel_or_close(&mut self) {
        for layer in OVERLAY_STACK {
            if !self.overlay_present(layer) {
                continue;
            }
            if overlay_escape_closes(layer) {
                self.close_overlay(layer);
            }
            return;
        }
        if self.avatar_crop.is_some() {
            self.avatar_crop = None;
            return;
        }
        if self.group_remove_confirm.is_some() {
            self.group_remove_confirm = None;
            return;
        }
        if self.group_dissolve_confirm.is_some() {
            self.group_dissolve_confirm = None;
            return;
        }
        if self.group_create.is_some() {
            // 创建请求在途：与弹窗禁用按钮一致，不能偷偷关掉导致回执无处回填。
            if self
                .group_create
                .as_ref()
                .is_some_and(|dialog| dialog.submitting)
            {
                return;
            }
            self.group_create = None;
            return;
        }
        if self.profile_page.is_some() {
            self.close_profile_page();
            return;
        }
        if self.group_info_page.is_some() {
            self.close_group_info();
        }
    }

    /// 某浮层当前是否打开。
    pub(super) fn overlay_present(&self, layer: OverlayLayer) -> bool {
        match layer {
            OverlayLayer::DeviceRequestPopup => self.device_request_popup.is_some(),
            OverlayLayer::Viewer => self.viewer.is_some(),
            OverlayLayer::Reader => self.reader.is_some(),
            OverlayLayer::AgentCreate => self.agent_create.is_some(),
            OverlayLayer::AgentEdit => self.agent_edit.is_some(),
            OverlayLayer::ClearLocalData => self.clear_local_data.is_some(),
            OverlayLayer::ClearChat => self.clear_chat_confirm.is_some(),
            OverlayLayer::DeviceRename => self.device_rename.is_some(),
            OverlayLayer::RecoveryCode => self.recovery_modal.is_some(),
        }
    }

    /// 关闭某浮层（仅对允许 Esc 关闭的层调用；一次性找回码不在此列）。
    pub(super) fn close_overlay(&mut self, layer: OverlayLayer) {
        match layer {
            OverlayLayer::DeviceRequestPopup => self.dismiss_device_request_popup(),
            OverlayLayer::Viewer => self.viewer = None,
            OverlayLayer::Reader => self.close_reader(),
            OverlayLayer::AgentCreate => self.close_agent_create(),
            OverlayLayer::AgentEdit => self.close_agent_edit(),
            OverlayLayer::ClearLocalData => self.cancel_clear_local_data(),
            OverlayLayer::ClearChat => self.cancel_clear_chat(),
            OverlayLayer::DeviceRename => self.cancel_device_rename(),
            // 一次性找回码只能经「我已保存」确认关闭（S4 §3.4），此处不关闭。
            OverlayLayer::RecoveryCode => {}
        }
    }

    /// 当前是否存在动作层「弹窗上下文」的浮层（[`OVERLAY_STACK`] 任一层）。
    pub(super) fn dialog_open(&self) -> bool {
        OVERLAY_STACK
            .into_iter()
            .any(|layer| self.overlay_present(layer))
    }
}
