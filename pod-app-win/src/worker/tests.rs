//! worker 单测（内存库 + 注入传输，不联网）：按主题拆分到子模块，测试夹具在本模块。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

use pod_core::crypto::KeyStoreError;
use pod_core::error::CoreError;
use pod_core::net::{BoxFuture, HttpMethod, HttpRequest, HttpResponse};
use pod_core::protocol::frames::DeviceRequestEvent;
use pod_core::protocol::types::Role;
use pod_core::sync::SyncEvent;

use crate::keystore::MemoryVault;
use crate::view;

use super::*;

// 按主题拆分的测试子模块（仅 test 构建）。
mod agents;
mod attachment_cleanup;
mod attachments;
mod auth;
mod conversations;
mod device_request;
mod downloads;
mod enrollment;
mod groups;
mod messages;
mod moments;
mod older_messages;
mod profile;
mod reconcile;
mod session_epoch;
mod state;
mod sync_maintenance;
mod trust;
mod uploads;

/// 预置「延迟 + 响应」脚本的假传输（模拟网络/慢网/超时；全程不联网）。
struct ScriptTransport {
    script: Mutex<VecDeque<(Duration, Result<HttpResponse, CoreError>)>>,
    /// 流式附件下载脚本（`execute_with_download_progress` 专用；分块 + 块间延迟）。
    download_script: Mutex<VecDeque<StreamingDownload>>,
    requests: Mutex<Vec<String>>,
    /// 请求方法（与 `requests` 同序；断言 DELETE/POST/PATCH 等方法用）。
    methods: Mutex<Vec<HttpMethod>>,
    /// 请求体（与 `requests` 同序；断言上送字段用，如「注册 body 无 username」）。
    bodies: Mutex<Vec<Option<Vec<u8>>>>,
    /// 上传请求的 X-Upload-Id（仅记录带该头的请求；task-54 key 复用/跨重启回归）。
    upload_keys: Mutex<Vec<String>>,
}

/// 流式附件响应：每次推进一块字节，块间 `delay` 睡眠（可被 cancel 丢弃 future 中止）。
struct StreamingDownload {
    chunks: Vec<Vec<u8>>,
    delay: Duration,
    total: Option<u64>,
}

impl ScriptTransport {
    fn new() -> Self {
        Self {
            script: Mutex::new(VecDeque::new()),
            download_script: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            methods: Mutex::new(Vec::new()),
            bodies: Mutex::new(Vec::new()),
            upload_keys: Mutex::new(Vec::new()),
        }
    }

    fn respond_ok(&self, body: serde_json::Value) {
        self.respond_ok_after(Duration::ZERO, body);
    }

    fn respond_ok_after(&self, delay: Duration, body: serde_json::Value) {
        let mut value = match body {
            serde_json::Value::Object(map) => serde_json::Value::Object(map),
            other => {
                let mut map = serde_json::Map::new();
                map.insert("data".to_owned(), other);
                serde_json::Value::Object(map)
            }
        };
        if let serde_json::Value::Object(map) = &mut value {
            map.insert("ok".to_owned(), serde_json::Value::Bool(true));
        }
        self.push(
            delay,
            Ok(HttpResponse {
                status: 200,
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                body: serde_json::to_vec(&value).unwrap_or_default(),
            }),
        );
    }

    fn respond_error(&self, status: u16, code: &str, message: &str) {
        self.respond_error_body(
            status,
            serde_json::json!({"ok": false, "code": code, "message": message}),
        );
    }

    /// 带 `details` 的错误信封（如 429 `too_many_attempts` + `retryAfterMs`）。
    fn respond_error_details(
        &self,
        status: u16,
        code: &str,
        message: &str,
        details: serde_json::Value,
    ) {
        self.respond_error_body(
            status,
            serde_json::json!({"ok": false, "code": code, "message": message, "details": details}),
        );
    }

    fn respond_error_body(&self, status: u16, body: serde_json::Value) {
        self.push(
            Duration::ZERO,
            Ok(HttpResponse {
                status,
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                body: serde_json::to_vec(&body).unwrap_or_default(),
            }),
        );
    }

    /// 裸字节响应（附件下载：`GET /attachments/{id}` 返回图片字节）。
    fn respond_bytes(&self, body: Vec<u8>) {
        self.respond_bytes_after(Duration::ZERO, body);
    }

