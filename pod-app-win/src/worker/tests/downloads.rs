//! M4 §2.2 附件异步下载 host 侧测试：
//! - 慢/挂起传输不阻塞 worker 命令与 `pump_core_events`（下载挂起时仍处理 `/agents`、转发设备请求）；
//! - 缓存代次（`WorkerConfig::download_epoch`）过期、登出、认证代次过期 → 旧结果静默丢弃（不写缓存/不发事件）；
//! - 401 当前代次 → `finish_attachment_download_error` 统一出口（清 token → LoggedOut）并 emit 既有 `AttachmentFailed`；
//! - 保存/下载事件与旧路径一致：未缓存 Save → `AttachmentSaved`（不额外 Ready）；缓存命中同步 `AttachmentReady` 不联网。

use super::*;

use pod_core::runtime::{DownloadClass, SubscribeOrigin};

const PNG_ID: &str = "0123456789abcdef0123456789abcdef";
const OTHER_ID: &str = "11111111111111111111111111111111";
const ERROR_ID: &str = "22222222222222222222222222222222";

/// 直接驱动 `Worker` 的专用夹具：独立临时 data_dir / save_dir（不污染共享临时目录）。
fn manual_worker_with_dirs(
    transport: Arc<ScriptTransport>,
    data_dir: PathBuf,
    save_dir: PathBuf,
) -> (Worker, Receiver<WorkerEventEnvelope>) {
    let mut config = WorkerConfig::in_memory(transport);
    config.data_dir = data_dir;
    config.attachment_save_dir = Some(save_dir);
    config.tick = Duration::from_millis(5);
    config.cancel_poll = Duration::from_millis(5);
    config.enrollment_poll = Duration::from_millis(10);
    let (tx, rx) = mpsc::channel();
    let signal = Arc::new(WorkerSignal::default());
    let worker = Worker::new(config, tx, signal).expect("构造 Worker");
    (worker, rx)
}

/// worker 的网络 runtime 必须是 multi-thread：同 runtime 的下载 task 才能在 worker 线程
/// 阻塞 `recv_timeout` 时继续被 poll（256KiB 首开超时根因，见 worker-network-runtime.md）。
#[test]
fn worker_net_runtime_is_multi_thread_for_shared_downloads() {
    let transport = Arc::new(ScriptTransport::new());
    let data_dir = unique_temp_dir("downloads-runtime-data");
    let save_dir = unique_temp_dir("downloads-runtime-save");
    let (worker, _events) = manual_worker_with_dirs(transport, data_dir, save_dir);
    assert_eq!(
        worker.net.handle().runtime_flavor(),
        tokio::runtime::RuntimeFlavor::MultiThread,
        "worker 网络 runtime 应为 multi-thread，下载 task 才能与其共用 reqwest 连接池"
    );
}

/// 断言事件里没有任何「附件下载结果已落地」的痕迹（成功/失败/网络 Notice）。
fn assert_no_attachment_outcome(events: &[WorkerEvent], context: &str) {
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentReady { .. } | WorkerEvent::AttachmentFailed { .. }
        )),
        "{context}：过期下载结果不得 emit Ready/Failed：{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::Notice(text) if text.contains("附件") || text.contains("net.attachment")
        )),
        "{context}：过期下载结果不得 emit 附件 Notice：{events:?}"
    );
}

