//! SSE 客户端与监督任务（core/02 §6.1–§6.5）。
//!
//! # 生命周期
//!
//! 宿主在自己的 `tokio` 句柄上调用 [`spawn_supervisor`]，得到 [`SyncHandle`]：
//! 监督任务循环 `Connecting → Handshaking →(hello)→ CatchingUp →(replay_complete)→ Online`；
//! 失败按 [`BackoffPolicy`] 退避重连，`hello` 成功归零；致命 `closed`/401（或 3 次无 hello
//! 之外的不可重试错误）→ `Terminal` 并发 [`SyncEvent::AuthRequired`]。
//! 宿主用 [`SyncHandle::cancel`] + `tokio::time::timeout` 取消（`closed` 帧同样终止流读取）。
//!
//! # HTTP 细节（core/02 §6.1）
//!
//! `GET {base}/stream`，`Authorization: Bearer`、`Accept: text/event-stream`、
//! `Cache-Control: no-cache`；**不发** `Last-Event-ID`；连接超时 10s（来自 [`HttpSettings`]），
//! **无总超时**（流式读取，靠 45s 看门狗判半开）。
//!
//! # 补拉（core/02 §6.5 / 草案 §5.6）
//!
//! 重连带 `since=<syncedSeq 列表>`（≤100 项），顺序 `hello → 补发 message* →
//! state{replay_complete} → 实时`；补发截断的缺口由 [`FrameDispatcher`] 产
//! [`SyncEvent::BackfillNeeded`]，宿主用 `afterSeq` 续补（本模块不发 REST 请求）。
//!
//! # 可测试性
//!
//! HTTP 之外的整条链路（解帧 → 会话状态机 → 事件）由 [`drive_stream`] 以任意
//! `Stream<Item = Result<Bytes, E>>` 驱动，测试用 fixtures `sse/01`、`sse/02` 构造字节流，
//! **不联网**。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use reqwest::header::{ACCEPT, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode, Url};
use tokio::runtime::Handle;
use tracing::{debug, info, warn};

use crate::config::{CoreConfig, HttpSettings};
use crate::error::{AuthRequiredReason, CoreError, TransportKind};
use crate::protocol::frames::{ClosedReason, Frame, StateReason};
use crate::protocol::types::Role;
use crate::protocol::{MAX_SSE_FRAME_BYTES, MAX_SSE_LINE_BYTES};

use super::backoff::{BackoffPolicy, FailureAction, FailureKind};
use super::cursor::Cursors;
use super::dispatch::{DeliveryPhase, FrameDispatcher, MessageClassifier};
use super::sse::{SseDecoder, SseError};
use super::state::{
    HelloError, HelloExpectation, SyncMachine, SyncPhase, auth_required_for_closed, validate_hello,
};
use super::{
    CancelToken, HELLO_TIMEOUT, MAX_HONORED_RETRY_AFTER, SSE_WATCHDOG, STABLE_ONLINE_RESET,
    SyncEvent, SyncEventSink, SyncStatus, TokenProvider, USER_AGENT, lock,
};

/// SSE 客户端配置（在 [`CoreConfig`](crate::config::CoreConfig) 基础上补充连接维度）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseClientConfig {
    /// 服务端 base URL（`http(s)://host[:port][/prefix]`，末尾 `/` 可省略）。
    pub base_url: String,
    /// 连接角色（app / harness）。
    pub role: Role,
    /// 账号 id（`hello` 校验与事件上下文）。
    pub account_id: String,
    /// 设备 id（`hello` 校验与 `read` 帧归属）。
    pub device_id: String,
    /// HTTP 设置（连接超时/退避基准；SSE 不使用总超时）。
    pub http: HttpSettings,
    /// 45s 看门狗（无任何字节判半开）。
    pub watchdog: Duration,
    /// 首帧 `hello` 等待上限。
    pub hello_timeout: Duration,
    /// 单帧上限（默认 [`MAX_SSE_FRAME_BYTES`]）。
    pub max_frame_bytes: usize,
    /// 单行上限（默认 [`MAX_SSE_LINE_BYTES`]）。
    pub max_line_bytes: usize,
}

impl SseClientConfig {
    /// 以 base URL / 角色 / 账号 / 设备构造（其余取默认值）。
    #[must_use]
    pub fn new(
        base_url: impl Into<String>,
        role: Role,
        account_id: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            role,
            account_id: account_id.into(),
            device_id: device_id.into(),
            http: HttpSettings::default(),
            watchdog: SSE_WATCHDOG,
            hello_timeout: HELLO_TIMEOUT,
            max_frame_bytes: MAX_SSE_FRAME_BYTES,
            max_line_bytes: MAX_SSE_LINE_BYTES,
        }
    }

    /// 由内核启动配置派生连接配置：`server.base_url` 与 `http`（连接超时/退避基准）
    /// 直接取 [`CoreConfig`]，角色/账号/设备由宿主注入（core/01 §10：内核不猜平台值）。
    ///
    /// SSE **不使用** `http.request_timeout`（流式读取无总超时，靠 45s 看门狗判半开）；
    /// 普通 REST 请求才用该值与 `max_retries`。
    #[must_use]
    pub fn from_core_config(
        config: &CoreConfig,
        role: Role,
        account_id: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Self {
        let mut value = Self::new(config.server.base_url.clone(), role, account_id, device_id);
        value.http = config.http;
        value
    }

    /// SSE 端点 URL（`{base}/stream`，草案 §5.1 定稿路径）。
    pub fn stream_url(&self) -> Result<Url, CoreError> {
        let base = self.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(CoreError::Config("SSE base_url 为空".to_owned()));
        }
        let raw = format!("{base}/stream");
        let url = Url::parse(&raw)
            .map_err(|error| CoreError::Config(format!("SSE 端点 URL 非法：{error}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(CoreError::Config(format!(
                "SSE 端点只支持 http/https：{}",
                url.scheme()
            )));
        }
        Ok(url)
    }

    /// 启动前校验（不联网）。
    pub fn validate(&self) -> Result<(), CoreError> {
        self.stream_url()?;
        if self.account_id.trim().is_empty() {
            return Err(CoreError::Config("SSE account_id 为空".to_owned()));
        }
        if self.device_id.trim().is_empty() {
            return Err(CoreError::Config("SSE device_id 为空".to_owned()));
        }
        if self.watchdog.is_zero() {
            return Err(CoreError::Config("SSE watchdog 不能为 0".to_owned()));
        }
        if self.hello_timeout.is_zero() {
            return Err(CoreError::Config("SSE hello_timeout 不能为 0".to_owned()));
        }
        if self.max_frame_bytes == 0 || self.max_line_bytes == 0 {
            return Err(CoreError::Config("SSE 帧/行上限不能为 0".to_owned()));
        }
        if self.http.connect_timeout.is_zero() {
            return Err(CoreError::Config("SSE connect_timeout 不能为 0".to_owned()));
        }
        Ok(())
    }

    /// `hello` 校验期望值。
    #[must_use]
    pub fn hello_expectation(&self) -> HelloExpectation {
        HelloExpectation::new(
            self.role.clone(),
            self.account_id.clone(),
            self.device_id.clone(),
        )
    }
}

