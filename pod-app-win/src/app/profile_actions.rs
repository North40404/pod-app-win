//! 用户资料页 / 头像选择与裁剪的 PodApp 动作层。
//!
//! 只在 UI 与 worker 之间转接：图片解码/裁剪/编码在 `ui::avatar`（纯函数），平台文件选择在
//! `platform::image_picker`，资料读写/校验在 worker + pod-core。

use super::*;
use crate::attachments;
use crate::ui::avatar;
use crate::ui::profile::{
    AvatarCropDialog, AvatarCropTarget, ProfilePage, normalize_profile_nickname_input,
    profile_update_payload,
};

/// 选择头像源文件的大小上限（压缩文件；解码后仍受附件 8192²/40 MB 限制）。
const AVATAR_SOURCE_MAX_BYTES: u64 = 32 * 1024 * 1024;

impl PodApp {
    /// 打开用户资料页（设置页「用户资料」和联系人页「昵称（我）」共用）。
    pub fn open_profile_page(&mut self) {
        let now = self.frame_time;
        if self.demo_mode {
            self.set_notice("演示模式没有真实账号资料（登录真实服务器后可查看）", now);
            return;
        }
        let Some(auth) = self.auth.as_ref() else {
            self.set_notice("未登录：登录后才能查看用户资料", now);
            return;
        };
        self.profile_page = Some(ProfilePage::from_values(
            &auth.account_id,
            &auth.nickname,
            &auth.avatar,
        ));
        self.avatar_crop = None;
        self.profile_update_request = None;
    }

    /// 关闭资料页（返回来源页）。
    pub fn close_profile_page(&mut self) {
        self.profile_page = None;
        self.avatar_crop = None;
    }

    /// 资料更新成功后把新昵称/头像写回 settings.json 的 session 元数据（自动登录展示用）。
    pub(super) fn persist_profile_session(&mut self) {
        let Some(auth) = self.auth.as_ref() else {
            return;
        };
        let nickname = auth.nickname.clone();
        let avatar = auth.avatar.clone();
        if let Some(session) = self.ui_settings.session.as_mut() {
            session.nickname = nickname.clone();
            session.avatar = avatar;
            self.login.nickname = nickname;
            self.persist_ui_settings();
            info!("app", "会话元数据已随资料更新保存（nickname/avatar）");
        }
    }

    /// 提交资料页草稿（校验昵称 → 只上送有变化的字段 → `UiCommand::UpdateProfile`）。
    pub fn submit_profile_update(&mut self) {
        let now = self.frame_time;
        if !self.authenticated() || self.demo_mode {
            if let Some(page) = self.profile_page.as_mut() {
                page.saving = false;
                page.error = Some("未登录：无法保存个人资料".to_owned());
            }
            return;
        }
        let Some(page) = self.profile_page.as_ref() else {
            return;
        };
        if page.saving {
            return;
        }
        let normalized = match normalize_profile_nickname_input(&page.nickname) {
            Ok(value) => value,
            Err(error) => {
                if let Some(page) = self.profile_page.as_mut() {
                    page.error = Some(error);
                }
                return;
            }
        };
        let payload = match profile_update_payload(page) {
            Ok(Some(payload)) => payload,
            Ok(None) => {
                self.set_notice("资料尚未修改", now);
                return;
            }
            Err(error) => {
                if let Some(page) = self.profile_page.as_mut() {
                    page.error = Some(error);
                }
                return;
            }
        };
        let command = UiCommand::UpdateProfile {
            nickname: payload.0,
            avatar: payload.1,
        };
        let Some(request_id) = self.enqueue_with_id(command) else {
            if let Some(page) = self.profile_page.as_mut() {
                page.saving = false;
                page.error = Some("本地数据服务不可用：无法保存个人资料".to_owned());
            }
            return;
        };
        if let Some(page) = self.profile_page.as_mut() {
            page.nickname = normalized;
            page.saving = true;
            page.error = None;
        }
        self.profile_update_request = Some(request_id);
        self.set_notice("正在保存资料…", now);
    }

