//! 「Pod系统」本地会话 + 新设备请求（M4 §4.2）的 app 动作层。
//!
//! - `Event::DeviceRequest` → 通知状态（pending/终态）、全局弹窗、托盘 Toast、刷新信任快照；
//! - `TrustState`（`listDeviceRequests`）→ 补设备名/平台、重建 pending；
//! - `DeviceRequestSettled` → 本机批准/拒绝成功后立即更新终态并关闭弹窗；
//! - `PodSystemState` 合成会话按普通时间并入 `self.conversations`（不置顶、只读）。
//!
//! 线程边界：全部在 UI 线程执行；这里只入队 `UiCommand::RefreshTrust`，不在 `pump`
//! 里发网络请求（设备名/平台由 `listDeviceRequests` 的 `TrustState` 回填）。

use super::*;
use crate::pod_system::{
    self, DeviceRequestEffect, DeviceRequestEventFields, DeviceRequestPopup, POD_SYSTEM_ROUTE_ID,
    POD_SYSTEM_TITLE, POD_SYSTEM_VIEW_ID,
};

impl PodApp {
    /// 应用一条 `Event::DeviceRequest`（由 `apply_core_event` 调用）。
    ///
    /// - `created`：幂等 upsert pending；**首次** pending 才弹全局弹窗、+未读、托盘提示并触发
    ///   一次 `RefreshTrust`（补设备名/平台）；
    /// - `resolved`：更新终态、关闭对应弹窗、状态条提示；不重复提示；
    /// - 更新「Pod系统」合成会话（标题蓝色、只读、不置顶）。
    pub(super) fn on_device_request_event(&mut self, fields: DeviceRequestEventFields) {
        if !self.authenticated() {
            // 未登录（登录页/已登出）不展示安全通知；worker 侧已按 logged_in 过滤，双保险。
            return;
        }
        let event_label = fields.event.as_str().to_owned();
        let request_id = fields.request_id.clone();
        let now_ms = wall_now_ms();
        let effect: DeviceRequestEffect = self.pod_system.apply_event(fields, now_ms);
        if effect.fresh_pending {
            // 全局弹窗（不依赖当前页面/导航）：最后绘制，Esc = 稍后处理（保留卡片）。
            self.device_request_popup = Some(DeviceRequestPopup {
                request_id: request_id.clone(),
            });
            // 正在看「Pod系统」时不计未读（仍弹窗，保证必须被看到）。
            if self.selected == Some(POD_SYSTEM_VIEW_ID) {
                self.pod_system.clear_unread();
            }
            // 设备名/平台只在 GET /auth/device-requests 里：事件到达后由 UI 触发一次刷新
            // （refresh_trust 自带 loading 去重；不在 worker pump 里做网络）。
            self.refresh_trust();
            self.notify_device_request(&request_id);
        }
        if effect.resolved {
            if self
                .device_request_popup
                .as_ref()
                .is_some_and(|popup| popup.request_id == request_id)
            {
                self.device_request_popup = None;
            }
            if let Some(notice) = self.pod_system.get(&request_id) {
                let now = self.frame_time;
                self.set_notice(
                    format!(
                        "设备请求{}：{}",
                        notice.state.label(),
                        notice.device_label()
                    ),
                    now,
                );
            }
        }
        self.sync_pod_system_conversation();
        info!(
            "app",
            "设备请求事件：event={event_label} request={request_id} fresh_pending={} resolved={}",
            effect.fresh_pending,
            effect.resolved
        );
    }

    /// 本机批准/拒绝成功（`WorkerEvent::DeviceRequestSettled`）：立即更新终态并关闭弹窗
    ///（即使 SSE resolved 尚未到/离线也能更新「Pod系统」卡片）。随后 worker 会推 `TrustState`。
    pub(super) fn handle_device_request_settled(&mut self, request_id: String, state: String) {
        let now_ms = wall_now_ms();
        let changed = self.pod_system.mark_settled(&request_id, &state, now_ms);
        if self
            .device_request_popup
            .as_ref()
            .is_some_and(|popup| popup.request_id == request_id)
        {
            self.device_request_popup = None;
        }
        if changed {
            self.sync_pod_system_conversation();
        }
        info!("app", "设备请求已结算：request={request_id} state={state}");
    }

