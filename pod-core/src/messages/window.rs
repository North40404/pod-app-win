//! 窗口与分页辅助：首屏窗口、上滑 `beforeSeq` 锚、缺口 `afterSeq` 补拉（core/02 §5）。
//!
//! 本模块只做**决策与切片**，不发请求：
//!
//! - [`first_screen_range`]：首屏 = 最新一页已确认消息 + 全部乐观行（core/02 §5）；
//! - [`older_range`] / [`newer_range`]：本地窗口内按 `seq` 锚切片（`beforeSeq`/`afterSeq`）；
//! - [`plan_older_load`]：上滑时「纯本地 / 回源填洞 / 回源更早一页 / 到头」的判定；
//! - [`PageQuery`]：把方向 + 锚点 + `limit` 收敛成互斥查询（草案 §4.5：三选一互斥，
//!   `beforeSeq` 与 `afterSeq` 同现属于 400 `invalid_seq`，因此用类型避免非法组合）；
//! - [`gap_from_incoming`]：`seq > 已收连续水位 + 1` 时给出缺口补拉请求参数。

use crate::protocol::types::Message as MessageDto;
use crate::protocol::{DEFAULT_PAGE_LIMIT as PROTOCOL_DEFAULT_PAGE_LIMIT, MAX_PAGE_LIMIT};

use super::model::Message;

/// 缺口补拉请求（core/02 §4.3 第 4 步 / 草案 §4.4）。
///
/// 服务端 `beforeSeq/afterSeq` 一次只能带一个锚（草案 §4.5），因此补齐方向统一用
/// `afterSeq = 已收连续水位`，向前翻页直到追上 `target_seq`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GapFill {
    /// 补拉锚点：从 `seq > after_seq` 的最早一页开始（= 已收连续水位）。
    pub after_seq: i64,
    /// 目标：已收到的乱序消息 seq（追平后缺口消除）。
    pub target_seq: i64,
}

impl GapFill {
    /// 缺失的 seq 条数（不含两端）。
    #[must_use]
    pub fn missing(&self) -> i64 {
        self.target_seq
            .saturating_sub(self.after_seq)
            .saturating_sub(1)
            .max(0)
    }

    /// 按 `limit` 估算需要回源的页数（上限由调用方另行限制，core/02 §5：单会话每轮 ≤10 页）。
    #[must_use]
    pub fn pages_needed(&self, limit: usize) -> usize {
        let limit = clamp_page_limit(limit);
        usize::try_from(self.missing()).map_or(usize::MAX, |missing| missing.div_ceil(limit))
    }
}

/// 由「已收连续水位 + 新收到的乱序 seq」得到缺口补拉请求。
///
/// `incoming_seq == synced_seq + 1` 时无缺口；`<=` 时属于重复回放（无缺口）。
#[must_use]
pub fn gap_from_incoming(synced_seq: i64, incoming_seq: i64) -> Option<GapFill> {
    if incoming_seq > synced_seq.saturating_add(1) {
        Some(GapFill {
            after_seq: synced_seq.max(0),
            target_seq: incoming_seq,
        })
    } else {
        None
    }
}

/// 按条数估算缺口所需页数（便利函数，等价 `GapFill::pages_needed`）。
#[must_use]
pub fn gap_pages_needed(gap: GapFill, limit: usize) -> usize {
    gap.pages_needed(limit)
}

/// 把请求 `limit` 收敛到协议范围 `[1, 200]`（草案 §4.5；默认 50 由调用方决定）。
#[must_use]
pub fn clamp_page_limit(limit: usize) -> usize {
    limit.clamp(1, MAX_PAGE_LIMIT as usize)
}

/// 协议默认分页大小（50，草案 §4.5 / core/02 §5）。
#[must_use]
pub const fn default_page_limit() -> usize {
    PROTOCOL_DEFAULT_PAGE_LIMIT as usize
}

/// 分页方向（草案 §4.5：无锚 = 最新一页向旧、`beforeSeq` = 更旧、`afterSeq` = 更新）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageDirection {
    /// 无锚：最新一页（向旧返回）。
    Latest,
    /// `beforeSeq=n`：`seq < n` 的最近 `limit` 条。
    Older,
    /// `afterSeq=n`：`seq > n` 的最早 `limit` 条。
    Newer,
}

