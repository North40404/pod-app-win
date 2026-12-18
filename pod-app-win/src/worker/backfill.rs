//! 消息缺口补拉（Backfill）host 侧：`Event::BackfillNeeded` → `Core::backfill_conversation`。
//!
//! 契约：`docs/pod-app-android/10-Backfill契约与记录.md` §2 D-BF4/D-BF5/D-BF8、§3、§6。
//! 职责边界（D-BF2）：分页拉取 / 落库 / 事件 / 回填水位都在 core；本模块只做：
//!
//! 1. **收集/归并**本批 `BackfillNeeded`（[`plan_backfill_tasks`]：去重、跳过无缺口）；
//! 2. **调用状态机** [`run_backfill`]（纯逻辑、可注入测试）：
//!    - 一轮 = 一次 `core.backfill_conversation(conv, after_seq, until_seq, limit=100)`；
//!    - `complete=false` → 以 `(last_seq, until_seq)` 续调，总计 ≤ [`BACKFILL_MAX_ROUNDS`] 轮；
//!      仍不 complete（或 `last_seq` 未前进）→ 按失败处理；
//!    - 可重试错误（`Transport` / 5xx / 429 / 单次调用超时 / `Backpressure`）最多
//!      [`BACKFILL_MAX_ATTEMPTS`] 次尝试（首次 + 2 次重试），重试前退避 500ms、1s；
//!    - 404 → `NotFound`（非重试）；401/`AuthRequired` → `Auth`（交既有认证失效路径）；
//!      其它（400/NotReady/…）→ `Failed` 不重试；
//! 3. **结果 → Notice** [`backfill_notice`]：成功**静默**（补回消息由**下一轮** pump 的既有
//!    `MessageAppended/Updated` 进入 UI 转发/会话快照）；404/最终失败 → `WorkerEvent::Notice`；
//!    401/AuthRequired 与 worker 中断 → 不弹 Notice。
//!
//! 线程：全部在 worker 线程（driver 用 worker 的网络 runtime `run_op`）；UI 线程不参与、不阻塞。
//! **不递归 pump**：补回的消息事件留在 core 事件队列，由主循环下一轮 `pump_core_events` 消费
//! （`recv_timeout(tick)` 40ms 后即再 pump；`emit` 的唤醒保证 UI 及时重绘）。

use super::*;

use pod_core::sync::BackfillRequest;

/// 单次 `backfill_conversation` 的 `limit`（D-BF4：host 传 100；core 允许 1..=200）。
pub const BACKFILL_PAGE_LIMIT: u32 = 100;
/// 每个缺口最多续调轮数（D-BF4：「总计 ≤10 轮/缺口」）。
pub const BACKFILL_MAX_ROUNDS: u32 = 10;
/// 每轮可重试错误最多尝试次数（含首次；即首次 + 2 次重试；§6「重试 3 次（500ms/1s 退避）」）。
///
/// 解释：契约的「重试 3 次（500ms/1s 退避）」按「最多 3 次尝试、两次重试退避 500ms/1s」实现
/// （与 D-BF7 Android 的「最多 3 次（0.5s/1s 退避）」同一读法）；改 [`BACKFILL_RETRY_BACKOFF`]
/// 与 `WorkerConfig::backfill_max_attempts` 即可调整。
pub const BACKFILL_MAX_ATTEMPTS: u32 = 3;
/// 重试退避：第 1 次重试前 500ms、第 2 次重试前 1s（§6）。
pub const BACKFILL_RETRY_BACKOFF: [Duration; 2] =
    [Duration::from_millis(500), Duration::from_millis(1_000)];

/// 补拉策略（`WorkerConfig` 可覆盖次数/退避；页大小与轮数固定按契约）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackfillPolicy {
    /// 单次调用 `limit`。
    pub limit: u32,
    /// 每缺口最多续调轮数。
    pub max_rounds: u32,
    /// 每轮最多尝试次数（含首次）。
    pub max_attempts: u32,
    /// 重试退避表；第 `attempt` 次尝试失败后取 `backoff[min(attempt-1, len-1)]`。
    pub backoff: [Duration; 2],
}