    /// 延迟 `delay` 后返回裸字节响应（慢网附件测试用；下载在后台线程，不阻塞 worker）。
    fn respond_bytes_after(&self, delay: Duration, body: Vec<u8>) {
        self.push(
            delay,
            Ok(HttpResponse {
                status: 200,
                headers: vec![("content-type".to_owned(), "image/png".to_owned())],
                body,
            }),
        );
    }

    /// 流式附件响应：按 `chunks` 逐块返回，块间 `delay`；`Content-Length` 为总字节。
    fn respond_download_chunks(&self, chunks: Vec<Vec<u8>>, delay: Duration) {
        let total: u64 = chunks.iter().map(|chunk| chunk.len() as u64).sum();
        lock(&self.download_script).push_back(StreamingDownload {
            chunks,
            delay,
            total: Some(total),
        });
    }

    /// 延迟 `delay` 后返回错误信封（慢网失败 / 慢 401 测试用）。
    fn respond_error_after(&self, delay: Duration, status: u16, code: &str, message: &str) {
        let body = serde_json::json!({"ok": false, "code": code, "message": message});
        self.push(
            delay,
            Ok(HttpResponse {
                status,
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                body: serde_json::to_vec(&body).unwrap_or_default(),
            }),
        );
    }

    fn push(&self, delay: Duration, result: Result<HttpResponse, CoreError>) {
        lock(&self.script).push_back((delay, result));
    }

    fn pending(&self) -> usize {
        lock(&self.script).len()
    }

    fn urls(&self) -> Vec<String> {
        lock(&self.requests).clone()
    }

    /// 全部上传请求的 X-Upload-Id（按请求发生顺序；重试/重启回归用）。
    fn upload_keys(&self) -> Vec<String> {
        lock(&self.upload_keys).clone()
    }

    /// 全部请求方法（与 `urls()` 同序）。
    fn methods(&self) -> Vec<HttpMethod> {
        lock(&self.methods).clone()
    }

    /// 全部请求体（与 `urls()` 同序；`None` = 无 body）。
    fn bodies(&self) -> Vec<Option<Vec<u8>>> {
        lock(&self.bodies).clone()
    }

    /// 某 URL 后缀对应的请求体（JSON 解析；找不到返回 `None`）。
    fn json_body_for(&self, url_suffix: &str) -> Option<serde_json::Value> {
        let urls = self.urls();
        let bodies = self.bodies();
        let index = urls.iter().position(|url| url.ends_with(url_suffix))?;
        let body = bodies.get(index)?.as_ref()?;
        serde_json::from_slice(body).ok()
    }
}

impl HttpTransport for ScriptTransport {
    fn execute<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, CoreError>> {
        if let Some(upload_id) = request.header("X-Upload-Id") {
            lock(&self.upload_keys).push(upload_id.to_owned());
        }
        lock(&self.requests).push(request.url.clone());
        lock(&self.methods).push(request.method);
        lock(&self.bodies).push(request.body.clone());
        let next = lock(&self.script).pop_front();
        Box::pin(async move {
            match next {
                Some((delay, result)) => {
                    tokio::time::sleep(delay).await;
                    result
                }
                None => Err(CoreError::Internal {
                    incident_id: "script-transport-empty".to_owned(),
                }),
            }
        })
    }