/// 一条分页查询（本地 `Query::MessagesPage` 或回源参数；方向与锚点天然互斥）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageQuery {
    /// 最新一页。
    Latest {
        /// 本页条数（已 clamp）。
        limit: usize,
    },
    /// 上滑更早：`seq < before_seq`。
    Older {
        /// `beforeSeq` 锚（窗口最小已确认 seq）。
        before_seq: i64,
        /// 本页条数（已 clamp）。
        limit: usize,
    },
    /// 缺口补拉/更新：`seq > after_seq`。
    Newer {
        /// `afterSeq` 锚（已收连续水位）。
        after_seq: i64,
        /// 本页条数（已 clamp）。
        limit: usize,
    },
}

impl PageQuery {
    /// 最新一页。
    #[must_use]
    pub fn latest(limit: usize) -> Self {
        Self::Latest {
            limit: clamp_page_limit(limit),
        }
    }

    /// 上滑更早一页（`beforeSeq` 锚）。
    #[must_use]
    pub fn older(before_seq: i64, limit: usize) -> Self {
        Self::Older {
            before_seq,
            limit: clamp_page_limit(limit),
        }
    }

    /// 缺口补拉/更新方向（`afterSeq` 锚）。
    #[must_use]
    pub fn newer(after_seq: i64, limit: usize) -> Self {
        Self::Newer {
            after_seq,
            limit: clamp_page_limit(limit),
        }
    }

    /// 分页方向。
    #[must_use]
    pub const fn direction(self) -> PageDirection {
        match self {
            Self::Latest { .. } => PageDirection::Latest,
            Self::Older { .. } => PageDirection::Older,
            Self::Newer { .. } => PageDirection::Newer,
        }
    }

    /// 本页条数。
    #[must_use]
    pub const fn limit(self) -> usize {
        match self {
            Self::Latest { limit } | Self::Older { limit, .. } | Self::Newer { limit, .. } => limit,
        }
    }

    /// `beforeSeq` 锚（仅 `Older`）。
    #[must_use]
    pub const fn before_seq(self) -> Option<i64> {
        match self {
            Self::Older { before_seq, .. } => Some(before_seq),
            _ => None,
        }
    }

    /// `afterSeq` 锚（仅 `Newer`）。
    #[must_use]
    pub const fn after_seq(self) -> Option<i64> {
        match self {
            Self::Newer { after_seq, .. } => Some(after_seq),
            _ => None,
        }
    }

    /// 是否无锚（最新一页）。
    #[must_use]
    pub const fn is_latest(&self) -> bool {
        matches!(self, Self::Latest { .. })
    }
}

/// 消息切片区间（`[start, end)`，相对规范序切片）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowRange {
    /// 起始下标（含）。
    pub start: usize,
    /// 结束下标（不含）。
    pub end: usize,
}

impl WindowRange {
    /// 空区间。
    #[must_use]
    pub const fn empty() -> Self {
        Self { start: 0, end: 0 }
    }

    /// 区间长度。
    #[must_use]
    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 从规范序切片取本区间的只读视图。
    #[must_use]
    pub fn slice<'a>(&self, messages: &'a [Message]) -> &'a [Message] {
        let end = self.end.min(messages.len());
        let start = self.start.min(end);
        &messages[start..end]
    }

    /// 从规范序切片取本区间（克隆；UI 需要持有窗口时用）。
    #[must_use]
    pub fn to_vec(&self, messages: &[Message]) -> Vec<Message> {
        self.slice(messages).to_vec()
    }
}

/// 拆分规范序切片为（已确认, 乐观）两段：乐观行恒在末尾（core/02 §4.2）。
#[must_use]
pub fn split_optimistic(messages: &[Message]) -> (&[Message], &[Message]) {
    let split = messages.partition_point(Message::is_confirmed);
    messages.split_at(split)
}

/// 首屏窗口区间：最新 `limit` 条已确认 + **全部**乐观行（core/02 §5）。
#[must_use]
pub fn first_screen_range(messages: &[Message], limit: usize) -> WindowRange {
    let (confirmed, _optimistic) = split_optimistic(messages);
    let limit = clamp_page_limit(limit);
    WindowRange {
        start: confirmed.len().saturating_sub(limit),
        end: messages.len(),
    }
}

/// 首屏窗口切片（[`first_screen_range`] 的切片形式）。
#[must_use]
pub fn first_screen(messages: &[Message], limit: usize) -> &[Message] {
    first_screen_range(messages, limit).slice(messages)
}