/// 监督器依赖（事件出口、消息分类、token、游标）。
pub struct SyncDeps {
    /// 连接配置。
    pub config: SseClientConfig,
    /// 事件出口（宿主 `runtime` 实现）。
    pub sink: Arc<dyn SyncEventSink>,
    /// 消息处置判定（`db`/`messages` 实现；未接库时可用 [`super::AppendAll`]）。
    pub classifier: Arc<dyn MessageClassifier>,
    /// token 提供者（登录/轮换后更新）。
    pub token: Arc<dyn TokenProvider>,
    /// 每设备游标（宿主可共享读取/落库）。
    pub cursors: Arc<Mutex<Cursors>>,
}

impl SyncDeps {
    /// 构造依赖（游标初始为空）。
    #[must_use]
    pub fn new(
        config: SseClientConfig,
        sink: Arc<dyn SyncEventSink>,
        classifier: Arc<dyn MessageClassifier>,
        token: Arc<dyn TokenProvider>,
    ) -> Self {
        Self {
            config,
            sink,
            classifier,
            token,
            cursors: Arc::new(Mutex::new(Cursors::new())),
        }
    }

    /// 注入已有游标（启动时从本地库恢复后传入）。
    #[must_use]
    pub fn with_cursors(mut self, cursors: Arc<Mutex<Cursors>>) -> Self {
        self.cursors = cursors;
        self
    }
}

impl std::fmt::Debug for SyncDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncDeps")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// 监督任务句柄（`Clone` 不需要；宿主持有一个）。
pub struct SyncHandle {
    cancel: CancelToken,
    status: Arc<Mutex<SyncStatus>>,
    cursors: Arc<Mutex<Cursors>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl SyncHandle {
    /// 请求取消并关闭 SSE（幂等；宿主登出/切账号必须调用）。
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// 是否已请求取消。
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// 当前连接状态快照。
    #[must_use]
    pub fn status(&self) -> SyncStatus {
        lock(&self.status).clone()
    }

    /// 共享游标（宿主读取 `since`/落库用；写回由监督任务负责）。
    #[must_use]
    pub fn cursors(&self) -> Arc<Mutex<Cursors>> {
        Arc::clone(&self.cursors)
    }

    /// 等待监督任务退出（宿主 `shutdown` 时在超时内调用）。
    pub async fn wait(mut self) -> Result<(), CoreError> {
        let Some(task) = self.task.take() else {
            return Ok(());
        };
        task.await.map_err(|error| CoreError::Internal {
            incident_id: format!("sync-supervisor:{error}"),
        })
    }
}

impl Drop for SyncHandle {
    fn drop(&mut self) {
        // 只发取消信号，不阻塞析构（core/01 §5 关闭顺序由宿主 `shutdown` 负责）。
        self.cancel.cancel();
    }
}

/// 在宿主提供的 `tokio` 句柄上启动同步监督任务（**不创建全局 runtime**）。
///
/// 返回的 [`SyncHandle`] 在被丢弃时会自动请求取消；宿主仍应在 `shutdown` 中
/// 显式 `cancel()` 并 `wait().await`（可在超时内）。
pub fn spawn_supervisor(handle: &Handle, deps: SyncDeps) -> Result<SyncHandle, CoreError> {
    let client = SseClient::new(deps)?;
    let cancel = CancelToken::new();
    let status = Arc::new(Mutex::new(SyncStatus::offline()));
    let cursors = Arc::clone(&client.cursors);
    let task = handle.spawn(client.run(cancel.clone(), Arc::clone(&status)));
    info!("同步监督任务已启动（SSE /stream）");
    Ok(SyncHandle {
        cancel,
        status,
        cursors,
        task: Some(task),
    })
}

/// SSE 客户端 + 监督循环实现。
pub struct SseClient {
    config: SseClientConfig,
    http: Client,
    expect: HelloExpectation,
    sink: Arc<dyn SyncEventSink>,
    classifier: Arc<dyn MessageClassifier>,
    token: Arc<dyn TokenProvider>,
    cursors: Arc<Mutex<Cursors>>,
    backoff: BackoffPolicy,
    /// 服务端拒绝过 `since`（400 `invalid_since`）后降级为不带 `since` 重连。
    since_disabled: bool,
}

impl SseClient {
    /// 构造客户端（校验配置、构建 reqwest 连接池；不联网）。
    pub fn new(deps: SyncDeps) -> Result<Self, CoreError> {
        deps.config.validate()?;
        let http = Client::builder()
            .connect_timeout(deps.config.http.connect_timeout)
            .user_agent(USER_AGENT)
            .tcp_nodelay(true)
            .build()
            .map_err(|error| CoreError::Transport {
                kind: TransportKind::Connect,
                message: sanitize_reqwest(error),
                retryable: true,
            })?;
        let expect = deps.config.hello_expectation();
        Ok(Self {
            config: deps.config,
            http,
            expect,
            sink: deps.sink,
            classifier: deps.classifier,
            token: deps.token,
            cursors: deps.cursors,
            backoff: BackoffPolicy::with_system_jitter(),
            since_disabled: false,
        })
    }