    fn execute_with_download_progress<'a>(
        &'a self,
        request: HttpRequest,
        progress: &'a (dyn Fn(u64, Option<u64>) + Send + Sync),
    ) -> BoxFuture<'a, Result<HttpResponse, CoreError>> {
        let next = lock(&self.download_script).pop_front();
        if let Some(stream) = next {
            lock(&self.requests).push(request.url.clone());
            lock(&self.methods).push(request.method);
            lock(&self.bodies).push(request.body);
            let StreamingDownload {
                chunks,
                delay,
                total,
            } = stream;
            Box::pin(async move {
                progress(0, total);
                let mut body = Vec::new();
                let mut received = 0_u64;
                for chunk in chunks {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    received = received.saturating_add(chunk.len() as u64);
                    body.extend_from_slice(&chunk);
                    progress(received, total);
                }
                Ok(HttpResponse {
                    status: 200,
                    headers: vec![(
                        "content-type".to_owned(),
                        "application/octet-stream".to_owned(),
                    )],
                    body,
                })
            })
        } else {
            let future = <Self as HttpTransport>::execute(self, request);
            Box::pin(async move {
                let response = future.await?;
                let total = response.body.len() as u64;
                progress(total, Some(total));
                Ok(response)
            })
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

const INFO_JSON: &str =
    r#"{"protocol":4,"name":"pod","version":"0.2.0","registrationMode":"code"}"#;

fn info_json() -> serde_json::Value {
    serde_json::from_str(INFO_JSON).expect("info fixture")
}

/// 账号 v2：13 字符 Crockford base32 accountId；响应里旧 `username` 字段容忍但不再读取。
const ACCOUNT_ID: &str = "acc0000000001";
/// 测试用恢复种子（26 字符分组展示形态）。
const RECOVERY_CODE: &str = "000g4-0r40m-30e20-9185g-r38e1w";
/// 第二个合法恢复种子（用于断言新旧不同）。
const NEW_RECOVERY_CODE: &str = "000g4-0r40m-30e20-9185g-r38e2c";

fn register_json() -> serde_json::Value {
    serde_json::json!({
        "accountId": ACCOUNT_ID,
        "deviceId": "d1",
        "role": "app",
        // 43 字符 base64url（草案 §2.4：token 明文长度固定，内核会校验）。
        "token": "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
        "account": {"accountId": ACCOUNT_ID, "nickname": "新用户"},
        "serverTime": 1_766_580_000_000_i64,
        "recoveryCode": RECOVERY_CODE
    })
}

/// 找回响应（与注册同构）：新 deviceId / 新 token / 新恢复码，accountId 不变。
fn recover_json() -> serde_json::Value {
    serde_json::json!({
        "accountId": ACCOUNT_ID,
        "deviceId": "d2",
        "role": "app",
        // 43 字符 base64url（草案 §2.4：token 明文长度固定，内核会校验）。
        "token": "BAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
        "account": {"accountId": ACCOUNT_ID, "nickname": "新用户"},
        "serverTime": 1_766_580_060_000_i64,
        "recoveryCode": NEW_RECOVERY_CODE
    })
}

fn sync_doc_json() -> serde_json::Value {
    serde_json::json!({
        "rev": 2,
        "doc": {
            "rev": 2,
            "conversations": [{
                "conversationId": "c1",
                "type": "dm_agent",
                "title": "助手",
                "lastSeq": 0
            }]
        }
    })
}

fn send_json(seq: i64) -> serde_json::Value {
    serde_json::json!({
        "duplicate": false,
        "message": {
            "messageId": format!("m{seq}"),
            "conversationId": "c1",
            "seq": seq,
            "sender": {"kind": "account", "id": ACCOUNT_ID, "name": "我"},
            "text": "你好",
            "at": 1_766_580_000_000_i64,
            "attachments": [],
            "mentions": []
        }
    })
}

fn challenge_json() -> serde_json::Value {
    serde_json::json!({
        "accountId": ACCOUNT_ID,
        "nonce": "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA",
        "at": 1_766_580_000_000_i64,
        "expiresAt": 1_766_580_120_000_i64
    })
}

/// 内存密钥端口 → 端口 trait 对象（返回位置做 unsizing 强制转换）。
fn dyn_vault(vault: &Arc<MemoryVault>) -> Arc<dyn KeyVault> {
    let cloned: Arc<MemoryVault> = Arc::clone(vault);
    cloned
}

/// 启动 worker 并返回句柄 + 假传输（测试配置：短超时、快心跳；内存密钥端口）。
fn spawn_worker(transport: Arc<ScriptTransport>, timeout: Duration) -> WorkerHandle {
    spawn_worker_with_vault(transport, timeout, Arc::new(MemoryVault::new()))
}

/// 注入自定义密钥端口的 worker（自动登录/DPAPI 降级测试用）。
fn spawn_worker_with_vault(
    transport: Arc<ScriptTransport>,
    timeout: Duration,
    vault: Arc<MemoryVault>,
) -> WorkerHandle {
    let mut config = WorkerConfig::in_memory(transport);
    config.command_timeout = timeout;
    config.tick = Duration::from_millis(5);
    config.cancel_poll = Duration::from_millis(5);
    // 新设备入网轮询在测试里加速到 10ms（生产默认 2s；每个用例可再覆盖）。
    config.enrollment_poll = Duration::from_millis(10);
    config.key_vault = dyn_vault(&vault);
    WorkerHandle::spawn(config).expect("worker 启动")
}

/// 磁盘库 worker（重启后仍保留本地身份；vault 可跨 worker 共享）。
fn spawn_persistent_worker(
    transport: Arc<ScriptTransport>,
    data_dir: PathBuf,
    vault: Arc<MemoryVault>,
) -> WorkerHandle {
    let mut config = WorkerConfig::production(data_dir);
    config.transport = Some(transport);
    config.start_sse = false;
    config.command_timeout = Duration::from_secs(2);
    config.tick = Duration::from_millis(5);
    config.cancel_poll = Duration::from_millis(5);
    config.enrollment_poll = Duration::from_millis(10);
    config.key_vault = dyn_vault(&vault);
    WorkerHandle::spawn(config).expect("worker 启动")
}

/// 附件测试专用：临时数据目录 + 临时保存目录（**不写真实 Downloads**）。
fn spawn_worker_with_dirs(
    transport: Arc<ScriptTransport>,
    data_dir: PathBuf,
    save_dir: PathBuf,
) -> WorkerHandle {
    spawn_worker_with_dirs_epoch(transport, data_dir, save_dir, Arc::new(AtomicU64::new(0)))
}

/// 附件异步测试专用：同上 + 与 UI 共享的缓存代次（`WorkerConfig::download_epoch`）。
fn spawn_worker_with_dirs_epoch(
    transport: Arc<ScriptTransport>,
    data_dir: PathBuf,
    save_dir: PathBuf,
    download_epoch: Arc<AtomicU64>,
) -> WorkerHandle {
    let mut config = WorkerConfig::in_memory(transport);
    config.data_dir = data_dir;
    config.attachment_save_dir = Some(save_dir);
    config.command_timeout = Duration::from_secs(2);
    config.tick = Duration::from_millis(5);
    config.cancel_poll = Duration::from_millis(5);
    config = config.with_download_epoch(download_epoch);
    WorkerHandle::spawn(config).expect("worker 启动")
}

/// 轮询等待某个条件成立（测试里等后台下载线程起跑 / 结果落地；非生产代码）。
fn wait_until(timeout: Duration, what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        assert!(Instant::now() < deadline, "等待超时：{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// 非阻塞排空 `WorkerHandle` 的事件通道（用于丢弃登录收尾等残留事件，再断言命令产生的事件）。
fn drain_handle_events(handle: &WorkerHandle) -> Vec<WorkerEvent> {
    let mut events = Vec::new();
    while let Ok(envelope) = handle.events.try_recv() {
        events.push(envelope.event);
    }
    events
}

/// 唯一临时目录（测试结束删除；不污染系统临时目录）。
fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    std::env::temp_dir().join(format!(
        "pod-app-win-worker-{tag}-{}-{nanos}",
        std::process::id()
    ))
}

/// 收事件直到 `predicate` 命中或超时（超时 panic 并打印已收事件）。
fn wait_event(
    handle: &WorkerHandle,
    timeout: Duration,
    mut predicate: impl FnMut(&WorkerEvent) -> bool,
) -> Vec<WorkerEvent> {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "等待事件超时；已收到：{seen:?}");
        match handle.events.recv_timeout(remaining) {
            Ok(envelope) => {
                let event = envelope.event;
                let hit = predicate(&event);
                seen.push(event);
                if hit {
                    return seen;
                }
            }
            Err(error) => panic!("等待事件失败：{error}；已收到：{seen:?}"),
        }
    }
}

