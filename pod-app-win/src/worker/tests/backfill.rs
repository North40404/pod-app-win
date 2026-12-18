//! Backfill host 测试（契约 `10-Backfill契约与记录.md` §6）：
//! 1) `worker::backfill` 纯状态机：参数/续调/重试退避/错误分类/Notice 文案（注入假 driver）；
//! 2) 直接驱动 `Worker`（不 spawn 线程、不启动 GUI）：`Event::BackfillNeeded` → 补拉 → 下一轮
//!    pump 转发 `MessageAppended`；失败 → `Notice`；401 → 不弹 Notice（留待 AuthRequired 路径）。

use std::collections::VecDeque;

use pod_core::db::MessageAnchor;
use pod_core::sync::{BackfillReason, BackfillRequest, SyncEvent};

use super::*;

use crate::worker::backfill::{
    BACKFILL_MAX_ATTEMPTS, BACKFILL_MAX_ROUNDS, BACKFILL_PAGE_LIMIT, BACKFILL_RETRY_BACKOFF,
    BackfillCallError, BackfillDriver, BackfillErrorKind, BackfillPolicy, BackfillRound,
    BackfillRunOutcome, BackfillRunResult, BackfillTask, backfill_notice, classify_backfill_error,
    plan_backfill_tasks, run_backfill,
};

// ======================================================================
// 假 driver（脚本化；记录调用参数与退避时长）
// ======================================================================

enum Step {
    Round {
        fetched: u32,
        applied: u32,
        last_seq: i64,
        complete: bool,
    },
    Err(CoreError),
    Timeout,
    Interrupted,
}

struct ScriptedDriver {
    steps: VecDeque<Step>,
    /// 每次 `call` 的 `(conversation_id, after_seq, until_seq, limit)`。
    calls: Vec<(String, i64, i64, u32)>,
    /// 每次 `sleep` 的退避时长。
    sleeps: Vec<Duration>,
    /// `sleep` 的返回值队列（空 = 返回 true）。
    sleep_results: VecDeque<bool>,
}

impl ScriptedDriver {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: steps.into(),
            calls: Vec::new(),
            sleeps: Vec::new(),
            sleep_results: VecDeque::new(),
        }
    }

    fn with_sleep_results(steps: Vec<Step>, sleep_results: Vec<bool>) -> Self {
        Self {
            steps: steps.into(),
            calls: Vec::new(),
            sleeps: Vec::new(),
            sleep_results: sleep_results.into(),
        }
    }

    fn leftover_steps(&self) -> usize {
        self.steps.len()
    }
}

impl BackfillDriver for ScriptedDriver {
    fn call(
        &mut self,
        conversation_id: &str,
        after_seq: i64,
        until_seq: i64,
        limit: u32,
    ) -> Result<BackfillRound, BackfillCallError> {
        self.calls
            .push((conversation_id.to_owned(), after_seq, until_seq, limit));
        match self
            .steps
            .pop_front()
            .expect("脚本步数不足：不应再有 core 调用")
        {
            Step::Round {
                fetched,
                applied,
                last_seq,
                complete,
            } => Ok(BackfillRound {
                fetched,
                applied,
                last_seq,
                complete,
            }),
            Step::Err(error) => Err(BackfillCallError::Core(error)),
            Step::Timeout => Err(BackfillCallError::Timeout),
            Step::Interrupted => Err(BackfillCallError::Interrupted),
        }
    }

    fn sleep(&mut self, duration: Duration) -> bool {
        self.sleeps.push(duration);
        self.sleep_results.pop_front().unwrap_or(true)
    }
}

fn round(fetched: u32, applied: u32, last_seq: i64, complete: bool) -> Step {
    Step::Round {
        fetched,
        applied,
        last_seq,
        complete,
    }
}

fn protocol(status: u16, code: &str, retryable: bool) -> Step {
    Step::Err(CoreError::Protocol {
        status,
        code: code.to_owned(),
        message: "测试错误".to_owned(),
        retryable,
        details: None,
    })
}

fn transport_error() -> Step {
    Step::Err(CoreError::Transport {
        kind: pod_core::error::TransportKind::Connect,
        message: "连接失败（测试）".to_owned(),
        retryable: true,
    })
}

fn task(conversation_id: &str, after_seq: i64, until_seq: i64) -> BackfillTask {
    BackfillTask {
        conversation_id: conversation_id.to_owned(),
        after_seq,
        until_seq,
    }
}

fn request(conversation_id: &str, after_seq: i64, until_seq: i64) -> BackfillRequest {
    BackfillRequest {
        conversation_id: conversation_id.to_owned(),
        after_seq,
        until_seq,
        reason: BackfillReason::GapOnLiveFrame,
    }
}

