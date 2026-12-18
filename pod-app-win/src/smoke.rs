//! `--core-smoke`：桌面 headless 联调（不启动窗口；v0.4 登录/设备/pending 验收）。
//!
//! 流程（对应 P2-B1 交付 §3）：
//! 1. 等待本地服务端 `GET /info`（协议闸门 `protocol=4`）；
//! 2. `Core` 启动（临时 dataDir + 内存 KeyStore）→ `configure_server` → **注册**（生成设备密钥；
//!    v0.4：只上送 密码/昵称/设备 + 恢复公钥持有证明；响应含一次性恢复种子）；
//! 3. 用设备密钥**挑战登录**（`Core::login()` 无参，app 角色），验证 token 可替换；
//! 4. `POST /agents` 建 agent；app 设备创建 harness pending（独立设备密钥）→ app 批准 →
//!    harness 设备轮询 approved → 用自己的密钥挑战登录 `role=harness` → 注册 harness → attach；
//! 5. `POST /conversations`（dm_agent）→ `/sync` + `/conversations` 落到本地库；
//! 6. 启动 SSE（后台 runtime）等 hello/在线 → app 发消息（乐观→结算）→ harness 以 agent 回消息；
//! 7. 断言 `/stream` 的 `message` 帧经事件泵落库（`MessageAppended`）→ 本地窗口分页 → 刷新列表；
//! 8. 上报已读（`POST /conversations/{id}/read`）；
//! 9. **找回闭环**（v0.4 §3.3）：`Core::recover(恢复种子, 新密码)` → seed-only challenge
//!    解析 accountId → 新 deviceId/token/恢复种子；旧种子随后必须 401；accountId 不变；
//! 10. 登出（清 token、保留设备密钥）。
//!
//! 退出码：0 = 全部断言通过；1 = 断言/网络失败；2 = 参数错误。临时 dataDir 默认清理。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pod_core::config::{CoreConfig, HttpSettings, ServerProfile};
use pod_core::crypto::{
    self, DeviceKey, DeviceKeyRecord, KeyId, KeyStore, KeyStoreError, TokenRecord,
    build_approve_device_message, build_device_request_message, canonical_roles,
};
use pod_core::db::MessageState;
use pod_core::error::CoreError;
use pod_core::net::{
    ApiClient, AuthSession, DeviceRegistration, DeviceRequestApproveRequest,
    DeviceRequestCreateRequest, RecoveryProof, ReqwestTransport,
};
use pod_core::protocol::types::{Role, SendMessageRequest};
use pod_core::runtime::{Core, CoreIdentity, Event, LoginOutcome};
use pod_core::sync::SyncPhase;

use crate::app::{DEFAULT_SERVER_URL, HTTP_TIMEOUT_SECONDS, format_recovery_code};
use crate::net_runtime::{self, SseRuntime};

/// 默认联调密码（仅本地临时服务端；不写真实密钥）。
const DEFAULT_PASSWORD: &str = "corr3ct-horse-9";
/// 找回时使用的新密码（仅本地联调）。
const RECOVERED_PASSWORD: &str = "corr3ct-horse-10";
/// 注册昵称（服务端默认 `Pod 用户`；联调用固定值便于断言）。
const SMOKE_NICKNAME: &str = "联调账号";

/// 冒烟参数（命令行 `--core-smoke` 之后的 flags + 环境变量）。
#[derive(Clone, Debug)]
pub struct SmokeOptions {
    /// 服务端 base URL（默认 `http://127.0.0.1:8800`，可用 `--server` / `POD_SMOKE_SERVER`）。
    pub server: String,
    /// 临时 dataDir（默认 `%TEMP%/pod-smoke-<pid>`，可用 `--data-dir`）。
    pub data_dir: PathBuf,
    /// 注册密码（默认仅本地联调值，可用 `--password`）。
    pub password: String,
    /// 保留临时 dataDir（调试用）。
    pub keep_data: bool,
    /// 等待服务端/SSE/消息的超时。
    pub timeout: Duration,
}

