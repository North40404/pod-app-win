//! 设置页动作：字号/主题/通知/自动登录/关窗行为、偏好落盘、目录与缓存、复制账号/设备信息。
//!
//! 危险操作（清空本机数据/清空缓存/忘记密钥）的二次确认状态在 [`super::dialogs`]；
//! 本模块只做「已确认后」的设置应用与持久化。

use super::state::*;
use super::support::{CacheStats, cache_stats, open_in_file_explorer};
use super::*;

/// D-04 纯规则：根据在途信任请求表算出两个共享布尔（任何请求→loading；批准/拒绝→request busy）。
///
/// 用引用表而非两个独立 bool，保证 `TrustState`/`TrustActionFailed` 只清自己的 request id。
pub(super) fn trust_busy_flags(inflight: &HashMap<u64, TrustRequestKind>) -> (bool, bool) {
    (
        !inflight.is_empty(),
        inflight.values().any(|kind| {
            matches!(
                kind,
                TrustRequestKind::Approve(_) | TrustRequestKind::Reject(_)
            )
        }),
    )
}
impl PodApp {
    // ==================================================================
    // 信任设备（设置页「账号与设备」）
    // ==================================================================

    /// 依据在途请求表重算 UI 共享布尔态（D-04）：任何信任请求→trust_loading；仍有批准/拒绝→device_request_busy。
    pub(super) fn sync_trust_busy_flags(&mut self) {
        let (loading, request_busy) = trust_busy_flags(&self.trust_inflight);
        self.trust_loading = loading;
        self.device_request_busy = request_busy;
    }

    fn track_trust_request(&mut self, request_id: u64, kind: TrustRequestKind) {
        self.trust_inflight.insert(request_id, kind);
        self.sync_trust_busy_flags();
    }

    /// 请求刷新设备列表与 pending。
    pub fn refresh_trust(&mut self) {
        if !self.authenticated() || self.trust_loading {
            return;
        }
        self.trust_error = None;
        if let Some(request_id) = self.enqueue_with_id(UiCommand::RefreshTrust) {
            self.track_trust_request(request_id, TrustRequestKind::Refresh);
        }
    }

    /// 批准一条 pending。
    pub fn approve_device_request(&mut self, request_id: String) {
        if !self.authenticated() {
            return;
        }
        self.trust_error = None;
        if let Some(id) = self.enqueue_with_id(UiCommand::ApproveDeviceRequest {
            request_id: request_id.clone(),
        }) {
            self.track_trust_request(id, TrustRequestKind::Approve(request_id));
        }
    }

    /// 拒绝一条 pending。
    pub fn reject_device_request(&mut self, request_id: String) {
        if !self.authenticated() {
            return;
        }
        self.trust_error = None;
        if let Some(id) = self.enqueue_with_id(UiCommand::RejectDeviceRequest {
            request_id: request_id.clone(),
        }) {
            self.track_trust_request(id, TrustRequestKind::Reject(request_id));
        }
    }

    /// 吊销一台非当前设备。
    pub fn revoke_device(&mut self, device_id: String) {
        if !self.authenticated() {
            return;
        }
        self.trust_error = None;
        if let Some(id) = self.enqueue_with_id(UiCommand::RevokeDevice {
            device_id: device_id.clone(),
        }) {
            self.track_trust_request(id, TrustRequestKind::Revoke(device_id));
        }
    }

    /// 请求「删除已吊销设备」（普通二次确认；仅已吊销且非当前设备可点）。
    pub fn request_purge_device(&mut self, device_id: String) {
        if !self.authenticated() {
            return;
        }
        let eligible = self.trust_devices.iter().any(|device| {
            device.device_id == device_id && device.revoked_at.is_some() && !device.current
        });
        if !eligible {
            return;
        }
        self.trust_error = None;
        self.trust_purge_pending = Some(device_id);
    }

    /// 取消「删除已吊销设备」确认（不发送命令）。
    pub fn cancel_purge_device(&mut self) {
        self.trust_purge_pending = None;
    }

    /// 确认「删除已吊销设备」：入队 `UiCommand::PurgeDevice`（硬删 + 级联清理）。
    ///
    /// 成功由 worker `Notice` + `TrustState` 回填；失败由 `TrustActionFailed` 回填。
    pub fn confirm_purge_device(&mut self) {
        let Some(device_id) = self.trust_purge_pending.take() else {
            return;
        };
        if !self.authenticated() {
            return;
        }
        self.trust_error = None;
        if let Some(id) = self.enqueue_with_id(UiCommand::PurgeDevice {
            device_id: device_id.clone(),
        }) {
            self.track_trust_request(id, TrustRequestKind::Purge(device_id));
        }
    }