// ======================================================================
// 参数 / 策略 / 规划
// ======================================================================

#[test]
fn policy_matches_contract_defaults() {
    assert_eq!(BACKFILL_PAGE_LIMIT, 100, "host 单次 limit 传 100（D-BF4）");
    assert_eq!(BACKFILL_MAX_ROUNDS, 10, "续调总计 ≤10 轮（D-BF4）");
    assert_eq!(BACKFILL_MAX_ATTEMPTS, 3, "可重试错误最多 3 次尝试");
    assert_eq!(
        BACKFILL_RETRY_BACKOFF,
        [Duration::from_millis(500), Duration::from_millis(1_000)],
        "退避 500ms/1s"
    );
    let policy = BackfillPolicy::default();
    assert_eq!(policy.limit, 100);
    assert_eq!(policy.max_rounds, 10);
    assert_eq!(policy.max_attempts, 3);
    assert_eq!(policy.backoff_after(1), Duration::from_millis(500));
    assert_eq!(policy.backoff_after(2), Duration::from_millis(1_000));
    assert_eq!(
        policy.backoff_after(3),
        Duration::from_millis(2_000),
        "默认策略用不到第 3 次退避；调大 max_attempts 时按最后一档翻倍（1s→2s→4s…）"
    );
    assert_eq!(policy.backoff_after(4), Duration::from_millis(4_000));
    assert_eq!(policy.backoff_after(0), Duration::from_millis(500));
}

#[test]
fn policy_from_config_overrides_attempts_and_backoff_only() {
    let mut config = WorkerConfig::in_memory(Arc::new(ScriptTransport::new()));
    config.backfill_max_attempts = 5;
    config.backfill_backoff = [Duration::from_millis(7), Duration::from_millis(9)];
    let policy = BackfillPolicy::from_config(&config);
    assert_eq!(policy.max_attempts, 5);
    assert_eq!(
        policy.backoff,
        [Duration::from_millis(7), Duration::from_millis(9)]
    );
    assert_eq!(policy.limit, BACKFILL_PAGE_LIMIT, "页大小固定 100");
    assert_eq!(policy.max_rounds, BACKFILL_MAX_ROUNDS, "轮数固定 10");
    config.backfill_max_attempts = 0;
    assert_eq!(
        BackfillPolicy::from_config(&config).max_attempts,
        1,
        "非法 0 次兜底为 1 次（不无限重试也不 panic）"
    );
}

#[test]
fn plan_dedupes_exact_requests_and_skips_empty_gaps() {
    let requests = vec![
        request("c1", 0, 3),
        request("c1", 0, 3), // 完全重复 → 去重
        request("c2", 5, 5), // 无缺口 → 跳过
        request("c2", 9, 4), // 反向 → 跳过
        request("c1", 3, 8), // 相邻（不同任务）→ 保留
        request("c2", 1, 4),
        request("c1", 0, 3), // 再次重复（非相邻）→ 去重
    ];
    let tasks = plan_backfill_tasks(&requests);
    assert_eq!(
        tasks,
        vec![task("c1", 0, 3), task("c1", 3, 8), task("c2", 1, 4),],
        "保留首次出现顺序；同批相同请求去重；空缺口跳过"
    );
    assert!(plan_backfill_tasks(&[]).is_empty());
}

// ======================================================================
// 成功 / 续调 / 上限
// ======================================================================

#[test]
fn single_complete_round_uses_100_limit_and_is_silent() {
    let mut driver = ScriptedDriver::new(vec![round(3, 2, 3, true)]);
    let result = run_backfill(&mut driver, &task("c1", 0, 3), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::Complete);
    assert_eq!(result.fetched, 3);
    assert_eq!(result.applied, 2);
    assert_eq!(result.last_seq, 3);
    assert_eq!(result.rounds, 1);
    assert_eq!(
        driver.calls,
        vec![("c1".to_owned(), 0, 3, 100)],
        "参数：conversation_id / after_seq / until_seq / limit=100"
    );
    assert!(driver.sleeps.is_empty(), "成功不重试/不退避");
    assert_eq!(driver.leftover_steps(), 0);
    assert_eq!(backfill_notice(&result), None, "成功静默（不弹 Notice）");
}

#[test]
fn empty_gap_is_complete_without_calling_core() {
    for (after, until) in [(5, 5), (9, 4)] {
        let mut driver = ScriptedDriver::new(Vec::new());
        let result = run_backfill(
            &mut driver,
            &task("c1", after, until),
            &BackfillPolicy::default(),
        );
        assert_eq!(result.outcome, BackfillRunOutcome::Complete);
        assert_eq!(result.rounds, 0);
        assert_eq!(result.last_seq, after);
        assert!(
            driver.calls.is_empty(),
            "无缺口不调用 core: after={after} until={until}"
        );
        assert_eq!(backfill_notice(&result), None);
    }
}