impl Default for BackfillPolicy {
    fn default() -> Self {
        Self {
            limit: BACKFILL_PAGE_LIMIT,
            max_rounds: BACKFILL_MAX_ROUNDS,
            max_attempts: BACKFILL_MAX_ATTEMPTS,
            backoff: BACKFILL_RETRY_BACKOFF,
        }
    }
}

impl BackfillPolicy {
    /// 从 worker 配置构造（次数/退避可由 `WorkerConfig` 覆盖；页大小/轮数固定）。
    #[must_use]
    pub(crate) fn from_config(config: &WorkerConfig) -> Self {
        Self {
            max_attempts: config.backfill_max_attempts.max(1),
            backoff: config.backfill_backoff,
            ..Self::default()
        }
    }

    /// 第 `attempt` 次尝试失败后的退避时长（`attempt` 从 1 起）。
    ///
    /// 默认策略下只会用到 `attempt=1,2` → `500ms`、`1s`。若把 `max_attempts` 调大（如 4 = 3 次
    /// 重试），超出退避表的部分按最后一档指数翻倍（1s → 2s → 4s…，封顶 60s）。
    #[must_use]
    pub(crate) fn backoff_after(&self, attempt: u32) -> Duration {
        let index = usize::try_from(attempt.saturating_sub(1)).unwrap_or(usize::MAX);
        let last = self.backoff.len().saturating_sub(1);
        let base = self
            .backoff
            .get(index.min(last))
            .copied()
            .unwrap_or(Duration::ZERO);
        let extra = index.saturating_sub(last).min(6) as u32;
        let millis = u64::try_from(base.as_millis())
            .unwrap_or(u64::MAX)
            .saturating_mul(1_u64 << extra)
            .min(60_000);
        Duration::from_millis(millis)
    }
}

/// 一个缺口的补拉任务（`(after_seq, until_seq]`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackfillTask {
    /// 会话 id（`c{n}`/`g{n}`）。
    pub conversation_id: String,
    /// 起点（不含；直接作为 `afterSeq`）。
    pub after_seq: i64,
    /// 目标（含；到达即闭合）。
    pub until_seq: i64,
}

/// 一轮 `backfill_conversation` 的返回值投影（与 core `BackfillOutcome` 同字段）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct BackfillRound {
    /// 本次从服务端读到的消息条数（含已存在/重复）。
    pub fetched: u32,
    /// 实际落库/更新/结算的条数。
    pub applied: u32,
    /// 本次处理到的最大 seq（无则 = after_seq）。
    pub last_seq: i64,
    /// 是否已覆盖 `until_seq` 或服务端无更多。
    pub complete: bool,
}

/// driver 调用失败分类（区分 worker 中断 / 单次超时 / core 错误）。
#[derive(Debug)]
pub(crate) enum BackfillCallError {
    /// core 返回的错误（见 [`classify_backfill_error`]）。
    Core(CoreError),
    /// 单次调用超过 worker 的总时限（`command_timeout`）→ 按可重试网络错误处理。
    Timeout,
    /// worker 退出/取消 → 静默停止，不弹 Notice。
    Interrupted,
}

/// 可重试分类（D-BF5/D-BF8）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackfillErrorKind {
    /// Transport / 5xx / 429 / Backpressure：退避后重试（≤ `max_attempts`）。
    Retryable,
    /// 401 / `AuthRequired`：交既有认证失效路径（core 已 note_net_error/发 AuthRequired）。
    Auth,
    /// 404：非重试；Notice 提示（会话不存在/已删除/已清理）。
    NotFound,
    /// 其它非重试错误（400/NotReady/…）：直接 Notice。
    Fatal,
}

