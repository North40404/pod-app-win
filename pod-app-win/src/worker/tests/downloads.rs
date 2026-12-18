//! M4 §2.2 附件异步下载 host 侧测试：
//! - 慢/挂起传输不阻塞 worker 命令与 `pump_core_events`（下载挂起时仍处理 `/agents`、转发设备请求）；
//! - 缓存代次（`WorkerConfig::download_epoch`）过期、登出、认证代次过期 → 旧结果静默丢弃（不写缓存/不发事件）；
//! - 401 当前代次 → `finish_attachment_download_error` 统一出口（清 token → LoggedOut）并 emit 既有 `AttachmentFailed`；
//! - 保存/下载事件与旧路径一致：未缓存 Save → `AttachmentSaved`（不额外 Ready）；缓存命中同步 `AttachmentReady` 不联网。

use super::*;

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
