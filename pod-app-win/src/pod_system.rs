//! 「Pod系统」本地合成会话 + 新设备请求通知状态（M4 契约 §4.2）。
//!
//! 纯宿主内存状态：**不写**服务端 conversations/messages、不依赖 core 的表结构；
//! 只消费 `Event::DeviceRequest`（`DeviceRequestEventFields`）与 `TrustState` 里的
//! `listDeviceRequests` 快照（`DeviceRequestStatus`），生成一个普通的、只读的本地会话。
//!
//! - `PodSystemState`：设备请求通知（pending → approved/rejected/expired/…）+ 未读数；
//!   `conversation_view()` 产出可并入普通会话列表的 [`Conversation`]（按 `sort_at_ms` 排序，
//!   不置顶；`kind == ConversationKind::PodSystem`）；
//! - `DeviceRequestPopup`：全局「新设备请求」弹窗状态（请求 id；`None` = 关闭）；
//! - `merge_conversation`：把合成会话按最后活动时间并入普通列表（不置顶；稳定）；
//! - 指纹核对 `verify_pending_fingerprint`：本地由 pending 公钥重算（与设置页同一口径）。
//!
//! # 边界（M4 §4.2）
//! - 历史仅本次进程内存：重启后由 `TrustState.requests`（当前 pending）重建待批准卡片；
//!   已批准/已拒绝的旧历史不持久化（本轮契约允许，记录于此）；本次运行内由
//!   `Event::DeviceRequest(resolved)` / `DeviceRequestSettled` 更新并保留。
//! - 不实现会话删除/隐藏（契约列为后续）；「Pod系统」与普通会话一样按时间排序、不置顶。

use pod_core::net::DeviceRequestStatus;
use pod_core::protocol::frames::DeviceRequestEvent;
use pod_core::protocol::types::Role;

use crate::demo::{
    Conversation, ConversationId, ConversationKind, DeliveryState, Message, Role as ViewRole,
};
use crate::view;

/// 会话显示名（精确：无空格；不是「服务器」/「Pod 系统」）。
pub const POD_SYSTEM_TITLE: &str = "Pod系统";
/// 「Pod系统」会话的本地视图 id（协议会话 id 不会产生该值，避免与 c/g 冲突）。
pub const POD_SYSTEM_VIEW_ID: ConversationId = u64::MAX;
/// 原生通知点击后回到「Pod系统」会话的路由标记（`ToastActivated.conversation_id`）。
pub const POD_SYSTEM_ROUTE_ID: &str = "pod-system";

/// 设备请求通知的本地状态（待批准/已批准/已拒绝/已过期/已作废/已结束）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NoticeState {
    /// 待批准（可操作卡片 / 弹窗）。
    #[default]
    Pending,
    /// 已批准。
    Approved,
    /// 已拒绝。
    Rejected,
    /// 已过期。
    Expired,
    /// 已作废（如账号被找回）。
    Invalidated,
    /// 已结束（未知终态/服务端 pending 列表中已消失）。
    Ended,
}

impl NoticeState {
    /// 服务端线上状态串 → 本地状态（未知取值保守归到 `Ended`）。
    #[must_use]
    pub fn from_wire(state: &str) -> Self {
        match state.trim().to_ascii_lowercase().as_str() {
            "pending" => Self::Pending,
            "approved" => Self::Approved,
            "rejected" => Self::Rejected,
            "expired" => Self::Expired,
            "invalidated" => Self::Invalidated,
            _ => Self::Ended,
        }
    }

    /// 中文状态文案。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pending => "待批准",
            Self::Approved => "已批准",
            Self::Rejected => "已拒绝",
            Self::Expired => "已过期",
            Self::Invalidated => "已作废",
            Self::Ended => "已结束",
        }
    }

    /// 是否仍待批准（可操作）。
    #[must_use]
    pub const fn is_pending(self) -> bool {
        matches!(self, Self::Pending)
    }
}

/// 一条本地「Pod系统」通知（新设备请求）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodSystemNotice {
    /// 请求 id（`dr{n}`，幂等键）。
    pub request_id: String,
    /// 本地状态。
    pub state: NoticeState,
    /// 预分配设备 id。
    pub device_id: String,
    /// 设备名（SSE 帧里没有；由 `TrustState`/`listDeviceRequests` 回填）。
    pub device_name: Option<String>,
    /// 平台（同上，可缺省）。
    pub platform: Option<String>,
    /// 新设备公钥（公开值；用于本地重算指纹）。
    pub new_device_pubkey: String,
    /// 服务端声明/回传的设备指纹（16 hex；展示与核对均以本地重算为准）。
    pub fingerprint: String,
    /// 申请角色（线上串）。
    pub roles: Vec<String>,
    /// 过期时间（毫秒；0 = 未提供）。
    pub expires_at: i64,
    /// 首次出现/创建时间（毫秒）。
    pub created_at_ms: i64,
    /// 最近活动时间（毫秒；用于普通时间排序）。
    pub updated_at_ms: i64,
}

