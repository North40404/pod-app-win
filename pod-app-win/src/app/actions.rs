//! 应用动作层：命令入队与业务动作（登录/注销、会话/消息、动态、导航、按键动作分发）。
//!
//! 只把用户动作翻译成 [`crate::worker::UiCommand`] / [`crate::input::UiAction`] 并维护 UI
//! 状态；网络/存储全部在 [`crate::worker`]，本模块不出现 HTTP/SQL/密钥细节。

use super::state::*;
use super::worker_events::should_report_read;
use super::*;

/// task-58：发送前守卫的纯判定（`send_draft` 与守卫回归共用；旧分支顺序不变）。
///
/// - 空文本且没有 Ready 附件 → `NoOp`（点击发送静默 no-op，不写 notice）；
/// - Pod系统 / 只读会话 → `Notice`（原提示）；
/// - 附件门 `Blocked(reason)` → `Notice(reason)`（发送键仍可点，但由这里给原因）；
/// - 已有在途发送 → `NoOp`（不重复入队，也不改 draft/seq）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendDraftDecision<'a> {
    Proceed,
    NoOp,
    Notice(&'a str),
}

#[must_use]
pub(super) fn send_draft_decision<'a>(
    draft: &str,
    ready_attachment_count: usize,
    selected_is_pod_system: bool,
    selected_is_read_only: bool,
    gate_block_reason: Option<&'a str>,
    send_in_flight: u32,
) -> SendDraftDecision<'a> {
    if draft.trim().is_empty() && ready_attachment_count == 0 {
        return SendDraftDecision::NoOp;
    }
    if selected_is_pod_system {
        return SendDraftDecision::Notice("「Pod系统」为只读本地通知，不可发送消息");
    }
    if selected_is_read_only {
        return SendDraftDecision::Notice("该联系人已删除：历史消息保留，只读");
    }
    if let Some(reason) = gate_block_reason {
        return SendDraftDecision::Notice(reason);
    }
    if send_in_flight > 0 {
        return SendDraftDecision::NoOp;
    }
    SendDraftDecision::Proceed
}

/// task-115：transient quote jump 期间禁止任何 markRead（reducer 已抑制 effect，action 层再兜底）。
#[must_use]
pub(super) fn quote_jump_blocks_mark_read(quote_jump_active: bool) -> bool {
    quote_jump_active
}

/// task-126：消息右键「复制文本」的纯动作（不含 UI 状态）：原文非空白才写系统剪贴板，
/// 成功返回可见提示「已复制」。只写 `message.text` 原文（不含 quote 块 / sender / time）。
pub(super) fn copy_message_text_action(
    egui_ctx: &egui::Context,
    text: &str,
) -> Option<&'static str> {
    if text.trim().is_empty() {
        return None;
    }
    egui_ctx.copy_text(text.to_owned());
    Some("已复制")
}

impl PodApp {
    /// 启动自动登录（每个进程最多一次）：读 `settings.json` 会话记录 → 命令 worker 探测密钥。
    ///
    /// 全程非阻塞：UI 显示「正在自动登录…」+ 取消按钮；结果由
    /// [`WorkerEvent::Authenticated`]/`AuthFailed`/`AutoLoginSkipped` 回填。无会话记录直接跳过。
    pub(super) fn start_auto_login(&mut self) {
        if self.auto_login_attempted || self.demo_mode {
            return;
        }
        let Some(session) = self.ui_settings.session.clone() else {
            return;
        };
        // 1.0.0-rc2：`settings.json` v3 `auto_login` 总开关（关闭时直接到登录页，
        // 设备密钥与会话记录保留，可手动登录）。
        if !session::should_attempt_auto_login(
            self.ui_settings.auto_login_enabled(),
            self.demo_mode,
            Some(&session),
        ) {
            info!(
                "app",
                "启动自动登录已关闭（settings.json auto_login=false）：直接到登录页（设备密钥保留，可手动登录）"
            );
            return;
        }
        self.auto_login_attempted = true;
        // 回填表单：自动登录失败/跳过时用户可直接重试或改注册（账号 v2 无 username）。
        self.login.server = session.server_url.clone();
        self.login.nickname = session.nickname.clone();
        self.busy = true;
        self.login_cancelling = false;
        self.login_error = None;
        self.server_info = None;
        self.conn_state = ConnState::Connecting;
        self.connection = "正在自动登录…".to_owned();
        self.auto_login = Some(AutoLoginStatus {
            label: session.auto_login_label(),
            server: session.server_url.clone(),
        });
        info!(
            "app",
            "启动自动登录：account={} server={}（设备密钥经 DPAPI；可在登录页取消）",
            crate::logging::mask_account_id(&session.account_id),
            session.server_url
        );
        let now = self.frame_time;
        self.set_notice("正在自动登录（使用本机设备密钥；可取消）", now);
        let request = worker::AutoLoginRequest::from_session(&session);
        self.pending_auth_server = Some(session.server_url.clone());
        if !self.enqueue(UiCommand::AutoLogin(request)) {
            self.pending_auth_server = None;
            self.auto_login = None;
            self.busy = false;
            self.conn_state = ConnState::Idle;
            self.connection = "未连接".to_owned();
        }
    }

    /// 保存会话记录到 `settings.json` v2（登录/注册/找回成功后；供下次启动自动登录）。
    ///
    /// 账号 v2：只存 accountId/deviceId/serverUrl/nickname/avatar（无 username/设备名；
    /// 设备名是服务端权威，显示缓存另存 `UiSettings.device_name`）。
    pub(super) fn save_session(&mut self, auth: &AuthInfo, submitted_server: &str) {
        let record = SessionRecord::from_fields(
            &auth.account_id,
            &auth.device_id,
            submitted_server,
            &auth.nickname,
            &auth.avatar,
        );
        self.ui_settings.session = record.sanitized();
        if let Some(session) = &self.ui_settings.session {
            info!(
                "app",
                "会话记录已保存（settings.json v2）：account={} device={} server={}（不含 token/私钥）",
                crate::logging::mask_account_id(&session.account_id),
                session.device_id,
                session.server_url
            );
        }
        self.persist_ui_settings();
    }

    /// 清除会话记录（登出/忘记密钥/自动登录发现记录过期）：下次启动不再自动登录。
    pub(super) fn clear_session_record(&mut self) {
        if self.ui_settings.session.take().is_some() {
            info!("app", "会话记录已清除（下次启动不自动登录；设备密钥保留）");
            self.persist_ui_settings();
        }
    }

    /// 向 worker 入队一条命令；worker 不可用时在状态条提示并返回 `false`。
    pub(super) fn enqueue(&mut self, command: UiCommand) -> bool {
        self.enqueue_with_id(command).is_some()
    }