    /// 监督主循环（由 [`spawn_supervisor`] 在宿主 runtime 上 spawn）。
    pub async fn run(mut self, cancel: CancelToken, status: Arc<Mutex<SyncStatus>>) {
        let mut machine = SyncMachine::new();
        self.publish(&status, &machine, None);
        loop {
            if cancel.is_cancelled() {
                machine.stop();
                self.publish(&status, &machine, None);
                return;
            }
            machine.start(Instant::now());
            self.publish(&status, &machine, None);

            let attempt_started = Instant::now();
            let outcome = self.connect_once(&cancel, &mut machine, &status).await;
            let attempt_lasted = attempt_started.elapsed();
            match outcome {
                AttemptEnd::Cancelled => {
                    machine.stop();
                    self.publish(&status, &machine, None);
                    return;
                }
                AttemptEnd::Terminal { note } => {
                    machine.terminate();
                    self.publish(&status, &machine, Some(note));
                    return;
                }
                AttemptEnd::Disconnected {
                    failure,
                    retry_after,
                    note,
                } => {
                    // 稳定在线 ≥ STABLE_ONLINE_RESET 才把失败 streak 归零（core/02 §6.4）。
                    if attempt_lasted >= STABLE_ONLINE_RESET {
                        machine.mark_stable();
                    }
                    let attempt = machine.reconnect_attempt();
                    let phase = machine.on_failure(Instant::now(), failure);
                    let action = self.backoff.decide(failure, attempt, retry_after, phase);
                    let delay = match action {
                        FailureAction::Retry { delay } | FailureAction::Degraded { delay } => delay,
                        FailureAction::Terminal => {
                            self.publish(&status, &machine, Some(note));
                            return;
                        }
                    };
                    self.publish(&status, &machine, Some(note));
                    let cancelled = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => true,
                        _ = tokio::time::sleep(delay) => false,
                    };
                    if cancelled {
                        machine.stop();
                        self.publish(&status, &machine, None);
                        return;
                    }
                }
            }
        }
    }