impl PodSystemNotice {
    /// 设备展示名：设备名（若有）否则设备 id。
    #[must_use]
    pub fn device_label(&self) -> String {
        match self.device_name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => self.device_id.clone(),
        }
    }

    /// 角色展示串（`app+harness`）。
    #[must_use]
    pub fn roles_label(&self) -> String {
        self.roles.join("+")
    }

    /// 平台展示串（缺省「未知平台」）。
    #[must_use]
    pub fn platform_label(&self) -> String {
        match self.platform.as_deref().map(str::trim) {
            Some(platform) if !platform.is_empty() => platform.to_owned(),
            _ => "未知平台".to_owned(),
        }
    }

    /// 有效期剩余文案（`now_ms` 为当前墙钟毫秒）。
    #[must_use]
    pub fn expiry_label(&self, now_ms: i64) -> String {
        if self.expires_at <= 0 {
            return "有效期：未提供".to_owned();
        }
        let remaining = self.expires_at.saturating_sub(now_ms);
        if remaining <= 0 {
            "有效期：已过期".to_owned()
        } else if remaining < 60_000 {
            "有效期：不足 1 分钟".to_owned()
        } else {
            format!("有效期：约 {} 分钟", remaining / 60_000)
        }
    }

    /// 列表预览 / 通知摘要。
    #[must_use]
    pub fn summary(&self) -> String {
        let device = self.device_label();
        match self.state {
            NoticeState::Pending => format!("新设备请求：{device} · 待批准"),
            NoticeState::Approved => format!("设备请求已批准：{device}"),
            NoticeState::Rejected => format!("设备请求已拒绝：{device}"),
            NoticeState::Expired => format!("设备请求已过期：{device}"),
            NoticeState::Invalidated => format!("设备请求已作废：{device}"),
            NoticeState::Ended => format!("设备请求已结束：{device}"),
        }
    }

    /// 合成消息正文（会话 messages 用；只读通知）。
    #[must_use]
    pub fn message_text(&self, now_ms: i64) -> String {
        let lines = [
            format!(
                "新设备请求：{}（{} · {}）",
                self.device_label(),
                self.device_id,
                self.platform_label()
            ),
            format!("角色：{}", self.roles_label()),
            format!("指纹：{}", self.fingerprint),
            self.expiry_label(now_ms),
            format!("状态：{}", self.state.label()),
        ];
        lines.join("\n")
    }
}

/// `Event::DeviceRequest` 的 9 个字段（便于纯状态层处理/测试，不依赖 `Event`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRequestEventFields {
    /// `created` / `resolved`（未知取值保留原始串）。
    pub event: DeviceRequestEvent,
    /// 请求 id（`dr{n}`）。
    pub request_id: String,
    /// 线上状态串（pending / approved / rejected / …）。
    pub state: String,
    /// 预分配设备 id。
    pub device_id: String,
    /// 新设备公钥（公开值）。
    pub new_device_pubkey: String,
    /// 服务端声明的设备指纹（16 hex）。
    pub fingerprint: String,
    /// 申请角色。
    pub roles: Vec<Role>,
    /// 过期时间（毫秒）。
    pub expires_at: i64,
    /// 服务端时间（毫秒）。
    pub server_time: i64,
}

/// `PodSystemState::apply_event` 的结果（供 app 决定弹窗/提示/刷新）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceRequestEffect {
    /// 本次事件首次产生一条**待批准**通知（弹窗/托盘/未读 +1）。
    pub fresh_pending: bool,
    /// 本次事件把请求带到终态（resolved；app 关闭对应弹窗/更新提示）。
    pub resolved: bool,
}

/// 全局「新设备请求」弹窗状态（`None` 在 `PodApp.device_request_popup` 上表示关闭）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRequestPopup {
    /// 正在展示的请求 id（内容每次从 `PodSystemState` 实时读取）。
    pub request_id: String,
}

/// 「Pod系统」本地状态：通知（按 `request_id` 幂等）+ 未读数。
#[derive(Clone, Debug, Default)]
pub struct PodSystemState {
    notices: Vec<PodSystemNotice>,
    unread: u32,
}

impl PodSystemState {
    /// 清空（登出/换账号/清空本机数据）。
    pub fn clear(&mut self) {
        self.notices.clear();
        self.unread = 0;
    }

