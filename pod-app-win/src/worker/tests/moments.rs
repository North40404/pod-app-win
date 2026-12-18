//! 本地动态读写测试。

use super::*;

#[test]
fn moments_round_trip_through_worker() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    // 启动时的空快照。
    wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::Moments { items, append: false, .. } if items.is_empty()),
    );

    handle
        .command(UiCommand::CreateMoment {
            text: "第一条动态".to_owned(),
            client_moment_id: "cm-moment-1".to_owned(),
            at_ms: 1_766_580_000_000,
        })
        .expect("入队发布");
    // 等发布提示（快照在前、提示在后）。
    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::Notice(text) if text.contains("已发布")),
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::Moments { items, append: false, .. } if items.len() == 1
        )),
        "应有 1 条动态快照：{events:?}"
    );

    handle
        .command(UiCommand::DeleteMoment {
            moment_id: "mo1".to_owned(),
            at_ms: 1_766_580_000_000,
        })
        .expect("入队删除");
    let events = wait_event(
        &handle,
        Duration::from_secs(5),
        |event| matches!(event, WorkerEvent::Notice(text) if text.contains("已删除")),
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::Moments { items, append: false, .. } if items.is_empty()
        )),
        "删除后快照应为空：{events:?}"
    );
    assert_eq!(transport.pending(), 0, "动态操作不联网");
}

#[test]
fn load_more_moments_without_core_returns_terminal_event() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(transport);
    let _ = drain_events(&rx);
    worker.core = None;
    let mut stop = false;
    worker.dispatch(
        UiCommand::LoadMoreMoments {
            cursor: "cursor-old".to_owned(),
        },
        0,
        77,
        &mut stop,
    );
    let envelope = rx
        .try_recv()
        .expect("core=None 时 LoadMoreMoments 也必须回包");
    assert_eq!(
        envelope.request_id, 77,
        "回包 request_id 要匹配以清掉 pending"
    );
    assert!(
        matches!(envelope.event, WorkerEvent::MomentsError(ref text) if text.contains("加载更早动态")),
        "应为 MomentsError（加载更早动态失败）：{:?}",
        envelope.event
    );
}