/// 补拉错误 → host 处理分类（纯函数）。
///
/// - `AuthRequired` 或 `Protocol{status:401}` → [`BackfillErrorKind::Auth`]；
/// - `Protocol{status:404}` → [`BackfillErrorKind::NotFound`]；
/// - `Transport` / `Backpressure` / `Protocol{retryable:true}` / 5xx / 429 → `Retryable`；
/// - 其它（400、NotReady、Config、Crypto、Storage、Internal、Cancelled…）→ `Fatal`。
#[must_use]
pub(crate) fn classify_backfill_error(error: &CoreError) -> BackfillErrorKind {
    match error {
        CoreError::AuthRequired { .. } => BackfillErrorKind::Auth,
        CoreError::Protocol { status: 401, .. } => BackfillErrorKind::Auth,
        CoreError::Protocol { status: 404, .. } => BackfillErrorKind::NotFound,
        CoreError::Protocol {
            status, retryable, ..
        } if *retryable || *status == 429 || *status >= 500 => BackfillErrorKind::Retryable,
        CoreError::Transport { .. } | CoreError::Backpressure(_) => BackfillErrorKind::Retryable,
        _ => BackfillErrorKind::Fatal,
    }
}

/// 补拉结束类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackfillRunOutcome {
    /// 已覆盖 `until_seq` 或服务端无更多（`complete=true`）→ 成功**静默**。
    Complete,
    /// 401/AuthRequired → 不弹 Notice（core 已发 `Event::AuthRequired`，下一轮 pump 走认证失效）。
    Auth,
    /// 404 → Notice（会话不存在/已删除）。
    NotFound,
    /// 重试耗尽 / 不可重试错误 / 续调达上限仍未 complete → Notice。
    Failed,
    /// worker 退出/取消 → 静默停止。
    Interrupted,
}

/// [`run_backfill`] 结果（含诊断计数与 Notice 文案）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackfillRunResult {
    /// 结束类别。
    pub outcome: BackfillRunOutcome,
    /// 累计 `fetched`。
    pub fetched: u32,
    /// 累计 `applied`（「已补回 N 条」口径）。
    pub applied: u32,
    /// 最后一次已知进度（`until` 未覆盖时即续调起点）。
    pub last_seq: i64,
    /// 实际调用轮数（不含重试）。
    pub rounds: u32,
    /// `NotFound`/`Failed` 的可读 Notice 文案；其它类别为空。
    pub detail: String,
}

impl BackfillRunResult {
    fn new(task: &BackfillTask) -> Self {
        Self {
            outcome: BackfillRunOutcome::Complete,
            fetched: 0,
            applied: 0,
            last_seq: task.after_seq,
            rounds: 0,
            detail: String::new(),
        }
    }
}

/// 补拉 driver（生产 = core + worker 网络 runtime；测试 = 脚本化假实现）。
///
/// 抽象只保留三件事：一轮 core 调用、退避等待（可被 worker 退出打断）、以及「是否已退出」。
pub(crate) trait BackfillDriver {
    /// 调用一轮 core 补拉（`after_seq` 已按续调更新；`limit` 来自策略）。
    fn call(
        &mut self,
        conversation_id: &str,
        after_seq: i64,
        until_seq: i64,
        limit: u32,
    ) -> Result<BackfillRound, BackfillCallError>;

    /// 退避等待；返回 `false` 表示等待期间 worker 退出/取消（静默停止）。
    fn sleep(&mut self, duration: Duration) -> bool;
}

/// 把 core 错误/driver 错误转成可读详情（不含敏感数据）。
fn describe_backfill_error(error: &BackfillCallError) -> String {
    match error {
        BackfillCallError::Core(error) => error.to_string(),
        BackfillCallError::Timeout => {
            format!("补拉请求超时（{COMMAND_TIMEOUT_SECONDS}s）")
        }
        BackfillCallError::Interrupted => "已中止".to_owned(),
    }
}

