//! 认证与会话：注册 / 登录 / 找回 / 自动登录 / DPAPI 设备密钥持久化 / 登出 / SSE 启停。
//!
//! 只含 `impl Worker` 方法块；`Worker` 结构、公开命令/事件与共享状态仍在 `worker.rs`。

use super::*;

/// 认证入口的文案/模式（[`Worker::prepare_auth`] 共用，F02：登录/找回准备流程只此一份）。
pub(super) struct AuthFlow {
    /// 失败事件走手工还是自动登录文案。
    mode: LoginMode,
    /// 动作名（`"登录"` / `"找回"`；用于守卫/内核不可用文案）。
    action: &'static str,
    /// 登录中守卫提示前缀。
    busy: &'static str,
    /// 发起认证时（`LoginRequested`）的连接阶段文案。
    connecting: &'static str,
    /// `/info` 通过后（`CredentialsSent`）的认证阶段文案。
    credentials: &'static str,
    /// 前置守卫失败时是否按「登录失败收尾」复位（找回原实现如此；登录保留原 precondition 语义）。
    reset_guard: bool,
}

impl AuthFlow {
    pub(super) fn login(mode: LoginMode) -> Self {
        Self {
            mode,
            action: "登录",
            busy: "登录进行中",
            connecting: match mode {
                LoginMode::Manual => "连接服务器中…",
                LoginMode::Auto => "正在自动登录…",
            },
            credentials: "认证中…",
            reset_guard: false,
        }
    }

    pub(super) fn recover() -> Self {
        Self {
            mode: LoginMode::Manual,
            action: "找回",
            busy: "正在登录/找回中",
            connecting: "正在找回账号…",
            credentials: "找回中…",
            reset_guard: true,
        }
    }
}

impl Worker {
    // ------------------------------------------------------------------
    // 登录 / 登出
    // ------------------------------------------------------------------

    /// 认证公共准备（登录/注册/找回共用；F02）：入网/登录中/内核守卫 → `LoginRequested`
    /// → `/info` 协议闸门（推 [`WorkerEvent::ServerInfo`]）→ `configure_server`（测试传输回装）。
    ///
    /// 失败时已发对应失败事件并复位状态，返回 `false`（调用方直接 return）。
    /// 设备名不在认证流程中上送/校验：服务端按 `device_platform` 分配默认名。
    pub(super) fn prepare_auth(&mut self, server: &str, flow: &AuthFlow) -> bool {
        if self.enrollment.is_some() {
            crate::warn!(
                "worker",
                "新设备入网等待老设备批准：忽略并发的{}请求",
                flow.action
            );
            return false;
        }
        if self.state.is_login_busy() {
            self.finish_guard_failure(flow, format!("{}，请稍候", flow.busy));
            return false;
        }
        if self.core.is_none() {
            self.finish_guard_failure(
                flow,
                format!(
                    "本地内核不可用：无法{}（见动态页错误，可重试打开）",
                    flow.action
                ),
            );
            self.state_signal(StateSignal::Fatal, Some("本地内核不可用".to_owned()));
            return false;
        }
        self.session_state = None;
        self.state_signal(
            StateSignal::LoginRequested,
            Some(flow.connecting.to_owned()),
        );

        // 1) `/info` 协议闸门。
        let probe = match probe_server(&self.net, &self.signal, &self.config, server) {
            Ok(info) => info,
            Err(error) => {
                self.finish_login_failure(flow.mode, error);
                return false;
            }
        };
        self.emit(WorkerEvent::ServerInfo(ServerInfo {
            protocol: probe.protocol,
            name: probe.name.clone(),
            version: probe.version.clone(),
            registration_mode: probe.registration_mode.clone(),
        }));

        // 2) 配置服务器（失败即终止，属本地参数错误）；测试/离线注入的传输在 configure 后回装。
        self.state_signal(
            StateSignal::CredentialsSent,
            Some(flow.credentials.to_owned()),
        );
        let prepared = {
            let Some(core) = self.core.as_mut() else {
                self.finish_login_failure(flow.mode, "本地内核不可用".to_owned());
                return false;
            };
            match core.configure_server(server) {
                Ok(()) => {
                    if let Some(transport) = &self.config.transport {
                        let _ = core.install_transport(Arc::clone(transport));
                    }
                    Ok(())
                }
                Err(error) => Err(format!("配置服务器失败：{error}")),
            }
        };
        if let Err(error) = prepared {
            self.finish_login_failure(flow.mode, error);
            return false;
        }
        true
    }