/// 慢附件下载挂起（500ms）时，worker 仍立刻处理 `RefreshAgents` 命令（旧同步实现会停泵 500ms）；
/// 慢下载随后正常完成 → `AttachmentReady` + 缓存落盘。
#[test]
fn slow_attachment_download_does_not_block_worker_commands() {
    let data_dir = unique_temp_dir("downloads-async-data");
    let save_dir = unique_temp_dir("downloads-async-save");
    let transport = Arc::new(ScriptTransport::new());
    let mut handle =
        spawn_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_and_sync(&handle, &transport);

    let png = crate::attachments::tiny_png_bytes();
    // 慢附件响应在前（500ms 后才返回 PNG），随后是普通的 GET /agents 响应。
    transport.respond_bytes_after(Duration::from_millis(500), png.clone());
    transport.respond_ok(serde_json::json!({"agents": []}));

    handle
        .command(UiCommand::DownloadAttachment {
            file_id: PNG_ID.to_owned(),
            origin: pod_core::runtime::SubscribeOrigin::Explicit,
        })
        .expect("入队下载");
    wait_until(
        Duration::from_secs(2),
        "后台下载线程已发起 GET /attachments",
        || {
            transport
                .urls()
                .iter()
                .any(|url| url.ends_with(&format!("/attachments/{PNG_ID}")))
        },
    );

    // 下载挂起中：普通命令必须立即被 worker 处理，且不能等到附件返回。
    let command_started = Instant::now();
    handle
        .command(UiCommand::RefreshAgents)
        .expect("入队刷新 agent");
    let events = wait_event(&handle, Duration::from_secs(3), |event| {
        matches!(event, WorkerEvent::Agents(_))
    });
    let waited = command_started.elapsed();
    assert!(
        waited < Duration::from_millis(350),
        "慢下载挂起时 RefreshAgents 应立即被处理（实际等待 {waited:?}；旧同步路径需 500ms）"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::AttachmentReady { .. })),
        "Agents 快照应先于慢附件完成到达（否则 worker 被下载阻塞）：{events:?}"
    );

    // 慢附件随后正常完成：AttachmentReady + 写缓存。
    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::AttachmentReady { file_id, .. } if file_id == PNG_ID),
    );
    let image = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::AttachmentReady { file_id, image } if file_id == PNG_ID => {
                Some(image.clone())
            }
            _ => None,
        })
        .expect("慢下载完成后应有 AttachmentReady");
    assert_eq!((image.width, image.height), (2, 2));
    let cache_dir = pod_core::runtime::attachments_cache_dir(&data_dir);
    assert!(
        cache_dir.join(PNG_ID).exists(),
        "慢下载结果应原子写缓存：{}",
        cache_dir.join(PNG_ID).display()
    );

    // 请求顺序：附件 GET 在后台线程先发出并挂起；/agents 在挂起期间被处理。
    let urls = transport.urls();
    let attachment_index = urls
        .iter()
        .position(|url| url.ends_with(&format!("/attachments/{PNG_ID}")))
        .expect("应有附件 GET");
    let agents_index = urls
        .iter()
        .position(|url| url.ends_with("/agents"))
        .expect("应有 GET /agents");
    assert!(
        attachment_index < agents_index,
        "附件请求应先发出、/agents 在挂起期间处理：{urls:?}"
    );
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 手工驱动 `Worker`：慢下载挂起期间 `pump_core_events` 立即返回并转发 `DeviceRequest`；
/// 结果由 `poll_download_results`（主循环同款轮询）收下 → `AttachmentReady` + 缓存。
#[test]
fn slow_download_does_not_block_pump_and_forwards_device_request() {
    let data_dir = unique_temp_dir("downloads-pump-data");
    let save_dir = unique_temp_dir("downloads-pump-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);

    let png = crate::attachments::tiny_png_bytes();
    transport.respond_bytes_after(Duration::from_millis(500), png);
    worker.handle_download_attachment(PNG_ID);
    wait_until(
        Duration::from_secs(2),
        "后台下载线程已发起 GET /attachments",
        || {
            transport
                .urls()
                .iter()
                .any(|url| url.ends_with(&format!("/attachments/{PNG_ID}")))
        },
    );

    // 下载挂起中：向 core 事件队列注入一条 DeviceRequest；pump 必须立刻返回并转发它。
    worker
        .core
        .as_mut()
        .expect("core")
        .apply_sync_event(device_request_sync_event(
            "dr-download",
            DeviceRequestEvent::Created,
            "pending",
        ))
        .expect("apply DeviceRequest");
    let pump_started = Instant::now();
    worker.pump_core_events();
    let pump_elapsed = pump_started.elapsed();
    assert!(
        pump_elapsed < Duration::from_millis(200),
        "pump_core_events 不得等待附件下载（耗时 {pump_elapsed:?}）"
    );
    let events = drain_events(&rx);
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::Core(inner)
                if inner.iter().any(|inner| matches!(
                    inner,
                    Event::DeviceRequest { request_id, .. } if request_id == "dr-download"
                ))
        )),
        "下载挂起时 pump 仍应转发设备请求：{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::AttachmentReady { .. })),
        "此时慢下载尚未完成，不应已到 AttachmentReady：{events:?}"
    );
    let cache_dir = pod_core::runtime::attachments_cache_dir(&data_dir);
    assert!(!cache_dir.join(PNG_ID).exists(), "下载挂起中不应提前写缓存");

    // 结果回来：poll_download_results（主循环命令排空后的轮询步骤）→ 解码 + 写缓存。
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut collected = Vec::new();
    loop {
        worker.poll_download_results();
        collected.extend(drain_events(&rx));
        if collected.iter().any(|event| {
            matches!(event, WorkerEvent::AttachmentReady { file_id, .. } if file_id == PNG_ID)
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "等待慢下载结果超时；已收事件：{collected:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !collected
            .iter()
            .any(|event| matches!(event, WorkerEvent::AttachmentFailed { .. })),
        "慢下载应成功：{collected:?}"
    );
    assert!(cache_dir.join(PNG_ID).exists(), "结果落地应写缓存");
    let _ = transport.pending();

    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 缓存代次过期（UI 清空附件缓存/登出/换服 bump `download_epoch`）：迟到的成功与失败结果都
/// 静默丢弃——不写缓存、不发 `AttachmentReady/Failed/Notice`。
#[test]
fn stale_cache_epoch_discards_inflight_success_and_error_results() {
    let data_dir = unique_temp_dir("downloads-epoch-data");
    let save_dir = unique_temp_dir("downloads-epoch-save");
    let cache_dir = pod_core::runtime::attachments_cache_dir(&data_dir);
    let transport = Arc::new(ScriptTransport::new());
    let epoch = Arc::new(AtomicU64::new(0));
    let mut handle = spawn_worker_with_dirs_epoch(
        Arc::clone(&transport),
        data_dir.clone(),
        save_dir.clone(),
        Arc::clone(&epoch),
    );
    login_and_sync(&handle, &transport);
    let png = crate::attachments::tiny_png_bytes();

    // 1) 慢成功结果：挂起期间 bump epoch → 结果必须丢弃（不写缓存、不发 Ready）。
    transport.respond_bytes_after(Duration::from_millis(300), png.clone());
    handle
        .command(UiCommand::DownloadAttachment {
            file_id: PNG_ID.to_owned(),
            origin: pod_core::runtime::SubscribeOrigin::Explicit,
        })
        .expect("入队下载");
    wait_until(
        Duration::from_secs(2),
        "后台下载线程已发起成功用例的 GET /attachments",
        || {
            transport
                .urls()
                .iter()
                .any(|url| url.ends_with(&format!("/attachments/{PNG_ID}")))
        },
    );
    epoch.fetch_add(1, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(500));
    let events = drain_handle_events(&handle);
    assert_no_attachment_outcome(&events, "缓存代次过期的成功结果");
    assert!(
        !cache_dir.join(PNG_ID).exists(),
        "过期成功结果不得写缓存：{}",
        cache_dir.join(PNG_ID).display()
    );

    // 2) 慢失败结果：同样过期 → 不 emit Failed / 不弹附件 Notice。
    transport.respond_error_after(Duration::from_millis(300), 404, "not_found", "附件不存在");
    handle
        .command(UiCommand::DownloadAttachment {
            file_id: ERROR_ID.to_owned(),
            origin: pod_core::runtime::SubscribeOrigin::Explicit,
        })
        .expect("入队下载");
    wait_until(
        Duration::from_secs(2),
        "后台下载线程已发起失败用例的 GET /attachments",
        || {
            transport
                .urls()
                .iter()
                .any(|url| url.ends_with(&format!("/attachments/{ERROR_ID}")))
        },
    );
    epoch.fetch_add(1, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(500));
    let events = drain_handle_events(&handle);
    assert_no_attachment_outcome(&events, "缓存代次过期的失败结果");
    assert!(!cache_dir.join(ERROR_ID).exists(), "失败结果不得写缓存");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 登出后旧下载结果丢弃：登出后迟到的成功结果不得写缓存、不得 emit `AttachmentReady`。
#[test]
fn logout_discards_inflight_download_result() {
    let data_dir = unique_temp_dir("downloads-logout-data");
    let save_dir = unique_temp_dir("downloads-logout-save");
    let cache_dir = pod_core::runtime::attachments_cache_dir(&data_dir);
    let transport = Arc::new(ScriptTransport::new());
    let mut handle =
        spawn_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_and_sync(&handle, &transport);

    transport.respond_bytes_after(
        Duration::from_millis(500),
        crate::attachments::tiny_png_bytes(),
    );
    handle
        .command(UiCommand::DownloadAttachment {
            file_id: PNG_ID.to_owned(),
            origin: pod_core::runtime::SubscribeOrigin::Explicit,
        })
        .expect("入队下载");
    wait_until(
        Duration::from_secs(2),
        "后台下载线程已发起 GET /attachments",
        || {
            transport
                .urls()
                .iter()
                .any(|url| url.ends_with(&format!("/attachments/{PNG_ID}")))
        },
    );

    // 登出（POST /auth/logout 由脚本响应）；`handle_logout` 先清 logged_in，再停同步/清 token。
    transport.respond_ok(serde_json::json!({"ok": true}));
    handle.command(UiCommand::Logout).expect("入队登出");
    let logout_events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::LoggedOut { .. })
    });
    assert!(
        logout_events
            .iter()
            .any(|event| matches!(event, WorkerEvent::LoggedOut { reason: None })),
        "主动登出应发 LoggedOut{{reason:None}}：{logout_events:?}"
    );

    // 等超过慢下载时长：旧结果不得再出现。
    thread::sleep(Duration::from_millis(700));
    let after = drain_handle_events(&handle);
    assert_no_attachment_outcome(&after, "登出后的迟到结果");
    assert!(
        !cache_dir.join(PNG_ID).exists(),
        "登出后的旧结果不得写缓存：{}",
        cache_dir.join(PNG_ID).display()
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 认证代次过期（`logged_in` 仍为 true、仅 `AuthSession::generation` 前进）：结果静默丢弃。
#[test]
fn stale_generation_after_session_clear_is_discarded() {
    let data_dir = unique_temp_dir("downloads-gen-data");
    let save_dir = unique_temp_dir("downloads-gen-save");
    let cache_dir = pod_core::runtime::attachments_cache_dir(&data_dir);
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);

    transport.respond_bytes_after(
        Duration::from_millis(300),
        crate::attachments::tiny_png_bytes(),
    );
    worker.handle_download_attachment(PNG_ID);
    wait_until(
        Duration::from_secs(2),
        "后台下载线程已发起 GET /attachments",
        || {
            transport
                .urls()
                .iter()
                .any(|url| url.ends_with(&format!("/attachments/{PNG_ID}")))
        },
    );

    // 模拟重新登录/换服：会话代次前进，但 worker 仍认为已登录（logged_in == true）。
    worker.core.as_mut().expect("core").session().clear();
    assert!(
        worker.logged_in,
        "本用例专门覆盖 logged_in 仍为 true、仅认证代次过期的场景"
    );

    let deadline = Instant::now() + Duration::from_millis(700);
    let mut collected = Vec::new();
    loop {
        worker.poll_download_results();
        collected.extend(drain_events(&rx));
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_no_attachment_outcome(&collected, "认证代次过期的结果");
    assert!(
        !cache_dir.join(PNG_ID).exists(),
        "过期认证代次的结果不得写缓存：{}",
        cache_dir.join(PNG_ID).display()
    );

    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 当前代次的 401：`finish_attachment_download_error` 统一出口清 token → `LoggedOut`；
/// 同时 emit 既有 `AttachmentFailed`（文案形如 `附件下载失败：需要重新认证：…`）；不写缓存。
#[test]
fn unauthorized_attachment_download_current_generation_logs_out() {
    let data_dir = unique_temp_dir("downloads-401-data");
    let save_dir = unique_temp_dir("downloads-401-save");
    let cache_dir = pod_core::runtime::attachments_cache_dir(&data_dir);
    let transport = Arc::new(ScriptTransport::new());
    let mut handle =
        spawn_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_and_sync(&handle, &transport);

    transport.respond_error(401, "invalid_token", "token 已失效");
    handle
        .command(UiCommand::DownloadAttachment {
            file_id: ERROR_ID.to_owned(),
            origin: pod_core::runtime::SubscribeOrigin::Explicit,
        })
        .expect("入队下载");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::LoggedOut { .. })
    });
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentFailed { file_id, error }
                if file_id == ERROR_ID
                    && error.contains("附件下载失败")
                    && error.contains("需要重新认证")
        )),
        "401 当前代次应 emit 既有 AttachmentFailed：{events:?}"
    );
    let reason = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::LoggedOut { reason } => Some(reason.clone()),
            _ => None,
        })
        .expect("应发 LoggedOut");
    assert!(
        reason.as_deref().is_some_and(
            |reason| reason.contains("登录状态失效") && reason.contains("token 被拒绝")
        ),
        "401 应走既有认证失效路径：{reason:?}"
    );
    assert!(
        !cache_dir.join(ERROR_ID).exists(),
        "401 失败不得写缓存：{}",
        cache_dir.join(ERROR_ID).display()
    );

    // 登出后 worker 不再为附件联网（旧结果不得污染新会话）。
    let requests_before = transport.urls().len();
    handle
        .command(UiCommand::DownloadAttachment {
            file_id: ERROR_ID.to_owned(),
            origin: pod_core::runtime::SubscribeOrigin::Explicit,
        })
        .expect("入队下载");
    let after = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::AttachmentFailed { file_id, .. } if file_id == ERROR_ID),
    );
    assert!(
        after.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentFailed { error, .. }
                if error.contains("未登录") || error.contains("需要登录") || error.contains("需要重新认证")
        )),
        "登出后下载应在 begin 阶段本地失败（不联网）：{after:?}"
    );
    assert_eq!(
        transport.urls().len(),
        requests_before,
        "登出后不得再为附件发起网络请求：{:?}",
        transport.urls()
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 保存/下载事件顺序与旧路径一致：未缓存 `SaveAttachment` → 后台下载 → `AttachmentSaved`
/// （不额外发 `AttachmentReady`）；缓存命中后 `DownloadAttachment` 同步 `AttachmentReady` 且不联网。
#[test]
fn save_attachment_async_emits_saved_and_cache_hit_download_stays_sync() {
    let data_dir = unique_temp_dir("downloads-save-data");
    let save_dir = unique_temp_dir("downloads-save-store");
    let cache_dir = pod_core::runtime::attachments_cache_dir(&data_dir);
    let transport = Arc::new(ScriptTransport::new());
    let mut handle =
        spawn_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_and_sync(&handle, &transport);
    let png = crate::attachments::tiny_png_bytes();

    transport.respond_bytes_after(Duration::from_millis(60), png.clone());
    handle
        .command(UiCommand::SaveAttachment {
            file_id: OTHER_ID.to_owned(),
            name: "../截图:1.png".to_owned(),
        })
        .expect("入队保存");
    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::AttachmentSaved { file_id, .. } if file_id == OTHER_ID),
    );
    let saved = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::AttachmentSaved { file_id, path, .. } if file_id == OTHER_ID => {
                Some(path.clone())
            }
            _ => None,
        })
        .expect("未缓存 Save 应经后台下载后发 AttachmentSaved");
    let saved_path = std::path::PathBuf::from(&saved);
    assert!(
        saved_path.starts_with(&save_dir),
        "保存应落在注入的临时目录：{saved}"
    );
    assert!(
        saved_path.ends_with("截图_1.png"),
        "净化后的文件名：{saved}"
    );
    assert_eq!(std::fs::read(&saved_path).expect("读回保存文件"), png);
    assert!(cache_dir.join(OTHER_ID).exists(), "保存成功后应同时写缓存");
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentReady { file_id, .. } if file_id == OTHER_ID
        )),
        "保存不应额外发 AttachmentReady：{events:?}"
    );
    assert!(
        !events.iter().any(
            |event| matches!(event, WorkerEvent::Notice(text) if text.contains("保存附件失败"))
        ),
        "保存成功不应弹错误 Notice：{events:?}"
    );

    // 缓存命中：DownloadAttachment 同步 emit AttachmentReady，不再联网。
    let requests_before = transport.urls().len();
    handle
        .command(UiCommand::DownloadAttachment {
            file_id: OTHER_ID.to_owned(),
            origin: pod_core::runtime::SubscribeOrigin::Explicit,
        })
        .expect("入队下载");
    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::AttachmentReady { file_id, .. } if file_id == OTHER_ID),
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentReady { image, .. }
                if (image.width, image.height) == (2, 2)
        )),
        "缓存命中应直接解码出 2x2 图片：{events:?}"
    );
    assert_eq!(
        transport.urls().len(),
        requests_before,
        "缓存命中不应再联网：{:?}",
        transport.urls()
    );
    assert_eq!(transport.pending(), 0, "脚本响应应全部消费");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 文件卡片下载：流式进度事件（0/33/66/100%）→ 落盘到设置的自定义目录；