/// 补拉状态机（纯逻辑，可注入 driver；不访问 Core/网络/时钟/线程）。
///
/// 语义（契约 D-BF4/D-BF5/D-BF8、§6）：
/// - `until_seq <= after_seq` → 立即 `Complete`（不调用 driver）；
/// - 每轮成功：累计 `fetched/applied`、更新 `last_seq`、`rounds += 1`；
///   - `complete=true` → `Complete`（成功）；
///   - `complete=false` → `after_seq = last_seq` 续调；`last_seq <= after_seq`（未推进）→ `Failed`；
///   - 达到 `max_rounds` 仍未 complete → `Failed`（按失败处理）；
/// - 每轮内：可重试错误在 `attempt < max_attempts` 时 `sleep(backoff_after(attempt))` 后重试；
///   尝试用尽 → `Failed`；`Auth` → `Auth`；`NotFound` → `NotFound`；其它 → `Failed`；
/// - `Interrupted` 或 `sleep` 返回 `false` → `Interrupted`（静默）。
pub(crate) fn run_backfill(
    driver: &mut dyn BackfillDriver,
    task: &BackfillTask,
    policy: &BackfillPolicy,
) -> BackfillRunResult {
    let mut result = BackfillRunResult::new(task);
    if task.until_seq <= task.after_seq {
        // 无缺口（防御：core 也会立即 Ok complete；host 不浪费一次调用）。
        return result;
    }
    let mut after = task.after_seq;
    while result.rounds < policy.max_rounds {
        result.rounds = result.rounds.saturating_add(1);
        let mut attempt: u32 = 0;
        let round = loop {
            attempt = attempt.saturating_add(1);
            match driver.call(&task.conversation_id, after, task.until_seq, policy.limit) {
                Ok(round) => break round,
                Err(BackfillCallError::Interrupted) => {
                    result.outcome = BackfillRunOutcome::Interrupted;
                    result.detail.clear();
                    return result;
                }
                Err(error) => {
                    let kind = match &error {
                        BackfillCallError::Core(core_error) => classify_backfill_error(core_error),
                        BackfillCallError::Timeout => BackfillErrorKind::Retryable,
                        BackfillCallError::Interrupted => BackfillErrorKind::Retryable,
                    };
                    match kind {
                        BackfillErrorKind::Auth => {
                            // 不弹 Notice：core 已 note_net_error → Event::AuthRequired 入队，
                            // 下一轮 pump 走既有 on_auth_required 认证失效路径。
                            result.outcome = BackfillRunOutcome::Auth;
                            result.detail.clear();
                            return result;
                        }
                        BackfillErrorKind::NotFound => {
                            result.outcome = BackfillRunOutcome::NotFound;
                            result.detail = format!(
                                "消息补拉失败：会话 {} 不存在或已删除（404）",
                                task.conversation_id
                            );
                            return result;
                        }
                        BackfillErrorKind::Fatal => {
                            result.outcome = BackfillRunOutcome::Failed;
                            result.detail =
                                format!("消息补拉失败：{}", describe_backfill_error(&error));
                            return result;
                        }
                        BackfillErrorKind::Retryable => {
                            if attempt >= policy.max_attempts {
                                result.outcome = BackfillRunOutcome::Failed;
                                result.detail = format!(
                                    "消息补拉失败：{}（已尝试 {attempt} 次）",
                                    describe_backfill_error(&error)
                                );
                                return result;
                            }
                            let backoff = policy.backoff_after(attempt);
                            if !driver.sleep(backoff) {
                                result.outcome = BackfillRunOutcome::Interrupted;
                                result.detail.clear();
                                return result;
                            }
                        }
                    }
                }
            }
        };
        result.fetched = result.fetched.saturating_add(round.fetched);
        result.applied = result.applied.saturating_add(round.applied);
        result.last_seq = round.last_seq;
        if round.complete {
            result.outcome = BackfillRunOutcome::Complete;
            result.detail.clear();
            return result;
        }
        if round.last_seq <= after {
            // 未 complete 且没有前进：再续调只会死循环 → 按失败处理（保留后续新帧/重连再触发）。
            result.outcome = BackfillRunOutcome::Failed;
            result.detail = format!(
                "消息补拉失败：服务端未返回新的消息（会话 {}，afterSeq={after}，lastSeq={}，untilSeq={}）",
                task.conversation_id, round.last_seq, task.until_seq
            );
            return result;
        }
        after = round.last_seq;
    }
    result.outcome = BackfillRunOutcome::Failed;
    result.detail = format!(
        "消息补拉未完成：会话 {} 已续调 {} 轮仍未覆盖缺口（lastSeq={}，untilSeq={}）",
        task.conversation_id, policy.max_rounds, result.last_seq, task.until_seq
    );
    result
}