#[test]
fn incomplete_round_continues_from_last_seq_until_complete() {
    let mut driver = ScriptedDriver::new(vec![round(100, 100, 10, false), round(2, 2, 12, true)]);
    let result = run_backfill(&mut driver, &task("c1", 0, 12), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::Complete);
    assert_eq!(result.rounds, 2);
    assert_eq!(result.fetched, 102);
    assert_eq!(result.applied, 102);
    assert_eq!(result.last_seq, 12);
    assert_eq!(
        driver.calls,
        vec![
            ("c1".to_owned(), 0, 12, 100),
            ("c1".to_owned(), 10, 12, 100)
        ],
        "complete=false → 以 (last_seq, until_seq) 续调（until 不变、limit 仍 100）"
    );
    assert!(driver.sleeps.is_empty());
    assert_eq!(backfill_notice(&result), None);
}

#[test]
fn continuation_caps_at_ten_rounds_then_fails_with_notice() {
    // 每轮只前进 10（last_seq=10,20,…,100），10 轮后仍未覆盖 until=1000。
    let steps: Vec<Step> = (1..=10).map(|n| round(10, 10, n * 10, false)).collect();
    let mut driver = ScriptedDriver::new(steps);
    let result = run_backfill(
        &mut driver,
        &task("c1", 0, 1000),
        &BackfillPolicy::default(),
    );
    assert_eq!(result.outcome, BackfillRunOutcome::Failed);
    assert_eq!(result.rounds, 10, "总计 ≤10 轮/缺口");
    assert_eq!(driver.calls.len(), 10);
    let expected_calls: Vec<(String, i64, i64, u32)> = (0..10)
        .map(|n| ("c1".to_owned(), n * 10, 1000, 100))
        .collect();
    assert_eq!(
        driver.calls, expected_calls,
        "每轮以 (last_seq, until_seq) 续调"
    );
    assert_eq!(result.last_seq, 100);
    assert_eq!(result.fetched, 100);
    assert_eq!(result.applied, 100);
    assert!(
        result.detail.contains("未完成") && result.detail.contains("10 轮"),
        "应说明续调上限：{}",
        result.detail
    );
    let notice = backfill_notice(&result).expect("达上限未 complete 按失败 → Notice");
    assert!(notice.contains("消息补拉未完成"), "{notice}");
    assert!(notice.contains("untilSeq=1000"), "{notice}");
}

#[test]
fn incomplete_round_without_progress_fails_instead_of_looping() {
    let mut driver = ScriptedDriver::new(vec![round(0, 0, 0, false)]);
    let result = run_backfill(&mut driver, &task("c1", 0, 10), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::Failed);
    assert_eq!(
        driver.calls.len(),
        1,
        "未推进立即失败（防死循环，不再续调）"
    );
    assert!(
        result.detail.contains("未返回新的消息"),
        "{}",
        result.detail
    );
    let notice = backfill_notice(&result).expect("最终失败 → Notice");
    assert!(notice.contains("消息补拉失败"), "{notice}");
}

// ======================================================================
// 重试 / 退避 / 错误分类
// ======================================================================

#[test]
fn retryable_errors_use_500ms_then_1s_backoff_then_succeed() {
    let mut driver = ScriptedDriver::new(vec![
        transport_error(),
        protocol(500, "internal", true),
        round(2, 2, 2, true),
    ]);
    let result = run_backfill(&mut driver, &task("c1", 0, 2), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::Complete);
    assert_eq!(driver.calls.len(), 3, "首次 + 2 次重试");
    assert_eq!(
        driver.sleeps,
        vec![Duration::from_millis(500), Duration::from_millis(1_000)],
        "重试退避 500ms → 1s"
    );
    assert_eq!(result.rounds, 1, "重试不算续调轮数");
    assert_eq!(result.applied, 2);
    assert_eq!(backfill_notice(&result), None);
    // 所有重试参数不变（同一缺口起点）。
    assert!(
        driver
            .calls
            .iter()
            .all(|call| call == &("c1".to_owned(), 0, 2, 100))
    );
}

#[test]
fn rate_limited_and_timeout_are_retryable() {
    // 429（即使服务端 retryable 标 false 也按契约重试）。
    let mut driver = ScriptedDriver::new(vec![
        protocol(429, "too_many_requests", false),
        round(1, 1, 1, true),
    ]);
    let result = run_backfill(&mut driver, &task("c1", 0, 1), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::Complete);
    assert_eq!(driver.calls.len(), 2);
    assert_eq!(driver.sleeps, vec![Duration::from_millis(500)]);

    // 单次调用超时（worker run_op 总时限）→ 视为可重试网络错误。
    let mut driver = ScriptedDriver::new(vec![Step::Timeout, Step::Timeout, round(1, 1, 1, true)]);
    let result = run_backfill(&mut driver, &task("c1", 0, 1), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::Complete);
    assert_eq!(driver.calls.len(), 3);
    assert_eq!(
        driver.sleeps,
        vec![Duration::from_millis(500), Duration::from_millis(1_000)]
    );
}