    /// 资料页「选择图片…」。
    pub fn pick_profile_avatar(&mut self) {
        self.choose_avatar(AvatarCropTarget::Profile);
    }

    /// 自有 agent 编辑弹窗「选择图片…」。
    pub fn pick_agent_avatar(&mut self, agent_id: &str) {
        self.choose_avatar(AvatarCropTarget::Agent(agent_id.to_owned()));
    }

    fn choose_avatar(&mut self, target: AvatarCropTarget) {
        let picked = match crate::platform::image_picker::pick_image(None) {
            Ok(path) => path,
            Err(error) => {
                self.set_avatar_form_error(&target, format!("无法打开图片选择器：{error}"));
                return;
            }
        };
        let Some(path) = picked else {
            return;
        };
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("图片")
            .to_owned();
        let bytes = match std::fs::metadata(&path) {
            Ok(metadata) if metadata.len() > AVATAR_SOURCE_MAX_BYTES => {
                self.set_avatar_form_error(
                    &target,
                    format!(
                        "图片文件过大：上限 {} MiB",
                        AVATAR_SOURCE_MAX_BYTES / 1024 / 1024
                    ),
                );
                return;
            }
            Ok(_) => match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    self.set_avatar_form_error(&target, format!("读取图片失败：{error}"));
                    return;
                }
            },
            Err(error) => {
                self.set_avatar_form_error(&target, format!("读取图片失败：{error}"));
                return;
            }
        };
        match attachments::decode_image(&bytes) {
            Ok(image) => {
                self.clear_avatar_form_error(&target);
                self.avatar_crop = Some(AvatarCropDialog::new(target, image, file_name));
                self.egui_ctx.request_repaint();
            }
            Err(error) => {
                self.set_avatar_form_error(&target, format!("图片无法使用：{error}"));
            }
        }
    }

    /// 裁剪弹窗确认：编码 128×128 JPEG data URL → 写回目标表单的 avatar 草稿（点保存才提交）。
    pub fn confirm_avatar_crop(&mut self) {
        let Some(crop) = self.avatar_crop.take() else {
            return;
        };
        let [r, g, b, _] = self.theme.colors.avatar_bg.to_array();
        match avatar::avatar_data_url_from_crop(&crop.source, crop.zoom, crop.center, [r, g, b]) {
            Ok(url) => match &crop.target {
                AvatarCropTarget::Profile => {
                    if let Some(page) = self.profile_page.as_mut() {
                        page.avatar = url;
                        page.error = None;
                    }
                }
                AvatarCropTarget::Agent(agent_id) => {
                    if let Some(dialog) = self.agent_edit.as_mut()
                        && dialog.agent_id == *agent_id
                    {
                        dialog.avatar = url;
                        dialog.error = None;
                    }
                }
            },
            Err(error) => {
                let mut crop = crop;
                crop.error = Some(error);
                self.avatar_crop = Some(crop);
            }
        }
    }

    fn clear_avatar_form_error(&mut self, target: &AvatarCropTarget) {
        match target {
            AvatarCropTarget::Profile => {
                if let Some(page) = self.profile_page.as_mut() {
                    page.error = None;
                }
            }
            AvatarCropTarget::Agent(agent_id) => {
                if let Some(dialog) = self.agent_edit.as_mut()
                    && dialog.agent_id == *agent_id
                {
                    dialog.error = None;
                }
            }
        }
    }

    fn set_avatar_form_error(&mut self, target: &AvatarCropTarget, error: String) {
        match target {
            AvatarCropTarget::Profile => {
                if let Some(page) = self.profile_page.as_mut() {
                    page.error = Some(error);
                } else {
                    let now = self.frame_time;
                    self.set_notice(error, now);
                }
            }
            AvatarCropTarget::Agent(agent_id) => {
                if let Some(dialog) = self.agent_edit.as_mut()
                    && dialog.agent_id == *agent_id
                {
                    dialog.error = Some(error);
                } else {
                    let now = self.frame_time;
                    self.set_notice(error, now);
                }
            }
        }
    }
}