    /// 入队命令并返回全局 request id（D-04/D-05/D-06 的请求-回执配对用）。
    pub(super) fn enqueue_with_id(&mut self, command: UiCommand) -> Option<u64> {
        let Some(worker) = self.worker.as_ref() else {
            let now = self.frame_time;
            self.set_notice("本地数据服务不可用：请到动态页重试打开本地内核", now);
            return None;
        };
        match worker.command_with_id(command) {
            Ok(request_id) => Some(request_id),
            Err(error) => {
                let now = self.frame_time;
                self.set_notice(
                    format!("本地数据服务已退出：{error}（可在动态页重试）"),
                    now,
                );
                None
            }
        }
    }

    // ==================================================================
    // 登录流（P2-C：表单 → worker 命令；结果从事件回填）
    // ==================================================================

    /// 提交登录/注册（只入队，不等待网络；账号 v2 无 username）。
    ///
    /// 成功后 worker 发 [`WorkerEvent::Authenticated`] → [`Self::enter_shell`]；
    /// 失败/取消/超时发 [`WorkerEvent::AuthFailed`]（登录页错误条 + 可重试）；
    /// 注册被本地绑定守卫拒绝 → [`WorkerEvent::RegisterBlocked`]（引导清空本机数据）。
    pub fn submit_login(&mut self, now: f64) {
        if self.busy || self.demo_mode {
            return;
        }
        let mode = self.login.mode;
        if let Err(error) = validate_auth_form(&self.login, mode) {
            self.pending_auth_server = None;
            self.login_error = Some(error);
            return;
        }
        let server = self.login.server.trim().to_owned();
        let account_id = self.login.account_id.trim().to_owned();
        let register = mode == LoginMode::Register;
        let request = worker::LoginRequest {
            server,
            account_id,
            password: self.login.password.clone(),
            nickname: self.login.nickname.trim().to_owned(),
            invite_code: self.login.invite_code.clone(),
            register,
        };
        self.pending_auth_server = Some(request.server.clone());
        self.bump_session_epoch();
        if !self.enqueue(UiCommand::Login(request)) {
            self.pending_auth_server = None;
            return;
        }
        self.register_blocked = None;
        self.begin_auth_request(now, if register { "注册" } else { "登录" });
    }

    /// 提交找回账号（v0.4：恢复种子 + 新密码 → `Core::recover`；设备名不上送）。
    ///
    /// 与登录共用 [`validate_auth_form`] 做「非空」表单拦截（单一校验入口）；
    /// 格式/凭证/限流由 core/服务端权威判定（不复制找回逻辑）。
    pub fn submit_recover(&mut self, now: f64) {
        if self.busy || self.demo_mode {
            return;
        }
        if let Err(error) = validate_auth_form(&self.login, LoginMode::Recover) {
            self.pending_auth_server = None;
            self.login_error = Some(error);
            return;
        }
        let server = self.login.server.trim().to_owned();
        let recovery_seed = self.login.recover.recovery_seed.trim().to_owned();
        let new_password = self.login.recover.new_password.clone();
        let request = worker::RecoverRequest {
            server,
            recovery_seed,
            new_password,
        };
        self.pending_auth_server = Some(request.server.clone());
        self.bump_session_epoch();
        if !self.enqueue(UiCommand::Recover(request)) {
            self.pending_auth_server = None;
            return;
        }
        self.register_blocked = None;
        self.begin_auth_request(now, "找回");
    }

    /// 认证请求入队后的公共 UI 状态（loading/取消/状态机/状态条）。
    pub(super) fn begin_auth_request(&mut self, now: f64, action: &str) {
        // 新认证流程开始（登录/注册/找回/换服）：旧会话的在途附件下载结果作废。
        self.bump_download_epoch();
        self.busy = true;
        self.login_cancelling = false;
        self.login_error = None;
        self.server_info = None;
        self.conn_state = ConnState::Connecting;
        self.connection = format!("连接服务器中…（{action}）");
        self.set_notice(
            format!("正在{action}：网络请求在后台线程执行（可点「取消」）"),
            now,
        );
    }

    /// 取消正在进行的登录/注册（原子标志；worker 在 25ms 轮询点退出并回 `AuthFailed`）。
    pub fn cancel_login(&mut self) {
        if !self.busy || self.login_cancelling {
            return;
        }
        if let Some(worker) = &self.worker {
            worker.request_cancel();
            self.login_cancelling = true;
        }
    }

    /// 取消等待老设备批准（新设备入网）：请求 worker 停止轮询并仅本地取消 pending。
    ///
    /// 立即置 `login_cancelling`（按钮显示「取消中…」）；worker 在 25ms 内打断在途轮询，
    /// 发 `EnrollmentEnded{Cancelled}` → 登录页恢复表单并提示。UI 线程不阻塞。
    /// 服务端 pending 可能仍保留（老设备可拒绝或等 TTL 过期）——文案由 worker 给出。
    pub fn cancel_enrollment(&mut self) {
        if self.enrollment_wait.is_none() || self.login_cancelling {
            return;
        }
        if !self.enqueue(UiCommand::CancelEnrollment) {
            // worker 不可用：不能继续等，清等待态回表单并提示。
            self.enrollment_wait = None;
            self.busy = false;
            self.login_cancelling = false;
            self.conn_state = ConnState::Idle;
            self.login_error = Some("本地数据服务不可用：已退出等待。请重试或重启应用".to_owned());
            return;
        }
        if let Some(worker) = &self.worker {
            // 立即打断在途的那一次轮询（guard 25ms 内看到取消标志 → EnrollmentEnded）。
            worker.request_cancel();
        }
        self.login_cancelling = true;
        let now = self.frame_time;
        self.set_notice("正在取消等待老设备批准…", now);
    }

    /// 登录成功后进入主界面（会话/消息由 worker 快照与事件填充）。
    pub fn enter_shell(&mut self, now: f64) {
        self.auto_login = None;
        self.forget_key_pending = false;
        self.screen = Screen::Shell;
        self.selected = None;
        self.conversations.clear();
        self.contact_groups.clear();
        self.core_meta.clear();
        self.reported_read.clear();
        self.history.clear();
        // M4：账号级临时态（信任快照 / 只读会话 / 「Pod系统」通知）不跨登录保留。
        self.trust_devices.clear();
        self.trust_requests.clear();
        self.trust_loading = false;
        self.trust_inflight.clear();
        self.moments_load_request = None;
        self.trust_error = None;
        self.trust_purge_pending = None;
        self.device_rename = None;
        self.clear_chat_confirm = None;
        self.read_only_conversations.clear();
        self.pod_system.clear();
        self.device_request_popup = None;
        self.device_request_busy = false;
        self.profile_page = None;
        self.avatar_crop = None;
        self.profile_update_request = None;
        self.group_create = None;
        self.group_info_page = None;
        self.group_dissolve_confirm = None;
        self.group_remove_confirm = None;
        self.sync_error = None;
        self.last_sync_at = 0.0;
        // 「Pod系统」是登录后的普通（只读）会话：空态也先出现，待 TrustState/事件填充。
        self.sync_pod_system_conversation();
        let account = self
            .auth
            .as_ref()
            .map_or_else(|| "?".to_owned(), |auth| auth.nickname.clone());
        self.set_notice(format!("已登录（{account}），正在同步…"), now);
    }