#[test]
fn retryable_errors_exhaust_attempts_then_fail_with_notice() {
    let mut driver = ScriptedDriver::new(vec![
        transport_error(),
        transport_error(),
        transport_error(),
    ]);
    let result = run_backfill(&mut driver, &task("c1", 0, 5), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::Failed);
    assert_eq!(driver.calls.len(), 3, "最多 3 次尝试（首次 + 2 次重试）");
    assert_eq!(
        driver.sleeps,
        vec![Duration::from_millis(500), Duration::from_millis(1_000)],
        "两次重试前各退避一次（不再多睡）"
    );
    assert_eq!(driver.leftover_steps(), 0);
    assert!(result.detail.contains("已尝试 3 次"), "{}", result.detail);
    assert!(
        result.detail.contains("连接失败（测试）"),
        "{}",
        result.detail
    );
    let notice = backfill_notice(&result).expect("最终失败 → Notice");
    assert!(notice.contains("消息补拉失败"), "{notice}");
    assert!(notice.contains("已尝试 3 次"), "{notice}");
}

#[test]
fn retry_budget_is_per_round_and_resets_after_success() {
    // 第 1 轮：Transport 失败 1 次后成功但 complete=false；第 2 轮：再失败 2 次后成功。
    let mut driver = ScriptedDriver::new(vec![
        transport_error(),
        round(10, 10, 10, false),
        transport_error(),
        transport_error(),
        round(2, 2, 12, true),
    ]);
    let result = run_backfill(&mut driver, &task("c1", 0, 12), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::Complete);
    assert_eq!(result.rounds, 2);
    assert_eq!(driver.calls.len(), 5);
    assert_eq!(driver.sleeps.len(), 3);
    assert_eq!(result.applied, 12);
}

#[test]
fn auth_errors_are_not_retried_and_produce_no_notice() {
    for step in [
        Step::Err(CoreError::AuthRequired {
            reason: pod_core::error::AuthRequiredReason::TokenRejected,
        }),
        protocol(401, "invalid_token", false),
    ] {
        let mut driver = ScriptedDriver::new(vec![step]);
        let result = run_backfill(&mut driver, &task("c1", 0, 5), &BackfillPolicy::default());
        assert_eq!(
            result.outcome,
            BackfillRunOutcome::Auth,
            "401/AuthRequired → 交既有认证失效路径"
        );
        assert_eq!(driver.calls.len(), 1, "认证错误不重试");
        assert!(driver.sleeps.is_empty(), "认证错误不退避");
        assert_eq!(
            backfill_notice(&result),
            None,
            "不重复弹 Notice（core 已发 Event::AuthRequired）"
        );
        assert!(result.detail.is_empty());
    }
}

#[test]
fn not_found_404_is_terminal_once_and_gets_notice() {
    let mut driver = ScriptedDriver::new(vec![protocol(404, "not_found", false)]);
    let result = run_backfill(&mut driver, &task("c1", 0, 5), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::NotFound);
    assert_eq!(driver.calls.len(), 1, "404 不重试");
    assert!(driver.sleeps.is_empty());
    let notice = backfill_notice(&result).expect("404 → Notice");
    assert!(notice.contains("消息补拉失败"), "{notice}");
    assert!(notice.contains("404"), "{notice}");
    assert!(notice.contains("c1"), "{notice}");
}

#[test]
fn fatal_errors_are_not_retried_and_get_notice() {
    for step in [
        protocol(400, "invalid_request", false),
        Step::Err(CoreError::NotReady {
            reason: "网络层未配置".to_owned(),
        }),
        Step::Err(CoreError::Cancelled),
    ] {
        let mut driver = ScriptedDriver::new(vec![step]);
        let result = run_backfill(&mut driver, &task("c1", 0, 5), &BackfillPolicy::default());
        assert_eq!(result.outcome, BackfillRunOutcome::Failed);
        assert_eq!(driver.calls.len(), 1, "非重试错误只调用一次");
        assert!(driver.sleeps.is_empty());
        let notice = backfill_notice(&result).expect("最终失败 → Notice");
        assert!(notice.contains("消息补拉失败"), "{notice}");
    }
}