    /// 一次建连尝试：请求 `/stream` → 校验响应 → 驱动整条流，直到流结束/断连/终止。
    async fn connect_once(
        &mut self,
        cancel: &CancelToken,
        machine: &mut SyncMachine,
        status: &Arc<Mutex<SyncStatus>>,
    ) -> AttemptEnd {
        let Some(token) = self.token.current_token() else {
            self.emit(SyncEvent::AuthRequired {
                reason: AuthRequiredReason::LoginRequired,
            });
            return AttemptEnd::Terminal {
                note: "缺少 token（需登录）".to_owned(),
            };
        };

        let since = if self.since_disabled {
            None
        } else {
            let list = lock(&self.cursors).since();
            if list.is_empty() {
                None
            } else {
                Some(list.encode())
            }
        };

        let request = match self.build_request(&token, since.as_deref()) {
            Ok(request) => request,
            Err(error) => {
                return AttemptEnd::Disconnected {
                    failure: FailureKind::Config,
                    retry_after: None,
                    note: error.to_string(),
                };
            }
        };
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                return AttemptEnd::Disconnected {
                    failure: classify_reqwest_error(&error),
                    retry_after: None,
                    note: sanitize_reqwest(error),
                };
            }
        };

        let status_code = response.status();
        if status_code == StatusCode::UNAUTHORIZED {
            let (code, message) = read_error_envelope(response).await;
            let reason = auth_reason_from_http_error(code.as_deref());
            self.emit(SyncEvent::AuthRequired { reason });
            return AttemptEnd::Terminal {
                note: format!("HTTP 401：{message}"),
            };
        }
        if status_code == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = parse_retry_after(response.headers());
            let (_, message) = read_error_envelope(response).await;
            return AttemptEnd::Disconnected {
                failure: FailureKind::RateLimited,
                retry_after,
                note: format!("HTTP 429：{message}"),
            };
        }
        if !status_code.is_success() {
            let retry_after = parse_retry_after(response.headers());
            let (code, message) = read_error_envelope(response).await;
            if code.as_deref() == Some("invalid_since") {
                warn!("服务端拒绝 since（invalid_since），降级为不带 since 重连");
                self.since_disabled = true;
                return AttemptEnd::Disconnected {
                    failure: FailureKind::Protocol,
                    retry_after: Some(Duration::ZERO),
                    note: format!("HTTP {}：{message}", status_code.as_u16()),
                };
            }
            let failure = if status_code.is_server_error() {
                FailureKind::HttpServer
            } else {
                FailureKind::HttpClient
            };
            return AttemptEnd::Disconnected {
                failure,
                retry_after,
                note: format!("HTTP {}：{message}", status_code.as_u16()),
            };
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_ascii_lowercase);
        match content_type {
            Some(content_type) if content_type.starts_with("text/event-stream") => {}
            Some(content_type) => {
                return AttemptEnd::Disconnected {
                    failure: FailureKind::Protocol,
                    retry_after: None,
                    note: format!("非 SSE Content-Type：{content_type}"),
                };
            }
            None => {
                return AttemptEnd::Disconnected {
                    failure: FailureKind::Protocol,
                    retry_after: None,
                    note: "SSE 响应缺少 Content-Type".to_owned(),
                };
            }
        }

        // 响应头合法（200 + SSE Content-Type）才算握手成功，进入「等待 hello」。
        let phase = machine.handshake_ok();
        self.publish(status, machine, None);
        debug!(phase = phase.as_str(), "SSE 已连接，等待 hello");

        let mut decoder =
            SseDecoder::with_limits(self.config.max_line_bytes, self.config.max_frame_bytes);
        let mut session = SseSession::new(
            machine,
            Arc::clone(&self.sink),
            Arc::clone(&self.classifier),
            Arc::clone(&self.cursors),
            self.expect.clone(),
            self.config.device_id.clone(),
        );
        let stream = response.bytes_stream().boxed();
        let end = drive_stream(
            stream,
            &mut session,
            &mut decoder,
            cancel,
            self.config.watchdog,
            self.config.hello_timeout,
        )
        .await;
        drop(session);
        match end {
            StreamEnd::Cancelled => AttemptEnd::Cancelled,
            StreamEnd::Eof => AttemptEnd::Disconnected {
                failure: FailureKind::Stream,
                retry_after: None,
                note: "SSE 流结束（EOF）".to_owned(),
            },
            StreamEnd::Watchdog => AttemptEnd::Disconnected {
                failure: FailureKind::Watchdog,
                retry_after: None,
                note: "SSE 看门狗判定半开（45s 无字节）".to_owned(),
            },
            StreamEnd::HelloTimeout => AttemptEnd::Disconnected {
                failure: FailureKind::HelloTimeout,
                retry_after: None,
                note: "首帧 hello 超时（15s）".to_owned(),
            },
            StreamEnd::StreamError(note) => AttemptEnd::Disconnected {
                failure: FailureKind::Stream,
                retry_after: None,
                note,
            },
            StreamEnd::FrameLimit(error) => AttemptEnd::Disconnected {
                failure: FailureKind::Protocol,
                retry_after: None,
                note: error.to_string(),
            },
            StreamEnd::ProtocolError { note, auth } => match auth {
                Some(reason) => {
                    self.emit(SyncEvent::AuthRequired { reason });
                    AttemptEnd::Terminal { note }
                }
                None => AttemptEnd::Disconnected {
                    failure: FailureKind::Protocol,
                    retry_after: None,
                    note,
                },
            },
            StreamEnd::Closed {
                reason,
                retry_after,
            } => self.on_closed(reason, retry_after, &token, machine),
        }
    }

    /// `closed` 帧后的策略（core/02 §6.4 13 项表）。
    fn on_closed(
        &mut self,
        reason: ClosedReason,
        retry_after: Option<Duration>,
        used_token: &str,
        machine: &mut SyncMachine,
    ) -> AttemptEnd {
        let new_token_available = self
            .token
            .current_token()
            .is_some_and(|current| current != used_token);
        let rotation = matches!(
            reason,
            ClosedReason::TokenRotated | ClosedReason::TokenReplaced
        );
        let phase = machine.on_closed(reason.reconnect_policy(), new_token_available);
        let note = format!("closed:{reason}");
        if phase == SyncPhase::Terminal {
            let auth =
                auth_required_for_closed(&reason).unwrap_or(AuthRequiredReason::TokenRejected);
            self.emit(SyncEvent::AuthRequired { reason: auth });
            return AttemptEnd::Terminal { note };
        }
        let retry_after = if rotation && new_token_available {
            // 已持新 token：立即用新 token 重连（草案 §5.5 唯一例外）。
            Some(Duration::ZERO)
        } else {
            retry_after
        };
        AttemptEnd::Disconnected {
            failure: FailureKind::Stream,
            retry_after,
            note,
        }
    }

    fn build_request(
        &self,
        token: &str,
        since: Option<&str>,
    ) -> Result<reqwest::RequestBuilder, CoreError> {
        let mut url = self.config.stream_url()?;
        if let Some(since) = since
            && !since.is_empty()
        {
            url.query_pairs_mut().append_pair("since", since);
        }
        Ok(self
            .http
            .get(url)
            .bearer_auth(token)
            .header(ACCEPT, "text/event-stream")
            .header(CACHE_CONTROL, "no-cache"))
    }

    fn emit(&self, event: SyncEvent) {
        self.sink.emit(event);
    }

    fn publish(
        &self,
        status: &Arc<Mutex<SyncStatus>>,
        machine: &SyncMachine,
        last_error: Option<String>,
    ) {
        let snapshot = SyncStatus {
            phase: machine.phase(),
            reconnect_attempt: machine.reconnect_attempt(),
            hello_failures: machine.hello_failures(),
            consecutive_failures: machine.consecutive_failures(),
            last_hello_rev: machine.last_hello_rev(),
            last_error,
        };
        *lock(status) = snapshot.clone();
        self.emit(SyncEvent::ConnectionChanged {
            phase: snapshot.phase,
            reconnect_attempt: snapshot.reconnect_attempt,
        });
    }
}

/// 一次建连尝试的结局（由监督循环消费）。
enum AttemptEnd {
    /// 宿主取消。
    Cancelled,
    /// 终态（已发 `AuthRequired`/`Closed` 等事件）。
    Terminal { note: String },
    /// 可退避重连（含 429 `Retry-After`、`closed` 退避类、token 轮换立即重连）。
    Disconnected {
        failure: FailureKind,
        retry_after: Option<Duration>,
        note: String,
    },
}