    /// 旧演示模式进入主界面（`--demo`：进程内数据、不联网）。
    pub fn enter_demo_shell(&mut self, now: f64) {
        self.screen = Screen::Shell;
        self.set_notice("已进入演示主界面（--demo：进程内数据、不联网）", now);
    }

    /// 请求一次结构同步（worker 执行 `/sync` + `/conversations`）。
    ///
    /// `first` 保留旧签名（登录后首次同步已由 worker 在认证流程内自动执行）。
    pub fn sync_from_server(&mut self, now: f64, first: bool) {
        if self.demo_mode || !self.authenticated() {
            return;
        }
        self.last_sync_at = now;
        let _ = first;
        let _ = self.enqueue(UiCommand::RefreshSync);
    }

    /// 退出登录：立即回登录页（UI 侧清态），worker 后台停同步/清 token。
    ///
    /// 同时清除 `settings.json` 会话记录（下次启动**不**自动登录）；
    /// **设备密钥保留**（core/03 §5.3：主动登出不删除设备身份，可再次免密登录；
    /// 需要删除时用设置页「忘记本机密钥」）。
    pub fn logout(&mut self, now: f64) {
        // 先中止附件下载（CancelAllDownloads 排在 Logout 之前入队），再走登出命令。
        self.bump_download_epoch();
        // D-02：start a new session epoch before queueing logout; old in-flight worker events are dropped.
        self.bump_session_epoch();
        let _ = self.enqueue(UiCommand::Logout);
        self.clear_session_record();
        self.reset_after_logout();
        self.set_notice(
            "已登出：token 与自动登录记录已清除；设备密钥保留在本机（设置页可「忘记本机密钥」）",
            now,
        );
    }

    /// 清空 UI 侧登录态（主动登出与「登录失效」共用）。
    pub(super) fn reset_after_logout(&mut self) {
        // 附件异步下载：登出/失效后旧会话的在途结果不得写入缓存或污染新会话。
        self.bump_download_epoch();
        self.auth = None;
        self.pending_auth_server = None;
        self.server_info = None;
        self.screen = Screen::Login;
        self.auto_login = None;
        self.forget_key_pending = false;
        // 一次性找回码/清空数据确认不跨账号/会话保留（明文只活到用户确认）。
        self.recovery_modal = None;
        self.clear_local_data = None;
        self.clear_chat_confirm = None;
        self.register_blocked = None;
        // 新设备入网等待态不跨账号/会话保留（重新登录后不会沿用旧指纹）。
        self.enrollment_wait = None;
        self.conversations.clear();
        self.contact_groups.clear();
        self.core_meta.clear();
        self.reported_read.clear();
        self.history.clear();
        self.selected = None;
        self.draft.clear();
        // 待发附件只在本次登录内存中：登出/换服/失效立即清空，不恢复。
        self.attachment_uploads = Default::default();
        self.attachment_cleanup = None;
        self.attachment_picker = None;
        self.attachment_clipboard_probe = None;
        self.connected = false;
        self.conn_state = ConnState::Idle;
        self.connection = "未连接".to_owned();
        self.sync_error = None;
        self.login_error = None;
        self.busy = false;
        self.login_cancelling = false;
        self.send_in_flight = 0;
        self.retry_in_flight = 0;
        self.last_sync_at = 0.0;
        // 深链/通知路由不跨账号保留（避免把 A 账号的 `c1` 打开到 B 账号，§3.4）。
        self.pending_route = None;
        self.pending_route_sync = false;
        // 联系人页的 agent 列表属于账号数据：登出即清（重新登录后再拉）。
        self.agents.clear();
        self.agents_loading = false;
        self.agents_error = None;
        self.agents_requested_at = 0.0;
        self.agent_create = None;
        self.agent_edit = None;
        self.profile_page = None;
        self.avatar_crop = None;
        self.profile_update_request = None;
        self.group_create = None;
        self.group_info_page = None;
        self.group_dissolve_confirm = None;
        self.group_remove_confirm = None;
        self.cache_clear_pending = false;
        // M4：信任设备/只读会话/「Pod系统」通知与弹窗属于账号会话数据，登出即清。
        self.trust_devices.clear();
        self.trust_requests.clear();
        self.trust_loading = false;
        self.trust_inflight.clear();
        self.moments_load_request = None;
        self.trust_error = None;
        self.trust_purge_pending = None;
        self.device_rename = None;
        self.device_name_sync_pending = false;
        self.read_only_conversations.clear();
        self.pod_system.clear();
        self.device_request_popup = None;
        self.device_request_busy = false;
        // 附件 UI 状态/纹理与查看器属于账号会话视图：登出即清（不跨账号残留）。
        attachments::reset();
        self.viewer = None;
        // H2：登出/登录失效/清空本机数据是 NotificationGate 的 Reset 边界（清 dedupe/throttle）；
        // 关闭通知开关/权限或 notifications_ready false→true 不 reset。
        self.notification_gate.reset();
        // 重新登录后等首次同步完成（Online）再恢复通知（§6.2）。
        self.notifications_ready = false;
    }

    // ==================================================================
    // 会话 / 消息
    // ==================================================================

    /// 装载某会话的最新一页消息（请求 worker 查本地库窗口分页）。
    pub fn load_messages(&mut self, conversation_id: ConversationId) {
        let Some(meta) = self.core_meta.get(&conversation_id).cloned() else {
            return;
        };
        // 新窗口到达前不沿用旧窗口的 beforeSeq/在途状态（apply_messages 会重置）。
        self.history.forget(conversation_id);
        let _ = self.enqueue(UiCommand::LoadMessages {
            view_id: conversation_id,
            protocol_id: meta.protocol_id,
        });
    }