impl SmokeOptions {
    /// 解析 `--core-smoke` 之后的参数；未知参数忽略（GUI 参数可能同时出现）。
    pub fn from_args(args: &[String]) -> Result<Self, String> {
        let mut server = std::env::var("POD_SMOKE_SERVER")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_SERVER_URL.to_owned());
        let mut data_dir = std::env::var("POD_SMOKE_DATA_DIR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from);
        let mut password = None;
        let mut keep_data = false;
        let mut timeout = Duration::from_secs(20);
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "--server" => {
                    server = next_value(args, &mut index, "--server")?;
                }
                "--data-dir" => {
                    data_dir = Some(PathBuf::from(next_value(args, &mut index, "--data-dir")?));
                }
                "--password" => {
                    password = Some(next_value(args, &mut index, "--password")?);
                }
                "--keep-data" => keep_data = true,
                "--timeout-secs" => {
                    let raw = next_value(args, &mut index, "--timeout-secs")?;
                    let secs = raw
                        .parse::<u64>()
                        .map_err(|_| format!("--timeout-secs 非法：{raw}"))?;
                    timeout = Duration::from_secs(secs.max(1));
                }
                _ => {}
            }
            index += 1;
        }
        let password = password.unwrap_or_else(|| DEFAULT_PASSWORD.to_owned());
        let data_dir = data_dir.unwrap_or_else(|| {
            std::env::temp_dir().join(format!("pod-core-smoke-{}", std::process::id()))
        });
        Ok(Self {
            server: server.trim_end_matches('/').to_owned(),
            data_dir,
            password,
            keep_data,
            timeout,
        })
    }
}

/// 取下一个参数值（缺省报错，不 panic）。
fn next_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} 缺少取值"))
}

/// 记录保存过的设备密钥 `keyId`（内存 KeyStore 的薄包装；联调取回 app 密钥签 pending 批准）。
struct RecordingKeyStore {
    inner: pod_core::crypto::InMemoryKeyStore,
    saved: Mutex<Vec<KeyId>>,
}

impl RecordingKeyStore {
    fn new() -> Self {
        Self {
            inner: pod_core::crypto::InMemoryKeyStore::new(),
            saved: Mutex::new(Vec::new()),
        }
    }

    fn last_key_id(&self) -> Option<KeyId> {
        self.saved.lock().ok()?.last().cloned()
    }

    fn len(&self) -> usize {
        self.saved.lock().map_or(0, |saved| saved.len())
    }
}

impl KeyStore for RecordingKeyStore {
    fn load(&self, key_id: &KeyId) -> Result<Option<DeviceKeyRecord>, KeyStoreError> {
        self.inner.load(key_id)
    }

    fn save(&self, record: &DeviceKeyRecord) -> Result<(), KeyStoreError> {
        if let Ok(mut saved) = self.saved.lock() {
            saved.push(record.key_id().clone());
        }
        self.inner.save(record)
    }

    fn delete(&self, key_id: &KeyId) -> Result<bool, KeyStoreError> {
        self.inner.delete(key_id)
    }
}

/// 联调进度输出：同时写 stdout（可重定向）与落盘日志（P2-G：GUI 子系统无控制台时仍可诊断）。
fn say(message: &str) {
    println!("{message}");
    crate::info!("smoke", "{message}");
}

/// 联调入口：打印每步断言，返回结果（调用方决定退出码；临时 dataDir 在此清理）。
pub fn run(options: &SmokeOptions) -> Result<(), String> {
    say(&format!(
        "[smoke] server={} data_dir={}（v0.4：注册无 username，昵称固定「{SMOKE_NICKNAME}」）",
        options.server,
        options.data_dir.display()
    ));
    if options.data_dir.exists()
        && let Err(error) = std::fs::remove_dir_all(&options.data_dir)
    {
        return Err(format!(
            "清理旧 dataDir 失败（{}）：{error}",
            options.data_dir.display()
        ));
    }
    std::fs::create_dir_all(&options.data_dir)
        .map_err(|error| format!("创建 dataDir 失败：{error}"))?;

    let outcome = run_steps(options);

    if !options.keep_data
        && let Err(error) = std::fs::remove_dir_all(&options.data_dir)
    {
        say(&format!(
            "[smoke] 警告：清理 dataDir 失败（{}）：{error}",
            options.data_dir.display()
        ));
    }
    outcome
}