/// 流读取结局（[`drive_stream`] 返回值）。
#[derive(Debug)]
pub(crate) enum StreamEnd {
    /// 宿主取消。
    Cancelled,
    /// 流 EOF（无 `closed` 帧）。
    Eof,
    /// 45s 无字节判半开。
    Watchdog,
    /// 首帧 `hello` 15s 未到。
    HelloTimeout,
    /// 传输层错误（已脱敏）。
    StreamError(String),
    /// 解帧超限/连续坏帧。
    FrameLimit(SseError),
    /// 协议异常；`auth=Some` 表示应终止并 `AuthRequired`。
    ProtocolError {
        /// 诊断信息（不含敏感数据）。
        note: String,
        /// 需要重登时的原因。
        auth: Option<AuthRequiredReason>,
    },
    /// `closed` 帧（策略由 [`SseClient::on_closed`] 决定）。
    Closed {
        /// 13 项冻结原因。
        reason: ClosedReason,
        /// 建议退避。
        retry_after: Option<Duration>,
    },
}

/// 单次连接的会话状态（`hello` 校验、补发阶段、帧分发）。
pub(crate) struct SseSession<'a> {
    machine: &'a mut SyncMachine,
    sink: Arc<dyn SyncEventSink>,
    classifier: Arc<dyn MessageClassifier>,
    cursors: Arc<Mutex<Cursors>>,
    expect: HelloExpectation,
    device_id: String,
    hello_seen: bool,
}

impl<'a> SseSession<'a> {
    fn new(
        machine: &'a mut SyncMachine,
        sink: Arc<dyn SyncEventSink>,
        classifier: Arc<dyn MessageClassifier>,
        cursors: Arc<Mutex<Cursors>>,
        expect: HelloExpectation,
        device_id: String,
    ) -> Self {
        Self {
            machine,
            sink,
            classifier,
            cursors,
            expect,
            device_id,
            hello_seen: false,
        }
    }

    fn hello_seen(&self) -> bool {
        self.hello_seen
    }

    fn on_frame(&mut self, frame: Frame, now: Instant) -> SessionStep {
        if !self.hello_seen {
            if !matches!(&frame, Frame::Hello { .. }) {
                return SessionStep::Fatal {
                    error: SessionError::FirstFrameNotHello {
                        kind: frame.kind().to_owned(),
                    },
                };
            }
            let info = match validate_hello(&frame, &self.expect) {
                Ok(info) => info,
                Err(error) => {
                    return SessionStep::Fatal {
                        error: SessionError::Hello(error),
                    };
                }
            };
            self.hello_seen = true;
            let phase = self.machine.hello(now, info.replaying, info.rev);
            self.emit_connection(phase);
            return SessionStep::Continue;
        }

        if matches!(frame, Frame::Hello { .. }) {
            debug!("重复 hello 帧，忽略");
            return SessionStep::Continue;
        }

        let closed = match &frame {
            Frame::Closed {
                reason,
                retry_after_ms,
            } => Some((
                reason.clone(),
                retry_after_ms
                    .and_then(|millis| u64::try_from(millis).ok())
                    .map(Duration::from_millis),
            )),
            _ => None,
        };
        let replay_complete = matches!(
            &frame,
            Frame::State {
                reason: StateReason::ReplayComplete,
                ..
            }
        );
        let phase = if self.machine.is_replaying() {
            DeliveryPhase::Replay
        } else {
            DeliveryPhase::Live
        };
        {
            let mut cursors = lock(&self.cursors);
            let mut dispatcher =
                FrameDispatcher::new(&mut cursors, self.classifier.as_ref(), &self.device_id);
            dispatcher.dispatch(frame, phase, self.sink.as_ref());
        }
        if replay_complete {
            let phase = self.machine.replay_complete(now);
            self.emit_connection(phase);
        }
        if let Some((reason, retry_after)) = closed {
            return SessionStep::Closed {
                reason,
                retry_after,
            };
        }
        SessionStep::Continue
    }

    fn emit_connection(&self, phase: SyncPhase) {
        let reconnect_attempt = self.machine.reconnect_attempt();
        self.sink.emit(SyncEvent::ConnectionChanged {
            phase,
            reconnect_attempt,
        });
    }
}

/// 会话层结局。
enum SessionStep {
    /// 继续读取。
    Continue,
    /// `closed` 帧：终止流，交由监督器按策略处理。
    Closed {
        reason: ClosedReason,
        retry_after: Option<Duration>,
    },
    /// 协议异常。
    Fatal { error: SessionError },
}

/// 会话层错误。
enum SessionError {
    /// `hello` 校验失败。
    Hello(HelloError),
    /// 首帧不是 `hello`。
    FirstFrameNotHello { kind: String },
}

fn protocol_end(error: SessionError) -> StreamEnd {
    match error {
        SessionError::Hello(error) => {
            let auth = error.auth_required_reason();
            StreamEnd::ProtocolError {
                note: error.to_string(),
                auth,
            }
        }
        SessionError::FirstFrameNotHello { kind } => StreamEnd::ProtocolError {
            note: format!("首帧不是 hello（实际 kind={kind}）"),
            auth: None,
        },
    }
}

/// 驱动一条 SSE 字节流：解帧 → 会话状态机 → 帧分发 → 事件，直到终止条件。
///
/// 测试可用任意 `Stream<Item = Result<Bytes, E>>`（含 fixtures 构造的字节流）调用，
/// **不联网**。
pub(crate) async fn drive_stream<S, E>(
    mut stream: S,
    session: &mut SseSession<'_>,
    decoder: &mut SseDecoder,
    cancel: &CancelToken,
    watchdog: Duration,
    hello_timeout: Duration,
) -> StreamEnd
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    let started = Instant::now();
    let hello_deadline = started + hello_timeout;
    let mut idle_deadline = started + watchdog;
    loop {
        let deadline = if session.hello_seen() {
            idle_deadline
        } else {
            hello_deadline
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return if session.hello_seen() {
                StreamEnd::Watchdog
            } else {
                StreamEnd::HelloTimeout
            };
        }
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => return StreamEnd::Cancelled,
            item = tokio::time::timeout(remaining, stream.next()) => item,
        };
        let Some(item) = (match next {
            Ok(item) => item,
            Err(_elapsed) => continue,
        }) else {
            return StreamEnd::Eof;
        };
        let chunk = match item {
            Ok(chunk) => chunk,
            Err(error) => return StreamEnd::StreamError(error.to_string()),
        };
        idle_deadline = Instant::now() + watchdog;
        // 先消费本 chunk 已解出的帧，再按 push 结果决定是否断连（避免丢最后一批有效帧）。
        let push_result = decoder.push(&chunk);
        while let Some(frame) = decoder.pop_frame() {
            match session.on_frame(frame, Instant::now()) {
                SessionStep::Continue => {}
                SessionStep::Closed {
                    reason,
                    retry_after,
                } => {
                    return StreamEnd::Closed {
                        reason,
                        retry_after,
                    };
                }
                SessionStep::Fatal { error } => return protocol_end(error),
            }
        }
        if let Err(error) = push_result {
            return StreamEnd::FrameLimit(error);
        }
    }
}