    /// 请求加载更早一页（聊天页**用户上滑**触发；真实模式）。
    ///
    /// `beforeSeq` = 窗口最小已确认 `seq`；去重由 [`HistoryPager`] 保证（同一会话只有一页在途）。
    /// 本地还有更早时走纯本地 `messages_before`；本地 `has_more=false` 后才走显式远端
    /// `load_older_messages`。返回是否真正入队（`false` = 无更早/在途/未装载/worker 不可用）。
    pub fn load_earlier_messages(&mut self, conversation_id: ConversationId) -> bool {
        if self.demo_mode {
            return false;
        }
        let Some(meta) = self.core_meta.get(&conversation_id).cloned() else {
            return false;
        };
        let oldest = self
            .conversations
            .iter()
            .find(|conversation| conversation.id == conversation_id)
            .map_or(0, |conversation| {
                history::oldest_confirmed_seq(&conversation.messages)
            });
        if let Some(request) = self.history.request(conversation_id, oldest) {
            let queued = self.enqueue(UiCommand::LoadEarlierMessages {
                view_id: conversation_id,
                protocol_id: meta.protocol_id,
                before_seq: request.before_seq,
                limit: request.limit,
            });
            if !queued {
                self.history.fail(conversation_id, request.before_seq);
            }
            return queued;
        }
        let Some(request) = self.history.request_remote(conversation_id, oldest) else {
            return false;
        };
        let queued = self.enqueue(UiCommand::LoadOlderMessages {
            view_id: conversation_id,
            protocol_id: meta.protocol_id,
            before_seq: request.before_seq,
            limit: request.limit,
        });
        if !queued {
            self.history
                .fail_remote(conversation_id, request.before_seq);
        }
        queued
    }

    /// 选中会话（列表点击）：装载消息窗口并上报已读。
    pub fn select_conversation(&mut self, id: ConversationId) {
        // 从会话列表点选另一个会话时，关闭仍在查看的群聊信息子页。
        self.group_info_page = None;
        self.group_remove_confirm = None;
        self.selected = Some(id);
        // H5：切换会话清引用选择/临时 jump/缓存/本地高亮（不把上一会话的 transient 带入）。
        self.quote_target = None;
        self.quote_jump = None;
        self.quote_cache.clear();
        self.highlight_message_seq = None;
        self.highlight_until = 0.0;
        self.preference_in_flight = false;
        // 草稿按会话持久化为 P2-C 待办（`desktop/02` §7.7），本版直接清空。
        self.draft.clear();
        if id == pod_system::POD_SYSTEM_VIEW_ID {
            // 「Pod系统」是本地合成只读会话：没有 core 会话/游标；清未读并重算视图。
            self.pod_system.clear_unread();
            self.sync_pod_system_conversation();
            return;
        }
        self.load_messages(id);
        self.mark_read_selected();
    }

    /// task-126：消息右键「复制文本」→ 写系统剪贴板 + 可见提示「已复制」。
    /// 只读 DM / 失败行 / transient quote jump 也走此只读动作；不依赖引用权限。
    pub fn copy_message_text(&mut self, text: &str) {
        let Some(notice) = copy_message_text_action(&self.egui_ctx, text) else {
            return;
        };
        let now = self.frame_time;
        self.set_notice(notice, now);
    }

    /// H5：聊天页「引用」右键/预览入口（当前会话非只读/非 PodSystem 才允许）。
    pub fn quote_message(&mut self, target: crate::quote::QuoteTarget) {
        if self.selected_is_pod_system() || self.selected_is_read_only() {
            return;
        }
        self.quote_target = Some(target);
    }

    /// H5：取消输入区引用预览（不发送）。
    pub fn cancel_quote(&mut self) {
        self.quote_target = None;
    }