    /// 认证前置守卫失败收尾：找回沿用「登录失败收尾」（复位状态机 + 清 `logged_in`），
    /// 登录/自动登录沿用「前置条件失败」（自动登录走 `AutoLoginSkipped`）。
    fn finish_guard_failure(&mut self, flow: &AuthFlow, message: String) {
        if flow.reset_guard {
            self.finish_login_failure(flow.mode, message);
        } else {
            self.finish_login_precondition(flow.mode, message);
        }
    }

    /// 登录/注册全流程（`/info` → 配置服务器 → register/login → SSE → 首次同步）。
    ///
    /// `mode` 只影响状态/失败文案（自动登录与手工登录共用同一条网络链路，自动登录**无密码**）；
    /// 成功后由 [`Self::after_authenticated`] 把设备密钥持久化并推送持久化状态。
    pub(super) fn handle_login(&mut self, request: LoginRequest, mode: LoginMode) {
        let flow = AuthFlow::login(mode);
        if !self.prepare_auth(&request.server, &flow) {
            return;
        }

        // 3) 注册 / 挑战登录（可取消；10s 总时限）。
        // 新设备入网只在「手工登录 + 密码非空 + core 说本机无可用设备密钥」时触发；
        // 自动登录（无密码）与密码为空的手工登录保持原跳过/失败语义。
        let can_enroll = mode == LoginMode::Manual && !request.password.is_empty();
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                self.finish_login_failure(mode, "本地内核不可用".to_owned());
                return;
            };
            let timeout = self.config.command_timeout;
            let poll = self.config.cancel_poll;
            if request.register {
                let nickname = Some(request.nickname.as_str()).filter(|value| !value.is_empty());
                let invite_code =
                    Some(request.invite_code.trim()).filter(|value| !value.is_empty());
                run_op(
                    &self.net,
                    &self.signal,
                    timeout,
                    poll,
                    true,
                    core.register(&request.password, nickname, invite_code),
                )
                .map_err(|interrupt| AuthFailure::Failed(interrupt_text(interrupt, "注册")))
                .and_then(|result| result.map(auth_info).map_err(classify_register_failure))
            } else {
                let password = request.password.clone();
                let account_id = request.account_id.clone();
                run_op(
                    &self.net,
                    &self.signal,
                    timeout,
                    poll,
                    true,
                    async move {
                        if password.is_empty() {
                            core.login().await
                        } else {
                            core.login_password(&account_id, &password).await
                        }
                    },
                )
                .map_err(|interrupt| AuthFailure::Failed(interrupt_text(interrupt, "登录")))
                .and_then(|result| match result {
                    Ok(LoginOutcome::Authenticated(session)) => {
                        Ok(auth_info_from_session(session))
                    }
                    // 手工登录 + 密码非空：本机没有可用设备密钥 → 自动发起新设备入网
                    // （老设备批准后本机成为正式设备；不要求另注册账号）。
                    Ok(LoginOutcome::DeviceNotRegistered) if can_enroll => {
                        Err(AuthFailure::NeedsEnrollment)
                    }
                    Ok(LoginOutcome::DeviceNotRegistered) => Err(AuthFailure::Failed(
                        "本机没有可用的设备密钥（可能已被清除、损坏或换了 Windows 用户）：请重新注册设备"
                            .to_owned(),
                    )),
                    Err(error) => Err(AuthFailure::Failed(format!("登录失败：{error}"))),
                })
            }
        };
        self.signal.clear_cancel();

        let auth = match outcome {
            Ok(auth) => auth,
            Err(AuthFailure::Failed(error)) => {
                self.finish_login_failure(mode, error);
                return;
            }
            Err(AuthFailure::RegisterBlocked(reason)) => {
                self.finish_register_blocked(reason);
                return;
            }
            Err(AuthFailure::NeedsEnrollment) => {
                // 手工登录 → DeviceNotRegistered → begin_device_enrollment → 等待老设备批准。
                // 之后由主循环 `tick_enrollment` 轮询；成功时走 `complete_authentication` 进入主界面。
                self.handle_new_device_enrollment(&request.account_id, &request.password);
                return;
            }
        };
        self.complete_authentication(auth, mode);
    }

    /// 找回账号（S4 §3.3）：`/info` 闸门 → 配置服务器 → `Core::recover` → 提交新身份。
    ///
    /// - 旧 session/token/设备密钥的吊销/替换由 core 在单事务提交里完成（失败时本地不变）；
    /// - 成功后走与注册相同的收尾（[`Self::complete_authentication`]）：新设备密钥落盘、
    ///   推 `Authenticated`（带**新**一次性找回码）→ SSE → 首次同步。
    pub(super) fn handle_recover(&mut self, request: RecoverRequest) {
        let flow = AuthFlow::recover();
        if !self.prepare_auth(&request.server, &flow) {
            return;
        }

        // 3) `Core::recover`（归一化/本地快速失败/跨账号守卫/服务端错误映射全在 core）。
        let outcome = {
            let Some(core) = self.core.as_mut() else {
                self.finish_login_failure(LoginMode::Manual, "本地内核不可用".to_owned());
                return;
            };
            run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                true,
                core.recover(&request.recovery_seed, &request.new_password),
            )
            .map_err(|interrupt| interrupt_text(interrupt, "找回"))
            .and_then(|result| {
                result
                    .map(auth_info)
                    .map_err(|error| recover_failure_text(&error))
            })
        };
        self.signal.clear_cancel();

        let auth = match outcome {
            Ok(auth) => auth,
            Err(error) => {
                self.finish_login_failure(LoginMode::Manual, error);
                return;
            }
        };
        crate::info!(
            "worker",
            "找回成功（account={}，旧设备/token 已由服务端吊销，新设备已创建）",
            mask_account_id(&auth.account_id)
        );
        self.complete_authentication(auth, LoginMode::Manual);
    }

    /// 认证成功统一收尾（注册/登录/找回共用）：设备密钥落盘 → `Authenticated` → 状态 → SSE →
    /// 首次结构同步。`AuthOutcome.recovery_code` 只经 `Authenticated` 事件交给 UI 一次性模态。
    pub(super) fn complete_authentication(&mut self, auth: AuthInfo, mode: LoginMode) {
        // 新认证代次：旧账号的上传项/下载调度/状态全部丢弃（epoch 递增，旧结果不会污染新会话）。
        self.uploads.dispose();
        self.downloads.dispose();
        self.logged_in = true;
        self.reset_warm_start_state();
        // H1 R6：登录成功只在这里 reset 一次，随后刷新 candidates → AuthSucceeded →（若在线）Online。
        self.sync_auth_succeeded();
        // 设备密钥收尾（换账号删旧密钥 + 落盘 + 持久化状态）必须在 Authenticated 之前完成，
        // 保证 UI 进入主界面后读到的 `KeyStorage` 是本次登录的最终结果。
        self.after_authenticated(&auth, mode);
        // `session_state` 只由事件驱动、不手工置 `Authenticated`：登录期间 `configure_server`
        // 会先投递一条 `LoggedOut`，手工预置会把这条旧事件误判成「已认证 → 失效」。
        self.emit(WorkerEvent::Authenticated(auth));
        self.state_signal(StateSignal::AuthAccepted, Some("同步中…".to_owned()));
        self.start_sse();
        // 首次结构同步（失败也进入主界面，状态条显示 Error 可重试）。
        self.run_sync(true);
    }

    /// 注册被本地绑定守卫拒绝：`RegisterBlocked`（UI 引导清空本机数据）+ 状态回 Idle。
    pub(super) fn finish_register_blocked(&mut self, reason: String) {
        self.logged_in = false;
        self.signal.clear_cancel();
        self.emit(WorkerEvent::RegisterBlocked { reason });
        self.state_signal(StateSignal::Reset, Some(ConnState::Idle.label().to_owned()));
    }

    /// 登录前置条件失败（未进入网络阶段）：自动登录 → `AutoLoginSkipped`，手工 → `AuthFailed`。
    pub(super) fn finish_login_precondition(&mut self, mode: LoginMode, error: String) {
        self.signal.clear_cancel();
        match mode {
            LoginMode::Manual => self.emit(WorkerEvent::AuthFailed(error)),
            LoginMode::Auto => self.emit(WorkerEvent::AutoLoginSkipped {
                reason: error,
                clear_session: false,
            }),
        }
    }

    /// 登录失败收尾（状态回 Idle；失败文案给登录页错误条；自动登录带前缀便于区分）。
    pub(super) fn finish_login_failure(&mut self, mode: LoginMode, error: String) {
        self.logged_in = false;
        self.signal.clear_cancel();
        let text = match mode {
            LoginMode::Manual => error,
            LoginMode::Auto => format!("自动登录失败：{error}（请在下方手动登录）"),
        };
        self.emit(WorkerEvent::AuthFailed(text));
        self.state_signal(StateSignal::Reset, Some(ConnState::Idle.label().to_owned()));
    }

    /// 认证成功后的设备密钥收尾：换账号删旧密钥 → 绑定新账号 → 落盘 → 推送持久化状态。
    pub(super) fn after_authenticated(&mut self, auth: &AuthInfo, mode: LoginMode) {
        if let Some(previous) = self.key_store.switch_account(&auth.account_id) {
            crate::info!(
                "worker",
                "换账号：已删除旧账号 {} 的设备密钥文件",
                mask_account_id(&previous)
            );
        }
        match self.key_store.persist_unsaved() {
            Ok(saved) if saved > 0 => crate::info!(
                "worker",
                "设备密钥已加密落盘（account={}，条数 {saved}，端口 {}）",
                mask_account_id(&auth.account_id),
                self.key_store.vault_name()
            ),
            Ok(_) => {}
            Err(error) => crate::warn!(
                "worker",
                "设备密钥持久化失败（account={}）：{error}（本次登录不会持久化）",
                mask_account_id(&auth.account_id)
            ),
        }
        if mode == LoginMode::Auto {
            crate::info!(
                "worker",
                "自动登录成功（account={}，设备密钥挑战签名，无密码）",
                mask_account_id(&auth.account_id)
            );
        }
        self.emit_key_storage();
    }

    /// 推送设备密钥持久化状态（首次「仅内存」时附一次性状态条提示，不含密钥内容）。
    pub(super) fn emit_key_storage(&mut self) {
        let availability = self.key_store.availability();
        let persistent = availability.is_persistent();
        let detail = availability.detail().to_owned();
        if matches!(availability, KeyAvailability::MemoryOnly(_)) && !self.key_notice_sent {
            self.key_notice_sent = true;
            self.emit(WorkerEvent::Notice(
                "DPAPI 不可用：本次登录不会持久化（重启需重新注册/登录）".to_owned(),
            ));
        }
        self.emit(WorkerEvent::KeyStorage { persistent, detail });
    }

    /// 启动自动登录：会话记录 + DPAPI 设备密钥探测 → 决策 → 挑战签名登录或回登录页。
    ///
    /// 决策是纯函数 [`plan_auto_login`]（有密钥/无密钥/DPAPI 失败/损坏/登出后单测覆盖），
    /// worker 只负责探测与执行；全程在 worker 线程，UI 线程零阻塞（可取消/超时同手工登录）。
    pub(super) fn handle_auto_login(&mut self, request: AutoLoginRequest) {
        if self.state.is_login_busy() {
            self.emit(WorkerEvent::AutoLoginSkipped {
                reason: "登录进行中：已跳过自动登录".to_owned(),
                clear_session: false,
            });
            return;
        }
        if self.core.is_none() {
            self.emit(WorkerEvent::AutoLoginSkipped {
                reason: "本地内核不可用：无法自动登录（见动态页错误，可重试打开）".to_owned(),
                clear_session: false,
            });
            return;
        }
        let session = request.session();
        // 只读探测 DPAPI（不创建文件）；先绑定账号，使后续挑战登录能从该账号文件取密钥。
        self.key_store.bind_account(&request.account_id);
        let probe = self.key_store.probe(&request.account_id);
        if matches!(probe, KeyProbe::Unavailable) {
            // DPAPI 不可用：仍回登录页（本次手动登录走内存、不会持久化），并推送提示状态。
            self.emit_key_storage();
        }
        match plan_auto_login(Some(&session), probe) {
            AutoLoginPlan::Auto => {
                crate::info!(
                    "worker",
                    "自动登录：账号 {} 的设备密钥可用，开始挑战签名登录（无密码）",
                    mask_account_id(&request.account_id)
                );
                self.handle_login(
                    LoginRequest {
                        server: request.server_url,
                        account_id: request.account_id,
                        password: String::new(),
                        nickname: String::new(),
                        invite_code: String::new(),
                        register: false,
                    },
                    LoginMode::Auto,
                );
            }
            AutoLoginPlan::Skip {
                reason,
                clear_session,
            } => {
                crate::info!("worker", "自动登录跳过：{reason}");
                self.emit(WorkerEvent::AutoLoginSkipped {
                    reason,
                    clear_session,
                });
                self.state_signal(StateSignal::Reset, Some(ConnState::Idle.label().to_owned()));
            }
        }
    }

    /// 忘记本机设备密钥：删除 DPAPI 文件 + 解绑（二次确认在 UI；不删服务端账号）。
    pub(super) fn handle_forget_device_key(&mut self) {
        let Some(account) = self.key_store.bound_account() else {
            self.emit(WorkerEvent::DeviceKeyForgotten {
                deleted: false,
                error: Some("没有已绑定的账号（未登录/未注册）".to_owned()),
            });
            return;
        };
        match self.key_store.forget(&account) {
            Ok(deleted) => {
                crate::info!(
                    "worker",
                    "已忘记本机密钥（account={}，deleted={deleted}；下次登录需重新注册设备）",
                    mask_account_id(&account)
                );
                self.emit(WorkerEvent::DeviceKeyForgotten {
                    deleted,
                    error: None,
                });
                self.emit_key_storage();
            }
            Err(error) => {
                crate::warn!(
                    "worker",
                    "忘记本机密钥失败（account={}）：{error}",
                    mask_account_id(&account)
                );
                self.emit(WorkerEvent::DeviceKeyForgotten {
                    deleted: false,
                    error: Some(error.to_string()),
                });
            }
        }
    }

    /// 启动 SSE 常驻 runtime 并挂载同步监督器（幂等；测试/离线可关闭）。
    pub(super) fn start_sse(&mut self) {
        if !self.config.start_sse || self.sse.is_some() {
            return;
        }
        match SseRuntime::start() {
            Ok(runtime) => {
                let handle = runtime.handle();
                if let Some(core) = self.core.as_mut()
                    && let Err(error) = core.start_sync_authenticated(&handle)
                {
                    self.emit(WorkerEvent::Notice(format!("同步监督器启动失败：{error}")));
                }
                self.sse = Some(runtime);
            }
            Err(error) => self.emit(WorkerEvent::Notice(format!(
                "同步 runtime 启动失败：{error}"
            ))),
        }
    }

    /// 停止 SSE 常驻 runtime（登出/失效/退出）。
    pub(super) fn stop_sse(&mut self) {
        self.sse = None;
    }

    /// 登出：停同步 → 尽力 `POST /auth/logout` → 清 token（设备密钥保留）。
    pub(super) fn handle_logout(&mut self) {
        // 登出：立即清空全部会话待发项/下载订阅，取消 queued/uploading/in-flight（旧 epoch 晚到结果丢弃）。
        self.uploads.dispose();
        self.downloads.dispose();
        // 本次 `LoggedOut` 由主动登出触发，不按「登录失效」处理。
        self.session_state = None;
        self.logged_in = false;
        self.reset_warm_start_state();
        self.pending_refresh = false;
        self.stop_sse();
        {
            let Some(core) = self.core.as_mut() else {
                self.emit(WorkerEvent::LoggedOut { reason: None });
                self.state_signal(
                    StateSignal::LoggedOut,
                    Some(ConnState::Idle.label().to_owned()),
                );
                return;
            };
            core.stop_sync();
            let _ = run_op(
                &self.net,
                &self.signal,
                self.config.command_timeout,
                self.config.cancel_poll,
                false,
                core.logout(),
            );
        }
        self.emit(WorkerEvent::LoggedOut { reason: None });
        self.state_signal(
            StateSignal::LoggedOut,
            Some(ConnState::Idle.label().to_owned()),
        );
        self.emit(WorkerEvent::Conversations(Vec::new()));
    }
}