/// 断言步骤主体（Core 在本函数作用域内析构后才允许删 dataDir）。
fn run_steps(options: &SmokeOptions) -> Result<(), String> {
    let mut passed = 0_usize;
    let server = options.server.clone();
    let transport = Arc::new(
        ReqwestTransport::new(&http_settings())
            .map_err(|error| format!("创建 HTTP 传输失败：{error}"))?,
    );

    // 1) 等待服务端 /info（协议闸门 protocol=4）。
    let info_client = ApiClient::new(server.clone(), transport.clone())
        .map_err(|error| format!("服务器地址非法：{error}"))?;
    let info = wait_for_info(&info_client, options.timeout)?;
    ensure(
        &mut passed,
        "GET /info",
        info.protocol == 4,
        format!(
            "protocol={} name={} version={} registrationMode={}",
            info.protocol, info.name, info.version, info.registration_mode
        ),
    )?;

    // 2) Core 启动 + 配置服务器（真实 dataDir + 记录式内存 KeyStore）。
    let mut config = CoreConfig::new(ServerProfile::new(server.clone()), options.data_dir.clone());
    config.http = http_settings();
    config.server.base_url = server.clone();
    let key_store = Arc::new(RecordingKeyStore::new());
    // v0.4：占位身份必须是 13 字符 Crockford base32（core 启动校验）。
    let mut core = Core::start(config, CoreIdentity::new("acc0000000000", "d1"))
        .map_err(|error| format!("Core::start 失败：{error}"))?;
    core.set_device_platform(Some("windows"));
    core.install_key_store(key_store.clone());
    core.configure_server(&server)
        .map_err(|error| format!("Core::configure_server 失败：{error}"))?;
    ensure(
        &mut passed,
        "Core.configure_server",
        core.is_network_configured(),
        "网络层已配置（reqwest + rustls）".to_owned(),
    )?;

    // 3) 注册（app 角色，生成 Ed25519 设备密钥；v0.4：password/nickname/device + recovery 证明）。
    let register = run_future(core.register(&options.password, Some(SMOKE_NICKNAME), None))?;
    let account_id = register.session.account_id.clone();
    let device_id = register.session.device_id.clone();
    // 恢复种子：只在内存里保留到「找回」步骤；**不打印/不落盘**（v0.4 §3）。
    let recovery_seed = register
        .recovery_seed
        .as_ref()
        .map(|seed| seed.display())
        .ok_or_else(|| "注册结果缺少恢复种子（客户端必须生成并一次性展示）".to_owned())?;
    let recovery_seed_len = crypto::RecoverySeed::parse(&recovery_seed)
        .map(|_| {
            recovery_seed
                .chars()
                .filter(|c| !matches!(c, '-' | ' '))
                .count()
        })
        .map_err(|_| "恢复种子格式不正确".to_owned())?;
    ensure(
        &mut passed,
        "POST /auth/register",
        core.session().has_token()
            && crypto::is_valid_account_id(&account_id)
            && device_id.starts_with('d')
            && recovery_seed_len == 26,
        format!(
            "accountId={account_id}（13 字符 Crockford base32）deviceId={device_id} token=内存；\
             恢复种子已收到（{recovery_seed_len} 字符，不打印）"
        ),
    )?;

    // 4) 挑战登录（app 角色，复用设备密钥；token 被替换；`Core::login()` 无参）。
    let login = run_future(core.login())?;
    ensure(
        &mut passed,
        "POST /auth/challenge + /auth/login",
        matches!(login, LoginOutcome::Authenticated(_)) && core.session().has_token(),
        "设备密钥挑战签名通过，token 已刷新".to_owned(),
    )?;

    // 5) 建 agent（app token）。
    let app_client = ApiClient::new(server.clone(), transport.clone())
        .map_err(|error| format!("创建 app 客户端失败：{error}"))?
        .with_session(core.session().clone());
    let agent = run_future(app_client.create_agent(&pod_core::net::CreateAgentRequest {
        name: "联调助手".to_owned(),
        avatar: None,
        visibility: Some("private".to_owned()),
    }))?;
    ensure(
        &mut passed,
        "POST /agents",
        agent.agent_id.starts_with('a'),
        format!("agentId={} name={}", agent.agent_id, agent.name),
    )?;

    // 6) harness 身份：独立设备 key → app 设备批准 pending → 用自己的 key 登录 → 注册/attach。
    let app_key_id = key_store
        .last_key_id()
        .ok_or_else(|| "注册后 KeyStore 未记录设备密钥 keyId".to_owned())?;
    let app_record = key_store
        .load(&app_key_id)
        .map_err(|error| format!("读取 app 设备密钥失败：{error}"))?
        .ok_or_else(|| "KeyStore 中找不到设备密钥记录".to_owned())?;
    let app_key = DeviceKey::from_record(&app_record)
        .map_err(|error| format!("app 设备密钥记录损坏：{error}"))?;

    // 6a) 为 harness 生成独立设备密钥，创建 pending（role=harness，无密码）。
    let harness_key = DeviceKey::generate();
    let harness_pubkey = harness_key.public_key_base64url();
    let request_at = now_ms();
    let request_canonical =
        build_device_request_message(&account_id, "harness", &harness_pubkey, request_at);
    let request = DeviceRequestCreateRequest {
        account_id: account_id.clone(),
        password: None,
        roles: vec![Role::Harness],
        device: DeviceRegistration {
            pubkey: harness_pubkey.clone(),
            platform: Some("windows".to_owned()),
        },
        proof: RecoveryProof {
            at: request_at,
            signature: harness_key
                .sign(request_canonical.as_bytes())
                .to_base64url(),
        },
    };
    let harness_onboard = ApiClient::new(server.clone(), transport.clone())
        .map_err(|error| format!("创建 harness 入网客户端失败：{error}"))?;
    let pending = run_future(harness_onboard.create_device_request(&request))?;
    ensure(
        &mut passed,
        "POST /auth/device-requests(role=harness)",
        pending.request_id.starts_with("dr")
            && pending.device_id.starts_with('d')
            && pending.device_id != device_id
            && pending.roles.len() == 1
            && pending.roles[0] == Role::Harness
            && pending.fingerprint.len() == 16
            && !pending.request_token.is_empty(),
        format!(
            "requestId={} harnessDeviceId={}（appDeviceId={}）fingerprint={}",
            pending.request_id, pending.device_id, device_id, pending.fingerprint
        ),
    )?;

    // 6b) app 设备拉 pending 列表并批准（app 私钥签 approve canonical）。
    let pending_list = run_future(app_client.list_device_requests())?;
    let request_status = pending_list
        .requests
        .iter()
        .find(|item| item.request_id == pending.request_id)
        .ok_or_else(|| format!("pending 列表缺少 {}", pending.request_id))?;
    ensure(
        &mut passed,
        "GET /auth/device-requests(app pending list)",
        request_status.new_device_pubkey == harness_pubkey
            && request_status.fingerprint == pending.fingerprint
            && request_status.device_id == pending.device_id,
        format!(
            "pending 可见：state={} device={} fingerprint={}",
            request_status.state, request_status.device_id, request_status.fingerprint
        ),
    )?;
    let roles = canonical_roles(
        &request_status
            .roles
            .iter()
            .map(|role| role.as_str().to_owned())
            .collect::<Vec<_>>(),
    )
    .map_err(|error| format!("规范化 pending roles 失败：{error}"))?;
    let approve_at = now_ms();
    let approve_canonical = build_approve_device_message(
        &account_id,
        &pending.request_id,
        &request_status.new_device_pubkey,
        &request_status.fingerprint,
        &roles,
        approve_at,
    );
    let approved = run_future(app_client.approve_device_request(
        &pending.request_id,
        &DeviceRequestApproveRequest {
            at: approve_at,
            signature: app_key.sign(approve_canonical.as_bytes()).to_base64url(),
        },
    ))?;
    ensure(
        &mut passed,
        "POST /auth/device-requests/{id}/approve",
        approved.state == "approved" && approved.device_id == pending.device_id,
        format!(
            "state={} deviceId={} requestId={}",
            approved.state, approved.device_id, approved.request_id
        ),
    )?;

    // 6c) harness 用自己的 requestToken 轮询到 approved，再用自己的 key 登录 role=harness。
    let harness_device_id = wait_for_device_approval(
        &harness_onboard,
        &pending.request_id,
        &pending.request_token,
        options.timeout,
    )?;
    ensure(
        &mut passed,
        "GET /auth/device-requests/{id}(requestToken)",
        harness_device_id == pending.device_id,
        format!("approved harnessDeviceId={harness_device_id}"),
    )?;
    let harness_session = AuthSession::new();
    let harness_client = ApiClient::new(server.clone(), transport.clone())
        .map_err(|error| format!("创建 harness 客户端失败：{error}"))?
        .with_role(Role::Harness)
        .with_session(harness_session.clone());
    let harness_login =
        run_future(harness_client.login(&harness_key, &account_id, &harness_device_id))?;
    harness_session.set(
        TokenRecord::new(
            server.clone(),
            account_id.clone(),
            harness_device_id.clone(),
            harness_key.key_id().clone(),
            Role::Harness,
            harness_login.token.into_string(),
            harness_login.session.server_time,
        )
        .map_err(|error| format!("构造 harness token 记录失败：{error}"))?,
    );
    ensure(
        &mut passed,
        "POST /auth/login(role=harness)",
        harness_session.has_token() && core.session().has_token() && harness_device_id != device_id,
        format!(
            "harness token 与 app token 并存（app={device_id} harness={harness_device_id}，独立 key）"
        ),
    )?;
    let harness = run_future(harness_client.register_harness(
        &pod_core::net::RegisterHarnessRequest {
            harness_type: "dsh".to_owned(),
            name: "联调 harness".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            capabilities: serde_json::json!({
                "markdown": true,
                "voice": false,
                "maxConcurrentTurns": 2,
                "maxTextChars": 4000
            }),
        },
    ))?;
    ensure(
        &mut passed,
        "POST /harnesses",
        harness.harness_id.starts_with('h'),
        format!("harnessId={} online={}", harness.harness_id, harness.online),
    )?;
    let attached = run_future(harness_client.attach_agent(&agent.agent_id))?;
    ensure(
        &mut passed,
        "POST /agents/{id}/attach",
        attached
            .attachment
            .as_ref()
            .is_some_and(|attachment| attachment.status == "attached"),
        format!(
            "agentId={} attachment={:?}",
            attached.agent_id,
            attached
                .attachment
                .as_ref()
                .map(|attachment| { (attachment.harness_id.as_str(), attachment.status.as_str()) })
        ),
    )?;

    // 7) 建 dm_agent 会话（app token）。
    let created = run_future(app_client.create_conversation_dm_agent(&agent.agent_id))?;
    let conversation_id = created.conversation.conversation_id.clone();
    ensure(
        &mut passed,
        "POST /conversations(dm_agent)",
        conversation_id.starts_with('c'),
        format!(
            "conversationId={conversation_id} created={}",
            created.created
        ),
    )?;

    // 8) 结构同步：/sync + /conversations → 本地库登记会话。
    let rev = run_future(core.refresh_sync())?;
    let local = run_future(core.refresh_conversations(50))?;
    ensure(
        &mut passed,
        "GET /sync + GET /conversations",
        local
            .iter()
            .any(|conversation| conversation.conversation_id == conversation_id),
        format!("rev={rev} 本地会话数={}", local.len()),
    )?;

    // 9) 启动 SSE（后台 runtime）并等待 hello/在线。
    let sse_runtime = SseRuntime::start()?;
    core.start_sync_authenticated(&sse_runtime.handle())
        .map_err(|error| format!("启动 SSE 监督器失败：{error}"))?;
    let phase = wait_for_sync_phase(&mut core, options.timeout)?;
    ensure(
        &mut passed,
        "GET /stream（SSE hello）",
        phase.is_connected(),
        format!("sync phase={phase}"),
    )?;

    // 10) app 发消息：乐观 pending → HTTP 结算。
    let client_msg_id = format!("smoke-{}", std::process::id());
    let settled =
        run_future(core.send_message(&conversation_id, "联调消息：你好", &client_msg_id))?;
    ensure(
        &mut passed,
        "app 发消息（乐观→结算）",
        settled.state == MessageState::Synced && settled.seq > 0 && settled.message_id.is_some(),
        format!(
            "seq={} messageId={:?} state={}",
            settled.seq, settled.message_id, settled.state
        ),
    )?;

    // 11) harness 以 agent 身份回消息 → app 侧 `/stream` 应收到 message 帧。
    let agent_client_msg_id = format!("smoke-agent-{}", std::process::id());
    let reply_text = "联调回复：来自 agent（harness role）";
    let reply = run_future(harness_client.send_message(
        &conversation_id,
        &SendMessageRequest {
            client_msg_id: agent_client_msg_id.clone(),
            text: reply_text.to_owned(),
            attachments: Vec::new(),
            mentions: Vec::new(),
            reply_to: None,
            as_agent_id: Some(agent.agent_id.clone()),
        },
    ))?;
    ensure(
        &mut passed,
        "agent 回消息（harness 发送）",
        reply.message.seq > settled.seq,
        format!(
            "seq={} messageId={}",
            reply.message.seq, reply.message.message_id
        ),
    )?;
    let received = wait_for_incoming_message(&mut core, reply_text, options.timeout)?;
    ensure(
        &mut passed,
        "/stream 收到 message",
        !received.is_empty(),
        format!("事件泵落库 MessageAppended：messageId={received}"),
    )?;

    // 12) 本地窗口分页 + 刷新会话列表（服务端权威 lastSeq/预览）。
    let page = core
        .messages_page(&conversation_id, pod_core::db::MessageAnchor::Latest, 50)
        .map_err(|error| format!("本地消息分页失败：{error}"))?;
    ensure(
        &mut passed,
        "本地窗口分页（messages_page）",
        page.messages.len() >= 2
            && page
                .messages
                .iter()
                .any(|message| message.text == reply_text),
        format!(
            "窗口 {} 条 · lastSeq={} · hasMore={}",
            page.messages.len(),
            page.last_seq,
            page.has_more
        ),
    )?;
    let conversations = run_future(core.refresh_conversations(50))?;
    let conversation = conversations
        .iter()
        .find(|item| item.conversation_id == conversation_id)
        .ok_or_else(|| "刷新后本地列表缺少该会话".to_owned())?;
    ensure(
        &mut passed,
        "刷新会话列表",
        conversation.last_seq >= reply.message.seq
            && conversation
                .last_preview
                .as_deref()
                .is_some_and(|preview| preview.contains("联调回复")),
        format!(
            "lastSeq={} preview={:?} unread={}",
            conversation.last_seq, conversation.last_preview, conversation.unread_count
        ),
    )?;

    // 12b) 上滑历史前插分页（P2-D）：`beforeSeq` 取更早一页。
    let earlier = core
        .messages_before(&conversation_id, reply.message.seq, 50)
        .map_err(|error| format!("更早一页分页失败：{error}"))?;
    ensure(
        &mut passed,
        "更早一页分页（messages_before）",
        !earlier.messages.is_empty()
            && earlier
                .messages
                .iter()
                .all(|message| message.seq < reply.message.seq),
        format!(
            "更早 {} 条 · headSeq={:?} · hasMore={}",
            earlier.messages.len(),
            earlier.head_seq,
            earlier.has_more
        ),
    )?;

    // 13) 上报已读（本地推进 + POST /conversations/{id}/read）。
    let latest_seq = page
        .messages
        .iter()
        .map(|message| message.seq)
        .max()
        .unwrap_or(conversation.last_seq)
        .max(conversation.last_seq);
    run_future(core.report_read(&conversation_id, latest_seq))?;
    let conversations = run_future(core.refresh_conversations(50))?;
    let unread = conversations
        .iter()
        .find(|item| item.conversation_id == conversation_id)
        .map_or(-1, |item| item.unread_count);
    ensure(
        &mut passed,
        "POST /conversations/{id}/read（已读上报）",
        unread == 0,
        format!("readSeq={latest_seq} 服务端 unread={unread}"),
    )?;

    // 13b) 找回闭环（v0.4 §3.3）：accountId 不变、deviceId/token/恢复种子换新；
    //      旧种子立即失效（401 invalid_credentials）；分组/小写输入应被接受（忽略分隔符）。
    let grouped_seed = format_recovery_code(&recovery_seed).to_lowercase();
    let recovered = run_future(core.recover(&grouped_seed, RECOVERED_PASSWORD))?;
    let new_device_id = recovered.session.device_id.clone();
    let new_recovery_seed = recovered
        .recovery_seed
        .as_ref()
        .map(|seed| seed.display())
        .ok_or_else(|| "找回结果缺少新恢复种子".to_owned())?;
    let recovered_account_id = recovered.session.account_id.clone();
    ensure(
        &mut passed,
        "POST /auth/recover（找回闭环）",
        recovered_account_id == account_id
            && new_device_id != device_id
            && new_recovery_seed != recovery_seed
            && core.session().has_token()
            && crypto::is_valid_account_id(&recovered_account_id),
        format!(
            "accountId 不变={recovered_account_id}；新 deviceId={new_device_id}（旧 {device_id}）；\
             新恢复种子已收到（不打印）；旧设备密钥已由 core 删除"
        ),
    )?;
    // 旧恢复码立即失效：再找回一次必须 401 invalid_credentials（本地状态不变）。
    let stale = run_future_raw(core.recover(&recovery_seed, RECOVERED_PASSWORD))?;
    let stale_ok = matches!(
        stale,
        Err(CoreError::Protocol {
            status: 401,
            ref code,
            ..
        }) if code == pod_core::protocol::errors::codes::INVALID_CREDENTIALS
    );
    ensure(
        &mut passed,
        "旧恢复种子失效",
        stale_ok && core.session().has_token(),
        "旧码 → 401 invalid_credentials；本地 token 未被清除".to_owned(),
    )?;

    // 14) 登出：清 token、保留设备密钥（下次同进程可免密挑战登录）。
    core.stop_sync();
    run_future(core.logout())?;
    ensure(
        &mut passed,
        "POST /auth/logout（清 token）",
        !core.session().has_token() && key_store.len() >= 1,
        format!(
            "token 已清；KeyStore 保留 {} 条设备密钥记录",
            key_store.len()
        ),
    )?;

    // 15) 收尾：停内核、停 SSE runtime（drop 时 join 后台线程）。
    let stop = core.stop();
    drop(sse_runtime);
    stop.map_err(|error| format!("Core::stop 失败：{error}"))?;

    say(&format!("[smoke] 全部断言通过：{passed}/{passed}，0 失败"));
    Ok(())
}