#[test]
fn interrupted_call_or_sleep_stops_silently() {
    // 调用本身被 worker 退出打断。
    let mut driver = ScriptedDriver::new(vec![Step::Interrupted]);
    let result = run_backfill(&mut driver, &task("c1", 0, 5), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::Interrupted);
    assert_eq!(driver.calls.len(), 1);
    assert_eq!(backfill_notice(&result), None, "worker 退出静默");

    // 重试退避等待期间 worker 退出（sleep 返回 false）→ 不再调用 core、静默。
    let mut driver = ScriptedDriver::with_sleep_results(
        vec![transport_error(), round(1, 1, 1, true)],
        vec![false],
    );
    let result = run_backfill(&mut driver, &task("c1", 0, 1), &BackfillPolicy::default());
    assert_eq!(result.outcome, BackfillRunOutcome::Interrupted);
    assert_eq!(driver.calls.len(), 1, "退避被打断后不得再调用 core");
    assert_eq!(driver.sleeps, vec![Duration::from_millis(500)]);
    assert_eq!(backfill_notice(&result), None);
}

#[test]
fn error_classification_table_matches_contract() {
    let cases: Vec<(CoreError, BackfillErrorKind)> = vec![
        (
            CoreError::Transport {
                kind: pod_core::error::TransportKind::Timeout,
                message: "超时".to_owned(),
                retryable: false,
            },
            BackfillErrorKind::Retryable,
        ),
        (
            CoreError::Backpressure("忙".to_owned()),
            BackfillErrorKind::Retryable,
        ),
        (
            CoreError::Protocol {
                status: 500,
                code: "internal".to_owned(),
                message: String::new(),
                retryable: true,
                details: None,
            },
            BackfillErrorKind::Retryable,
        ),
        (
            CoreError::Protocol {
                status: 503,
                code: "unavailable".to_owned(),
                message: String::new(),
                retryable: true,
                details: None,
            },
            BackfillErrorKind::Retryable,
        ),
        (
            CoreError::Protocol {
                status: 429,
                code: "too_many_requests".to_owned(),
                message: String::new(),
                retryable: false,
                details: None,
            },
            BackfillErrorKind::Retryable,
        ),
        (
            CoreError::Protocol {
                status: 401,
                code: "invalid_token".to_owned(),
                message: String::new(),
                retryable: false,
                details: None,
            },
            BackfillErrorKind::Auth,
        ),
        (
            CoreError::AuthRequired {
                reason: pod_core::error::AuthRequiredReason::TokenRejected,
            },
            BackfillErrorKind::Auth,
        ),
        (
            CoreError::Protocol {
                status: 404,
                code: "not_found".to_owned(),
                message: String::new(),
                retryable: false,
                details: None,
            },
            BackfillErrorKind::NotFound,
        ),
        (
            CoreError::Protocol {
                status: 400,
                code: "invalid_request".to_owned(),
                message: String::new(),
                retryable: false,
                details: None,
            },
            BackfillErrorKind::Fatal,
        ),
        (
            CoreError::NotReady {
                reason: "未登录".to_owned(),
            },
            BackfillErrorKind::Fatal,
        ),
        (CoreError::Cancelled, BackfillErrorKind::Fatal),
        (
            CoreError::Internal {
                incident_id: "x".to_owned(),
            },
            BackfillErrorKind::Fatal,
        ),
    ];
    for (error, expected) in cases {
        assert_eq!(
            classify_backfill_error(&error),
            expected,
            "分类不符：{error:?}"
        );
    }
}

#[test]
fn notice_fallback_for_empty_failure_detail() {
    let result = BackfillRunResult {
        outcome: BackfillRunOutcome::Failed,
        fetched: 0,
        applied: 0,
        last_seq: 0,
        rounds: 1,
        detail: "   ".to_owned(),
    };
    let notice = backfill_notice(&result).expect("失败必须有 Notice");
    assert!(notice.contains("消息补拉失败"), "{notice}");
}

// ======================================================================
// 直接驱动 Worker（不 spawn 线程 / 不启动 GUI）：pump 集成 + 下一轮转发
// ======================================================================
// 共享夹具（`manual_worker` / `drain_events` / `login_worker`）已上移到 `worker::tests`
//（多个测试子模块共用；不 spawn worker 线程，直接驱动 `Worker` 内部方法）。

/// 一条协议 `Message`（供 `GET /conversations/c1/messages?afterSeq=` 分页响应）。
fn page_message_json(seq: i64) -> serde_json::Value {
    serde_json::json!({
        "messageId": format!("m{seq}"),
        "conversationId": "c1",
        "seq": seq,
        "sender": {"kind": "agent", "id": "a1", "name": "助手"},
        "text": format!("补回消息 {seq}"),
        "at": 1_766_580_000_000_i64 + seq,
        "attachments": [],
        "mentions": []
    })
}