/// 同名保存不覆盖；不污染默认测试 save_dir。
#[test]
fn file_card_download_reports_progress_and_uses_configured_dir() {
    let data_dir = unique_temp_dir("downloads-progress-data");
    let default_save_dir = unique_temp_dir("downloads-progress-default-save");
    let custom_save_dir = unique_temp_dir("downloads-progress-custom-save");
    let transport = Arc::new(ScriptTransport::new());
    let mut handle = spawn_worker_with_dirs(
        Arc::clone(&transport),
        data_dir.clone(),
        default_save_dir.clone(),
    );
    login_and_sync(&handle, &transport);

    handle
        .command(UiCommand::SetDownloadDir {
            dir: Some(custom_save_dir.to_string_lossy().into_owned()),
        })
        .expect("设置下载目录");

    const FILE_ID: &str = "33333333333333333333333333333333";
    transport.respond_download_chunks(
        vec![b"abc".to_vec(), b"def".to_vec(), b"ghi".to_vec()],
        Duration::from_millis(40),
    );
    let request_id = handle
        .command_with_id(UiCommand::DownloadFileAttachment {
            file_id: FILE_ID.to_owned(),
            name: "进度.txt".to_owned(),
        })
        .expect("入队文件下载");
    let events = wait_event(
        &handle,
        Duration::from_secs(4),
        |event| matches!(event, WorkerEvent::AttachmentSaved { file_id, .. } if file_id == FILE_ID),
    );
    let progress: Vec<(u64, Option<u64>)> = events
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::AttachmentProgress {
                file_id,
                received,
                total,
                ..
            } if file_id == FILE_ID => Some((*received, *total)),
            _ => None,
        })
        .collect();
    assert_eq!(
        progress,
        vec![(0, Some(9)), (3, Some(9)), (6, Some(9)), (9, Some(9)),],
        "应有从 0 到 100% 的流式进度事件"
    );
    assert!(
        events
            .iter()
            .filter(|event| matches!(event, WorkerEvent::AttachmentProgress { .. }))
            .all(|event| matches!(
                event,
                WorkerEvent::AttachmentProgress { request_id: got, .. } if *got == request_id
            )),
        "所有进度事件都应带发起命令的 request_id={request_id}：{events:?}"
    );
    let path = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::AttachmentSaved {
                file_id,
                path,
                request_id: saved_request_id,
            } if file_id == FILE_ID => {
                assert_eq!(
                    *saved_request_id, request_id,
                    "AttachmentSaved 应带发起命令的 request_id"
                );
                Some(PathBuf::from(path))
            }
            _ => None,
        })
        .expect("应有 AttachmentSaved");
    assert_eq!(
        path.parent(),
        Some(custom_save_dir.as_path()),
        "应保存到设置的自定义目录：{}",
        path.display()
    );
    assert_eq!(std::fs::read(&path).expect("读保存文件"), b"abcdefghi");
    assert!(
        !default_save_dir.exists()
            || std::fs::read_dir(&default_save_dir)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(true),
        "不应写到旧的/默认保存目录"
    );
    assert!(
        pod_core::runtime::attachments_cache_dir(&data_dir)
            .join(FILE_ID)
            .exists(),
        "下载成功后应写缓存"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&default_save_dir);
    let _ = std::fs::remove_dir_all(&custom_save_dir);
}