/// 在临时 current-thread runtime 上执行一个 `Result` future（业务错误转可读文案）。
fn run_future<T, F>(future: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, CoreError>>,
{
    run_future_raw(future)?.map_err(|error| format!("网络请求失败：{error}"))
}

/// 同上但**保留 `CoreError`**（需要按错误码断言的联调步骤用，如旧找回码 401）。
fn run_future_raw<T, F>(future: F) -> Result<Result<T, CoreError>, String>
where
    F: std::future::Future<Output = Result<T, CoreError>>,
{
    net_runtime::blocking(future).map_err(|error| format!("启动网络 runtime 失败：{error}"))
}

/// 断言：成功打印 `[ok]` 并计数；失败返回可读错误。
fn ensure(passed: &mut usize, name: &str, condition: bool, detail: String) -> Result<(), String> {
    *passed += 1;
    if condition {
        say(&format!("[ok {passed}] {name}：{detail}"));
        Ok(())
    } else {
        Err(format!("断言失败：{name} → {detail}"))
    }
}

/// 当前 Unix 毫秒时间（pending/proof/approve canonical 用）。
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// 轮询 pending 直到 approved；rejected/expired/invalidated 立即失败。
fn wait_for_device_approval(
    client: &ApiClient,
    request_id: &str,
    request_token: &str,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let mut last_state;
    loop {
        match net_runtime::blocking(client.poll_device_request(request_id, request_token)) {
            Ok(Ok(status)) => {
                last_state = status.state.clone();
                match status.state.as_str() {
                    "approved" => return Ok(status.device_id),
                    "rejected" | "expired" | "invalidated" => {
                        return Err(format!(
                            "pending {request_id} 进入终态 {last_state}，无法完成 harness 登录"
                        ));
                    }
                    _ => {}
                }
            }
            Ok(Err(error)) => return Err(format!("轮询 pending 失败：{error}")),
            Err(error) => return Err(format!("运行 pending 轮询失败：{error}")),
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "等待 pending approved 超时（{}s）：requestId={request_id} state={last_state}",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 轮询 `GET /info` 直到服务端就绪（连接类错误重试；协议不符立即失败）。
fn wait_for_info(
    client: &ApiClient,
    timeout: Duration,
) -> Result<pod_core::net::InfoResponse, String> {
    let deadline = Instant::now() + timeout;
    let mut last_error;
    loop {
        match net_runtime::blocking(client.get_info()) {
            Ok(Ok(info)) => return Ok(info),
            Ok(Err(CoreError::VersionMismatch { expected, got })) => {
                return Err(format!(
                    "服务端协议版本不符：期望 protocol={expected}，实际 {got}"
                ));
            }
            Ok(Err(error)) => last_error = error.to_string(),
            Err(error) => last_error = error,
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "等待服务端 /info 超时（{}s）：{last_error}",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 轮询事件泵直到 SSE 进入可实时收发阶段。
///
/// 以 `Event::ConnectionChanged` 为准（SSE 阶段事件是内核对外唯一权威出口；
/// `SyncHandle::status()` 的 `phase` 在 hello 成功后不一定被刷新，GUI 同样用事件驱动）。
fn wait_for_sync_phase(core: &mut Core, timeout: Duration) -> Result<SyncPhase, String> {
    let verbose = std::env::var_os("POD_SMOKE_VERBOSE").is_some();
    let deadline = Instant::now() + timeout;
    let mut observed = SyncPhase::Offline;
    let mut events_seen = 0_usize;
    loop {
        core.apply_pending_sync_events()
            .map_err(|error| format!("应用同步事件失败：{error}"))?;
        for event in core.poll_events(256) {
            events_seen = events_seen.saturating_add(1);
            if verbose {
                say(&format!("[smoke][event] {event:?}"));
            }
            match event {
                Event::ConnectionChanged { phase, .. } => {
                    observed = phase;
                    if verbose {
                        say(&format!("[smoke][sync] phase={phase}"));
                    }
                }
                Event::Closed { reason, .. } => {
                    return Err(format!("SSE 被服务端关闭：{reason}"));
                }
                Event::AuthRequired { reason } => {
                    return Err(format!("SSE 认证失败：{reason}"));
                }
                _ => {}
            }
        }
        if observed.is_connected() {
            return Ok(observed);
        }
        if observed.is_terminal() {
            return Err("SSE 进入 terminal（不可重连）阶段".to_owned());
        }
        if Instant::now() >= deadline {
            let status = core.sync_status();
            return Err(format!(
                "等待 SSE 在线超时（{}s）：phase={observed} status_phase={} hello_failures={} last_error={:?} events={events_seen}",
                timeout.as_secs(),
                status.phase,
                status.hello_failures,
                status.last_error
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 轮询事件泵直到收到指定正文的入站消息（验证 `/stream` 的 `message` 帧已落库）。
fn wait_for_incoming_message(
    core: &mut Core,
    text: &str,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    loop {
        // 同步事件应用后同时进入主队列，统一从 `poll_events` 消费（避免重复处理）。
        core.apply_pending_sync_events()
            .map_err(|error| format!("应用同步事件失败：{error}"))?;
        for event in core.poll_events(256) {
            if let Event::MessageAppended { message, .. } | Event::MessageUpdated { message, .. } =
                event
                && message.text == text
            {
                return Ok(message.message_id.clone().unwrap_or_default());
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "等待 /stream message 帧超时（{}s）：{text}",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// HTTP 设置（8s 超时；与 GUI 一致）。
fn http_settings() -> HttpSettings {
    HttpSettings {
        connect_timeout: Duration::from_secs(4),
        request_timeout: Some(Duration::from_secs(HTTP_TIMEOUT_SECONDS)),
        ..HttpSettings::default()
    }
}
