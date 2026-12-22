//! 附件下载解码 / 缓存 / 保存测试。

use super::*;

#[test]
fn attachment_download_decodes_caches_and_saves_without_real_downloads_dir() {
    use crate::attachments;

    const IMAGE_ID: &str = "0123456789abcdef0123456789abcdef";
    const MISSING_ID: &str = "fedcba9876543210fedcba9876543210";
    let data_dir = unique_temp_dir("attachment-data");
    let save_dir = unique_temp_dir("attachment-save");
    let transport = Arc::new(ScriptTransport::new());
    let mut handle =
        spawn_worker_with_dirs(Arc::clone(&transport), data_dir.clone(), save_dir.clone());
    login_and_sync(&handle, &transport);

    // 1) 首次下载：脚本给 PNG 字节 → worker 解码 → AttachmentReady（宽高/像素正确）。
    let png = attachments::tiny_png_bytes();
    transport.respond_bytes(png.clone());
    handle
        .command(UiCommand::DownloadAttachment {
            file_id: IMAGE_ID.to_owned(),
            origin: pod_core::runtime::SubscribeOrigin::Explicit,
        })
        .expect("入队下载");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentReady { .. })
    });
    let image = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::AttachmentReady { file_id, image } if file_id == IMAGE_ID => {
                Some(image.clone())
            }
            _ => None,
        })
        .expect("应有 AttachmentReady");
    assert_eq!((image.width, image.height), (2, 2));
    assert_eq!(image.rgba.len(), 16);
    assert!(
        transport
            .urls()
            .last()
            .is_some_and(|url| url.ends_with(&format!("/attachments/{IMAGE_ID}"))),
        "应请求 GET /attachments/{{id}}：{:?}",
        transport.urls()
    );
    // 磁盘缓存已落盘（dataDir/cache/attachments/<id>）。
    let cached = pod_core::runtime::attachments_cache_dir(&data_dir).join(IMAGE_ID);
    assert!(cached.exists(), "缓存文件应存在：{}", cached.display());

    // 2) 缓存命中：第二次下载不再发请求（脚本已空，若联网会得到 Internal 错误）。
    let request_count = transport.urls().len();
    handle
        .command(UiCommand::DownloadAttachment {
            file_id: IMAGE_ID.to_owned(),
            origin: pod_core::runtime::SubscribeOrigin::Explicit,
        })
        .expect("入队下载");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentReady { .. })
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::AttachmentReady { .. })),
        "缓存命中应直接 Ready：{events:?}"
    );
    assert_eq!(
        transport.urls().len(),
        request_count,
        "缓存命中不应再次联网"
    );

    // 3) 保存：落临时目录（不是真实 Downloads），文件名净化 + 不覆盖。
    handle
        .command(UiCommand::SaveAttachment {
            file_id: IMAGE_ID.to_owned(),
            name: "../截图:1.png".to_owned(),
        })
        .expect("入队保存");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentSaved { .. })
    });
    let saved = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::AttachmentSaved { path, .. } => Some(path.clone()),
            _ => None,
        })
        .expect("应有 AttachmentSaved");
    let saved_path = std::path::PathBuf::from(&saved);
    assert!(
        saved_path.starts_with(&save_dir),
        "保存应落在注入的临时目录：{saved}"
    );
    assert!(saved_path.ends_with("截图_1.png"));
    assert_eq!(std::fs::read(&saved_path).expect("读回保存文件"), png);

    // 4) 失败：404 → AttachmentFailed（UI 占位 + 点击重试）。
    transport.respond_error(404, "not_found", "附件不存在");
    handle
        .command(UiCommand::DownloadAttachment {
            file_id: MISSING_ID.to_owned(),
            origin: pod_core::runtime::SubscribeOrigin::Explicit,
        })
        .expect("入队下载");
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::AttachmentFailed { .. })
    });
    let error = events
        .iter()
        .rev()
        .find_map(|event| match event {
            WorkerEvent::AttachmentFailed { file_id, error } if file_id == MISSING_ID => {
                Some(error.clone())
            }
            _ => None,
        })
        .expect("应有 AttachmentFailed");
    assert!(error.contains("附件下载失败"), "错误文案：{error}");
    // 失败不写缓存（不留半成品）。
    assert!(
        !pod_core::runtime::attachments_cache_dir(&data_dir)
            .join(MISSING_ID)
            .exists()
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&save_dir);
}