/// 本地窗口内「更早」一页：已确认行中 `seq < before_seq` 的最后 `limit` 条。
///
/// 不包含乐观行（乐观行恒在末尾，不属于历史）。
#[must_use]
pub fn older_range(messages: &[Message], before_seq: i64, limit: usize) -> WindowRange {
    let (confirmed, _optimistic) = split_optimistic(messages);
    let limit = clamp_page_limit(limit);
    let end = confirmed
        .partition_point(|message| message.seq < before_seq)
        .min(confirmed.len());
    WindowRange {
        start: end.saturating_sub(limit),
        end,
    }
}

/// 本地窗口内「更新」一页：已确认行中 `seq > after_seq` 的最早 `limit` 条。
#[must_use]
pub fn newer_range(messages: &[Message], after_seq: i64, limit: usize) -> WindowRange {
    let (confirmed, _optimistic) = split_optimistic(messages);
    let limit = clamp_page_limit(limit);
    let start = confirmed.partition_point(|message| message.seq <= after_seq);
    WindowRange {
        start,
        end: (start + limit).min(confirmed.len()),
    }
}

/// 上滑加载决策（core/02 §5）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OlderLoad {
    /// 本地窗口外仍有本地历史（db 里更早的行）：纯本地返回，不需联网。
    Local,
    /// 已知缺口（syncedSeq 与窗口之间有洞）：先回源填洞（`afterSeq = local_floor_seq`）。
    FillGap {
        /// 补拉锚点（本地最早 seq）。
        after_seq: i64,
    },
    /// 本地已到最早行：回源更早一页（`beforeSeq = window_min_seq`）。
    FetchOlder {
        /// `beforeSeq` 锚。
        before_seq: i64,
    },
    /// 已到服务端头部（或窗口为空）：不能再上滑。
    Exhausted,
}

/// 上滑判定的输入（由 db/sync 提供当前窗口与本地水位）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OlderLoadInput {
    /// 当前窗口内最小已确认 `seq`（空窗口为 `None`）。
    pub window_min_seq: Option<i64>,
    /// 本地库最早消息 `seq`（`0` = 本地无更早数据；裁剪后为 `local_floor_seq`）。
    pub local_floor_seq: i64,
    /// 是否已知缺口（`syncedSeq` 与内存窗口不连续，需要回源补齐）。
    pub has_gap: bool,
    /// 已知服务端头部 `seq`（`None` = 未知；已知且 `window_min_seq <= head` 即到头）。
    pub head_seq: Option<i64>,
}

/// 判定上滑加载路径（core/02 §5；纯决策，不联网）。
#[must_use]
pub fn plan_older_load(input: OlderLoadInput) -> OlderLoad {
    let Some(window_min) = input.window_min_seq else {
        return OlderLoad::Exhausted;
    };
    // 会话 seq 从 1 开始：窗口已是 1 则头部。
    if window_min <= 1 {
        return OlderLoad::Exhausted;
    }
    // 已知服务端头部：窗口最小 seq 不高于头部 → 无更早消息。
    if input
        .head_seq
        .is_some_and(|head_seq| window_min <= head_seq)
    {
        return OlderLoad::Exhausted;
    }

    let local_floor = input.local_floor_seq.max(0);
    let local_has_older = local_floor > 0 && window_min > local_floor.saturating_add(1);
    if local_has_older {
        return if input.has_gap {
            OlderLoad::FillGap {
                after_seq: local_floor,
            }
        } else {
            OlderLoad::Local
        };
    }

    OlderLoad::FetchOlder {
        before_seq: window_min,
    }
}

/// 便利：把一条语义化分页查询转成协议参数（`(beforeSeq, afterSeq, limit)`）。
///
/// 互斥由类型保证：最多一个锚非 `None`（草案 §4.5：同现 400 `invalid_seq`）。
#[must_use]
pub fn page_query_params(query: PageQuery) -> (Option<i64>, Option<i64>, usize) {
    match query {
        PageQuery::Latest { limit } => (None, None, limit),
        PageQuery::Older { before_seq, limit } => (Some(before_seq), None, limit),
        PageQuery::Newer { after_seq, limit } => (None, Some(after_seq), limit),
    }
}

/// 便利：一页协议消息里是否包含某 `seq`（判断缺口是否已被补齐）。
#[must_use]
pub fn page_contains_seq(messages: &[MessageDto], seq: i64) -> bool {
    messages.iter().any(|message| message.seq == seq)
}