/// 下载中再点 `||`：中止流式请求；不写下载目录、不写缓存、不发失败 Notice；
/// 只发 `AttachmentDownloadCancelled`。
#[test]
fn cancelling_file_card_download_leaves_no_partial_files() {
    let data_dir = unique_temp_dir("downloads-cancel-data");
    let save_dir = unique_temp_dir("downloads-cancel-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    const FILE_ID: &str = "44444444444444444444444444444444";
    worker.event_request_id = 77; // 模拟 dispatch 中发起文件卡片下载（D-06 回执 request id）
    transport.respond_download_chunks(
        vec![b"aaaa".to_vec(), b"bbbb".to_vec(), b"cccc".to_vec()],
        Duration::from_millis(100),
    );
    worker.handle_download_file_attachment(FILE_ID, "取消测试.bin");
    wait_until(
        Duration::from_secs(2),
        "流式附件请求已开始",
        || {
            transport
                .urls()
                .iter()
                .any(|url| url.ends_with(&format!("/attachments/{FILE_ID}")))
        },
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut collected = Vec::new();
    loop {
        worker.poll_download_results();
        collected.extend(drain_events(&rx));
        let got_bytes = collected.iter().any(|event| {
            matches!(
                event,
                WorkerEvent::AttachmentProgress { file_id, received, .. }
                    if file_id == FILE_ID && *received > 0
            )
        });
        if got_bytes {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "等待首个非零进度超时：{collected:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    worker.handle_cancel_attachment_download(FILE_ID);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        worker.poll_download_results();
        collected.extend(drain_events(&rx));
        if collected.iter().any(|event| {
            matches!(
                event,
                WorkerEvent::AttachmentDownloadCancelled { file_id, request_id }
                    if file_id == FILE_ID && *request_id == 77
            )
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "等待取消事件超时：{collected:?}");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !collected.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentSaved { .. } | WorkerEvent::AttachmentDownloadFailed { .. }
        )),
        "取消不得保存或发失败事件：{collected:?}"
    );
    assert!(
        !pod_core::runtime::attachments_cache_dir(&data_dir)
            .join(FILE_ID)
            .exists(),
        "取消后不得写缓存/半成品"
    );
    assert!(
        !save_dir.exists()
            || std::fs::read_dir(&save_dir)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(true),
        "取消后不得写下载目录"
    );
    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 主体点击预览：未缓存的 .txt 走 Markdown 文本事件（不产生下载圆环进度、不写下载目录）；
/// 其他类型点主体直接失败提示、不联网。
#[test]
fn preview_loads_streamed_text_into_cache_without_download_progress_or_save() {
    let data_dir = unique_temp_dir("preview-data");
    let save_dir = unique_temp_dir("preview-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    const FILE_ID: &str = "55555555555555555555555555555555";
    const ZIP_ID: &str = "66666666666666666666666666666666";
    const TEXT: &str = "# 标题\n\n正文 *emphasis*";
    let chunks = vec![
        TEXT.as_bytes()[..4].to_vec(),
        TEXT.as_bytes()[4..12].to_vec(),
        TEXT.as_bytes()[12..].to_vec(),
    ];
    transport.respond_download_chunks(chunks, Duration::from_millis(15));
    worker.handle_load_attachment_preview(FILE_ID, "notes.txt", "text/plain", TEXT.len() as i64);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut collected = Vec::new();
    loop {
        worker.poll_download_results();
        collected.extend(drain_events(&rx));
        if collected.iter().any(|event| {
            matches!(event, WorkerEvent::AttachmentPreviewReady { file_id, .. } if file_id == FILE_ID)
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "等待预览就绪超时：{collected:?}");
        thread::sleep(Duration::from_millis(5));
    }
    let text = collected
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::AttachmentPreviewReady { file_id, text } if file_id == FILE_ID => {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("应有 AttachmentPreviewReady");
    assert_eq!(text, TEXT);
    assert!(
        !collected
            .iter()
            .any(|event| matches!(event, WorkerEvent::AttachmentProgress { .. })),
        "预览加载不得复用下载圆环进度：{collected:?}"
    );
    assert!(
        pod_core::runtime::attachments_cache_dir(&data_dir)
            .join(FILE_ID)
            .exists(),
        "预览成功后文本应进附件缓存"
    );
    assert!(
        !save_dir.exists()
            || std::fs::read_dir(&save_dir)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(true),
        "预览不得写下载目录"
    );

    // 不支持的 zip：点主体 = 提示不支持，不联网（不自动下载/保存）。
    let before = transport.urls().len();
    worker.handle_load_attachment_preview(ZIP_ID, "archive.zip", "application/zip", 10);
    let events = drain_events(&rx);
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentPreviewFailed { file_id, error }
                if file_id == ZIP_ID && error.contains("暂不支持预览")
        )),
        "zip 应提示暂不支持预览：{events:?}"
    );
    assert_eq!(transport.urls().len(), before, "不支持类型不应联网");

    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 阅读器加载中关闭：取消预览下载；不落缓存、不发 Ready。
#[test]
fn cancelling_preview_loading_discards_result() {
    let data_dir = unique_temp_dir("preview-cancel-data");
    let save_dir = unique_temp_dir("preview-cancel-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    const FILE_ID: &str = "77777777777777777777777777777777";
    transport.respond_download_chunks(
        vec![b"# one".to_vec(), b"## two".to_vec(), b"three".to_vec()],
        Duration::from_millis(100),
    );
    worker.handle_load_attachment_preview(FILE_ID, "long.md", "text/markdown", 100);
    wait_until(
        Duration::from_secs(2),
        "预览附件请求已开始",
        || {
            transport
                .urls()
                .iter()
                .any(|url| url.ends_with(&format!("/attachments/{FILE_ID}")))
        },
    );
    worker.handle_cancel_attachment_preview(FILE_ID);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut collected = Vec::new();
    loop {
        worker.poll_download_results();
        collected.extend(drain_events(&rx));
        if collected.iter().any(|event| {
            matches!(event, WorkerEvent::AttachmentPreviewCancelled { file_id } if file_id == FILE_ID)
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "等待预览取消超时：{collected:?}");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !collected.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentPreviewReady { .. }
                | WorkerEvent::AttachmentPreviewFailed { .. }
        )),
        "取消后不得 ready/failed：{collected:?}"
    );
    assert!(
        !pod_core::runtime::attachments_cache_dir(&data_dir)
            .join(FILE_ID)
            .exists(),
        "关闭阅读器取消后不得写缓存/半成品"
    );
    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 文件卡片下载失败：`AttachmentDownloadFailed` 带可读原因（UI 据此清圆环/提示）；
/// 不写缓存与下载目录。
#[test]
fn file_card_download_failure_emits_dedicated_event_without_files() {
    let data_dir = unique_temp_dir("downloads-fail-data");
    let save_dir = unique_temp_dir("downloads-fail-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    const FILE_ID: &str = "88888888888888888888888888888888";
    worker.event_request_id = 88; // 模拟 dispatch 中发起文件卡片下载（D-06 回执 request id）
    transport.respond_error_after(Duration::ZERO, 404, "not_found", "附件不存在");
    worker.handle_download_file_attachment(FILE_ID, "missing.bin");
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut collected = Vec::new();
    loop {
        worker.poll_download_results();
        collected.extend(drain_events(&rx));
        if collected.iter().any(|event| {
            matches!(event, WorkerEvent::AttachmentDownloadFailed { file_id, .. } if file_id == FILE_ID)
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "等待下载失败事件超时：{collected:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let error = collected
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AttachmentDownloadFailed {
                file_id,
                error,
                request_id,
            } if file_id == FILE_ID => {
                assert_eq!(*request_id, 88, "失败回执应带发起命令的 request_id");
                Some(error.clone())
            }
            _ => None,
        })
        .expect("应有 AttachmentDownloadFailed");
    assert!(error.contains("附件下载失败"), "失败文案应可读：{error}");
    assert!(
        !collected
            .iter()
            .any(|event| matches!(event, WorkerEvent::AttachmentSaved { .. })),
        "失败不得发 AttachmentSaved：{collected:?}"
    );
    assert!(
        !pod_core::runtime::attachments_cache_dir(&data_dir)
            .join(FILE_ID)
            .exists()
    );
    assert!(
        !save_dir.exists()
            || std::fs::read_dir(&save_dir)
                .map(|mut it| it.next().is_none())
                .unwrap_or(true)
    );
    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// `CancelAllDownloads`（登出/换服/清缓存/清空本机数据）：在途下载立即中止，
/// 排队中的下载不再起跑；均不落盘、不写缓存。
#[test]
fn cancel_all_downloads_aborts_active_and_queued_jobs() {
    let data_dir = unique_temp_dir("downloads-cancel-all-data");
    let save_dir = unique_temp_dir("downloads-cancel-all-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    const ACTIVE_ID: &str = "99999999999999999999999999999999";
    const QUEUED_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    transport.respond_download_chunks(
        vec![b"aaaa".to_vec(), b"bbbb".to_vec(), b"cccc".to_vec()],
        Duration::from_millis(80),
    );
    worker.handle_download_file_attachment(ACTIVE_ID, "active.bin");
    wait_until(
        Duration::from_secs(2),
        "在途附件请求已开始",
        || {
            transport
                .urls()
                .iter()
                .any(|url| url.ends_with(&format!("/attachments/{ACTIVE_ID}")))
        },
    );
    worker.handle_download_file_attachment(QUEUED_ID, "queued.bin");
    worker.handle_cancel_all_downloads();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut collected = Vec::new();
    loop {
        worker.poll_download_results();
        collected.extend(drain_events(&rx));
        let active_cancelled = collected.iter().any(|event| {
            matches!(event, WorkerEvent::AttachmentDownloadCancelled { file_id, .. } if file_id == ACTIVE_ID)
        });
        let queued_cancelled = collected.iter().any(|event| {
            matches!(event, WorkerEvent::AttachmentDownloadCancelled { file_id, .. } if file_id == QUEUED_ID)
        });
        if active_cancelled && queued_cancelled {
            break;
        }
        assert!(Instant::now() < deadline, "等待全部取消失败：{collected:?}");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !collected.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentSaved { .. } | WorkerEvent::AttachmentDownloadFailed { .. }
        )),
        "取消全部不得保存或失败：{collected:?}"
    );
    let cache = pod_core::runtime::attachments_cache_dir(&data_dir);
    assert!(!cache.join(ACTIVE_ID).exists());
    assert!(!cache.join(QUEUED_ID).exists());
    assert!(
        !save_dir.exists()
            || std::fs::read_dir(&save_dir)
                .map(|mut it| it.next().is_none())
                .unwrap_or(true)
    );
    let urls = transport.urls();
    assert!(
        !urls
            .iter()
            .any(|url| url.ends_with(&format!("/attachments/{QUEUED_ID}"))),
        "排队任务被取消后不应发起请求：{urls:?}"
    );
    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 字节已下载完但 worker 尚未 poll 结果时用户点了取消：按取消处理，不写缓存/保存。
#[test]
fn cancel_after_bytes_received_but_before_result_poll_discards_completed_download() {
    let data_dir = unique_temp_dir("downloads-cancel-race-data");
    let save_dir = unique_temp_dir("downloads-cancel-race-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    const FILE_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    transport.respond_download_chunks(vec![b"complete-payload".to_vec()], Duration::ZERO);
    worker.handle_download_file_attachment(FILE_ID, "race.bin");
    wait_until(Duration::from_secs(2), "下载请求已发出", || {
        transport
            .urls()
            .iter()
            .any(|url| url.ends_with(&format!("/attachments/{FILE_ID}")))
    });
    // 等后台线程收完字节并把 Done 放进通道；此时 worker 尚未 poll，用户点击取消。
    thread::sleep(Duration::from_millis(80));
    worker.handle_cancel_attachment_download(FILE_ID);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut collected = Vec::new();
    loop {
        worker.poll_download_results();
        collected.extend(drain_events(&rx));
        if collected.iter().any(|event| {
            matches!(event, WorkerEvent::AttachmentDownloadCancelled { file_id, .. } if file_id == FILE_ID)
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "等待取消事件超时：{collected:?}");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !collected.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentSaved { .. } | WorkerEvent::AttachmentDownloadFailed { .. }
        )),
        "取消应覆盖已收完但尚未落盘的结果：{collected:?}"
    );
    assert!(
        !pod_core::runtime::attachments_cache_dir(&data_dir)
            .join(FILE_ID)
            .exists(),
        "取消后不得写缓存"
    );
    assert!(
        !save_dir.exists()
            || std::fs::read_dir(&save_dir)
                .map(|mut it| it.next().is_none())
                .unwrap_or(true),
        "取消后不得写下载目录"
    );
    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

// ======================================================================
// task-70：core DownloadScheduler Windows 适配（auto 水位 / deferred /
// QueueFull / 同 key 多订阅 / permit 驱动 spawn / cache hit 不占）
// ======================================================================

/// 生成合法的 32 位小写 hex file id（测试不跨用例依赖真实文件）。
fn scheduler_test_file_id(prefix: u32, index: u32) -> String {
    format!("{:032x}", prefix.wrapping_add(index))
}

#[test]
fn purpose_class_mapping_and_auto_only_interactive_are_enforced() {
    use super::downloads::DownloadPurpose;

    assert_eq!(
        DownloadPurpose::Decode.download_class(),
        DownloadClass::Interactive
    );
    assert_eq!(
        DownloadPurpose::Preview {
            name: "notes.txt".to_owned(),
            mime: "text/plain".to_owned(),
        }
        .download_class(),
        DownloadClass::Interactive
    );
    assert_eq!(
        DownloadPurpose::Download {
            name: "x.bin".to_owned(),
        }
        .download_class(),
        DownloadClass::ChatAttach
    );
    assert_eq!(
        DownloadPurpose::Save {
            name: "x.bin".to_owned(),
        }
        .download_class(),
        DownloadClass::ChatAttach
    );

    let data_dir = unique_temp_dir("downloads-origin-data");
    let save_dir = unique_temp_dir("downloads-origin-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    let file_id = scheduler_test_file_id(0x7c00_0000, 0);

    // AutoPrefetch 只允许 Interactive：Download 是 ChatAttach，必须 InvalidOrigin，
    // 不建 transfer、不占队列、不发起网络。
    worker.start_attachment_download(
        &file_id,
        DownloadPurpose::Download {
            name: "auto-invalid.bin".to_owned(),
        },
        SubscribeOrigin::AutoPrefetch,
    );
    let events = drain_events(&rx);
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentDownloadFailed { file_id: id, error, .. }
                if id == &file_id && error.contains("无效的下载来源")
        )),
        "自动来源误用于 ChatAttach 应给可读失败：{events:?}"
    );
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.in_flight_len(DownloadClass::ChatAttach), 0);
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 0);
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 0);
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 0);
    }
    assert_eq!(worker.downloads.deferred_auto_len(), 0);
    assert!(
        !transport
            .urls()
            .iter()
            .any(|url| url.ends_with(&format!("/attachments/{file_id}"))),
        "InvalidOrigin 不得发起网络请求"
    );

    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 一条消息 10 张可见图：1 in-flight + 8 auto waiting + 第 10 个 deferred；
/// 无用户可见 Failed/QueueFull；完成一个后 deferred 被接纳并最终全部 Ready。
#[test]
fn ten_image_auto_prefetch_respects_watermark_then_drains_deferred_without_failure() {
    let data_dir = unique_temp_dir("downloads-auto10-data");
    let save_dir = unique_temp_dir("downloads-auto10-save");
    let cache_dir = pod_core::runtime::attachments_cache_dir(&data_dir);
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    let png = crate::attachments::tiny_png_bytes();
    let ids: Vec<String> = (0..10)
        .map(|index| scheduler_test_file_id(0x7d00_0000, index))
        .collect();
    for _ in &ids {
        transport.respond_download_chunks(vec![png.clone()], Duration::from_millis(5));
    }
    for file_id in &ids {
        worker.handle_download_attachment_with_origin(file_id, SubscribeOrigin::AutoPrefetch);
    }

    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 1);
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 8);
        assert_eq!(scheduler.auto_waiting_len(DownloadClass::Interactive), 8);
        assert_eq!(scheduler.in_flight_len(DownloadClass::ChatAttach), 0);
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 0);
        assert_eq!(scheduler.total_in_flight(), 1);
    }
    assert_eq!(worker.downloads.deferred_auto_len(), 1);

    let mut events = drain_events(&rx);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentFailed { .. }
                | WorkerEvent::AttachmentDownloadFailed { .. }
                | WorkerEvent::AttachmentPreviewFailed { .. }
                | WorkerEvent::Notice(_)
        )),
        "auto 水位/推迟不得产生用户可见失败/notice：{events:?}"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_first_ready = false;
    loop {
        worker.poll_download_results();
        events.extend(drain_events(&rx));
        let ready = events
            .iter()
            .filter(|event| matches!(event, WorkerEvent::AttachmentReady { file_id, .. } if ids.contains(file_id)))
            .count();
        if !saw_first_ready && ready >= 1 {
            assert_eq!(
                worker.downloads.deferred_auto_len(),
                0,
                "完成一个后 deferred auto 应被接纳，不再是 deferred"
            );
            saw_first_ready = true;
        }
        if ready == 10 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "等待 10 张自动图片全部 Ready 超时：ready={ready} deferred={} events={events:?}",
            worker.downloads.deferred_auto_len()
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_first_ready);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, WorkerEvent::AttachmentReady { .. }))
            .count(),
        10,
        "每条 auto 订阅恰一个 AttachmentReady：{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentFailed { .. }
                | WorkerEvent::AttachmentDownloadFailed { .. }
                | WorkerEvent::Notice(_)
        )),
        "10 图自动加载全程不得有 Failed/Notice：{events:?}"
    );
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 0);
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 0);
        assert_eq!(scheduler.auto_waiting_len(DownloadClass::Interactive), 0);
        assert_eq!(scheduler.total_in_flight(), 0);
    }
    assert_eq!(worker.downloads.deferred_auto_len(), 0);
    let urls = transport.urls();
    for file_id in &ids {
        assert_eq!(
            urls.iter()
                .filter(|url| url.ends_with(&format!("/attachments/{file_id}")))
                .count(),
            1,
            "auto 单飞每图只应一次 GET：{file_id}"
        );
        assert!(cache_dir.join(file_id).exists(), "成功应写缓存：{file_id}");
    }

    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// auto 水位满 + 1 deferred 时，Explicit 新订阅仍可在剩余 waiting 槽（16-8）内成功；