    /// 用服务端权威设备名更新本地显示缓存并持久化（仅登录成功同步 / 重命名成功调用）。
    ///
    /// `name` 原样写入（不 trim/不校验；`Some("")` 也保持空串）；普通 trust 刷新不走这里。
    pub fn apply_server_device_name(&mut self, name: &str) {
        self.ui_settings.device_name = Some(name.to_owned());
        self.persist_ui_settings();
        info!("app", "设备名显示缓存已按服务端当前设备名更新");
    }

    /// 打开当前设备重命名弹窗（预填服务端当前名字；仅 `current && 未吊销` 可打开）。
    pub fn request_rename_device(&mut self, device_id: String) {
        if !self.authenticated() {
            return;
        }
        let Some(device) = self
            .trust_devices
            .iter()
            .find(|device| device.device_id == device_id)
        else {
            return;
        };
        if !device.current || device.revoked_at.is_some() {
            return;
        }
        self.device_rename = Some(DeviceRenameDialog::for_current(
            &device.device_id,
            &device.name,
        ));
    }

    /// 取消当前设备重命名（在途时不可取消，避免与回包竞态）。
    pub fn cancel_device_rename(&mut self) {
        if self
            .device_rename
            .as_ref()
            .is_some_and(|dialog| dialog.submitting)
        {
            return;
        }
        self.device_rename = None;
    }

    /// 提交当前设备重命名：本地校验（trim / 1–32 码点 / 非空 / 禁控制字符）→ 仅当前设备核对
    /// → `UiCommand::RenameDevice`（只传当前设备 id）。服务端权威校验/错误映射由 worker 回包。
    pub fn submit_device_rename(&mut self) {
        let Some(dialog) = self.device_rename.as_ref() else {
            return;
        };
        if dialog.submitting {
            return;
        }
        let name = match validate_device_name_input(&dialog.name) {
            Ok(name) => name,
            Err(error) => {
                if let Some(dialog) = self.device_rename.as_mut() {
                    dialog.error = Some(error);
                }
                return;
            }
        };
        if !self.authenticated() {
            return;
        }
        let device_id = dialog.device_id.clone();
        // 只允许当前未吊销设备：设备列表可能已刷新（弹窗打开后设备被吊销/切换）。
        let eligible = self.trust_devices.iter().any(|device| {
            device.device_id == device_id && device.current && device.revoked_at.is_none()
        });
        if !eligible {
            if let Some(dialog) = self.device_rename.as_mut() {
                dialog.error =
                    Some("仅当前设备可重命名（设备列表已变化，请刷新后重试）".to_owned());
            }
            return;
        }
        if let Some(dialog) = self.device_rename.as_mut() {
            dialog.name = name.clone();
            dialog.error = None;
            dialog.submitting = true;
        }
        if !self.enqueue(UiCommand::RenameDevice { device_id, name })
            && let Some(dialog) = self.device_rename.as_mut()
        {
            dialog.submitting = false;
            dialog.error = Some("本地数据服务不可用：重命名未发送，请重试".to_owned());
        }
    }

    // ==================================================================
    // UI 偏好（settings.json v1；字号/通知/关窗行为/主题预设）
    // ==================================================================

    /// 应用字号档（`desktop/10` §3.3/§5.2）：量化 → 重建主题 → 热生效 → 原子写盘。
    ///
    /// 热生效链路：`ThemeTokens.font_scale` → 页面 `theme.font_*()` 全部按新字号绘制；
    /// 聊天帧 `commit_layout` 检测 `FontScale` 档变化 → `LayoutEpoch + 1` + 行高缓存全清 +
    /// `HeightIndex` 重建 + 同帧锚点补偿（S6/D-05，`desktop/10` §3.9.2）。
    pub fn set_font_scale(&mut self, font_scale: f32) {
        let font_scale = ui_prefs::quantize_font_scale(font_scale);
        if (font_scale - self.ui_settings.font_scale).abs() <= f32::EPSILON {
            return;
        }
        let previous = self.ui_settings.font_scale;
        self.ui_settings.font_scale = font_scale;
        self.theme = ThemeTokens::with_font_scale(font_scale);
        self.theme.apply(&self.egui_ctx);
        self.persist_ui_settings();
        info!(
            "app",
            "字号缩放：{previous} → {font_scale}（热生效；LayoutEpoch 由聊天帧 bump，缓存重建）"
        );
        let now = self.frame_time;
        self.set_notice(
            format!(
                "字号已切换为 {}（即时生效；滚动位置按行锚点保持）",
                ui_prefs::font_scale_label(font_scale)
            ),
            now,
        );
    }

