//! 消息缺口补拉（Backfill）：结果类型与上限常量（契约：`docs/pod-app-android/10-Backfill契约与记录.md` §2/§3）。
//!
//! # 背景（契约 §1 / §2 D-BF1–D-BF5）
//!
//! 同步监督器按会话维护 `recv_seq`；当 live/replay 帧出现 `seq > recv_seq + 1` 时产生
//! `SyncEvent::BackfillNeeded(BackfillRequest { conversation_id, after_seq, until_seq, reason })`。
//! 宿主（Android FFI / 桌面 worker）收到该事件后调用 [`Core::backfill_conversation`][crate::runtime::Core::backfill_conversation]
//! 完成 `afterSeq` 续补：分页拉取 → 既有 `apply_sync_event` 落库/事件 → 回填内存水位。
//! 本模块只放**结果类型**与上限常量；实现见 `runtime::core` 的 `backfill_conversation`。
//!
//! # 结果字段语义（与 `FfiBackfillResult` 一一对应）
//!
//! - `fetched`：本次从服务端**读到**的消息条数（各页 `messages.len()` 之和；含本地已存在/重复、
//!   以及页内 `seq > until_seq` 的条目——即 raw 读取量，不是「新增条数」）；
//! - `applied`：实际**落库/更新/结算**的条数（走 `Event::MessageAppended`/`Event::MessageUpdated`
//!   路径的条数，含已存在幂等命中；`replay_conflict` 只产生既有 `sync.message` 诊断、不计入）；
//! - `last_seq`：本次处理到的最大 `seq`（无则 = `after_seq`）；
//! - `complete`：是否已覆盖 `until_seq` 或服务端在 `(after_seq, until_seq]` 范围内无更多。
//!
//! # 与既有约束的关系（D-BF3/D-BF9）
//!
//! - 不新增 `Event` 变体：补回消息走既有 `Event::MessageAppended{replay:true}`（已存在 → `MessageUpdated`）；
//! - 不修改 `Cursors`/DB 已读游标与 `EarlierPage`/`local_floor_seq` 语义；
//! - 不主动触发/重启同步（仅 host 由 `BackfillNeeded` 触发，D-BF10）。

/// 单次 [`Core::backfill_conversation`][crate::runtime::Core::backfill_conversation] 最多拉取的页数（D-BF4）。
///
/// 达到上限仍未覆盖 `until_seq` 时返回 `complete=false`，由 host 以 `after_seq=last_seq`
/// 续调（总计 ≤10 轮/缺口，D-BF4/D-BF7/D-BF8）。
pub const MAX_BACKFILL_PAGES: usize = 10;

/// 单次补拉结果（runtime 导出；FFI `FfiBackfillResult` 的来源，契约 §3/§4）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillOutcome {
    /// 本次从服务端读到的消息条数（各页 `messages.len()` 之和；含已存在/重复与页内超出
    /// `until_seq` 的条目）。
    pub fetched: u32,
    /// 实际落库/更新/结算的条数（`MessageAppended`/`MessageUpdated` 路径；含已存在幂等命中；
    /// `replay_conflict` 不计）。
    pub applied: u32,
    /// 本次处理到的最大 `seq`（无则 = `after_seq`）。
    pub last_seq: i64,
    /// 是否已覆盖 `until_seq` 或服务端在范围内无更多（空页/不满一页/页内越过 `until_seq`）。
    pub complete: bool,
}