    /// `TrustState.requests` → 重建/补全「Pod系统」待批准通知（重启后至少 pending 可恢复）。
    /// 不在 seed 时弹窗/加未读；之前 pending 已不在列表 → 标记已结束；对应弹窗自动关闭。
    pub(super) fn sync_trust_requests_to_pod_system(
        &mut self,
        requests: &[pod_core::net::DeviceRequestStatus],
    ) {
        let now_ms = wall_now_ms();
        self.pod_system.seed_pending(requests, now_ms);
        if let Some(popup) = &self.device_request_popup {
            let still_pending = self
                .pod_system
                .get(&popup.request_id)
                .is_some_and(|notice| notice.state.is_pending());
            if !still_pending {
                self.device_request_popup = None;
            }
        }
        self.sync_pod_system_conversation();
    }

    /// 「Pod系统」右上角「清空记录」：删除本机会话历史中的全部非待批准记录
    ///（已批准/已拒绝/已过期/已作废/已结束），只保留待批准请求；不联网。
    /// 清空后若列表变空仍保留 Pod系统 会话（常驻）。
    pub fn clear_pod_system_records(&mut self) {
        let now_ms = wall_now_ms();
        let cleared = self.pod_system.clear_history(now_ms);
        if cleared > 0 {
            self.sync_pod_system_conversation();
        }
        let now = self.frame_time;
        let text = if cleared > 0 {
            format!("已清空 {cleared} 条记录")
        } else {
            "没有可清空的记录".to_owned()
        };
        self.set_notice(text, now);
        info!("app", "Pod系统历史记录清理：cleared={cleared}");
    }

    /// 重建 `self.conversations` 里的「Pod系统」合成会话（保留其它会话顺序/状态）。
    pub(crate) fn sync_pod_system_conversation(&mut self) {
        let now_ms = wall_now_ms();
        let _ = self.pod_system.expire_due(now_ms);
        if !self.authenticated() || self.demo_mode {
            self.conversations
                .retain(|conversation| conversation.kind != ConversationKind::PodSystem);
            return;
        }
        let pod = self.pod_system.conversation_view(now_ms);
        pod_system::merge_conversation(&mut self.conversations, pod);
    }

    /// 关闭全局「新设备请求」弹窗（Esc / 点遮罩 / 稍后处理）——不改变 pending 状态。
    pub(crate) fn dismiss_device_request_popup(&mut self) {
        self.device_request_popup = None;
    }

    /// 打开「Pod系统」本地会话（托盘通知点击 / 状态条入口）。未登录时忽略。
    pub(super) fn open_pod_system(&mut self) {
        if !self.authenticated() && !self.demo_mode {
            return;
        }
        self.screen = Screen::Shell;
        self.nav = NavSection::Conversations;
        self.moment_edit = None;
        self.moment_delete_pending = None;
        self.sync_pod_system_conversation();
        if self
            .conversations
            .iter()
            .any(|conversation| conversation.id == POD_SYSTEM_VIEW_ID)
        {
            self.select_conversation(POD_SYSTEM_VIEW_ID);
        }
        self.pending_route = None;
        self.pending_route_sync = false;
    }

    /// 托盘提示（有托盘时）：新设备请求弹原生 Toast；点击回「Pod系统」会话。
    /// 失败降级为页内提示 + 任务栏闪烁（不阻塞、不 panic；与既有 `maybe_notify` 同口径）。
    fn notify_device_request(&mut self, request_id: &str) {
        let Some(notice) = self.pod_system.get(request_id).cloned() else {
            return;
        };
        if !self.authenticated() || self.quitting || !self.tray_available() {
            return;
        }
        let body = pod_system::notification_body(&notice);
        match self
            .toast
            .show_for(Some(POD_SYSTEM_ROUTE_ID), POD_SYSTEM_TITLE, &body)
        {
            Ok(()) => {
                info!("app", "新设备请求托盘提示已弹出（request={request_id}）");
            }
            Err(error) => {
                let now = self.frame_time;
                let detail = match error {
                    ToastError::Busy => "通知过密，已降级为页内提示".to_owned(),
                    other => other.to_string(),
                };
                self.set_notice(format!("新设备请求（{detail}）"), now);
                self.attention_request = true;
                warn!(
                    "app",
                    "设备请求托盘提示降级（新设备请求仍在「Pod系统」与弹窗中）：{detail}"
                );
            }
        }
    }
}