/// `MessagePage` 响应（`seqs` 升序；`hasMore=false` 表示服务端无更多）。
fn message_page_json(seqs: &[i64], has_more: bool, last_seq: i64) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = seqs.iter().map(|seq| page_message_json(*seq)).collect();
    serde_json::json!({
        "conversationId": "c1",
        "messages": messages,
        "hasMore": has_more,
        "headSeq": seqs.first(),
        "tailSeq": seqs.last(),
        "lastSeq": last_seq
    })
}

/// 注入一条 `Event::BackfillNeeded`（经 core 公共 `apply_sync_event` 进入 core 事件队列，
/// 与真实同步监督器产生的路径一致）。
fn inject_backfill_needed(worker: &mut Worker, after_seq: i64, until_seq: i64) {
    let core = worker.core.as_mut().expect("core 应已打开");
    let produced = core
        .apply_sync_event(SyncEvent::BackfillNeeded(BackfillRequest {
            conversation_id: "c1".to_owned(),
            after_seq,
            until_seq,
            reason: BackfillReason::GapOnLiveFrame,
        }))
        .expect("apply_sync_event(BackfillNeeded)");
    assert!(
        produced
            .iter()
            .any(|event| matches!(event, Event::BackfillNeeded(_))),
        "BackfillNeeded 应进入 core 事件队列"
    );
}

/// §6 核心路径：`pump_core_events` 收到 `BackfillNeeded` → 清空补齐 → **下一轮** pump 才把
/// `MessageAppended(replay=true)` 走既有转发；成功静默（无 Notice）；不递归 pump。
#[test]
fn worker_pump_backfills_gap_then_next_pump_forwards_appended_messages() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    inject_backfill_needed(&mut worker, 0, 2);
    // 补拉调用：GET /conversations/c1/messages?limit=100&afterSeq=0 → 返回 seq 1、2（无更多）。
    transport.respond_ok(message_page_json(&[1, 2], false, 2));

    // 第一轮 pump：收集 BackfillNeeded → 循环结束后补拉；不递归 pump。
    worker.pump_core_events();
    let first = drain_events(&rx);
    assert!(
        !first
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "成功补拉应静默（不弹 Notice）：{first:?}"
    );
    assert!(
        !first.iter().any(|event| match event {
            WorkerEvent::Core(inner) => inner
                .iter()
                .any(|inner| matches!(inner, Event::MessageAppended { .. })),
            _ => false,
        }),
        "不得在本次调用内递归转发补回消息（留待下一轮 pump）：{first:?}"
    );

    // 请求参数：limit=100 & afterSeq=0（契约 §3/§6：host 传 100）。
    let urls = transport.urls();
    let backfill_url = urls
        .iter()
        .find(|url| url.contains("/conversations/c1/messages") && url.contains("afterSeq="))
        .unwrap_or_else(|| panic!("应有 afterSeq 补拉请求：{urls:?}"));
    assert!(backfill_url.contains("limit=100"), "{backfill_url}");
    assert!(backfill_url.contains("afterSeq=0"), "{backfill_url}");
    assert_eq!(
        urls.iter()
            .filter(|url| url.contains("/conversations/c1/messages") && url.contains("afterSeq="))
            .count(),
        1,
        "complete=true → 只调用一轮（不续调）：{urls:?}"
    );

    // 补回已落本地库（core 职责：apply_sync_event → DB）。
    let page = worker
        .core
        .as_ref()
        .expect("core")
        .messages_page("c1", MessageAnchor::Latest, 50)
        .expect("读本地消息页");
    let seqs: Vec<i64> = page.messages.iter().map(|row| row.seq).collect();
    assert_eq!(seqs, vec![1, 2], "补回 seq 1/2 应按序落库");
    assert!(
        page.messages
            .iter()
            .all(|row| row.text.starts_with("补回消息")),
        "补回正文来自服务端页"
    );

    // 下一轮 pump：既有 MessageAppended(replay=true) 分支转发 + 会话快照刷新。
    worker.pump_core_events();
    let second = drain_events(&rx);
    let appended: Vec<(i64, bool)> = second
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Core(inner) => Some(inner),
            _ => None,
        })
        .flatten()
        .filter_map(|event| match event {
            Event::MessageAppended { message, replay } => Some((message.seq, *replay)),
            _ => None,
        })
        .collect();
    assert_eq!(
        appended,
        vec![(1, true), (2, true)],
        "下一轮 pump 应把补回消息按 seq 升序经既有 Core(MessageAppended) 转发：{second:?}"
    );
    assert!(
        second
            .iter()
            .any(|event| matches!(event, WorkerEvent::Conversations(_))),
        "补回消息应触发既有会话快照刷新：{second:?}"
    );
    assert!(
        !second
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "成功路径全程静默：{second:?}"
    );
    assert_eq!(transport.pending(), 0, "脚本应全部消费");
}