/// Explicit 不改变 auto waiting 计数（B9：origin 固定，不做升级/降级）。
#[test]
fn explicit_subscription_fits_remaining_waiting_slots_when_auto_watermark_is_full() {
    let data_dir = unique_temp_dir("downloads-explicit-after-auto-data");
    let save_dir = unique_temp_dir("downloads-explicit-after-auto-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    let png = crate::attachments::tiny_png_bytes();
    let auto_ids: Vec<String> = (0..10)
        .map(|index| scheduler_test_file_id(0x7e00_0000, index))
        .collect();
    for _ in &auto_ids {
        transport.respond_download_chunks(vec![png.clone()], Duration::from_millis(400));
    }
    for file_id in &auto_ids {
        worker.handle_download_attachment_with_origin(file_id, SubscribeOrigin::AutoPrefetch);
    }
    let explicit_id = scheduler_test_file_id(0x7e00_0000, 10);
    worker.handle_download_attachment_with_origin(&explicit_id, SubscribeOrigin::Explicit);

    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 1);
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 9);
        assert_eq!(
            scheduler.auto_waiting_len(DownloadClass::Interactive),
            8,
            "Explicit 新订阅不改变 auto 水位计数（B9）"
        );
    }
    assert_eq!(worker.downloads.deferred_auto_len(), 1);
    let events = drain_events(&rx);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentFailed { .. }
                | WorkerEvent::AttachmentDownloadFailed { .. }
                | WorkerEvent::Notice(_)
        )),
        "剩余 waiting 槽内的 Explicit 订阅不得 QueueFull：{events:?}"
    );
    assert!(
        !transport
            .urls()
            .iter()
            .any(|url| url.ends_with(&format!("/attachments/{explicit_id}"))),
        "Explicit 仍 waiting，不得提前发起网络"
    );

    worker.handle_cancel_all_downloads();
    let _ = drain_events(&rx);
    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// ChatAttach 队列 32 waiting 满：第 34 个 Explicit Download 固定文案失败、原子拒绝；