    /// 应用主题预设（1.0.0 只有 `pod-dark`；其它 id 忽略并提示）。
    pub fn set_theme_preset(&mut self, preset: &str) {
        if preset != ui_prefs::DEFAULT_THEME_PRESET {
            let now = self.frame_time;
            self.set_notice(
                "主题预设本期只提供「深色（pod-dark）」；亮色/跟随系统后续版本",
                now,
            );
            return;
        }
        if self.ui_settings.theme_preset == preset {
            return;
        }
        self.ui_settings.theme_preset = preset.to_owned();
        self.theme = ThemeTokens::with_font_scale(self.ui_settings.font_scale);
        self.theme.apply(&self.egui_ctx);
        self.persist_ui_settings();
        let now = self.frame_time;
        self.set_notice("已切换主题预设：深色（pod-dark）", now);
    }

    /// 桌内通知开关（`desktop/01` §6.2；热生效 + 持久化）。
    pub fn set_notifications(&mut self, enabled: bool) {
        if self.ui_settings.notifications == enabled {
            return;
        }
        self.ui_settings.notifications = enabled;
        self.persist_ui_settings();
        let now = self.frame_time;
        self.set_notice(
            if enabled {
                "桌内通知已开启（窗口不可见/非当前会话时弹原生通知）"
            } else {
                "桌内通知已关闭（未读与托盘提示仍正常）"
            },
            now,
        );
    }

    /// 聊天页性能诊断浮层开关（设置→诊断；持久化，热生效）。
    pub fn set_diagnostics_hud(&mut self, enabled: bool) {
        if self.ui_settings.diagnostics_hud == enabled {
            return;
        }
        self.ui_settings.diagnostics_hud = enabled;
        self.chat_list.set_show_diagnostics(enabled);
        self.persist_ui_settings();
        let now = self.frame_time;
        self.set_notice(
            if enabled {
                "已开启性能诊断浮层（仅排障用）"
            } else {
                "已关闭性能诊断浮层"
            },
            now,
        );
    }

    /// 设置→诊断「启用手动刷新功能」开关（持久化，热生效）。
    /// 关闭时只隐藏会话页与联系人页的「刷新」入口，自动同步/自动加载不受影响。
    pub fn set_manual_refresh_enabled(&mut self, enabled: bool) {
        if self.ui_settings.manual_refresh_enabled == enabled {
            return;
        }
        self.ui_settings.manual_refresh_enabled = enabled;
        self.persist_ui_settings();
        let now = self.frame_time;
        self.set_notice(
            if enabled {
                "已开启手动刷新功能（会话页与联系人页显示「刷新」）"
            } else {
                "已关闭手动刷新功能（已隐藏「刷新」入口）"
            },
            now,
        );
    }

    /// 启动自动登录开关（`settings.json` v3 `auto_login`；1.0.0-rc2）。
    ///
    /// 只影响**下次启动**的自动登录尝试：关闭后启动直接到登录页；`session` 记录与
    /// DPAPI 设备密钥都保留，手动登录仍走设备密钥挑战登录（core/03 §5.3）。
    pub fn set_auto_login(&mut self, enabled: bool) {
        if self.ui_settings.auto_login == enabled {
            return;
        }
        self.ui_settings.auto_login = enabled;
        self.persist_ui_settings();
        info!(
            "app",
            "启动自动登录已{}（settings.json v3 auto_login；设备密钥保留）",
            if enabled { "开启" } else { "关闭" }
        );
        let now = self.frame_time;
        self.set_notice(
            if enabled {
                "已开启启动自动登录：下次启动无需输入密码"
            } else {
                "已关闭启动自动登录：下次启动到登录页（设备密钥保留，可手动登录）"
            },
            now,
        );
    }