    /// 当前通知（按 `request_id` 唯一；顺序为首次出现顺序，展示方自行排序）。
    #[must_use]
    pub fn notices(&self) -> &[PodSystemNotice] {
        &self.notices
    }

    /// 最近活动优先的通知副本（「Pod系统」详情 / 弹窗查找用）。
    #[must_use]
    pub fn notices_newest_first(&self) -> Vec<PodSystemNotice> {
        let mut notices = self.notices().to_vec();
        notices.sort_by(|left, right| {
            right
                .updated_at_ms
                .cmp(&left.updated_at_ms)
                .then_with(|| right.created_at_ms.cmp(&left.created_at_ms))
                .then_with(|| left.request_id.cmp(&right.request_id))
        });
        notices
    }

    /// 按请求 id 查通知。
    #[must_use]
    pub fn get(&self, request_id: &str) -> Option<&PodSystemNotice> {
        self.notices
            .iter()
            .find(|notice| notice.request_id == request_id)
    }

    /// 未读数（新 pending 事件 +1；选中会话后清零）。
    #[must_use]
    pub fn unread(&self) -> u32 {
        self.unread
    }

    /// 清空未读（打开「Pod系统」会话时）。
    pub fn clear_unread(&mut self) {
        self.unread = 0;
    }

    /// 当前待批准数量（弹窗提示「另有 N 个」）。
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.notices
            .iter()
            .filter(|notice| notice.state.is_pending())
            .count()
    }

    /// 当前可清空的本机历史记录数（非待批准；不含仍待批准请求）。
    /// 调用方先 `expire_due(now_ms)` 时，到期的 pending 已归入 `Expired`。
    #[must_use]
    pub fn clearable_count(&self) -> usize {
        self.notices
            .iter()
            .filter(|notice| !notice.state.is_pending())
            .count()
    }

    /// 清空本机 Pod系统历史记录：先扫到期 pending → Expired，再删除所有非 `Pending`
    /// 记录（已批准/已拒绝/已过期/已作废/已结束）；**只保留待批准请求**。
    /// 不删服务端审计、不做网络请求。返回清掉的条数。
    pub fn clear_history(&mut self, now_ms: i64) -> usize {
        let _ = self.expire_due(now_ms);
        let before = self.notices.len();
        self.notices.retain(|notice| notice.state.is_pending());
        before.saturating_sub(self.notices.len())
    }

    /// 应用一条 `Event::DeviceRequest`：created 幂等 upsert pending（不重复弹窗/计数），
    /// resolved 更新终态；首次 pending 才 `fresh_pending=true`（未读 +1）。
    pub fn apply_event(
        &mut self,
        fields: DeviceRequestEventFields,
        now_ms: i64,
    ) -> DeviceRequestEffect {
        let mut effect = DeviceRequestEffect::default();
        let created = matches!(fields.event, DeviceRequestEvent::Created);
        let resolved = matches!(fields.event, DeviceRequestEvent::Resolved);
        // 未知事件类型：仅记录（向前兼容），不改状态、不弹窗。
        if !created && !resolved {
            return effect;
        }
        let resolved_state = normalize_resolved(&fields.state);
        let timestamp = if fields.server_time > 0 {
            fields.server_time
        } else {
            now_ms
        };
        let roles: Vec<String> = fields
            .roles
            .iter()
            .map(Role::as_str)
            .map(str::to_owned)
            .collect();

        if let Some(existing) = self
            .notices
            .iter_mut()
            .find(|notice| notice.request_id == fields.request_id)
        {
            if created {
                // 重复 created：只在仍 pending 时刷新元数据；终态不回退（幂等/乱序保护）。
                if existing.state.is_pending() {
                    apply_created_fields(
                        existing,
                        &fields.device_id,
                        &fields.new_device_pubkey,
                        &fields.fingerprint,
                        roles,
                        fields.expires_at,
                    );
                    existing.updated_at_ms = existing.updated_at_ms.max(timestamp);
                    if existing.created_at_ms <= 0 {
                        existing.created_at_ms = timestamp;
                    }
                }
            } else {
                // resolved：更新终态（含重复 resolved 的幂等覆盖）；保留已有元数据。
                existing.state = resolved_state;
                existing.updated_at_ms = existing.updated_at_ms.max(timestamp);
                if existing.created_at_ms <= 0 {
                    existing.created_at_ms = timestamp;
                }
                enrich_empty_fields(
                    existing,
                    &fields.device_id,
                    &fields.new_device_pubkey,
                    &fields.fingerprint,
                    roles,
                    fields.expires_at,
                );
                effect.resolved = true;
            }
            return effect;
        }

        // 首次出现：created → pending；resolved（少见：另一台设备先处理）→ 终态历史。
        let state = if created {
            NoticeState::Pending
        } else {
            resolved_state
        };
        let notice = PodSystemNotice {
            request_id: fields.request_id,
            state,
            device_id: fields.device_id,
            device_name: None,
            platform: None,
            new_device_pubkey: fields.new_device_pubkey,
            fingerprint: fields.fingerprint,
            roles,
            expires_at: fields.expires_at,
            created_at_ms: timestamp,
            updated_at_ms: timestamp,
        };
        if created {
            self.unread = self.unread.saturating_add(1);
            effect.fresh_pending = true;
        } else {
            effect.resolved = true;
        }
        self.notices.push(notice);
        effect
    }

    /// 用 `TrustState.requests`（`listDeviceRequests` 的当前 pending）重建/刷新待批准条目：
    /// - 已有 pending：补设备名/平台/角色等元数据（不重复、不加未读）；
    /// - 没有的 pending：新增（重启后重建当前 pending）；
    /// - 之前的 pending 但已不在 pending 列表：标记为「已结束」（不再可操作，等待已知终态）。
    ///
    /// 返回是否有状态变化。
    pub fn seed_pending(&mut self, requests: &[DeviceRequestStatus], now_ms: i64) -> bool {
        let mut changed = false;
        let mut seen: Vec<&str> = Vec::with_capacity(requests.len());
        for request in requests {
            seen.push(request.request_id.as_str());
            let wire_state = NoticeState::from_wire(&request.state);
            let state = if wire_state == NoticeState::Pending {
                NoticeState::Pending
            } else {
                wire_state
            };
            let roles: Vec<String> = request
                .roles
                .iter()
                .map(Role::as_str)
                .map(str::to_owned)
                .collect();
            let created = if request.created_at > 0 {
                request.created_at
            } else {
                now_ms
            };
            if let Some(existing) = self
                .notices
                .iter_mut()
                .find(|notice| notice.request_id == request.request_id)
            {
                // 终态不被 pending 列表回退；pending 则补齐元数据。
                if existing.state.is_pending() {
                    let before = existing.clone();
                    existing.device_id = request.device_id.clone();
                    existing.device_name = normalize_text(Some(request.device_name.as_str()));
                    existing.platform = normalize_text(request.platform.as_deref());
                    existing.new_device_pubkey = request.new_device_pubkey.clone();
                    existing.fingerprint = request.fingerprint.clone();
                    existing.roles = roles;
                    existing.expires_at = request.expires_at;
                    if existing.created_at_ms <= 0 {
                        existing.created_at_ms = created;
                    }
                    if existing.updated_at_ms <= 0 {
                        existing.updated_at_ms = created;
                    }
                    if *existing != before {
                        changed = true;
                    }
                }
                continue;
            }
            self.notices.push(PodSystemNotice {
                request_id: request.request_id.clone(),
                state,
                device_id: request.device_id.clone(),
                device_name: normalize_text(Some(request.device_name.as_str())),
                platform: normalize_text(request.platform.as_deref()),
                new_device_pubkey: request.new_device_pubkey.clone(),
                fingerprint: request.fingerprint.clone(),
                roles,
                expires_at: request.expires_at,
                created_at_ms: created,
                updated_at_ms: created,
            });
            changed = true;
        }
        // 之前 pending 但不在服务端 pending 列表 → 已结束（不假装是批准/拒绝）。
        for notice in &mut self.notices {
            if notice.state.is_pending() && !seen.contains(&notice.request_id.as_str()) {
                notice.state = NoticeState::Ended;
                changed = true;
            }
        }
        changed
    }

    /// 本机批准/拒绝成功（`WorkerEvent::DeviceRequestSettled`）→ 立即更新终态并关闭弹窗。
    /// 返回是否有变化。未知 request 也会留一条最小终态记录（历史可见）。
    pub fn mark_settled(&mut self, request_id: &str, state: &str, now_ms: i64) -> bool {
        let target = normalize_resolved(state);
        if let Some(existing) = self
            .notices
            .iter_mut()
            .find(|notice| notice.request_id == request_id)
        {
            let before = existing.state;
            existing.state = target;
            existing.updated_at_ms = existing.updated_at_ms.max(now_ms);
            return before != target;
        }
        self.notices.push(PodSystemNotice {
            request_id: request_id.to_owned(),
            state: target,
            device_id: String::new(),
            device_name: None,
            platform: None,
            new_device_pubkey: String::new(),
            fingerprint: String::new(),
            roles: Vec::new(),
            expires_at: 0,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
        true
    }

    /// 本地过期扫除：待批准且 `expires_at > 0 && now >= expires_at` → 已过期。
    /// 返回是否有变化。
    pub fn expire_due(&mut self, now_ms: i64) -> bool {
        let mut changed = false;
        for notice in &mut self.notices {
            if notice.state.is_pending() && notice.expires_at > 0 && now_ms >= notice.expires_at {
                notice.state = NoticeState::Expired;
                notice.updated_at_ms = notice.updated_at_ms.max(now_ms);
                changed = true;
            }
        }
        changed
    }

    /// 合成只读普通会话视图（标题「Pod系统」、系统身份发送者、按最近活动排序、不置顶）。
    #[must_use]
    pub fn conversation_view(&self, now_ms: i64) -> Conversation {
        let latest = self.notices.iter().max_by(|left, right| {
            left.updated_at_ms
                .cmp(&right.updated_at_ms)
                .then_with(|| left.created_at_ms.cmp(&right.created_at_ms))
                .then_with(|| right.request_id.cmp(&left.request_id))
        });
        let sort_at_ms = latest.map_or(0, |notice| notice.updated_at_ms);
        Conversation {
            id: POD_SYSTEM_VIEW_ID,
            title: POD_SYSTEM_TITLE.to_owned(),
            last_message: latest
                .map_or_else(|| "暂无系统通知".to_owned(), PodSystemNotice::summary),
            unread: self.unread(),
            updated_at: view::clock(sort_at_ms),
            avatar: "P".to_owned(),
            messages: self.messages(now_ms),
            kind: ConversationKind::PodSystem,
            sort_at_ms,
        }
    }

    /// 合成消息列表（按时间升序；`Role::System` + 作者「Pod系统」）。
    #[must_use]
    pub fn messages(&self, now_ms: i64) -> Vec<Message> {
        let mut notices: Vec<&PodSystemNotice> = self.notices().iter().collect();
        notices.sort_by(|left, right| {
            left.created_at_ms
                .cmp(&right.created_at_ms)
                .then_with(|| left.updated_at_ms.cmp(&right.updated_at_ms))
                .then_with(|| left.request_id.cmp(&right.request_id))
        });
        notices
            .into_iter()
            .enumerate()
            .map(|(index, notice)| Message {
                role: ViewRole::System,
                author: POD_SYSTEM_TITLE.to_owned(),
                at: view::clock(notice.updated_at_ms),
                text: notice.message_text(now_ms),
                divider: None,
                media: None,
                attachments: Vec::new(),
                mentions: Vec::new(),
                seq: i64::try_from(index).unwrap_or(i64::MAX).saturating_add(1),
                delivery: DeliveryState::Synced,
                client_msg_id: None,
                message_id: None,
            })
            .collect()
    }
}

/// 把「Pod系统」合成会话按最后活动时间并入普通会话列表（**不置顶**；稳定排序：
/// `sort_at_ms` 更大的在前，等值排在已有会话之后）。
///
/// 会先移除已有的 `PodSystem` 项；普通会话相对顺序保持不变（不重新排序）。
pub fn merge_conversation(conversations: &mut Vec<Conversation>, pod: Conversation) {
    conversations.retain(|conversation| conversation.kind != ConversationKind::PodSystem);
    let index = conversations
        .iter()
        .position(|conversation| conversation.sort_at_ms < pod.sort_at_ms)
        .unwrap_or(conversations.len());
    conversations.insert(index, pod);
}

/// 设备公钥指纹本地重算结果 + 是否与服务端声明一致（与设置页同一口径）。
///
/// 返回 `(展示用指纹, 是否一致)`：公钥解析失败时退回服务端声明值并视为不一致（禁止批准）。
#[must_use]
pub fn verify_pending_fingerprint(new_device_pubkey: &str, claimed: &str) -> (String, bool) {
    match pod_core::crypto::parse_public_key_base64url(new_device_pubkey) {
        Ok(pubkey) => {
            let local = pod_core::crypto::recovery_fingerprint(&pubkey);
            let matches = local == claimed;
            (local, matches)
        }
        Err(_) => (claimed.to_owned(), false),
    }
}

/// 新设备请求托盘通知正文（纯文本；不含 token/私钥）。
#[must_use]
pub fn notification_body(notice: &PodSystemNotice) -> String {
    let mut parts = vec![format!("新设备请求：{}", notice.device_label())];
    if !notice.roles.is_empty() {
        parts.push(format!("角色 {}", notice.roles_label()));
    }
    parts.push(format!("指纹 {}", notice.fingerprint));
    parts.join(" · ")
}

/// resolved 事件/本地 settle 的线上状态 → 终态（`pending` 等异常值归 `Ended`）。
fn normalize_resolved(state: &str) -> NoticeState {
    let parsed = NoticeState::from_wire(state);
    if parsed.is_pending() {
        NoticeState::Ended
    } else {
        parsed
    }
}

fn normalize_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn apply_created_fields(
    notice: &mut PodSystemNotice,
    device_id: &str,
    new_device_pubkey: &str,
    fingerprint: &str,
    roles: Vec<String>,
    expires_at: i64,
) {
    if !device_id.is_empty() {
        notice.device_id = device_id.to_owned();
    }
    if !new_device_pubkey.is_empty() {
        notice.new_device_pubkey = new_device_pubkey.to_owned();
    }
    if !fingerprint.is_empty() {
        notice.fingerprint = fingerprint.to_owned();
    }
    if !roles.is_empty() {
        notice.roles = roles;
    }
    if expires_at > 0 {
        notice.expires_at = expires_at;
    }
}

fn enrich_empty_fields(
    notice: &mut PodSystemNotice,
    device_id: &str,
    new_device_pubkey: &str,
    fingerprint: &str,
    roles: Vec<String>,
    expires_at: i64,
) {
    if notice.device_id.is_empty() && !device_id.is_empty() {
        notice.device_id = device_id.to_owned();
    }
    if notice.new_device_pubkey.is_empty() && !new_device_pubkey.is_empty() {
        notice.new_device_pubkey = new_device_pubkey.to_owned();
    }
    if notice.fingerprint.is_empty() && !fingerprint.is_empty() {
        notice.fingerprint = fingerprint.to_owned();
    }
    if notice.roles.is_empty() && !roles.is_empty() {
        notice.roles = roles;
    }
    if notice.expires_at <= 0 && expires_at > 0 {
        notice.expires_at = expires_at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(
        event: DeviceRequestEvent,
        request_id: &str,
        state: &str,
    ) -> DeviceRequestEventFields {
        DeviceRequestEventFields {
            event,
            request_id: request_id.to_owned(),
            state: state.to_owned(),
            device_id: "d2".to_owned(),
            new_device_pubkey: "pubkey".to_owned(),
            fingerprint: "0123456789abcdef".to_owned(),
            roles: vec![Role::App],
            expires_at: 10_000,
            server_time: 1_000,
        }
    }

    fn request(request_id: &str) -> DeviceRequestStatus {
        DeviceRequestStatus {
            request_id: request_id.to_owned(),
            state: "pending".to_owned(),
            device_id: "d2".to_owned(),
            new_device_pubkey: "pubkey".to_owned(),
            device_name: "Windows 桌面".to_owned(),
            platform: Some("windows".to_owned()),
            fingerprint: "0123456789abcdef".to_owned(),
            roles: vec![Role::App],
            expires_at: 10_000,
            created_at: 1_000,
        }
    }

    #[test]
    fn created_is_idempotent_and_increments_unread_once() {
        let mut state = PodSystemState::default();
        let first = state.apply_event(fields(DeviceRequestEvent::Created, "dr1", "pending"), 2_000);
        assert!(first.fresh_pending);
        assert!(!first.resolved);
        assert_eq!(state.pending_count(), 1);
        assert_eq!(state.unread(), 1);

        // 重复 created：不再弹窗/不再 +未读/不重复卡片。
        let duplicate =
            state.apply_event(fields(DeviceRequestEvent::Created, "dr1", "pending"), 2_100);
        assert!(!duplicate.fresh_pending);
        assert_eq!(state.notices().len(), 1);
        assert_eq!(state.unread(), 1);
        let notice = state.get("dr1").expect("通知");
        assert_eq!(
            notice.fingerprint, "0123456789abcdef",
            "只保留指纹作为核对信息"
        );
        let text = notice.message_text(2_100);
        assert!(text.contains("指纹：0123456789abcdef"), "{text}");
        assert!(!text.contains("验证码"), "不得再显示入网验证码：{text}");
        let body = notification_body(notice);
        assert!(body.contains("指纹 0123456789abcdef"), "{body}");
        assert!(!body.contains("验证码"), "托盘通知不得带验证码：{body}");
    }

    #[test]
    fn resolved_updates_state_and_does_not_reopen() {
        let mut state = PodSystemState::default();
        state.apply_event(fields(DeviceRequestEvent::Created, "dr1", "pending"), 2_000);
        let resolved = state.apply_event(
            fields(DeviceRequestEvent::Resolved, "dr1", "approved"),
            2_500,
        );
        assert!(resolved.resolved);
        assert!(!resolved.fresh_pending);
        assert_eq!(state.get("dr1").expect("通知").state, NoticeState::Approved);
        // 终态后重复 created 不回退到 pending，也不再 +未读。
        let duplicate =
            state.apply_event(fields(DeviceRequestEvent::Created, "dr1", "pending"), 2_600);
        assert!(!duplicate.fresh_pending);
        assert_eq!(state.get("dr1").expect("通知").state, NoticeState::Approved);
        assert_eq!(state.unread(), 1);
        // 再 resolved 也幂等。
        state.apply_event(
            fields(DeviceRequestEvent::Resolved, "dr1", "approved"),
            2_700,
        );
        assert_eq!(state.get("dr1").expect("通知").state, NoticeState::Approved);
    }

    #[test]
    fn seed_pending_rebuilds_names_and_ends_vanished_pending() {
        let mut state = PodSystemState::default();
        state.apply_event(fields(DeviceRequestEvent::Created, "dr1", "pending"), 2_000);
        let mut more = fields(DeviceRequestEvent::Created, "dr2", "pending");
        more.device_id = "d3".to_owned();
        state.apply_event(more, 2_100);
        assert_eq!(state.unread(), 2);

        // 重启后：只有 dr2 仍在服务端 pending 列表（带设备名/平台）；dr1 已不在 → 已结束。
        let seeded = state.seed_pending(&[request("dr2")], 3_000);
        assert!(seeded);
        assert_eq!(state.unread(), 2, "重建 pending 不加未读");
        assert_eq!(state.get("dr1").expect("dr1").state, NoticeState::Ended);
        assert_eq!(state.get("dr2").expect("dr2").state, NoticeState::Pending);
        assert_eq!(
            state.get("dr2").expect("dr2").device_label(),
            "Windows 桌面"
        );
        assert_eq!(state.get("dr2").expect("dr2").platform_label(), "windows");
        assert_eq!(state.pending_count(), 1);
        // 再次 seed：幂等。
        assert!(!state.seed_pending(&[request("dr2")], 3_100));
    }

    #[test]
    fn expiry_and_local_settle_update_states() {
        let mut state = PodSystemState::default();
        state.apply_event(fields(DeviceRequestEvent::Created, "dr1", "pending"), 2_000);
        assert!(state.expire_due(10_000));
        assert_eq!(state.get("dr1").expect("dr1").state, NoticeState::Expired);
        assert!(!state.expire_due(10_001), "已过期后再次扫描无变化");

        let mut state = PodSystemState::default();
        state.apply_event(fields(DeviceRequestEvent::Created, "dr1", "pending"), 2_000);
        assert!(state.mark_settled("dr1", "rejected", 2_500));
        assert_eq!(state.get("dr1").expect("dr1").state, NoticeState::Rejected);
        assert!(!state.mark_settled("dr1", "rejected", 2_600));
        assert!(state.mark_settled("dr9", "approved", 2_700));
        assert_eq!(state.get("dr9").expect("dr9").state, NoticeState::Approved);
    }

    #[test]
    fn clear_history_keeps_pending_and_removes_other_states() {
        let mut state = PodSystemState::default();
        state.apply_event(fields(DeviceRequestEvent::Created, "dr1", "pending"), 1_000);
        state.mark_settled("dr1", "approved", 1_500);
        state.apply_event(fields(DeviceRequestEvent::Created, "dr2", "pending"), 1_000);
        state.mark_settled("dr2", "rejected", 1_500);
        let mut expiring_soon = fields(DeviceRequestEvent::Created, "dr3", "pending");
        expiring_soon.expires_at = 5_000;
        state.apply_event(expiring_soon, 1_000);
        let mut still_pending = fields(DeviceRequestEvent::Created, "dr4", "pending");
        still_pending.expires_at = 50_000;
        state.apply_event(still_pending, 1_000);
        let mut invalidated = fields(DeviceRequestEvent::Created, "dr5", "pending");
        invalidated.expires_at = 50_000;
        state.apply_event(invalidated, 1_000);
        state.mark_settled("dr5", "invalidated", 1_500);

        // 到 10_000：dr3 过期；已批准/已拒绝/已过期/已作废都是可清历史；dr4 待批准必须保留。
        assert!(state.expire_due(10_000));
        assert_eq!(state.clearable_count(), 4);
        let cleared = state.clear_history(10_000);
        assert_eq!(cleared, 4);
        assert!(state.get("dr1").is_none(), "已批准记录删除");
        assert!(state.get("dr2").is_none(), "已拒绝记录删除");
        assert!(state.get("dr3").is_none(), "到期的记录删除");
        assert!(state.get("dr5").is_none(), "已作废记录删除");
        assert!(state.get("dr4").is_some(), "待批准请求保留");
        assert_eq!(state.clearable_count(), 0);
        assert_eq!(state.clear_history(10_001), 0, "重复清理幂等");

        // 待批准之后到期，才可在下一次清空时删除。
        assert_eq!(state.clear_history(60_000), 1);
        assert!(state.get("dr4").is_none());
        assert_eq!(state.pending_count(), 0);
    }

    #[test]
    fn conversation_view_is_ordinary_readonly_pod_system() {
        let mut state = PodSystemState::default();
        let empty = state.conversation_view(1_000);
        assert_eq!(empty.title, "Pod系统");
        assert_eq!(empty.kind, ConversationKind::PodSystem);
        assert_eq!(empty.sort_at_ms, 0);
        assert_eq!(empty.unread, 0);
        assert!(empty.messages.is_empty());
        assert_eq!(empty.last_message, "暂无系统通知");

        state.apply_event(fields(DeviceRequestEvent::Created, "dr1", "pending"), 2_000);
        let view = state.conversation_view(2_000);
        assert_eq!(view.id, POD_SYSTEM_VIEW_ID);
        assert_eq!(view.title, "Pod系统");
        assert_eq!(view.kind, ConversationKind::PodSystem);
        assert_eq!(view.sort_at_ms, 1_000, "按服务端时间排序（不是强制置顶）");
        assert_eq!(view.unread, 1);
        assert!(view.last_message.contains("待批准"));
        assert_eq!(view.messages.len(), 1);
        assert_eq!(view.messages[0].author, "Pod系统");
        assert_eq!(view.messages[0].role, ViewRole::System);
        assert!(!view.messages[0].text.contains("服务器"));
        assert!(view.messages[0].text.contains("0123456789abcdef"));
        assert!(!view.messages[0].text.contains("验证码"));
        assert!(state.notices_newest_first()[0].summary().contains("待批准"));
    }

    fn conversation(id: u64, title: &str, sort_at_ms: i64) -> Conversation {
        Conversation {
            id,
            title: title.to_owned(),
            last_message: String::new(),
            unread: 0,
            updated_at: String::new(),
            avatar: "A".to_owned(),
            messages: Vec::new(),
            kind: ConversationKind::Normal,
            sort_at_ms,
        }
    }

    #[test]
    fn merge_conversation_is_sorted_not_pinned() {
        let mut conversations = vec![
            conversation(1, "c1", 5_000),
            conversation(2, "c2", 3_000),
            conversation(3, "c3", 1_000),
        ];
        let mut state = PodSystemState::default();
        state.apply_event(fields(DeviceRequestEvent::Created, "dr1", "pending"), 2_000);
        // server_time = 1000 → 与 c3 相等时排在已有会话之后、不置顶。
        merge_conversation(&mut conversations, state.conversation_view(2_000));
        let titles: Vec<&str> = conversations.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["c1", "c2", "c3", "Pod系统"]);

        // 新活动（server_time=6000）→ 普通时间排序到最前（不是靠置顶）。
        let mut newer = fields(DeviceRequestEvent::Created, "dr2", "pending");
        newer.server_time = 6_000;
        state.apply_event(newer, 6_000);
        merge_conversation(&mut conversations, state.conversation_view(6_000));
        let titles: Vec<&str> = conversations.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["Pod系统", "c1", "c2", "c3"]);
        assert_eq!(conversations.len(), 4, "幂等合并：不重复出现");
    }

    #[test]
    fn verify_fingerprint_falls_back_when_pubkey_invalid() {
        let (shown, matches) = verify_pending_fingerprint("not-a-key", "0123456789abcdef");
        assert_eq!(shown, "0123456789abcdef");
        assert!(!matches, "公钥非法 → 视为不一致（禁止批准）");
    }

    #[test]
    fn verify_fingerprint_matches_locally_derived_value() {
        let key = pod_core::crypto::DeviceKey::from_seed([7_u8; 32]);
        let pubkey = key.public_key_base64url();
        let fingerprint = pod_core::crypto::recovery_fingerprint(key.public_key());
        let (shown, matches) = verify_pending_fingerprint(&pubkey, &fingerprint);
        assert!(matches, "合法公钥 + 正确指纹 → 本地重算一致");
        assert_eq!(shown, fingerprint);
        // 服务端声明被篡改 → 本地重算值仍是真实的，且判定不一致（禁止批准）。
        let (shown, matches) = verify_pending_fingerprint(&pubkey, "0000000000000000");
        assert_eq!(shown, fingerprint);
        assert!(!matches);
    }
}