/// 取消一个 queued 订阅释放槽后可重提成功（retryable），全程排队项零网络。
#[test]
fn explicit_chat_attach_queue_full_is_retryable_and_atomic() {
    let data_dir = unique_temp_dir("downloads-queuefull-data");
    let save_dir = unique_temp_dir("downloads-queuefull-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    let ids: Vec<String> = (0..34)
        .map(|index| scheduler_test_file_id(0x7f00_0000, index))
        .collect();
    transport.respond_download_chunks(vec![b"slow".to_vec()], Duration::from_secs(2));
    for file_id in ids.iter().take(33) {
        worker.handle_download_file_attachment(file_id, "queue-full.bin");
    }
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.in_flight_len(DownloadClass::ChatAttach), 1);
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 32);
    }

    worker.handle_download_file_attachment(&ids[33], "queue-full.bin");
    let events = drain_events(&rx);
    let error = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AttachmentDownloadFailed { file_id, error, .. } if file_id == &ids[33] => {
                Some(error.clone())
            }
            _ => None,
        })
        .expect("第 34 个 Explicit Download 应发 AttachmentDownloadFailed");
    assert_eq!(error, "下载队列已满，请稍后再试");
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 32);
        assert_eq!(scheduler.in_flight_len(DownloadClass::ChatAttach), 1);
    }
    assert!(
        !transport
            .urls()
            .iter()
            .any(|url| url.ends_with(&format!("/attachments/{}", ids[33]))),
        "QueueFull 原子拒绝：不得发起网络请求"
    );

    // 取消一个 queued Download 订阅释放 waiting 槽（id[1] 必在 waiting 队列，不应被网络访问）。
    worker.handle_cancel_attachment_download(&ids[1]);
    let cancel_events = drain_events(&rx);
    assert!(
        cancel_events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentDownloadCancelled { file_id, .. } if file_id == &ids[1]
        )),
        "取消 queued 订阅应立即合成取消事件：{cancel_events:?}"
    );
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 31);
    }

    // 重提同一个 Explicit Download：空间已释放，应重新入队而非 QueueFull。
    worker.handle_download_file_attachment(&ids[33], "queue-full.bin");
    let retry_events = drain_events(&rx);
    assert!(
        !retry_events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentDownloadFailed { file_id, .. } if file_id == &ids[33]
        )),
        "释放槽后同请求应可重入：{retry_events:?}"
    );
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 32);
    }
    assert!(
        !transport
            .urls()
            .iter()
            .any(|url| url.ends_with(&format!("/attachments/{}", ids[33]))),
        "重提仍在 waiting，不得提前发 HTTP"
    );
    assert!(
        !transport
            .urls()
            .iter()
            .any(|url| url.ends_with(&format!("/attachments/{}", ids[1]))),
        "取消 queued 后不得发起原本等待的 GET"
    );

    worker.handle_cancel_all_downloads();
    let _ = drain_events(&rx);
    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 同 file 的 Preview（Interactive）+ DownloadFile（ChatAttach）跨类多订阅 join 同一
