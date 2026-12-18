//! 状态机 / 状态文案 / 启动快照测试。

use super::*;

#[test]
fn state_machine_transitions_cover_all_signals() {
    use ConnState::{
        Authenticating, Connecting, Error, Idle, Offline, Online, Reconnecting, Syncing,
    };
    // 登录流程。
    assert_eq!(Idle.transition(StateSignal::LoginRequested), Connecting);
    assert_eq!(
        Connecting.transition(StateSignal::CredentialsSent),
        Authenticating
    );
    assert_eq!(
        Authenticating.transition(StateSignal::AuthAccepted),
        Syncing
    );
    assert_eq!(Syncing.transition(StateSignal::SyncSucceeded), Online);
    // 失败语义：未登录回落 Offline，已登录进 Error（可重试）。
    assert_eq!(Connecting.transition(StateSignal::SyncFailed), Offline);
    assert_eq!(Authenticating.transition(StateSignal::SyncFailed), Offline);
    assert_eq!(Syncing.transition(StateSignal::SyncFailed), Error);
    assert_eq!(Online.transition(StateSignal::SyncFailed), Error);
    assert_eq!(Error.transition(StateSignal::SyncSucceeded), Online);
    // SSE 阶段映射。
    assert_eq!(
        Online.transition(StateSignal::ConnectionPhase(SyncPhase::Online)),
        Online
    );
    assert_eq!(
        Online.transition(StateSignal::ConnectionPhase(SyncPhase::CatchingUp)),
        Syncing
    );
    assert_eq!(
        Online.transition(StateSignal::ConnectionPhase(SyncPhase::Backoff)),
        Reconnecting
    );
    assert_eq!(
        Online.transition(StateSignal::ConnectionPhase(SyncPhase::Terminal)),
        Offline
    );
    // 断开/登出/复位/致命。
    assert_eq!(Online.transition(StateSignal::Disconnected), Reconnecting);
    assert_eq!(Reconnecting.transition(StateSignal::SyncSucceeded), Online);
    assert_eq!(Online.transition(StateSignal::LoggedOut), Idle);
    assert_eq!(Error.transition(StateSignal::Reset), Idle);
    assert_eq!(Connecting.transition(StateSignal::Fatal), Error);
    // 文案/标志。
    for state in [
        Idle,
        Connecting,
        Authenticating,
        Syncing,
        Online,
        Reconnecting,
        Offline,
        Error,
    ] {
        assert!(!state.label().is_empty());
    }
    assert!(Connecting.is_login_busy() && Authenticating.is_login_busy());
    assert!(!Online.is_login_busy() && !Idle.is_login_busy());
    assert!(Online.is_online() && !Syncing.is_online());
}

#[test]
fn sync_phase_labels_cover_all_phases() {
    for phase in [
        SyncPhase::Offline,
        SyncPhase::Connecting,
        SyncPhase::Handshaking,
        SyncPhase::CatchingUp,
        SyncPhase::Online,
        SyncPhase::Backoff,
        SyncPhase::Degraded,
        SyncPhase::Terminal,
    ] {
        assert!(!sync_phase_label(phase).is_empty());
    }
    assert!(sync_phase_label(SyncPhase::Online).contains("在线"));
}

#[test]
fn worker_starts_with_core_ready_and_empty_moments() {
    let transport = Arc::new(ScriptTransport::new());
    let handle = spawn_worker(Arc::clone(&transport), Duration::from_secs(2));
    let events = wait_event(&handle, Duration::from_secs(5), |event| {
        matches!(event, WorkerEvent::Moments { .. })
    });
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::CoreReady)),
        "应收到 CoreReady：{events:?}"
    );
    let moments = events
        .iter()
        .find(|event| matches!(event, WorkerEvent::Moments { .. }));
    assert!(matches!(
        moments,
        Some(WorkerEvent::Moments { items, append: false, .. }) if items.is_empty()
    ));
    assert_eq!(transport.pending(), 0, "启动不联网");
}

/// 15s 周期兜底同步在已 Online 时不得先切成 `Syncing` 再切回 `Online`：
/// 那会让顶栏/底栏状态文案每 15s 闪一次，并误触发 `was_online=false` 的信任快照刷新。
#[test]
fn online_refresh_stays_online_without_syncing_flash() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);
    assert_eq!(worker.state, ConnState::Online, "登录+首次同步后应 Online");

    // 模拟下一轮周期 RefreshSync：/sync + /conversations 成功返回。
    transport.respond_ok(sync_doc_json());
    transport.respond_ok(serde_json::json!({"conversations": []}));
    worker.run_sync(true);
    pump_net_until(&mut worker, Duration::from_secs(5), |worker| {
        !worker.sync_in_flight
    });
    let events = drain_events(&rx);

    assert_eq!(worker.state, ConnState::Online);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            WorkerEvent::State {
                state: ConnState::Syncing,
                ..
            }
        )),
        "已在线时周期刷新不得发 Syncing 状态：{events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            WorkerEvent::State {
                state: ConnState::Online,
                ..
            }
        )),
        "成功刷新后仍应发 Online 摘要（rev/会话数）：{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Conversations(_))),
        "静默刷新仍应更新会话快照：{events:?}"
    );
    assert_eq!(transport.pending(), 0, "两次同步请求都应被消费");
}