/// `BackfillRunResult` → 给 UI 的 `WorkerEvent::Notice`（`None` = 静默）。
///
/// 契约 D-BF8：成功不弹窗（或可选 Notice）→ 这里**成功静默**（保持 UX 平静；补回的消息本身会
/// 在下一轮 pump 进入 `MessageAppended/Updated` 更新聊天/会话列表）；404 与最终失败 → Notice；
/// 401/AuthRequired 与中断不弹 Notice。
#[must_use]
pub(crate) fn backfill_notice(result: &BackfillRunResult) -> Option<String> {
    match result.outcome {
        BackfillRunOutcome::Complete
        | BackfillRunOutcome::Auth
        | BackfillRunOutcome::Interrupted => None,
        BackfillRunOutcome::NotFound | BackfillRunOutcome::Failed => {
            Some(if result.detail.trim().is_empty() {
                "消息补拉失败：请稍后重试或刷新会话列表".to_owned()
            } else {
                result.detail.clone()
            })
        }
    }
}

/// 本批 `BackfillNeeded` → 任务列表：跳过无缺口（`until_seq <= after_seq`）、按
/// `(conversation_id, after_seq, until_seq)` 去重（保留首次出现的顺序）。
#[must_use]
pub(crate) fn plan_backfill_tasks(requests: &[BackfillRequest]) -> Vec<BackfillTask> {
    let mut tasks: Vec<BackfillTask> = Vec::new();
    for request in requests {
        if request.until_seq <= request.after_seq {
            continue;
        }
        let task = BackfillTask {
            conversation_id: request.conversation_id.clone(),
            after_seq: request.after_seq,
            until_seq: request.until_seq,
        };
        if !tasks.contains(&task) {
            tasks.push(task);
        }
    }
    tasks
}

/// 生产 driver：core 调用走 worker 现有网络 runtime（`run_op`，总时限 `command_timeout`，
/// 仅 worker 退出可打断；UI 线程不参与）。
struct WorkerBackfillDriver<'a> {
    core: &'a mut Core,
    net: &'a tokio::runtime::Runtime,
    signal: &'a WorkerSignal,
    timeout: Duration,
    cancel_poll: Duration,
}