/// 401 失败信封 → `AuthRequired` 原因（草案 §1.5）。
fn auth_reason_from_http_error(code: Option<&str>) -> AuthRequiredReason {
    match code {
        Some("device_mismatch" | "device_revoked") => AuthRequiredReason::DeviceRevoked,
        Some("account_banned" | "account_deleted" | "account_recovered") => {
            AuthRequiredReason::AccountTerminated
        }
        Some("version_mismatch") => AuthRequiredReason::VersionMismatch,
        Some(other) => AuthRequiredReason::Other(other.to_owned()),
        None => AuthRequiredReason::TokenRejected,
    }
}

/// reqwest 错误分类（决定退避/终态）。
fn classify_reqwest_error(error: &reqwest::Error) -> FailureKind {
    if error.is_timeout() {
        FailureKind::Timeout
    } else if error.is_connect() {
        FailureKind::Connect
    } else if error.is_decode() {
        FailureKind::Protocol
    } else {
        FailureKind::Stream
    }
}

/// 错误信息脱敏：去掉 URL（避免把服务器地址/诊断信息带进错误链）。
///
/// `reqwest::Error::without_url` 消耗所有权，故本函数按值接收（调用点均持有 owned error）。
fn sanitize_reqwest(error: reqwest::Error) -> String {
    error.without_url().to_string()
}

/// 解析 `Retry-After`（仅支持秒数形式；HTTP-date 形式忽略并按默认退避）。
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let seconds = headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(Duration::from_secs(seconds).min(MAX_HONORED_RETRY_AFTER))
}