    /// H5：设置/取消置顶（菜单唯一入口；不等本地重排，成功由 core pref→快照刷新）。
    pub fn set_selected_conversation_pinned(&mut self, pinned: bool) {
        if self.selected_is_pod_system() || self.preference_in_flight {
            return;
        }
        let Some(view_id) = self.selected else {
            return;
        };
        if self.demo_mode {
            if let Some(conversation) = self
                .conversations
                .iter_mut()
                .find(|conversation| conversation.id == view_id)
            {
                conversation.pinned_at = pinned.then(wall_now_ms);
            }
            return;
        }
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            self.set_notice("会话未登记：无法设置置顶", self.frame_time);
            return;
        };
        let queued = self.enqueue(UiCommand::SetConversationPinned {
            view_id,
            protocol_id: meta.protocol_id,
            pinned,
            at_ms: wall_now_ms(),
        });
        if queued {
            self.preference_in_flight = true;
        } else {
            self.set_notice("本地数据服务不可用：无法设置置顶", self.frame_time);
        }
    }

    /// H5：设置/取消免打扰。Windows 按 Q-ENH-01 不 cancel 已显示 toast；只保证 core 事件
    /// 更新 CoreMeta.muted 后 H2 gate 对新消息返回 None（未读仍保留）。
    pub fn set_selected_conversation_muted(&mut self, muted: bool) {
        if self.selected_is_pod_system() || self.preference_in_flight {
            return;
        }
        let Some(view_id) = self.selected else {
            return;
        };
        if self.demo_mode {
            if let Some(conversation) = self
                .conversations
                .iter_mut()
                .find(|conversation| conversation.id == view_id)
            {
                conversation.muted = muted;
            }
            return;
        }
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            self.set_notice("会话未登记：无法设置免打扰", self.frame_time);
            return;
        };
        let queued = self.enqueue(UiCommand::SetConversationMuted {
            view_id,
            protocol_id: meta.protocol_id,
            muted,
        });
        if queued {
            self.preference_in_flight = true;
        } else {
            self.set_notice("本地数据服务不可用：无法设置免打扰", self.frame_time);
        }
    }

    /// H5：点击主窗口引用块 → 本地命中零网络滚动/高亮；窗口外走只读 target window。
    pub fn jump_to_quote(&mut self, target: &crate::quote::QuoteTarget) {
        let Some(view_id) = self.selected else {
            return;
        };
        if view_id == pod_system::POD_SYSTEM_VIEW_ID {
            return;
        }
        let local = self
            .conversations
            .iter()
            .find(|conversation| conversation.id == view_id)
            .and_then(|conversation| {
                conversation
                    .messages
                    .iter()
                    .find(|message| {
                        message.message_id.as_deref() == Some(target.message_id.as_str())
                            && (target.seq <= 0 || message.seq == target.seq)
                            && message.delivery == demo::DeliveryState::Synced
                            && message.role != demo::Role::System
                            && message.seq > 0
                    })
                    .map(|message| message.seq)
            });
        if let Some(seq) = local {
            self.highlight_message_seq = Some(seq);
            self.highlight_until = self.frame_time + 2.0;
            self.chat_list.scroll_to_message(view_id, seq);
            return;
        }
        if target.seq <= 0 {
            self.set_notice("引用原文不可用", self.frame_time);
            return;
        }
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            self.set_notice("引用原文加载失败：会话未登记", self.frame_time);
            return;
        };
        self.quote_jump = Some(crate::quote::QuoteJump {
            view_id,
            target_message_id: target.message_id.clone(),
            target_seq: target.seq,
            loading: true,
            messages: Vec::new(),
            target_found: false,
            after_loaded: false,
            after_error_code: None,
            error: None,
        });
        let queued = self.enqueue(UiCommand::LoadMessageContext {
            view_id,
            protocol_id: meta.protocol_id,
            target_message_id: target.message_id.clone(),
            target_seq: target.seq,
            limit: 50,
        });
        if !queued {
            self.quote_jump = None;
            self.set_notice("引用原文加载失败：本地数据服务不可用", self.frame_time);
        }
    }

    /// H5：after 非 auth 失败 partial 后的显式「重试」（重新同一请求；不自动链式翻页）。
    pub fn retry_quote_jump(&mut self) {
        let Some(jump) = self.quote_jump.clone() else {
            return;
        };
        if jump.loading {
            return;
        }
        let Some(meta) = self.core_meta.get(&jump.view_id).cloned() else {
            self.set_notice("引用原文加载失败：会话未登记", self.frame_time);
            return;
        };
        if let Some(active) = self.quote_jump.as_mut() {
            active.loading = true;
            active.error = None;
        }
        let queued = self.enqueue(UiCommand::LoadMessageContext {
            view_id: jump.view_id,
            protocol_id: meta.protocol_id,
            target_message_id: jump.target_message_id.clone(),
            target_seq: jump.target_seq,
            limit: 50,
        });
        if !queued {
            if let Some(active) = self.quote_jump.as_mut() {
                active.loading = false;
            }
            self.set_notice("引用原文加载失败：本地数据服务不可用", self.frame_time);
        }
    }

    /// H5：临时引用窗口「回最新/返回」→ 清 jump+高亮并重载主窗口最新页（不合并临时消息）。
    pub fn return_from_quote_jump(&mut self) {
        self.quote_jump = None;
        self.highlight_message_seq = None;
        self.highlight_until = 0.0;
        if let Some(view_id) = self.selected {
            self.load_messages(view_id);
        }
    }

    /// 上报选中会话已读（`Command::MarkRead` 本地推进 + 在线时上报服务端）。
    ///
    /// 只在新 `seq` 超过当前 claim 时上报；同一 seq 在途的重复选择不再入队第二份回执
    /// （失败回执会回滚 claim，下次会话快照会重新触发）。
    pub fn mark_read_selected(&mut self) {
        // task-115：transient quote jump 是只读窗口，任何残留 effect/调用都不得推进已读。
        if quote_jump_blocks_mark_read(self.quote_jump.is_some()) {
            return;
        }
        let Some(view_id) = self.selected else {
            return;
        };
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            return;
        };
        if meta.last_seq <= 0 {
            return;
        }
        let already = self.reported_read.get(&view_id).copied().unwrap_or(0);
        if !should_report_read(meta.last_seq, already) {
            return;
        }
        let read_seq = meta.last_seq;
        // D-03：先确认命令成功入队，再乐观记下本次 claim；若 `ReadReported` 报失败会按 seq 回滚，
        // 下次会话快照/切回该会话才可重新上报（不再永久早退）。
        if !self.enqueue(UiCommand::MarkRead {
            view_id,
            protocol_id: meta.protocol_id,
            read_seq,
            at_ms: wall_now_ms(),
        }) {
            return;
        }
        self.reported_read.insert(view_id, read_seq);
        if let Some(conversation) = self
            .conversations
            .iter_mut()
            .find(|conversation| conversation.id == view_id)
        {
            conversation.unread = 0;
        }
    }

    /// 隐藏会话（详情「⋯」菜单/列表行右键共用）：仅本机列表隐藏，保留历史/未读/游标。
    pub fn hide_conversation(&mut self, view_id: ConversationId) {
        if view_id == pod_system::POD_SYSTEM_VIEW_ID {
            return;
        }
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            let now = self.frame_time;
            self.set_notice("会话未登记：无法隐藏", now);
            return;
        };
        let command = UiCommand::HideConversation {
            view_id,
            protocol_id: meta.protocol_id,
            at_ms: wall_now_ms(),
        };
        if !self.enqueue(command) {
            let now = self.frame_time;
            self.set_notice("本地数据服务不可用：无法隐藏会话", now);
        }
    }

    /// 打开「清空聊天记录」二次确认（仅本机该会话消息/预览）。
    pub fn request_clear_chat(&mut self, view_id: ConversationId) {
        if view_id == pod_system::POD_SYSTEM_VIEW_ID {
            return;
        }
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            let now = self.frame_time;
            self.set_notice("会话未登记：无法清空聊天记录", now);
            return;
        };
        self.clear_chat_confirm = Some(ClearChatConfirm::Conversation {
            view_id,
            protocol_id: meta.protocol_id,
        });
    }

    /// 打开「清空所有聊天记录」二次确认（本机全部普通会话 + 上报全部已读）。
    pub fn request_clear_all_chats(&mut self) {
        if self.demo_mode || !self.authenticated() {
            return;
        }
        self.clear_chat_confirm = Some(ClearChatConfirm::All);
    }

    /// 取消清空聊天记录确认。
    pub fn cancel_clear_chat(&mut self) {
        self.clear_chat_confirm = None;
    }

    /// 应用清空聊天记录确认：投递 worker 命令（完成后 `ConversationCleared` 事件刷新 UI）。
    pub fn confirm_clear_chat(&mut self) {
        let Some(confirm) = self.clear_chat_confirm.take() else {
            return;
        };
        let clear_view = match &confirm {
            ClearChatConfirm::Conversation { view_id, .. } => Some(*view_id),
            ClearChatConfirm::All => None,
        };
        let command = match confirm {
            ClearChatConfirm::Conversation {
                view_id,
                protocol_id,
            } => UiCommand::ClearConversationMessages {
                view_id,
                protocol_id,
            },
            ClearChatConfirm::All => UiCommand::ClearAllConversationMessages,
        };
        if self.enqueue(command) {
            // H5：清空当前会话/全部时清引用选择、jump、缓存与高亮（主窗口）。
            self.quote_target = None;
            if let Some(view_id) = clear_view {
                if self.selected == Some(view_id) {
                    self.quote_jump = None;
                    self.highlight_message_seq = None;
                    self.highlight_until = 0.0;
                }
                self.quote_cache.retain(|(cid, _), _| *cid != view_id);
            } else {
                self.quote_jump = None;
                self.quote_cache.clear();
                self.highlight_message_seq = None;
                self.highlight_until = 0.0;
            }
        } else {
            let now = self.frame_time;
            self.set_notice("本地数据服务不可用：无法清空聊天记录", now);
        }
    }

    /// 发送当前输入框内容（乐观行 → 后台结算；失败可重试）。
    ///
    /// 附件发送门：有未就绪/失败/过期项时禁发并说明；全部 Ready 才带上传 200 快照
    /// 按选择顺序发 `SendWithAttachments`；纯文本仍走旧 `UiCommand::Send` 不变。
    pub fn send_draft(&mut self, now: f64) {
        let text = self.draft.trim().to_owned();
        let attachment_items = self.selected_attachment_items();
        let gate = crate::attachment_send::attachment_send_gate(
            &attachment_items,
            crate::app::wall_now_ms(),
        );
        let attachments = gate.ready_attachments().to_vec();
        match send_draft_decision(
            &text,
            attachments.len(),
            self.selected_is_pod_system(),
            self.selected_is_read_only(),
            gate.block_reason(),
            self.send_in_flight,
        ) {
            SendDraftDecision::Proceed => {}
            SendDraftDecision::NoOp => return,
            SendDraftDecision::Notice(reason) => {
                self.set_notice(reason.to_owned(), now);
                return;
            }
        }
        if self.demo_mode {
            if !attachments.is_empty() {
                self.set_notice("演示模式不支持附件发送", now);
                return;
            }
            self.send_demo_message(text, now);
            return;
        }
        let Some(view_id) = self.selected else {
            return;
        };
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            self.set_notice("会话未登记（等待结构同步）", now);
            return;
        };
        // H5：引用目标在入队时快照为 messageId（text-only 与附件路径都传）；发送命令
        // 入队后清空预览（失败行仍由 core 持久 pointer 保留引用块；重试复用 row pointer）。
        let reply_to_message_id = self
            .quote_target
            .as_ref()
            .map(|target| target.message_id.clone())
            .filter(|id| !id.trim().is_empty());
        self.send_seq += 1;
        let client_msg_id = format!("cm-{}-{}", wall_now_ms(), self.send_seq);
        let at_ms = wall_now_ms();
        let (command, upload_ids) = if attachments.is_empty() {
            (
                UiCommand::Send {
                    view_id,
                    protocol_id: meta.protocol_id,
                    text,
                    client_msg_id,
                    at_ms,
                    reply_to_message_id: reply_to_message_id.clone(),
                },
                Vec::new(),
            )
        } else {
            let upload_ids: Vec<u64> = attachment_items.iter().map(|item| item.upload_id).collect();
            (
                UiCommand::SendWithAttachments {
                    view_id,
                    protocol_id: meta.protocol_id,
                    text,
                    client_msg_id,
                    at_ms,
                    upload_ids: upload_ids.clone(),
                    reply_to_message_id: reply_to_message_id.clone(),
                },
                upload_ids,
            )
        };
        if self.enqueue(command) {
            self.send_in_flight = self.send_in_flight.saturating_add(1);
            self.draft.clear();
            self.quote_target = None;
            if !upload_ids.is_empty() {
                // 与旧 send_draft 的「入队即清」一致：待发条立即清；worker 本地准备失败会重推
                // 权威快照恢复，发送失败也不回填草稿、不重新上传（本地行/重试链留 refs）。
                self.attachment_uploads
                    .items
                    .retain(|item| !upload_ids.contains(&item.upload_id));
            }
        }
    }

    /// 旧演示模式的本地追加发送。
    pub(super) fn send_demo_message(&mut self, text: String, now: f64) {
        let Some(id) = self.selected else {
            return;
        };
        self.send_count = self.send_count.saturating_add(1);
        let mut message = demo::Message::local(text);
        // 演示模式也沿用同一引用 pointer/quote 块；真实模式 core local resolver 负责双字段。
        if let Some(target) = self.quote_target.clone() {
            message.reply_to_id = Some(target.message_id);
            message.reply_to_seq = (target.seq > 0).then_some(target.seq);
        }
        if let Some(conversation) = self
            .conversations
            .iter_mut()
            .find(|conversation| conversation.id == id)
        {
            conversation.append_demo(message);
            let cache = self.quote_cache.clone();
            crate::quote::enrich_quotes(&mut conversation.messages, id, &cache);
        }
        self.draft.clear();
        self.quote_target = None;
        self.set_notice("已发送（本地演示，--demo 模式不联网）", now);
    }

    /// 重试选中会话最新一条失败消息（请求 worker 复用同 `clientMsgId` 重发）。
    pub fn retry_failed_selected(&mut self, now: f64) {
        if self.selected_is_pod_system() || self.selected_is_read_only() {
            return;
        }
        let Some(view_id) = self.selected else {
            return;
        };
        let Some(meta) = self.core_meta.get(&view_id).cloned() else {
            return;
        };
        let target = self
            .conversations
            .iter()
            .find(|conversation| conversation.id == view_id)
            .and_then(|conversation| {
                conversation
                    .messages
                    .iter()
                    .find(|message| {
                        message.delivery == DeliveryState::Failed && message.client_msg_id.is_some()
                    })
                    .map(|message| {
                        (
                            message.client_msg_id.clone().unwrap_or_default(),
                            message.text.clone(),
                        )
                    })
            });
        let Some((client_msg_id, text)) = target else {
            self.set_notice("没有可重试的失败消息", now);
            return;
        };
        let command = UiCommand::RetrySend {
            protocol_id: meta.protocol_id,
            text,
            client_msg_id,
        };
        if self.enqueue(command) {
            self.retry_in_flight = self.retry_in_flight.saturating_add(1);
        }
    }

    // ==================================================================
    // 本地动态（读写经 worker 命令 + 快照；仍只落本地 SQLite）
    // ==================================================================

    /// 重新载入动态第一页（请求 worker 查本地库）。
    pub fn refresh_moments(&mut self) {
        let _ = self.enqueue(UiCommand::RefreshMoments);
    }

    /// 加载更早的一页动态（游标由上一页返回）。
    pub fn load_more_moments(&mut self) {
        if self.moments_load_request.is_some() {
            return;
        }
        let Some(cursor) = self.moments_cursor.clone() else {
            return;
        };
        if let Some(request_id) = self.enqueue_with_id(UiCommand::LoadMoreMoments { cursor }) {
            self.moments_load_request = Some(request_id);
        }
    }

    /// 发布一条本地动态（作者 = 本机账号；正文 ≤4000 码点；不联网）。
    pub fn publish_moment(&mut self, now: f64) {
        let text = self.moment_draft.trim().to_owned();
        if text.is_empty() {
            self.set_notice("动态正文不能为空", now);
            return;
        }
        if text.chars().count() > MAX_MOMENT_TEXT_CHARS {
            self.set_notice(format!("正文最多 {MAX_MOMENT_TEXT_CHARS} 字"), now);
            return;
        }
        self.moment_client_seq += 1;
        let client_moment_id = format!("cm-{}-{}", wall_now_ms(), self.moment_client_seq);
        let command = UiCommand::CreateMoment {
            text,
            client_moment_id,
            at_ms: wall_now_ms(),
        };
        if self.enqueue(command) {
            self.moment_draft.clear();
        }
    }

    /// 进入编辑态（预填当前正文）。
    pub fn start_edit_moment(&mut self, moment_id: &str) {
        let Some(moment) = self.moments.iter().find(|moment| moment.id == moment_id) else {
            return;
        };
        self.moment_edit = Some(MomentEdit {
            moment_id: moment.id.clone(),
            text: moment.text.clone(),
        });
        self.moment_delete_pending = None;
    }

    /// 取消编辑（丢弃草稿）。
    pub fn cancel_edit_moment(&mut self) {
        self.moment_edit = None;
    }

    /// 保存编辑（局部更新正文；`id`/作者/创建时间不变）。
    pub fn save_moment_edit(&mut self, now: f64) {
        let Some(edit) = self.moment_edit.clone() else {
            return;
        };
        let text = edit.text.trim().to_owned();
        if text.is_empty() {
            self.set_notice("编辑后的正文不能为空", now);
            return;
        }
        if text.chars().count() > MAX_MOMENT_TEXT_CHARS {
            self.set_notice(format!("正文最多 {MAX_MOMENT_TEXT_CHARS} 字"), now);
            return;
        }
        let command = UiCommand::UpdateMoment {
            moment_id: edit.moment_id,
            text,
            at_ms: wall_now_ms(),
        };
        if self.enqueue(command) {
            self.moment_edit = None;
        }
    }

    /// 请求删除（进入二次确认态，不直接删除）。
    pub fn request_delete_moment(&mut self, moment_id: &str) {
        self.moment_delete_pending = Some(moment_id.to_owned());
        self.moment_edit = None;
    }

    /// 取消删除确认。
    pub fn cancel_delete_moment(&mut self) {
        self.moment_delete_pending = None;
    }

    /// 二次确认后软删本地动态（保留行用于未来同步/恢复）。
    pub fn confirm_delete_moment(&mut self, _now: f64) {
        let Some(moment_id) = self.moment_delete_pending.clone() else {
            return;
        };
        self.moment_delete_pending = None;
        let _ = self.enqueue(UiCommand::DeleteMoment {
            moment_id,
            at_ms: wall_now_ms(),
        });
    }

    /// 设置一次性提示（状态条）。
    pub fn set_notice(&mut self, text: impl Into<String>, now: f64) {
        self.notice = Some((text.into(), now + NOTICE_SECONDS));
    }

    /// 切一级导航（`desktop/01` §3.1：切一级导航 = 回该导航根页，浮层与路由栈清空）。
    pub fn set_nav(&mut self, section: NavSection) {
        // 资料页是设置/联系人入口的子页面：切一级导航（或再点当前导航）先回根页。
        if self.profile_page.is_some() {
            self.close_profile_page();
            if self.nav == section {
                return;
            }
        }
        if self.group_info_page.is_some() {
            self.close_group_info();
            if self.nav == section {
                return;
            }
        }
        if self.nav == section {
            // 再点一次「动态」= 手动刷新本地列表（首次启动后列表可能尚未拉取）。
            if section == NavSection::Moments {
                self.refresh_moments();
            }
            return;
        }
        self.nav = section;
        // 切换导航清空动态页临时态（编辑/删除确认属于页面局部状态）。
        self.moment_edit = None;
        self.moment_delete_pending = None;
        if section == NavSection::Moments {
            self.refresh_moments();
        }
    }

    // ==================================================================
    // 联系人页（R1：自有 agent 列表；`desktop/01` §3.2/§10.1）
    // ==================================================================

    /// 请求刷新自有 agent 列表（`GET /agents`；手动「刷新」按钮）。
    pub fn refresh_agents(&mut self, now: f64) {
        if self.demo_mode {
            let text = "演示模式没有真实 agent 列表（登录真实服务器后可查看）";
            self.set_notice(text, now);
            return;
        }
        if !self.authenticated() {
            let text = "未登录：登录后自动加载 agent 列表";
            self.set_notice(text, now);
            return;
        }
        if self.agents_loading {
            return;
        }
        if self.enqueue(UiCommand::RefreshAgents) {
            self.agents_loading = true;
            self.agents_error = None;
            self.agents_requested_at = now;
        }
    }

    /// 首次进联系人页/登录后自动拉一次（失败后 3s 内不重复请求，避免刷屏）。
    pub fn ensure_agents_loaded(&mut self, now: f64) {
        if self.demo_mode || !self.authenticated() || self.agents_loading {
            return;
        }
        if !self.agents.is_empty() {
            return;
        }
        if self.agents_requested_at > 0.0
            && now - self.agents_requested_at < AGENTS_AUTO_REFRESH_SECONDS
        {
            return;
        }
        self.refresh_agents(now);
    }

    /// 点击 agent：打开其 `dm_agent` 会话（不存在则由 worker 在服务端创建后打开）。
    pub fn open_agent_conversation(&mut self, agent_id: &str) {
        if self.demo_mode {
            let now = self.frame_time;
            self.set_notice("演示模式没有真实会话（登录真实服务器后可打开）", now);
            return;
        }
        let now = self.frame_time;
        if !self.authenticated() {
            self.set_notice("未登录：无法打开 agent 会话", now);
            return;
        }
        if let Some(conversation_id) = self
            .agents
            .iter()
            .find(|agent| agent.agent_id == agent_id)
            .and_then(|agent| agent.conversation_id.clone())
        {
            // 本地已知会话：直接按协议 id 选中（快照里应已有该项）。
            let view_id = view::view_id(&conversation_id);
            if self
                .conversations
                .iter()
                .any(|conversation| conversation.id == view_id)
            {
                self.nav = NavSection::Conversations;
                self.select_conversation(view_id);
                self.set_notice(format!("已打开会话（{conversation_id}）"), now);
                return;
            }
        }
        if self.enqueue(UiCommand::OpenAgentConversation {
            agent_id: agent_id.to_owned(),
        }) {
            self.set_notice("正在打开 agent 会话…", now);
        }
    }

    // ==================================================================
    // 统一按键动作层（1.1 第一批：事件 → KeyMap(context) → UiAction → 本处分发）
    // ==================================================================

    /// 输入动作层唯一分发入口（`task-96`）：所有键盘动作只在这里消费/应用，控件不再散判按键。
    ///
    /// 同一帧调用两次（[`input::DispatchPhase`]）：
    /// - **绘制前**（`BeforeUi`）：弹窗上下文优先（Esc 关闭图片查看器/新建·编辑 Agent 弹窗——
    ///   必须在 `egui::Modal` 与查看器各自的 Esc 处理之前消费，避免双关或行为分叉），
    ///   否则全局上下文（Alt+1..5 切一级导航，`desktop/01` §8；原 `handle_nav_shortcuts` 迁入）；
    /// - **绘制后**（`AfterUi`）：输入框上下文（Enter→[`input::UiAction::SendMessage`]）。
    ///   放在 `TextEdit` 之后，保证同帧输入的字符先进入草稿、Shift+Enter 已由 `return_key`
    ///   换行、IME 组合态已更新——发送行为与 1.0.0-rc3 完全一致。
    ///
    /// 动作应用（[`PodApp::exec_ui_action`]）只在分发点发生；`ime_composing` 时动作层不产生动作，
    /// 输入框失焦/非会话页/有弹窗遮挡时 Enter 不发送。
    pub(super) fn dispatch_input_actions(
        &mut self,
        ctx: &egui::Context,
        phase: input::DispatchPhase,
    ) {
        let dialog_open = self.dialog_open()
            || self.profile_page.is_some()
            || self.avatar_crop.is_some()
            || self.group_create.is_some()
            || self.group_dissolve_confirm.is_some()
            || self.group_remove_confirm.is_some()
            || self.group_info_page.is_some();
        let action = match phase {
            input::DispatchPhase::BeforeUi => {
                self.keymap.resolve_dialog_or_global(ctx, dialog_open)
            }
            input::DispatchPhase::AfterUi => {
                // 输入框只在「会话页 + 选中会话」时绘制；弹窗浮层打开时不把按键漏给被遮挡的输入框。
                if dialog_open
                    || self.screen != Screen::Shell
                    || self.nav != NavSection::Conversations
                    || self.selected.is_none()
                    || self.selected_is_pod_system()
                    || self.selected_is_read_only()
                {
                    None
                } else {
                    self.keymap.resolve_composer_entry(ctx)
                }
            }
        };
        if let Some(action) = action {
            self.exec_ui_action(ctx, action);
        }
    }

    /// 应用一个 [`input::UiAction`]（动作语义的唯一落地点；与控件/按键无关）。
    pub(super) fn exec_ui_action(&mut self, ctx: &egui::Context, action: input::UiAction) {
        match action {
            input::UiAction::SendMessage => {
                // 与 1.0.0-rc3 一致的发送前置条件（输入框焦点/IME 已由动作层上下文保证）；
                // 实际发送仍走 `send_draft`（trim/演示模式/鉴权等原有分支）。
                let gate = self.selected_attachment_gate(crate::app::wall_now_ms());
                if gate.can_send(&self.draft, self.send_in_flight) {
                    let now = self.frame_time;
                    self.send_draft(now);
                }
            }
            input::UiAction::CancelOrClose => self.cancel_or_close(),
            input::UiAction::FocusComposer => {
                ctx.memory_mut(|memory| memory.request_focus(input::composer_id()));
            }
            input::UiAction::Navigate(section) => self.set_nav(section),
            // 控件自处理占位（`TextEdit::return_key`）：动作层不会把它返回给分发。
            input::UiAction::InsertNewline => {}
        }
    }

    /// 当前选中的是否为本地合成「Pod系统」只读会话。
    #[must_use]
    pub fn selected_is_pod_system(&self) -> bool {
        self.selected == Some(pod_system::POD_SYSTEM_VIEW_ID)
    }

    /// 当前选中的是否为已删除联系人的只读会话（历史保留，输入受限）。
    #[must_use]
    pub fn selected_is_read_only(&self) -> bool {
        self.selected
            .is_some_and(|id| self.read_only_conversations.contains(&id))
    }

    /// D-02：开始一次新认证/主动登出前递增会话代次。worker 的事件带发出代次，`try_recv` 在 UI
    /// 边界丢弃旧代次的事件（含旧会话在途命令的 `State`/`Conversations`/`SendSettled` 等）。
    pub(super) fn bump_session_epoch(&mut self) {
        if let Some(worker) = &self.worker {
            let _ = worker.bump_session_epoch();
        }
    }

    /// 附件异步下载缓存代次 +1（与 `WorkerConfig.download_epoch` 共享；UI 侧负责在
    /// 清空缓存/登出/换服/清空本机数据/开始新认证时调用；worker 负责丢弃旧结果）。
    pub(super) fn bump_download_epoch(&mut self) {
        self.download_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // 旧下载立即中止（不只是丢弃结果）：登出/换服/清缓存/清空本机数据都要用。
        let _ = self.enqueue(UiCommand::CancelAllDownloads);
        attachments::clear_all_download_progress();
        self.reader = None;
    }

    /// 关闭文本附件阅读器；若仍在加载则取消预览下载（不落盘）。
    pub fn close_reader(&mut self) {
        if let Some(reader) = self.reader.take()
            && reader.is_loading()
        {
            let _ = self.enqueue(UiCommand::CancelAttachmentPreview {
                file_id: reader.file_id,
            });
        }
    }

    /// 打开文本附件预览：只接受 `.txt/.md/.markdown`（或 text/plain、text/markdown），
    /// 2 MiB 以内；未缓存由 worker 下载到缓存并在阅读器显示「正在加载预览…」。
    pub fn open_attachment_preview(
        &mut self,
        file_id: String,
        name: String,
        mime: String,
        size: i64,
    ) {
        if !attachments::is_previewable(&mime, &name) {
            let now = self.frame_time;
            self.set_notice("此类型暂不支持预览，请点击下载按钮", now);
            return;
        }
        if size > attachments::PREVIEW_MAX_BYTES as i64 {
            let now = self.frame_time;
            self.set_notice("文件过大，请下载后查看", now);
            return;
        }
        // 同一时间只开一个阅读器；切换时取消旧预览加载。
        self.close_reader();
        self.viewer = None;
        self.reader = Some(crate::ui::reader::ReaderState::loading(
            file_id.clone(),
            name.clone(),
        ));
        if !self.enqueue(UiCommand::LoadAttachmentPreview {
            file_id,
            name,
            mime,
            size,
        }) {
            self.reader = Some(crate::ui::reader::ReaderState {
                file_id: String::new(),
                name: String::new(),
                content: crate::ui::reader::ReaderContent::Failed(
                    "本地数据服务不可用：无法加载预览".to_owned(),
                ),
            });
        }
    }

    /// 当前选中的会话（列表/聊天页共用的只读视图）。
    pub fn selected_conversation(&self) -> Option<&Conversation> {
        let id = self.selected?;
        self.conversations.iter().find(|c| c.id == id)
    }

    /// 当前选中会话的协议 id（无选中/演示模式为 `None`）。
    #[must_use]
    pub fn selected_protocol_id(&self) -> Option<&str> {
        let id = self.selected?;
        self.core_meta
            .get(&id)
            .map(|meta| meta.protocol_id.as_str())
    }

    /// 默认模式下的周期兜底同步（SSE 在线时事件驱动，轮询只兜底）。
    pub(super) fn periodic_sync(&mut self, now: f64) {
        if self.demo_mode || !self.authenticated() || self.busy {
            return;
        }
        if now - self.last_sync_at < REFRESH_INTERVAL_SECONDS {
            return;
        }
        self.sync_from_server(now, false);
    }
}