/// §6 同一批多个缺口（同一会话两段）：按收集顺序逐个补拉、互不阻塞/不丢请求。
#[test]
fn worker_pump_processes_multiple_gap_requests_in_one_batch() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    // 同一事件批里两条 BackfillNeeded：c1 (0,1] 与 c1 (2,3]。
    inject_backfill_needed(&mut worker, 0, 1);
    inject_backfill_needed(&mut worker, 2, 3);
    transport.respond_ok(message_page_json(&[1], false, 1));
    transport.respond_ok(message_page_json(&[3], false, 3));

    worker.pump_core_events();
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "两个缺口都成功应静默：{events:?}"
    );
    let after_urls: Vec<String> = transport
        .urls()
        .into_iter()
        .filter(|url| url.contains("afterSeq="))
        .collect();
    assert_eq!(after_urls.len(), 2, "两个缺口各补拉一次：{after_urls:?}");
    assert!(after_urls[0].contains("afterSeq=0"), "{}", after_urls[0]);
    assert!(after_urls[1].contains("afterSeq=2"), "{}", after_urls[1]);
    assert_eq!(transport.pending(), 0);

    let page = worker
        .core
        .as_ref()
        .expect("core")
        .messages_page("c1", MessageAnchor::Latest, 50)
        .expect("读本地消息页");
    let seqs: Vec<i64> = page.messages.iter().map(|row| row.seq).collect();
    assert_eq!(seqs, vec![1, 3], "两段缺口的消息都已落库");

    worker.pump_core_events();
    let forwarded: Vec<i64> = drain_events(&rx)
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Core(inner) => Some(inner),
            _ => None,
        })
        .flatten()
        .filter_map(|event| match event {
            Event::MessageAppended { message, .. } => Some(message.seq),
            _ => None,
        })
        .collect();
    assert_eq!(forwarded, vec![1, 3], "下一轮 pump 转发全部补回消息");
}

/// §6 失败路径：404 → 一次调用、`WorkerEvent::Notice` 提示（不重试、不崩溃、不转发消息）。
#[test]
fn worker_pump_404_emits_notice_once_and_does_not_retry() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    inject_backfill_needed(&mut worker, 0, 3);
    transport.respond_error(404, "not_found", "会话不存在或已删除");
    worker.pump_core_events();
    let events = drain_events(&rx);
    let notices: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Notice(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 1, "404 应恰好一条 Notice：{events:?}");
    assert!(
        notices[0].contains("消息补拉失败") && notices[0].contains("404"),
        "{}",
        notices[0]
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Core(_))),
        "失败不得转发补回消息：{events:?}"
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1,
        "404 非重试 → 只调用一次"
    );
    assert_eq!(transport.pending(), 0);

    // 不 panic / worker 仍可继续：再注入一个缺口（正常页）仍能补拉成功（后续新帧可重试）。
    inject_backfill_needed(&mut worker, 0, 1);
    transport.respond_ok(message_page_json(&[1], false, 1));
    worker.pump_core_events();
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "后续缺口补拉成功应静默：{events:?}"
    );
}

/// §6 重试：可重试错误（500）连续 3 次 → 3 次尝试后 `Notice`（测试配置退避 1ms/2ms）；
/// 期间不会把瞬时失败当 `Event::Error` 弹「同步异常」。
#[test]
fn worker_pump_retryable_failure_exhausts_attempts_then_notice() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    inject_backfill_needed(&mut worker, 0, 4);
    transport.respond_error(500, "internal", "服务端临时错误");
    transport.respond_error(500, "internal", "服务端临时错误");
    transport.respond_error(500, "internal", "服务端临时错误");
    worker.pump_core_events();
    let events = drain_events(&rx);
    let notices: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Notice(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 1, "最终失败恰好一条 Notice：{events:?}");
    assert!(
        notices[0].contains("消息补拉失败") && notices[0].contains("已尝试 3 次"),
        "{}",
        notices[0]
    );
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        3,
        "首次 + 2 次重试 = 3 次尝试"
    );
    assert_eq!(transport.pending(), 0);
}