/// 读取失败响应体（≤8 KiB）并解析失败信封；解析失败返回 `(None, "HTTP {status}")`。
async fn read_error_envelope(response: Response) -> (Option<String>, String) {
    let status = response.status();
    let body = match response.bytes().await {
        Ok(body) => body,
        Err(error) => {
            return (
                None,
                format!(
                    "HTTP {}（响应体读取失败：{}）",
                    status.as_u16(),
                    sanitize_reqwest(error)
                ),
            );
        }
    };
    let bytes: &[u8] = &body;
    let preview = &bytes[..bytes.len().min(8 * 1024)];
    match crate::protocol::errors::ServerError::from_bytes(status.as_u16(), preview) {
        Ok(envelope) => (Some(envelope.code), envelope.message),
        Err(_) => (None, format!("HTTP {}", status.as_u16())),
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use futures_util::stream;
    use serde_json::json;

    use super::*;
    use crate::sync::test_support::{
        CollectSink, FIXTURE_NOW_MS, chunked_wire, fixture_case_frames, wire_from_frames,
    };
    use crate::sync::{AppendAll, StaticToken};

    fn test_config() -> SseClientConfig {
        SseClientConfig::new("https://pod.example.com/", Role::App, "acc0000000001", "d1")
    }

    fn deps_with(
        config: SseClientConfig,
        sink: Arc<dyn SyncEventSink>,
        token: Arc<dyn TokenProvider>,
    ) -> SyncDeps {
        SyncDeps::new(config, sink, Arc::new(AppendAll), token)
    }

    fn session_for<'a>(
        machine: &'a mut SyncMachine,
        sink: &Arc<CollectSink>,
        cursors: &Arc<Mutex<Cursors>>,
        device_id: &str,
    ) -> SseSession<'a> {
        SseSession::new(
            machine,
            Arc::clone(sink) as Arc<dyn SyncEventSink>,
            Arc::new(AppendAll),
            Arc::clone(cursors),
            HelloExpectation::new(Role::App, "acc0000000001", device_id),
            device_id.to_owned(),
        )
    }

    #[test]
    fn config_is_derived_from_core_config_http_settings() {
        let mut core = CoreConfig::new(
            crate::config::ServerProfile::new("https://pod.example.com/"),
            std::env::temp_dir(),
        );
        core.http.max_retries = 2;
        core.http.connect_timeout = Duration::from_secs(3);
        let config = SseClientConfig::from_core_config(&core, Role::App, "acc0000000001", "d1");
        assert_eq!(config.base_url, "https://pod.example.com/");
        assert_eq!(
            config.http, core.http,
            "HttpSettings 必须与 CoreConfig 对齐"
        );
        assert_eq!(
            config.stream_url().expect("合法 URL").as_str(),
            "https://pod.example.com/stream"
        );
        // 账号/设备缺失仍由 validate 拦截（SSE 不猜平台值）。
        let invalid = SseClientConfig::from_core_config(&core, Role::App, "", "d1");
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn stream_url_appends_stream_path() {
        assert_eq!(
            test_config().stream_url().expect("合法 URL").as_str(),
            "https://pod.example.com/stream"
        );
        let config = SseClientConfig::new(
            "http://127.0.0.1:8800/pod/",
            Role::App,
            "acc0000000001",
            "d1",
        );
        assert_eq!(
            config.stream_url().expect("合法 URL").as_str(),
            "http://127.0.0.1:8800/pod/stream"
        );
    }

    #[test]
    fn config_validation_rejects_bad_values() {
        assert!(
            SseClientConfig::new("", Role::App, "acc0000000001", "d1")
                .validate()
                .is_err()
        );
        assert!(
            SseClientConfig::new("ftp://pod.example.com", Role::App, "acc0000000001", "d1")
                .validate()
                .is_err()
        );
        assert!(
            SseClientConfig::new("https://pod.example.com", Role::App, "", "d1")
                .validate()
                .is_err()
        );
        assert!(test_config().validate().is_ok());
    }

    #[test]
    fn build_request_sets_headers_and_since_query() {
        let config = test_config();
        let sink = Arc::new(CollectSink::new());
        let token = Arc::new(StaticToken::new(Some("secret-token".to_owned())));
        let client = SseClient::new(deps_with(
            config,
            Arc::clone(&sink) as Arc<dyn SyncEventSink>,
            token,
        ))
        .expect("客户端可构造");
        let request = client
            .build_request("secret-token", Some("c1:2,c2:3"))
            .expect("请求可构造")
            .build()
            .expect("请求可构建");
        assert_eq!(request.method().as_str(), "GET");
        assert_eq!(request.url().path(), "/stream");
        let since = request
            .url()
            .query_pairs()
            .find(|(key, _)| key == "since")
            .map(|(_, value)| value.into_owned());
        assert_eq!(since.as_deref(), Some("c1:2,c2:3"));
        assert_eq!(
            request
                .headers()
                .get(reqwest::header::ACCEPT)
                .and_then(|value| value.to_str().ok()),
            Some("text/event-stream")
        );
        assert_eq!(
            request
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer secret-token")
        );
        assert!(
            request
                .headers()
                .get(reqwest::header::CACHE_CONTROL)
                .is_some()
        );
        // 不依赖 Last-Event-ID（草案 §5.1）。
        assert!(request.headers().get("last-event-id").is_none());
        // 不自动带 since → 无查询参数。
        let no_since = client
            .build_request("secret-token", None)
            .expect("请求可构造")
            .build()
            .expect("请求可构建");
        assert!(no_since.url().query().is_none());
    }

    /// 重连顺序（fixtures `sse/02`）：hello → 补发 message* → replay_complete → 实时。
    #[tokio::test]
    async fn reconnect_order_hello_replay_complete_then_live() {
        let mut frames = fixture_case_frames(
            "sse/02-reconnect-since",
            "reconnect-since-two-conversations",
        );
        frames.push(json!({
            "kind": "message",
            "conversationId": "c1",
            "message": {
                "messageId": "m4",
                "conversationId": "c1",
                "seq": 4,
                "sender": {"kind": "account", "id": "acc0000000002", "name": "小满"},
                "text": "实时",
                "at": FIXTURE_NOW_MS,
                "attachments": [],
                "mentions": []
            }
        }));
        let wire = wire_from_frames(&frames);

        let sink = Arc::new(CollectSink::new());
        let cursors = Arc::new(Mutex::new(Cursors::new()));
        {
            // 预置 since 水位（c1:2, c2:3），使补发帧连续、不产生缺口。
            let mut guard = cursors.lock().expect("游标锁");
            guard.seed_conversation(
                "c1",
                crate::sync::ConversationCursors {
                    synced_seq: 2,
                    recv_seq: 2,
                    ..Default::default()
                },
            );
            guard.seed_conversation(
                "c2",
                crate::sync::ConversationCursors {
                    synced_seq: 3,
                    recv_seq: 3,
                    ..Default::default()
                },
            );
        }
        let mut machine = SyncMachine::new();
        machine.start(Instant::now());
        machine.handshake_ok();
        let mut session = session_for(&mut machine, &sink, &cursors, "d1");
        let mut decoder = SseDecoder::new();
        let stream = stream::iter(chunked_wire(&wire, 11)).boxed();
        let end = drive_stream(
            stream,
            &mut session,
            &mut decoder,
            &CancelToken::new(),
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .await;
        assert!(matches!(end, StreamEnd::Eof));
        drop(session);
        assert_eq!(machine.phase(), SyncPhase::Online);

        let events = sink.events();
        assert!(matches!(
            events[0],
            SyncEvent::ConnectionChanged {
                phase: SyncPhase::CatchingUp,
                ..
            }
        ));
        assert!(matches!(
            events[1],
            SyncEvent::MessageAppended { replay: true, .. }
        ));
        assert!(matches!(
            events[2],
            SyncEvent::MessageAppended { replay: true, .. }
        ));
        assert!(matches!(
            events[3],
            SyncEvent::StateChanged {
                reason: StateReason::ReplayComplete,
                ..
            }
        ));
        assert!(matches!(
            events[4],
            SyncEvent::ConnectionChanged {
                phase: SyncPhase::Online,
                ..
            }
        ));
        assert!(matches!(
            events[5],
            SyncEvent::MessageAppended { replay: false, .. }
        ));
        assert_eq!(events.len(), 6);
    }

    #[tokio::test]
    async fn cancelled_token_stops_stream() {
        let sink = Arc::new(CollectSink::new());
        let cursors = Arc::new(Mutex::new(Cursors::new()));
        let mut machine = SyncMachine::new();
        let mut session = session_for(&mut machine, &sink, &cursors, "d1");
        let mut decoder = SseDecoder::new();
        let cancel = CancelToken::new();
        cancel.cancel();
        let stream = stream::pending::<Result<Bytes, io::Error>>().boxed();
        let end = drive_stream(
            stream,
            &mut session,
            &mut decoder,
            &cancel,
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .await;
        assert!(matches!(end, StreamEnd::Cancelled));
    }

    #[tokio::test]
    async fn hello_timeout_and_watchdog_report_half_open() {
        // 无 hello：首帧超时优先。
        let sink = Arc::new(CollectSink::new());
        let cursors = Arc::new(Mutex::new(Cursors::new()));
        let mut machine = SyncMachine::new();
        let mut session = session_for(&mut machine, &sink, &cursors, "d1");
        let mut decoder = SseDecoder::new();
        let end = drive_stream(
            stream::pending::<Result<Bytes, io::Error>>().boxed(),
            &mut session,
            &mut decoder,
            &CancelToken::new(),
            Duration::from_millis(30),
            Duration::from_millis(30),
        )
        .await;
        assert!(matches!(end, StreamEnd::HelloTimeout));

        // 已有 hello：45s（测试缩短）无字节 → 看门狗。
        let sink = Arc::new(CollectSink::new());
        let cursors = Arc::new(Mutex::new(Cursors::new()));
        let mut machine = SyncMachine::new();
        machine.start(Instant::now());
        machine.handshake_ok();
        let mut session = session_for(&mut machine, &sink, &cursors, "d1");
        let mut decoder = SseDecoder::new();
        let hello = wire_from_frames(&[json!({
            "kind": "hello",
            "protocol": 4,
            "role": "app",
            "accountId": "acc0000000001",
            "deviceId": "d1",
            "rev": 100,
            "serverTime": FIXTURE_NOW_MS,
            "replaying": false,
            "replayMax": 500
        })]);
        let stream = stream::iter(chunked_wire(&hello, 64))
            .chain(stream::pending::<Result<Bytes, io::Error>>())
            .boxed();
        let end = drive_stream(
            stream,
            &mut session,
            &mut decoder,
            &CancelToken::new(),
            Duration::from_millis(30),
            Duration::from_millis(500),
        )
        .await;
        assert!(matches!(end, StreamEnd::Watchdog));
        drop(session);
        assert_eq!(machine.phase(), SyncPhase::Online);
    }

    #[tokio::test]
    async fn closed_frame_terminates_stream_with_reason() {
        let frames = [
            json!({
                "kind": "hello",
                "protocol": 4,
                "role": "app",
                "accountId": "acc0000000001",
                "deviceId": "d1",
                "rev": 100,
                "serverTime": FIXTURE_NOW_MS,
                "replaying": false,
                "replayMax": 500
            }),
            json!({"kind": "closed", "reason": "banned"}),
        ];
        let wire = wire_from_frames(&frames);
        let sink = Arc::new(CollectSink::new());
        let cursors = Arc::new(Mutex::new(Cursors::new()));
        let mut machine = SyncMachine::new();
        machine.start(Instant::now());
        machine.handshake_ok();
        let mut session = session_for(&mut machine, &sink, &cursors, "d1");
        let mut decoder = SseDecoder::new();
        let end = drive_stream(
            stream::iter(chunked_wire(&wire, 9)),
            &mut session,
            &mut decoder,
            &CancelToken::new(),
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .await;
        match end {
            StreamEnd::Closed { reason, .. } => assert_eq!(reason, ClosedReason::Banned),
            other => panic!("期望 StreamEnd::Closed，实际 {other:?}"),
        }
        assert!(sink
            .events()
            .iter()
            .any(|event| matches!(event, SyncEvent::Closed { reason, .. } if *reason == ClosedReason::Banned)));
    }

    #[tokio::test]
    async fn first_frame_must_be_hello() {
        let wire = wire_from_frames(&[json!({"kind": "state", "rev": 1, "reason": "rev_changed"})]);
        let sink = Arc::new(CollectSink::new());
        let cursors = Arc::new(Mutex::new(Cursors::new()));
        let mut machine = SyncMachine::new();
        machine.start(Instant::now());
        machine.handshake_ok();
        let mut session = session_for(&mut machine, &sink, &cursors, "d1");
        let mut decoder = SseDecoder::new();
        let end = drive_stream(
            stream::iter(chunked_wire(&wire, 32)),
            &mut session,
            &mut decoder,
            &CancelToken::new(),
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .await;
        match end {
            StreamEnd::ProtocolError { note, auth } => {
                assert!(note.contains("hello"), "note={note}");
                assert!(auth.is_none());
            }
            other => panic!("期望 ProtocolError，实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn hello_mismatch_maps_to_auth_required() {
        let wire = wire_from_frames(&[json!({
            "kind": "hello",
            "protocol": 3,
            "role": "app",
            "accountId": "acc0000000001",
            "deviceId": "d1",
            "rev": 100,
            "serverTime": FIXTURE_NOW_MS,
            "replaying": false,
            "replayMax": 500
        })]);
        let sink = Arc::new(CollectSink::new());
        let cursors = Arc::new(Mutex::new(Cursors::new()));
        let mut machine = SyncMachine::new();
        let mut session = session_for(&mut machine, &sink, &cursors, "d1");
        let mut decoder = SseDecoder::new();
        let end = drive_stream(
            stream::iter(chunked_wire(&wire, 16)),
            &mut session,
            &mut decoder,
            &CancelToken::new(),
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .await;
        match end {
            StreamEnd::ProtocolError { auth, .. } => {
                assert!(matches!(auth, Some(AuthRequiredReason::VersionMismatch)));
            }
            other => panic!("期望 ProtocolError，实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn spawn_without_token_reports_auth_required_and_stops() {
        let sink = Arc::new(CollectSink::new());
        let deps = SyncDeps::new(
            test_config(),
            Arc::clone(&sink) as Arc<dyn SyncEventSink>,
            Arc::new(AppendAll),
            Arc::new(StaticToken::new(None::<String>)),
        );
        let handle = spawn_supervisor(&Handle::current(), deps).expect("spawn 成功");
        handle.wait().await.expect("监督任务正常退出");
        let events = sink.events();
        assert!(events.iter().any(|event| matches!(
            event,
            SyncEvent::AuthRequired {
                reason: AuthRequiredReason::LoginRequired
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            SyncEvent::ConnectionChanged {
                phase: SyncPhase::Terminal,
                ..
            }
        )));
    }
}
