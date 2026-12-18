//! M4 §4.1/§4.2：`Event::DeviceRequest` 全字段经 `WorkerEvent::Core` 转发给 UI 测试。
//!
//! worker 只做转发（不写库/不改游标/不构造 deviceName）；登录态才转发，登出瞬间残留的
//! 旧事件不转发；弹窗/「Pod系统」会话的呈现由 UI 消费 `WorkerEvent::Core(events)` 完成。

use super::*;

/// logged_in：created/resolved 全字段原样、按 core 事件顺序进入 `WorkerEvent::Core`。
#[test]
fn device_request_events_are_forwarded_with_all_fields_when_logged_in() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    {
        let core = worker.core.as_mut().expect("core");
        core.apply_sync_event(device_request_sync_event(
            "dr1",
            DeviceRequestEvent::Created,
            "pending",
        ))
        .expect("apply DeviceRequest(created)");
        core.apply_sync_event(device_request_sync_event(
            "dr1",
            DeviceRequestEvent::Resolved,
            "approved",
        ))
        .expect("apply DeviceRequest(resolved)");
    }

    worker.pump_core_events();
    let events = drain_events(&rx);
    let forwarded: Vec<&Event> = events
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Core(inner) => Some(inner.iter().collect::<Vec<_>>()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(
        forwarded.len(),
        2,
        "应恰好转发 created + resolved 两条：{events:?}"
    );

    match forwarded[0] {
        Event::DeviceRequest {
            event,
            request_id,
            state,
            device_id,
            new_device_pubkey,
            fingerprint,
            roles,
            expires_at,
            server_time,
        } => {
            assert_eq!(*event, DeviceRequestEvent::Created);
            assert_eq!(request_id, "dr1");
            assert_eq!(state, "pending");
            assert_eq!(device_id, "d2");
            assert_eq!(
                new_device_pubkey,
                "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
            );
            assert_eq!(fingerprint, "a1b2c3d4e5f67890");
            assert_eq!(*roles, vec![Role::App, Role::Harness]);
            assert_eq!(*expires_at, 1_766_580_600_000);
            assert_eq!(*server_time, 1_766_580_000_000);
        }
        other => panic!("第 1 条应为 DeviceRequest(created)，实际：{other:?}"),
    }
    match forwarded[1] {
        Event::DeviceRequest {
            event,
            state,
            device_id,
            ..
        } => {
            assert_eq!(*event, DeviceRequestEvent::Resolved);
            assert_eq!(state, "approved");
            assert_eq!(device_id, "d2");
        }
        other => panic!("第 2 条应为 DeviceRequest(resolved)，实际：{other:?}"),
    }
    assert_eq!(
        worker.core.as_ref().expect("core").event_queue_len(),
        0,
        "事件应已全部 poll 走"
    );
}

/// 未登录（如登出瞬间残留的旧事件）：不转发给 UI，但事件仍被消费（不堵队列）。
#[test]
fn device_request_events_are_dropped_when_not_logged_in() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    worker.logged_in = false;
    worker
        .core
        .as_mut()
        .expect("core")
        .apply_sync_event(device_request_sync_event(
            "dr-logged-out",
            DeviceRequestEvent::Resolved,
            "rejected",
        ))
        .expect("apply DeviceRequest");

    worker.pump_core_events();
    let events = drain_events(&rx);
    assert!(
        !events.iter().any(|event| match event {
            WorkerEvent::Core(inner) => inner
                .iter()
                .any(|inner| matches!(inner, Event::DeviceRequest { .. })),
            _ => false,
        }),
        "未登录时不应转发 DeviceRequest：{events:?}"
    );
    assert_eq!(
        worker.core.as_ref().expect("core").event_queue_len(),
        0,
        "未登录也须消费掉该事件（不堵 core 事件队列）"
    );
}