    /// 关窗行为（隐藏到托盘 / 退出；热生效 + 持久化，`desktop/01` §2.8）。
    pub fn set_close_behavior(&mut self, behavior: CloseBehavior) {
        if self.ui_settings.close_behavior == behavior {
            return;
        }
        self.ui_settings.close_behavior = behavior;
        self.persist_ui_settings();
        info!("app", "关窗行为已切换为 {}（热生效）", behavior.key());
        let now = self.frame_time;
        let text = match behavior {
            CloseBehavior::HideToTray => {
                "关窗行为：隐藏到托盘（保留消息接收；托盘「退出 Pod」才退出）"
            }
            CloseBehavior::Quit => "关窗行为：退出程序（点关闭按钮将有序退出）",
        };
        self.set_notice(text, now);
    }

    /// 设置页「窗口大小」预设：记录到下一帧（`PodApp::ui` 有 winit 窗口可读显示器信息），
    /// 由 `apply_pending_window_size_preset` 居中/缩放并立即写入 window.json。
    pub fn request_window_size_preset(&mut self, preset: crate::layout::WindowSizePreset) {
        self.pending_window_size_preset = Some(preset);
        self.egui_ctx.request_repaint();
    }

    /// 设置页「恢复默认布局」：窗口恢复 1100×720 并居中（取消最大化/全屏）+
    /// 会话列表宽度恢复 260（settings.json）；其它偏好与数据不变。
    pub fn reset_layout_defaults(&mut self) {
        self.ui_settings.conversation_list_width = crate::layout::CONVERSATION_LIST_WIDTH_DEFAULT;
        self.persist_ui_settings();
        self.reset_conversation_list_panel = true;
        self.conversation_list_width_dirty = false;
        self.pending_window_size_preset = Some(crate::layout::WindowSizePreset::Default);
        let now = self.frame_time;
        self.set_notice("已恢复默认布局：窗口 1100×720 居中，会话列表宽度 260", now);
        self.egui_ctx.request_repaint();
    }

    /// 会话列表拖动后观察到的外框宽度：夹到 180–360 并热更新到 `ui_settings`；
    /// 指针松开后才写盘（拖动期间只更新内存，避免每帧写 settings.json）。
    pub(super) fn observe_conversation_list_width(&mut self, width: f32) {
        let width = crate::layout::sanitize_conversation_list_width(width);
        if (width - self.ui_settings.conversation_list_width).abs() > 0.5 {
            self.ui_settings.conversation_list_width = width;
            self.conversation_list_width_dirty = true;
        }
        if self.conversation_list_width_dirty
            && !self.egui_ctx.input(|input| input.pointer.any_down())
        {
            self.conversation_list_width_dirty = false;
            self.persist_ui_settings();
            info!(
                "app",
                "会话列表宽度已保存：{}", self.ui_settings.conversation_list_width
            );
        }
    }

    /// 当前生效的附件下载/保存目录（自定义路径优先，否则 `下载\Pod`）。
    #[must_use]
    pub fn effective_download_dir(&self) -> std::path::PathBuf {
        self.ui_settings
            .download_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(crate::attachments::downloads_dir)
    }

    /// 设置→文件与缓存→更改下载位置：系统文件夹选择器；取消不改变设置。
    pub fn change_download_dir(&mut self) {
        let current = self.effective_download_dir();
        // 默认 `Downloads\Pod` 首次使用时可能尚未创建：选择器从已存在的父目录开始。
        let initial = if current.is_dir() {
            current
        } else {
            let existing_parent = current
                .parent()
                .filter(|parent| parent.is_dir())
                .map(std::path::Path::to_path_buf);
            existing_parent.unwrap_or(current)
        };
        match crate::platform::folder_picker::pick_folder(Some(&initial)) {
            Ok(Some(path)) => self.set_download_dir(Some(path)),
            Ok(None) => {}
            Err(error) => {
                let now = self.frame_time;
                self.set_notice(format!("无法更改下载位置：{error}"), now);
            }
        }
    }

    /// 设置→文件与缓存→恢复默认（`下载\Pod`）。
    pub fn reset_download_dir(&mut self) {
        self.set_download_dir(None);
    }