/// transfer：只 1 次 HTTP、1 次 cache commit；进度只给 Download 订阅并带其 request_id；
/// Preview 与 Download 各自收到自己的终态事件。
#[test]
fn preview_and_download_subscriptions_share_one_transfer_progress_and_cache() {
    let data_dir = unique_temp_dir("downloads-multisub-data");
    let save_dir = unique_temp_dir("downloads-multisub-save");
    let cache_dir = pod_core::runtime::attachments_cache_dir(&data_dir);
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    let file_id = scheduler_test_file_id(0x8000_0000, 0);
    let text = b"hello preview and download share one transfer";
    let chunks = vec![
        text[..5].to_vec(),
        text[5..15].to_vec(),
        text[15..25].to_vec(),
        text[25..].to_vec(),
    ];
    transport.respond_download_chunks(chunks, Duration::from_millis(20));

    worker.handle_load_attachment_preview(&file_id, "notes.txt", "text/plain", text.len() as i64);
    worker.event_request_id = 77;
    worker.handle_download_file_attachment(&file_id, "notes.txt");
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.total_in_flight(), 1);
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 1);
        assert_eq!(scheduler.in_flight_len(DownloadClass::ChatAttach), 0);
        let transfer_id = scheduler.in_flight_ids(DownloadClass::Interactive)[0];
        assert_eq!(scheduler.subscriber_count(transfer_id), Some(2));
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    loop {
        worker.poll_download_results();
        events.extend(drain_events(&rx));
        let preview = events.iter().any(|event| {
            matches!(
                event,
                WorkerEvent::AttachmentPreviewReady { file_id: id, .. } if id == &file_id
            )
        });
        let saved = events.iter().any(|event| {
            matches!(
                event,
                WorkerEvent::AttachmentSaved { file_id: id, .. } if id == &file_id
            )
        });
        if preview && saved {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "等待 Preview+Download 双终态超时：{events:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentPreviewReady { file_id: id, text }
                if id == &file_id && text == "hello preview and download share one transfer"
        )),
        "Preview 应收到文本：{events:?}"
    );
    let saved_path = events
        .iter()
        .find_map(|event| match event {
            WorkerEvent::AttachmentSaved {
                file_id: id,
                path,
                request_id,
            } if id == &file_id => {
                assert_eq!(*request_id, 77, "Download 回执要带原 request_id");
                Some(path.clone())
            }
            _ => None,
        })
        .expect("Download 订阅应收到 AttachmentSaved");
    assert_eq!(
        std::fs::read(&saved_path).expect("读回保存文件"),
        text,
        "保存内容应完整"
    );
    assert!(cache_dir.join(&file_id).exists(), "cache commit 应完成");
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentPreviewFailed { .. }
                | WorkerEvent::AttachmentDownloadFailed { .. }
                | WorkerEvent::AttachmentFailed { .. }
        )),
        "多订阅 fanout 不应有失败：{events:?}"
    );
    let progress_requests: Vec<u64> = events
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::AttachmentProgress {
                file_id: id,
                request_id,
                ..
            } if id == &file_id => Some(*request_id),
            _ => None,
        })
        .collect();
    assert!(
        !progress_requests.is_empty(),
        "Download 订阅应收到 transfer 级进度：{events:?}"
    );
    assert!(
        progress_requests.iter().all(|request_id| *request_id == 77),
        "进度回执必须带 Download 订阅的 request_id：{progress_requests:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::AttachmentReady { .. })),
        "没有 Decode 订阅，不应发 AttachmentReady：{events:?}"
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with(&format!("/attachments/{file_id}")))
            .count(),
        1,
        "同 key 多订阅只应一次 HTTP GET"
    );
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.total_in_flight(), 0);
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 0);
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 0);
    }

    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 同 (purpose,file) 活跃请求 = join（不 supersede）：两个 Preview 订阅共享 1 个 transfer、
/// 1 次 HTTP；完成时两个订阅都收到终态。
#[test]
fn same_purpose_same_file_joins_existing_subscription_without_supersede() {
    let data_dir = unique_temp_dir("downloads-same-purpose-data");
    let save_dir = unique_temp_dir("downloads-same-purpose-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    let file_id = scheduler_test_file_id(0x8100_0000, 0);
    transport.respond_download_chunks(
        vec![b"same subscription data".to_vec()],
        Duration::from_millis(20),
    );

    worker.handle_load_attachment_preview(&file_id, "same.txt", "text/plain", 22);
    worker.handle_load_attachment_preview(&file_id, "same.txt", "text/plain", 22);
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.total_in_flight(), 1);
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 0);
        let transfer_id = scheduler.in_flight_ids(DownloadClass::Interactive)[0];
        assert_eq!(
            scheduler.subscriber_count(transfer_id),
            Some(2),
            "同 purpose/file 的第二个活跃请求应 join 同一 transfer，而不是 supersede 或新 transfer"
        );
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    loop {
        worker.poll_download_results();
        events.extend(drain_events(&rx));
        let count = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    WorkerEvent::AttachmentPreviewReady { file_id: id, .. } if id == &file_id
                )
            })
            .count();
        if count >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "同 key 两个 Preview 订阅都应收到终态：count={count} events={events:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with(&format!("/attachments/{file_id}")))
            .count(),
        1,
        "join 不得触发第二次 HTTP GET"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentPreviewFailed { .. } | WorkerEvent::AttachmentFailed { .. }
        )),
        "join 不应失败：{events:?}"
    );
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.total_in_flight(), 0);
    }

    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 同 file 多订阅中先取消 Download（Detached）：只取消该订阅并合成其取消事件；
/// Preview 仍继续、成功、零重复 HTTP；没有 Download 的 Saved/Failed。
#[test]
fn cancelling_one_subscription_keeps_other_subscriber_running() {
    let data_dir = unique_temp_dir("downloads-detach-data");
    let save_dir = unique_temp_dir("downloads-detach-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    let file_id = scheduler_test_file_id(0x8200_0000, 0);
    let text = b"preview survives download cancellation";
    transport.respond_download_chunks(
        vec![text[..8].to_vec(), text[8..].to_vec()],
        Duration::from_millis(40),
    );

    worker.handle_load_attachment_preview(&file_id, "keep.txt", "text/plain", text.len() as i64);
    worker.event_request_id = 78;
    worker.handle_download_file_attachment(&file_id, "keep.txt");
    worker.handle_cancel_attachment_download(&file_id);
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(
            scheduler.total_in_flight(),
            1,
            "取消一个订阅（Detached）不得取消仍在跑的 transfer"
        );
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 1);
        assert_eq!(scheduler.in_flight_len(DownloadClass::ChatAttach), 0);
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut events = drain_events(&rx);
    loop {
        worker.poll_download_results();
        events.extend(drain_events(&rx));
        if events.iter().any(|event| {
            matches!(
                event,
                WorkerEvent::AttachmentPreviewReady { file_id: id, .. } if id == &file_id
            )
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "取消 Download 订阅后 Preview 应继续成功：{events:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentDownloadCancelled { file_id: id, request_id }
                if id == &file_id && *request_id == 78
        )),
        "被取消的 Download 订阅应合成本身取消事件：{events:?}"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentSaved { .. } | WorkerEvent::AttachmentDownloadFailed { .. }
        )),
        "Download 订阅已取消，不应再 Saved/Failed：{events:?}"
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with(&format!("/attachments/{file_id}")))
            .count(),
        1,
        "Detached 取消不得重发网络"
    );
    assert!(
        !save_dir.exists()
            || std::fs::read_dir(&save_dir)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(true),
        "取消 Download 订阅后不应写下载目录"
    );
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.total_in_flight(), 0);
    }

    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 缓存命中（Decode 自动 + Download 文件卡片）同步返回，不进入 DownloadScheduler：
