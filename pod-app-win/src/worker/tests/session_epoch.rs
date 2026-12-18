//! D-02 SessionEpoch：旧代次事件不得穿过 WorkerHandle 的 UI 事件边界。

use super::*;

fn notice_text(event: &WorkerEvent) -> Option<&str> {
    match event {
        WorkerEvent::Notice(text) => Some(text),
        _ => None,
    }
}

#[test]
fn worker_handle_drops_queued_and_late_events_from_superseded_epoch() {
    let signal = Arc::new(WorkerSignal::default());
    let (event_tx, event_rx) = mpsc::channel::<WorkerEventEnvelope>();
    let (command_tx, _command_rx) = mpsc::channel::<QueuedCommand>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    drop(done_tx);
    let handle = WorkerHandle {
        commands: command_tx,
        events: event_rx,
        signal: Arc::clone(&signal),
        next_request_id: AtomicU64::new(0),
        thread: None,
        done: done_rx,
    };
    assert_eq!(signal.session_epoch(), 0);

    event_tx
        .send(WorkerEventEnvelope {
            request_id: 0,
            epoch: 0,
            event: WorkerEvent::Notice("old-current".to_owned()),
        })
        .unwrap();
    event_tx
        .send(WorkerEventEnvelope {
            request_id: 0,
            epoch: 0,
            event: WorkerEvent::Notice("old-queued".to_owned()),
        })
        .unwrap();
    let first = handle.try_recv().expect("current epoch event accepted");
    assert_eq!(notice_text(&first), Some("old-current"));

    assert_eq!(handle.bump_session_epoch(), 1);
    assert!(handle.try_recv().is_none(), "epoch 0 已排队事件必须被丢弃");
    event_tx
        .send(WorkerEventEnvelope {
            request_id: 0,
            epoch: 1,
            event: WorkerEvent::Notice("new-epoch".to_owned()),
        })
        .unwrap();
    let accepted = handle.try_recv().expect("当前 epoch 事件应接受");
    assert_eq!(notice_text(&accepted), Some("new-epoch"));

    // 旧命令晚到的事件还会带旧 epoch，即使队列里没有别的旧事件也必须被丢弃。
    event_tx
        .send(WorkerEventEnvelope {
            request_id: 0,
            epoch: 0,
            event: WorkerEvent::State {
                state: ConnState::Online,
                detail: None,
            },
        })
        .unwrap();
    assert!(handle.try_recv().is_none());

    // 进程级生命周期事件不受 epoch 过滤：登录提交 bump 后，启动期 CoreReady 仍必须送达。
    event_tx
        .send(WorkerEventEnvelope {
            request_id: 0,
            epoch: 0,
            event: WorkerEvent::CoreReady,
        })
        .unwrap();
    assert!(matches!(handle.try_recv(), Some(WorkerEvent::CoreReady)));
}

#[test]
fn in_flight_command_keeps_its_old_epoch_but_next_dispatch_uses_the_bumped_epoch() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(transport);
    assert_eq!(worker.event_epoch, worker.signal.session_epoch());
    let _startup_events = drain_events(&rx); // CoreReady / Moments 等启动事件不属于本用例。

    // UI 在旧命令仍执行时登出/重登：共享 epoch 立即 +1，但旧 dispatch 的 event_epoch 不变。
    let _ = worker.signal.bump_session_epoch();
    worker.emit(WorkerEvent::Notice("old-dispatch".to_owned()));
    let old = rx
        .try_recv()
        .expect("旧 dispatch 事件仍以旧 epoch 排入通道等待边界丢弃");
    assert_eq!(old.epoch, 0);
    assert_eq!(notice_text(&old.event), Some("old-dispatch"));

    let mut stop = false;
    let dispatched_epoch = worker.signal.session_epoch();
    worker.dispatch(UiCommand::ForgetDeviceKey, dispatched_epoch, 0, &mut stop);
    let mut events = Vec::new();
    while let Ok(envelope) = rx.try_recv() {
        events.push(envelope);
    }
    assert!(
        !events.is_empty(),
        "新的 dispatch 应产生 DeviceKeyForgotten 之类事件"
    );
    assert!(events.iter().all(|envelope| envelope.epoch == 1));
}

#[test]
fn command_envelopes_capture_epoch_at_enqueue_time() {
    let signal = Arc::new(WorkerSignal::default());
    let (event_tx, event_rx) = mpsc::channel::<WorkerEventEnvelope>();
    let (command_tx, command_rx) = mpsc::channel::<QueuedCommand>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    drop(done_tx);
    let handle = WorkerHandle {
        commands: command_tx,
        events: event_rx,
        signal: Arc::clone(&signal),
        next_request_id: AtomicU64::new(0),
        thread: None,
        done: done_rx,
    };
    drop(event_tx);

    handle.command(UiCommand::Logout).expect("入队旧命令");
    let old = command_rx.try_recv().expect("旧命令信封");
    assert_eq!(old.epoch, 0);
    assert_eq!(old.command, UiCommand::Logout);

    assert_eq!(handle.bump_session_epoch(), 1);
    handle
        .command(UiCommand::ForgetDeviceKey)
        .expect("入队新命令");
    let new = command_rx.try_recv().expect("新命令信封");
    assert_eq!(new.epoch, 1);
    assert_eq!(new.command, UiCommand::ForgetDeviceKey);
    assert_eq!(signal.session_epoch(), 1);
}

#[test]
fn queued_old_logout_keeps_enqueue_epoch_even_after_relogin_bump() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(transport);
    let _startup_events = drain_events(&rx);
    let old_epoch = worker.event_epoch;
    // UI 已重新登录 bump 到 1，但 Logout 是在 bump 前入队的，dispatch 只能用命令自带旧 epoch。
    let _ = worker.signal.bump_session_epoch();
    let mut stop = false;
    worker.dispatch(UiCommand::Logout, old_epoch, 0, &mut stop);
    let mut events = Vec::new();
    while let Ok(envelope) = rx.try_recv() {
        events.push(envelope);
    }
    assert!(
        events
            .iter()
            .any(|envelope| matches!(envelope.event, WorkerEvent::LoggedOut { .. })),
        "旧 Logout 的 LoggedOut 必须带旧 epoch 留在队列里等待 UI 边界丢弃"
    );
    assert!(events.iter().all(|envelope| envelope.epoch == old_epoch));
    assert_eq!(worker.signal.session_epoch(), 1);
}