fn login_request(register: bool) -> LoginRequest {
    LoginRequest {
        server: "http://127.0.0.1:8800".to_owned(),
        account_id: ACCOUNT_ID.to_owned(),
        password: "correct-horse-9".to_owned(),
        nickname: "新用户".to_owned(),
        invite_code: String::new(),
        register,
    }
}

fn is_authenticated(events: &[WorkerEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, WorkerEvent::Authenticated(_)))
}

/// 自动登录请求（与 `settings.json` v2 `session` 记录同形；账号 v2 无 username）。
fn auto_login_request() -> AutoLoginRequest {
    AutoLoginRequest {
        account_id: ACCOUNT_ID.to_owned(),
        device_id: "d1".to_owned(),
        server_url: "http://127.0.0.1:8800".to_owned(),
    }
}

fn is_state(events: &[WorkerEvent], target: ConnState) -> bool {
    events
        .iter()
        .any(|event| matches!(event, WorkerEvent::State { state, .. } if *state == target))
}

/// 完成登录（注册分支）+ 一次结构同步；返回事件序列。
///
/// 等到 `Conversations` 快照（`run_sync` 里最后一条事件）为止，确保 `Synced`/在线状态
/// 都已在序列中。
fn login_and_sync(handle: &WorkerHandle, transport: &ScriptTransport) -> Vec<WorkerEvent> {
    transport.respond_ok(info_json());
    transport.respond_ok(register_json());
    transport.respond_ok(sync_doc_json());
    transport.respond_ok(serde_json::json!({"conversations": []}));
    handle
        .command(UiCommand::Login(login_request(true)))
        .expect("入队登录");
    wait_event(handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Conversations(_))
    })
}