/// §6 续调：`complete=false` → 以 `(last_seq, until_seq)` 续调；两轮后 complete → 成功静默。
#[test]
fn worker_pump_continues_when_core_reports_incomplete() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    inject_backfill_needed(&mut worker, 0, 120);
    // 第 1 次调用：一页 100 条、hasMore=true（until 120 未覆盖 → complete=false）。
    let first: Vec<i64> = (1..=100).collect();
    transport.respond_ok(message_page_json(&first, true, 120));
    // 第 2 次调用：afterSeq=100 → seq 101..120、无更多 → complete=true。
    let second: Vec<i64> = (101..=120).collect();
    transport.respond_ok(message_page_json(&second, false, 120));

    worker.pump_core_events();
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "两轮续调完成应静默：{events:?}"
    );
    let after_urls: Vec<String> = transport
        .urls()
        .into_iter()
        .filter(|url| url.contains("afterSeq="))
        .collect();
    assert_eq!(
        after_urls.len(),
        2,
        "complete=false → 续调一次：{after_urls:?}"
    );
    assert!(after_urls[0].contains("afterSeq=0"), "{}", after_urls[0]);
    assert!(
        after_urls[1].contains("afterSeq=100"),
        "续调以 last_seq 为 afterSeq：{}",
        after_urls[1]
    );
    assert!(after_urls[1].contains("untilSeq") || after_urls[1].contains("afterSeq=100"));
    assert_eq!(transport.pending(), 0);
    // 下一轮 pump 转发 120 条（抽样首尾）。
    worker.pump_core_events();
    let second_events = drain_events(&rx);
    let seqs: Vec<i64> = second_events
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Core(inner) => Some(inner),
            _ => None,
        })
        .flatten()
        .filter_map(|event| match event {
            Event::MessageAppended { message, .. } => Some(message.seq),
            _ => None,
        })
        .collect();
    assert_eq!(seqs.len(), 120, "两轮补回 1..=120");
    assert_eq!(seqs.first(), Some(&1));
    assert_eq!(seqs.last(), Some(&120));
}

/// §6 401/AuthRequired：不弹错误 Notice；core 已 note_net_error → `Event::AuthRequired` 入队，
/// 下一轮 pump 走既有 `on_auth_required` → `LoggedOut`（认证失效路径）。
#[test]
fn worker_pump_auth_required_skips_notice_and_next_pump_logs_out() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    login_worker(&mut worker, &transport, &rx);

    inject_backfill_needed(&mut worker, 0, 3);
    // 401 invalid_token（core 应映射 AuthRequired 并 note_net_error → Event::AuthRequired）。
    transport.respond_error(401, "invalid_token", "token 已失效");
    worker.pump_core_events();
    let events = drain_events(&rx);
    let notices: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            WorkerEvent::Notice(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        notices.is_empty(),
        "401/AuthRequired 不得重复弹错误 Notice：{notices:?} / {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::LoggedOut { .. })),
        "本轮尚未处理 AuthRequired（留待下一轮 pump）：{events:?}"
    );

    // 下一轮 pump：既有 AuthRequired 分支 → LoggedOut（认证失效路径）。
    worker.pump_core_events();
    let next = drain_events(&rx);
    assert!(
        next.iter()
            .any(|event| matches!(event, WorkerEvent::LoggedOut { reason: Some(reason) } if reason.contains("登录状态失效"))),
        "401 应交既有认证失效路径（LoggedOut）：{next:?}"
    );
    assert!(
        next.iter().any(|event| matches!(
            event,
            WorkerEvent::State {
                state: ConnState::Idle,
                ..
            }
        )),
        "认证失效后回 Idle：{next:?}"
    );
    // 认证失效后：401 不重试（只发起过 1 次补拉）；即使队列里还有 BackfillNeeded 也不再补拉
    // （logged_in=false → `process_backfill_requests` 直接忽略）。
    // 认证失效后：即使队列里又来了 BackfillNeeded 也不再补拉（logged_in=false 直接忽略）。
    inject_backfill_needed(&mut worker, 0, 1);
    worker.pump_core_events();
    let _ = drain_events(&rx);
    assert_eq!(
        transport
            .urls()
            .iter()
            .filter(|url| url.contains("afterSeq="))
            .count(),
        1,
        "认证失效后的 BackfillNeeded 不得再发补拉请求：{:?}",
        transport.urls()
    );
}

/// 登出后残留的 `BackfillNeeded`：不联网补拉（logged_in=false）。
#[test]
fn worker_ignores_backfill_when_not_logged_in() {
    let transport = Arc::new(ScriptTransport::new());
    let (mut worker, rx) = manual_worker(Arc::clone(&transport));
    // 未登录（不调用 login_worker）；core 已启动、网络未配置。
    inject_backfill_needed(&mut worker, 0, 3);
    worker.pump_core_events();
    let events = drain_events(&rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, WorkerEvent::Notice(_))),
        "未登录时忽略 BackfillNeeded（不补拉不弹错）：{events:?}"
    );
    assert!(
        !transport.urls().iter().any(|url| url.contains("afterSeq=")),
        "未登录不得发补拉请求：{:?}",
        transport.urls()
    );
}