impl BackfillDriver for WorkerBackfillDriver<'_> {
    fn call(
        &mut self,
        conversation_id: &str,
        after_seq: i64,
        until_seq: i64,
        limit: u32,
    ) -> Result<BackfillRound, BackfillCallError> {
        // `cancelable=false`：补拉不是「取消登录」对象，只响应 worker 退出（Shutdown）。
        let outcome = run_op(
            self.net,
            self.signal,
            self.timeout,
            self.cancel_poll,
            false,
            self.core
                .backfill_conversation(conversation_id, after_seq, until_seq, limit),
        );
        match outcome {
            Ok(Ok(outcome)) => Ok(BackfillRound {
                fetched: outcome.fetched,
                applied: outcome.applied,
                last_seq: outcome.last_seq,
                complete: outcome.complete,
            }),
            Ok(Err(error)) => Err(BackfillCallError::Core(error)),
            Err(Interrupt::Timeout) => Err(BackfillCallError::Timeout),
            Err(Interrupt::Cancelled | Interrupt::Shutdown) => Err(BackfillCallError::Interrupted),
        }
    }

    fn sleep(&mut self, duration: Duration) -> bool {
        // 小步等待：worker 收到 Shutdown 后尽快退出（不关心 cancelled：补拉不是登录取消对象）。
        let step = self
            .cancel_poll
            .max(Duration::from_millis(5))
            .min(Duration::from_millis(25));
        let deadline = Instant::now() + duration;
        loop {
            if self.signal.shutdown() {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            thread::sleep((deadline - now).min(step));
        }
    }
}

impl Worker {
    /// 处理本批 `Event::BackfillNeeded`（§6）：在事件循环**之后**调用，逐缺口走
    /// [`run_backfill`]；不递归 `pump_core_events`——补回消息的 `MessageAppended/Updated`
    /// 留在 core 事件队列，下一轮 pump 消费（`recv_timeout(tick)` 后即再 pump）。
    pub(super) fn process_backfill_requests(&mut self, requests: &[BackfillRequest]) {
        if requests.is_empty() {
            return;
        }
        if !self.logged_in {
            // 登出/认证失效后队列里残留的 BackfillNeeded：不联网补拉（core 也会拒 NotReady）。
            crate::info!(
                "worker",
                "忽略 {} 条 BackfillNeeded：当前未登录",
                requests.len()
            );
            return;
        }
        let tasks = plan_backfill_tasks(requests);
        if tasks.is_empty() {
            return;
        }
        let policy = BackfillPolicy::from_config(&self.config);
        let timeout = self.config.command_timeout;
        let cancel_poll = self.config.cancel_poll;
        for task in tasks {
            if self.signal.shutdown() {
                break;
            }
            let result = {
                let Some(core) = self.core.as_mut() else {
                    break;
                };
                let mut driver = WorkerBackfillDriver {
                    core,
                    net: &self.net,
                    signal: &self.signal,
                    timeout,
                    cancel_poll,
                };
                run_backfill(&mut driver, &task, &policy)
            };
            match result.outcome {
                BackfillRunOutcome::Auth => {
                    // core 已 note_net_error → Event::AuthRequired 入队；下一轮 pump 走
                    // on_auth_required（既有认证失效路径）。这里不弹重复 Notice，并停止后续缺口。
                    crate::info!(
                        "worker",
                        "消息补拉遇到认证失效（会话 {}）：交由既有 AuthRequired 路径处理",
                        task.conversation_id
                    );
                    break;
                }
                BackfillRunOutcome::Interrupted => {
                    crate::info!(
                        "worker",
                        "消息补拉被 worker 退出中断（会话 {}）",
                        task.conversation_id
                    );
                    break;
                }
                BackfillRunOutcome::Complete => {
                    // 成功静默（`backfill_notice` = None）；日志留痕供诊断（不含正文）。
                    crate::info!(
                        "worker",
                        "消息补拉完成（会话 {}：补回 {} 条，fetched={}，lastSeq={}，轮次 {}）",
                        task.conversation_id,
                        result.applied,
                        result.fetched,
                        result.last_seq,
                        result.rounds
                    );
                }
                BackfillRunOutcome::NotFound | BackfillRunOutcome::Failed => {
                    crate::warn!(
                        "worker",
                        "消息补拉失败（会话 {}，outcome={:?}，轮次 {}，lastSeq={}）：{}",
                        task.conversation_id,
                        result.outcome,
                        result.rounds,
                        result.last_seq,
                        result.detail
                    );
                    if let Some(notice) = backfill_notice(&result) {
                        self.emit(WorkerEvent::Notice(notice));
                    }
                }
            }
        }
    }
}