// ======================================================================
// 直接驱动 Worker（不 spawn 线程 / 不启动 GUI）的共享夹具
// ======================================================================

/// 构造一个未 spawn 的 `Worker`（内存库 + 注入传输 + 内存密钥端口）与事件接收端。
///
/// 供 `sync_maintenance` / `reconcile` / `device_request` / `downloads` 等直接驱动 `Worker`
/// 内部方法的测试共用（会启动后台下载线程；不启动 worker 主循环）。
fn manual_worker(transport: Arc<ScriptTransport>) -> (Worker, Receiver<WorkerEventEnvelope>) {
    let mut config = WorkerConfig::in_memory(transport);
    config.tick = Duration::from_millis(5);
    config.cancel_poll = Duration::from_millis(5);
    config.enrollment_poll = Duration::from_millis(10);
    // 测试退避缩短（生产由 core SyncSchedulerConfig 默认 500ms/1s）：in_memory 用 1ms/2ms。
    config.backfill_max_attempts = 3;
    config.backfill_backoff = [Duration::from_millis(1), Duration::from_millis(2)];
    let (tx, rx) = mpsc::channel();
    let signal = Arc::new(WorkerSignal::default());
    let worker = Worker::new(config, tx, signal).expect("构造 Worker");
    (worker, rx)
}

/// 非阻塞排空当前已投递的 `WorkerEvent`。
fn drain_events(rx: &Receiver<WorkerEventEnvelope>) -> Vec<WorkerEvent> {
    let mut events = Vec::new();
    while let Ok(envelope) = rx.try_recv() {
        events.push(envelope.event);
    }
    events
}

/// 直接驱动 `manual_worker` 时（没有 run 主循环）：反复 poll 异步网络任务（FLOW-PERF-01），
/// 直到 predicate 成立（带超时）。
fn pump_net_until(worker: &mut Worker, timeout: Duration, mut done: impl FnMut(&Worker) -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        worker.poll_net_jobs();
        if done(worker) {
            return;
        }
        assert!(Instant::now() < deadline, "等待异步网络任务超时");
        thread::sleep(Duration::from_millis(2));
    }
}

/// 直接调 `handle_login`（注册分支）+ 首次同步（相当于 `login_and_sync`，但不 spawn 线程）。
fn login_worker(
    worker: &mut Worker,
    transport: &ScriptTransport,
    rx: &Receiver<WorkerEventEnvelope>,
) {
    transport.respond_ok(info_json());
    transport.respond_ok(register_json());
    transport.respond_ok(sync_doc_json());
    transport.respond_ok(serde_json::json!({"conversations": []}));
    worker.handle_login(login_request(true), LoginMode::Manual);
    // FLOW-PERF-01：首次结构同步现在是异步网络任务（结果要 poll 回 worker）；等它完成。
    pump_net_until(worker, Duration::from_secs(5), |worker| {
        !worker.sync_in_flight
    });
    let events = drain_events(rx);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Authenticated(_))),
        "准备阶段应已登录：{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Conversations(_))),
        "准备阶段应已有会话快照：{events:?}"
    );
    assert_eq!(transport.pending(), 0, "准备阶段脚本应全部消费");
}

/// 构造一条 `SyncEvent::DeviceRequest`（经 core 公共 `apply_sync_event` 入队，等同 SSE 帧路径）。
fn device_request_sync_event(
    request_id: &str,
    event: DeviceRequestEvent,
    state: &str,
) -> SyncEvent {
    SyncEvent::DeviceRequest {
        event,
        request_id: request_id.to_owned(),
        state: state.to_owned(),
        device_id: "d2".to_owned(),
        new_device_pubkey: "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8".to_owned(),
        fingerprint: "a1b2c3d4e5f67890".to_owned(),
        roles: vec![Role::App, Role::Harness],
        expires_at: 1_766_580_600_000,
        server_time: 1_766_580_000_000,
    }
}