    /// 应用下载目录：创建目录 → 持久化 → 通知 worker（运行中热生效；worker 未运行则下次启动生效）。
    fn set_download_dir(&mut self, dir: Option<std::path::PathBuf>) {
        let now = self.frame_time;
        let stored = if let Some(path) = dir {
            if path.as_os_str().is_empty() {
                self.set_notice("下载位置不能为空", now);
                return;
            }
            if let Err(error) = std::fs::create_dir_all(&path) {
                self.set_notice(format!("无法使用此下载位置：{error}"), now);
                return;
            }
            let Some(text) = path.to_str().map(str::to_owned) else {
                self.set_notice("下载位置包含无法表示的字符", now);
                return;
            };
            self.ui_settings.download_dir = Some(text.clone());
            Some(text)
        } else {
            self.ui_settings.download_dir = None;
            None
        };
        self.persist_ui_settings();
        let _ = self.enqueue(UiCommand::SetDownloadDir { dir: stored });
        let target = self.effective_download_dir();
        let text = if self.ui_settings.download_dir.is_some() {
            format!("下载位置已改为 {}", target.display())
        } else {
            format!("已恢复默认下载位置：{}", target.display())
        };
        info!("app", "附件下载位置：{}", target.display());
        self.set_notice(text, now);
    }

    /// 原子写 `settings.json`（失败只记错误 + 设置页提示，不回滚内存设置，`desktop/10` §4.4）。
    pub fn persist_ui_settings(&mut self) {
        match ui_prefs::save_to(&self.settings_path, &self.ui_settings) {
            Ok(()) => {
                self.settings_error = None;
                // 首次成功写盘后「缺失」变为「已载入」；坏文件/未知版本的备份说明保留
                // （用户仍需知道原文件被备份）。
                if matches!(self.settings_outcome, SettingsOutcome::Missing) {
                    self.settings_outcome = SettingsOutcome::Loaded;
                }
            }
            Err(error) => {
                warn!("app", "UI 偏好写入失败（本次运行仍生效）：{error}");
                self.settings_error = Some(error);
            }
        }
    }

    /// 设置页「偏好文件」状态行（路径 + 读取结果 + 写盘错误）。
    #[must_use]
    pub fn settings_status(&self) -> String {
        let mut text = format!(
            "{}（{}）",
            self.settings_path.display(),
            self.settings_outcome.note()
        );
        if let Some(error) = &self.settings_error {
            text.push_str(&format!(" · 上次写入失败：{error}"));
        }
        text
    }

    /// 复制设备 ID 到剪贴板（`desktop/01` §6.3；平台能力经 egui 上下文，UI 不碰密钥）。
    pub fn copy_device_id(&mut self) {
        let Some(auth) = &self.auth else {
            let now = self.frame_time;
            self.set_notice("未登录：没有可复制的设备 ID", now);
            return;
        };
        let device_id = auth.device_id.clone();
        self.egui_ctx.copy_text(device_id.clone());
        let now = self.frame_time;
        self.set_notice(format!("已复制设备 ID：{device_id}"), now);
    }

    /// 打开本地数据目录（资源管理器）；失败给可读提示，不 panic。
    pub fn open_data_dir(&mut self) {
        let path = self.data_dir.clone();
        let text = match open_in_file_explorer(&path) {
            Ok(()) => format!("已打开数据目录：{}", path.display()),
            Err(error) => format!("{OPEN_DIR_FAILED}：{error}"),
        };
        let now = self.frame_time;
        self.set_notice(text, now);
    }

    /// 打开日志目录（`%LOCALAPPDATA%\Pod\rust`；无日志文件时打开其父目录）。
    pub fn open_log_dir(&mut self) {
        let target = crate::logging::log_path().map_or_else(platform::app_state_dir, |path| {
            path.parent()
                .map_or_else(platform::app_state_dir, std::path::Path::to_path_buf)
        });
        let text = match open_in_file_explorer(&target) {
            Ok(()) => format!("已打开日志目录：{}", target.display()),
            Err(error) => format!("{OPEN_DIR_FAILED}：{error}"),
        };
        let now = self.frame_time;
        self.set_notice(text, now);
    }

    /// 本地缓存统计（`<data_dir>/cache` 下字节数与文件数；设置页「文件与缓存」）。
    #[must_use]
    pub fn cache_stats(&self) -> CacheStats {
        cache_stats(&self.data_dir.join("cache"))
    }

    /// 复制当前账号 AccountId（设置页「账号与设备」；accountId 是公开联系方式）。
    pub fn copy_account_id(&mut self) {
        let Some(auth) = &self.auth else {
            let now = self.frame_time;
            self.set_notice("未登录：没有可复制的账号 ID", now);
            return;
        };
        let account_id = auth.account_id.clone();
        self.egui_ctx.copy_text(account_id.clone());
        info!(
            "app",
            "已复制账号 ID（account={}）",
            crate::logging::mask_account_id(&account_id)
        );
        let now = self.frame_time;
        self.set_notice("已复制账号 ID（发给好友即可加好友；它不能用来登录）", now);
    }
}