/// in-flight/waiting/deferred 计数均 0，不占 permit，不发 HTTP。
#[test]
fn cache_hit_bypasses_download_scheduler_entirely() {
    let data_dir = unique_temp_dir("downloads-cachehit-data");
    let save_dir = unique_temp_dir("downloads-cachehit-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    let file_id = scheduler_test_file_id(0x8300_0000, 0);
    let png = crate::attachments::tiny_png_bytes();
    worker.cache_attachment_bytes(&file_id, &png);
    let requests_before = transport.urls().len();

    worker.handle_download_attachment_with_origin(&file_id, SubscribeOrigin::AutoPrefetch);
    worker.event_request_id = 79;
    worker.handle_download_file_attachment(&file_id, "cached.png");
    let events = drain_events(&rx);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::AttachmentReady { file_id: id, .. } if id == &file_id)),
        "缓存命中应同步解码 Ready：{events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentSaved { file_id: id, request_id: 79, .. } if id == &file_id
        )),
        "缓存命中应同步保存：{events:?}"
    );
    assert_eq!(transport.urls().len(), requests_before, "缓存命中不得联网");
    assert_eq!(
        worker.downloads.scheduler().total_in_flight(),
        0,
        "缓存命中不得占 in-flight permit"
    );
    assert_eq!(
        worker
            .downloads
            .scheduler()
            .waiting_len(DownloadClass::Interactive),
        0
    );
    assert_eq!(
        worker
            .downloads
            .scheduler()
            .waiting_len(DownloadClass::ChatAttach),
        0
    );
    assert_eq!(worker.downloads.deferred_auto_len(), 0);

    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// Explicit Preview 加入 auto-origin waiting transfer：join 同 transfer、不新建 transfer，
/// auto waiting 计数仍为 8（B9 不因 Explicit join 释放），deferred 仍不误接纳。
#[test]
fn explicit_preview_join_of_auto_waiting_keeps_auto_watermark_and_shares_transfer() {
    let data_dir = unique_temp_dir("downloads-auto-join-data");
    let save_dir = unique_temp_dir("downloads-auto-join-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    let png = crate::attachments::tiny_png_bytes();
    let auto_ids: Vec<String> = (0..10)
        .map(|index| scheduler_test_file_id(0x8400_0000, index))
        .collect();
    for _ in &auto_ids {
        transport.respond_download_chunks(vec![png.clone()], Duration::from_secs(2));
    }
    for file_id in &auto_ids {
        worker.handle_download_attachment_with_origin(file_id, SubscribeOrigin::AutoPrefetch);
    }
    let target = &auto_ids[1];
    worker.handle_load_attachment_preview(target, "visible.txt", "text/plain", 10);

    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 1);
        assert_eq!(
            scheduler.waiting_len(DownloadClass::Interactive),
            8,
            "Explicit join 不得为同 key 新建 transfer"
        );
        assert_eq!(
            scheduler.auto_waiting_len(DownloadClass::Interactive),
            8,
            "B9：Explicit join 不释放 auto waiting 水位"
        );
        let waiting = scheduler.waiting_ids(DownloadClass::Interactive);
        assert_eq!(waiting.len(), 8);
        assert!(
            waiting
                .iter()
                .any(|transfer_id| scheduler.subscriber_count(*transfer_id) == Some(2)),
            "目标 auto waiting transfer 应有两个订阅（auto Decode + explicit Preview）"
        );
    }
    assert_eq!(
        worker.downloads.deferred_auto_len(),
        1,
        "auto 水位未释放，deferred auto 应仍在队头等待"
    );
    let events = drain_events(&rx);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentFailed { .. }
                | WorkerEvent::AttachmentDownloadFailed { .. }
                | WorkerEvent::AttachmentPreviewFailed { .. }
                | WorkerEvent::Notice(_)
        )),
        "Explicit join auto waiting 不得失败/QueueFull：{events:?}"
    );

    worker.handle_cancel_all_downloads();
    let _ = drain_events(&rx);
    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}

/// 跨类 waiting promotion：ChatAttach waiting transfer 被 Interactive Preview join 后，
/// 目标 Interactive 槽空 → core 返回的 ack.permits 含该旧 transfer 的 permit；适配器必须
/// 遍历 permits 并立刻 spawn（不能只看新 transfer）。若漏掉，B 只能等 A 的 on_finished。
#[test]
fn ack_permits_from_cross_class_promotion_spawns_waiting_transfer_immediately() {
    let data_dir = unique_temp_dir("downloads-promote-data");
    let save_dir = unique_temp_dir("downloads-promote-save");
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) =
        manual_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_worker(&mut worker, &transport, &rx);
    let a = scheduler_test_file_id(0x8500_0000, 0);
    let b = scheduler_test_file_id(0x8500_0000, 1);
    // A 占 ChatAttach 在途 2s；B 先 waiting ChatAttach，随后被 Interactive Preview 提升。
    transport.respond_download_chunks(vec![b"slow-a".to_vec()], Duration::from_secs(2));
    transport.respond_download_chunks(vec![b"promoted text".to_vec()], Duration::from_millis(20));

    worker.handle_download_file_attachment(&a, "a.bin");
    assert_eq!(
        worker
            .downloads
            .scheduler()
            .in_flight_len(DownloadClass::ChatAttach),
        1
    );
    worker.handle_download_file_attachment(&b, "b.txt");
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(scheduler.in_flight_len(DownloadClass::ChatAttach), 1);
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 1);
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 0);
    }

    worker.handle_load_attachment_preview(&b, "b.txt", "text/plain", 13);
    {
        let scheduler = worker.downloads.scheduler();
        assert_eq!(
            scheduler.in_flight_len(DownloadClass::Interactive),
            1,
            "promotion 命中空位应立即把 B 的 transfer 置 InFlight（ack.permits）"
        );
        assert_eq!(scheduler.in_flight_len(DownloadClass::ChatAttach), 1);
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 0);
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 0);
        assert_eq!(scheduler.total_in_flight(), 2);
    }
    // 必须在 A（2s）完成前看到 B 的 GET：证明确实按 join ack.permits 立刻 spawn。
    wait_until(
        Duration::from_millis(800),
        "promotion permit 应立刻发起 B 的 GET（不等 A on_finished）",
        || {
            transport
                .urls()
                .iter()
                .any(|url| url.ends_with(&format!("/attachments/{b}")))
        },
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    loop {
        worker.poll_download_results();
        events.extend(drain_events(&rx));
        let preview = events.iter().any(|event| {
            matches!(
                event,
                WorkerEvent::AttachmentPreviewReady { file_id, text }
                    if file_id == &b && text == "promoted text"
            )
        });
        let saved = events.iter().any(|event| {
            matches!(
                event,
                WorkerEvent::AttachmentSaved { file_id, .. } if file_id == &b
            )
        });
        if preview && saved {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "promotion 后 B 的 Preview+Download 双终态超时：{events:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::AttachmentPreviewFailed { .. }
                | WorkerEvent::AttachmentDownloadFailed { .. }
                | WorkerEvent::AttachmentFailed { .. }
                | WorkerEvent::Notice(_)
        )),
        "promotion 成功路径不应失败：{events:?}"
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.ends_with(&format!("/attachments/{b}")))
            .count(),
        1,
        "promotion 后 B 仍应只 1 次 HTTP"
    );
    assert_eq!(
        worker
            .downloads
            .scheduler()
            .in_flight_len(DownloadClass::Interactive),
        0,
        "B 完成后 Interactive 槽应释放"
    );

    worker.handle_cancel_all_downloads();
    let _ = drain_events(&rx);
    worker.downloads.close();
    drop(worker);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}
