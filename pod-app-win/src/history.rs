//! 聊天历史前插分页的协调逻辑（P2-D：`beforeSeq` + 锚点补偿）。
//!
//! 职责边界：
//! - [`HistoryPager`]：**每会话**「是否有更早 / 在途 `beforeSeq` / 窗口最小 `seq`」状态机，
//!   负责**请求去重**（同一会话同时只允许一页在途）与页结果收敛（空页/重复页 → 到底）；
//! - [`prepend_messages`]：把更早一页合并进 UI 窗口（按 `messageId`/`clientMsgId` 去重、
//!   保持 `seq` 升序 + 乐观行末尾）；
//! - [`oldest_confirmed_seq`]：窗口最小已确认 `seq`（即下一页的 `beforeSeq` 锚点）。
//!
//! 本模块是**纯逻辑**（不依赖 egui / `pod-core` / worker / IO），便于单测「分页请求去重」
//! 与合并语义；真正的本地库查询在 worker（`Core::messages_before`），视口锚点补偿在
//! [`crate::ui::list`]（前插后按行 key 恢复像素位置）。
//!
//! 线程：仅 UI 线程使用（与 [`crate::ui::list::ChatListState`] 同侧）。

use std::collections::HashMap;

use crate::demo::{ConversationId, Message};

/// 上滑加载更早时的每页条数（草案 §4.5 默认 50；≤ core `MAX_QUERY_LIMIT` 200）。
pub const HISTORY_PAGE_LIMIT: u32 = 50;
/// 远端（服务端）更早历史状态（与本地 `has_more` 独立）。
///
/// - `Unknown`：本地已无更早，但还没发过显式远端请求（用户上滑到时才请求）；
/// - `HasMore`：最近一次远端页返回 `server_has_more=true`（下次用户上滑可继续）；
/// - `Failed`：最近一次远端请求失败（保留锚点，用户再次上滑可重试）；
/// - `Exhausted`：服务端明确无更多（或返回空页/无进展），不再请求。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemoteOlderState {
    #[default]
    Unknown,
    HasMore,
    Failed,
    Exhausted,
}

/// 单会话的历史分页状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConversationHistory {
    /// 本地是否还有更早一页（`false` = 已到最早 / 尚未装载）。
    pub has_more: bool,
    /// 在途请求的 `beforeSeq`（去重键；`None` = 没有在途请求）。
    pub in_flight: Option<i64>,
    /// 当前窗口最小已确认 `seq`（`0` = 还没有已确认消息，不能前插）。
    pub oldest_seq: i64,
    /// 远端（服务端）更早历史状态；只在本地 `has_more=false` 后生效。
    pub remote_state: RemoteOlderState,
    /// 当前在途请求是否为显式远端 `load_older_messages`（`false` = 本地 `messages_before`）。
    pub in_flight_remote: bool,
    /// U-15：当前快照是否来自 warm-start 尚未完成的空本地窗口（`last_seq>0`）。
    /// `true` 时不得把空 messages 当作 loaded-empty；warm 成功后重发 Messages 会清为 false。
    pub warm_pending: bool,
}

impl ConversationHistory {
    /// 是否正在加载更早一页（UI 显示「加载更早中…」并阻止重复请求）。
    #[must_use]
    pub const fn loading(&self) -> bool {
        self.in_flight.is_some()
    }

    /// 本地已无更早时，是否允许发显式远端 `load_older_messages`（未知/有更多/可重试）。
    #[must_use]
    pub fn remote_available(&self) -> bool {
        !self.has_more && self.oldest_seq > 0 && self.remote_state != RemoteOlderState::Exhausted
    }

    /// 是否还有任一来源的更早历史（UI「上滑加载更早」提示用）。
    #[must_use]
    pub fn can_load_older(&self) -> bool {
        self.has_more || self.remote_available()
    }
}

/// 一页更早消息的请求（已通过去重与状态检查；宿主转成 worker 命令）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EarlierRequest {
    /// 分页锚点：取 `seq < before_seq` 的一页（core `MessageAnchor::Before`）。
    pub before_seq: i64,
    /// 每页条数（[`HISTORY_PAGE_LIMIT`]）。
    pub limit: u32,
}

/// 一页结果的应用决策（宿主据此合并窗口并刷新「到底」状态）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageApply {
    /// 本页是否有可前插的新消息（`false` = 空页或重复页）。
    pub prepended: bool,
    /// 合并后是否还有更早一页。
    pub has_more: bool,
}

/// 从窗口最小已确认 `seq` 与已记录锚点取较小正数作为 `beforeSeq`。
fn older_anchor(state: &ConversationHistory, oldest_seq: i64) -> Option<i64> {
    match (oldest_seq, state.oldest_seq) {
        (left, right) if left > 0 && right > 0 => Some(left.min(right)),
        (left, _) if left > 0 => Some(left),
        (_, right) if right > 0 => Some(right),
        _ => None,
    }
}

/// 历史分页协调器（UI 侧；每会话一条 [`ConversationHistory`]）。
#[derive(Clone, Debug, Default)]
pub struct HistoryPager {
    states: HashMap<ConversationId, ConversationHistory>,
}

impl HistoryPager {
    /// 新建（空）协调器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 装载最新窗口后重置某会话：`oldest_seq` = 窗口最小已确认 `seq`，
    /// `has_more` = 本地是否还有更早（来自 `WorkerEvent::Messages`）。
    pub fn reset(&mut self, conversation_id: ConversationId, oldest_seq: i64, has_more: bool) {
        self.reset_with_warm_pending(conversation_id, oldest_seq, has_more, false);
    }

    /// U-15：同 [`Self::reset`]，但显式标记本次快照是否只是 warm-pending 的空窗口。
    /// worker 的 `Messages` 若来自未 warm 的本地库（`warm_pending=true`），不得当 loaded-empty。
    pub fn reset_with_warm_pending(
        &mut self,
        conversation_id: ConversationId,
        oldest_seq: i64,
        has_more: bool,
        warm_pending: bool,
    ) {
        self.states.insert(
            conversation_id,
            ConversationHistory {
                has_more,
                in_flight: None,
                oldest_seq: oldest_seq.max(0),
                remote_state: RemoteOlderState::Unknown,
                in_flight_remote: false,
                warm_pending,
            },
        );
    }

    /// 丢弃某会话状态（重新装载 / 会话消失）。
    pub fn forget(&mut self, conversation_id: ConversationId) {
        self.states.remove(&conversation_id);
    }

    /// 全部清空（登出）。
    pub fn clear(&mut self) {
        self.states.clear();
    }

    /// 某会话状态（`None` = 尚未装载；UI 据此显示「还有更早 / 加载中 / 已到最早」）。
    #[must_use]
    pub fn state(&self, conversation_id: ConversationId) -> Option<ConversationHistory> {
        self.states.get(&conversation_id).copied()
    }

    /// 发起一页更早请求（**去重**）：
    /// - 未装载 / 无更早（`!has_more`）/ 已有在途请求 → `None`；
    /// - `oldest_seq` 取窗口最小已确认 `seq`（与状态里的较小者），`≤ 0` 时无从锚定 → `None`；
    /// - 命中则在途置为该 `beforeSeq`，直到 [`Self::apply_page`]/[`Self::fail`] 清空。
    pub fn request(
        &mut self,
        conversation_id: ConversationId,
        oldest_seq: i64,
    ) -> Option<EarlierRequest> {
        let state = self.states.get_mut(&conversation_id)?;
        if !state.has_more || state.in_flight.is_some() {
            return None;
        }
        let before_seq = older_anchor(state, oldest_seq)?;
        state.in_flight = Some(before_seq);
        state.in_flight_remote = false;
        Some(EarlierRequest {
            before_seq,
            limit: HISTORY_PAGE_LIMIT,
        })
    }

    /// 本地已无更早（`has_more=false`）时，申请一次**显式远端** `load_older_messages`。
    ///
    /// 与 [`Self::request`] 使用同一每会话在途去重键；不自动由 worker 发起。只有用户
    /// 上滑、本地本地页耗尽后宿主才调用；`Exhausted` 后不再请求，失败后保留锚点可重试。
    pub fn request_remote(
        &mut self,
        conversation_id: ConversationId,
        oldest_seq: i64,
    ) -> Option<EarlierRequest> {
        let state = self.states.get_mut(&conversation_id)?;
        if state.has_more
            || state.in_flight.is_some()
            || state.remote_state == RemoteOlderState::Exhausted
        {
            return None;
        }
        let before_seq = older_anchor(state, oldest_seq)?;
        state.in_flight = Some(before_seq);
        state.in_flight_remote = true;
        Some(EarlierRequest {
            before_seq,
            limit: HISTORY_PAGE_LIMIT,
        })
    }

    /// 应用一页结果：清在途、必要时更新最小 `seq`、收敛 `has_more`。
    ///
    /// `head_seq` / `page_len` / `page_has_more` 直接来自 `WorkerEvent::EarlierMessages`
    /// （已由 core 按本地 floor 收敛）。重复页（`head_seq >= requested_before`）与空页一律
    /// 视为「更早已无本地数据」，避免同一锚点反复请求。
    pub fn apply_page(
        &mut self,
        conversation_id: ConversationId,
        requested_before: i64,
        head_seq: Option<i64>,
        page_len: usize,
        page_has_more: bool,
    ) -> PageApply {
        let Some(state) = self.states.get_mut(&conversation_id) else {
            return PageApply {
                prepended: false,
                has_more: false,
            };
        };
        if state.in_flight == Some(requested_before) {
            state.in_flight = None;
            state.in_flight_remote = false;
        }
        let prepended =
            page_len > 0 && head_seq.is_some_and(|head| head > 0 && head < requested_before);
        if prepended && let Some(head) = head_seq {
            state.oldest_seq = state.oldest_seq.min(head);
        }
        state.has_more = page_has_more && prepended;
        PageApply {
            prepended,
            has_more: state.has_more,
        }
    }

    /// 请求失败：只清在途（保留 `has_more`，用户可再次上滑重试）。
    pub fn fail(&mut self, conversation_id: ConversationId, requested_before: i64) {
        if let Some(state) = self.states.get_mut(&conversation_id)
            && state.in_flight == Some(requested_before)
        {
            state.in_flight = None;
            state.in_flight_remote = false;
        }
    }

    /// 显式远端更早一页成功：仅当回应匹配在途远端请求时清在途并更新状态。
    ///
    /// 不修改本地 `has_more`（本地是否还有更早由本地分页决定）；返回值的 `has_more`
    /// 表示合并后是否还有任一来源的更早历史。空页/重复页/`server_has_more=false` 收敛为
    /// `Exhausted`，避免同一锚点反复请求；`head_seq` 来自 core 的远端结果，更新窗口锚点。
    pub fn apply_remote_page(
        &mut self,
        conversation_id: ConversationId,
        requested_before: i64,
        head_seq: Option<i64>,
        page_len: usize,
        server_has_more: bool,
    ) -> PageApply {
        let Some(state) = self.states.get_mut(&conversation_id) else {
            return PageApply {
                prepended: false,
                has_more: false,
            };
        };
        if state.in_flight != Some(requested_before) || !state.in_flight_remote {
            return PageApply {
                prepended: false,
                has_more: state.can_load_older(),
            };
        }
        state.in_flight = None;
        state.in_flight_remote = false;
        let prepended =
            page_len > 0 && head_seq.is_some_and(|head| head > 0 && head < requested_before);
        if prepended && let Some(head) = head_seq {
            state.oldest_seq = if state.oldest_seq > 0 {
                state.oldest_seq.min(head)
            } else {
                head
            };
        }
        state.remote_state = if server_has_more && prepended {
            RemoteOlderState::HasMore
        } else {
            RemoteOlderState::Exhausted
        };
        PageApply {
            prepended,
            has_more: state.can_load_older(),
        }
    }

    /// 显式远端更早一页失败：只清匹配在途，标 `Failed`（保留锚点，用户再次上滑可重试）。
    pub fn fail_remote(&mut self, conversation_id: ConversationId, requested_before: i64) {
        if let Some(state) = self.states.get_mut(&conversation_id)
            && state.in_flight == Some(requested_before)
            && state.in_flight_remote
        {
            state.in_flight = None;
            state.in_flight_remote = false;
            state.remote_state = RemoteOlderState::Failed;
        }
    }

    /// 消息窗口变化后同步最小 `seq`（新消息/重新装载后避免陈旧锚点）。
    pub fn sync_oldest(&mut self, conversation_id: ConversationId, oldest_seq: i64) {
        if oldest_seq <= 0 {
            return;
        }
        if let Some(state) = self.states.get_mut(&conversation_id) {
            state.oldest_seq = state.oldest_seq.max(oldest_seq);
        }
    }
}

/// 窗口最小已确认 `seq`（忽略乐观行 `seq = 0`；没有已确认消息返回 `0`）。
#[must_use]
pub fn oldest_confirmed_seq(messages: &[Message]) -> i64 {
    messages
        .iter()
        .map(|message| message.seq)
        .filter(|seq| *seq > 0)
        .min()
        .unwrap_or(0)
}

/// 把更早一页前插进窗口（按 `messageId`/`clientMsgId` 去重；保持展示顺序）。
///
/// 返回实际前插条数（重复页/空页为 0，宿主据此避免误报「已加载」）。
pub fn prepend_messages(window: &mut Vec<Message>, older: Vec<Message>) -> usize {
    if older.is_empty() {
        return 0;
    }
    let mut prepend: Vec<Message> = Vec::with_capacity(older.len());
    for message in older {
        if window
            .iter()
            .chain(prepend.iter())
            .any(|existing| same_message(existing, &message))
        {
            continue;
        }
        prepend.push(message);
    }
    let count = prepend.len();
    if count == 0 {
        return 0;
    }
    window.splice(0..0, prepend);
    // 更早一页不会带乐观行，但窗口末尾可能有：统一按展示顺序（seq 升序、乐观行末尾）重排。
    crate::view::sort_messages(window);
    count
}

/// 同一条消息判定：优先 `messageId`，退化 `clientMsgId`（两者都缺 → 视为不同，不去重）。
fn same_message(left: &Message, right: &Message) -> bool {
    match (left.message_id.as_deref(), right.message_id.as_deref()) {
        (Some(left), Some(right)) => return left == right,
        (None, None) => {}
        _ => return false,
    }
    match (
        left.client_msg_id.as_deref(),
        right.client_msg_id.as_deref(),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::{DeliveryState, Role};

    fn message(seq: i64, text: &str) -> Message {
        Message {
            role: Role::Agent,
            author: "Pod 助手".to_owned(),
            at: "10:00".to_owned(),
            text: text.to_owned(),
            divider: None,
            media: None,
            attachments: Vec::new(),
            mentions: Vec::new(),
            seq,
            delivery: DeliveryState::Synced,
            client_msg_id: None,
            message_id: (seq > 0).then(|| format!("m{seq}")),
            reply_to_id: None,
            reply_to_seq: None,
            quote_preview: None,
        }
    }

    fn has_more(pager: &HistoryPager, conversation_id: ConversationId) -> bool {
        pager
            .state(conversation_id)
            .is_some_and(|state| state.has_more)
    }

    fn loading(pager: &HistoryPager, conversation_id: ConversationId) -> bool {
        pager
            .state(conversation_id)
            .is_some_and(|state| state.loading())
    }

    #[test]
    fn request_is_deduplicated_while_in_flight() {
        let mut pager = HistoryPager::new();
        assert_eq!(pager.request(1, 100), None, "未装载不请求");
        pager.reset(1, 100, true);
        let first = pager.request(1, 100).expect("首次请求");
        assert_eq!(
            first,
            EarlierRequest {
                before_seq: 100,
                limit: HISTORY_PAGE_LIMIT,
            }
        );
        assert!(loading(&pager, 1));
        assert_eq!(pager.request(1, 100), None, "在途期间重复上滑应去重");
        assert_eq!(pager.request(1, 76), None, "锚点变化也不并行发第二个请求");

        // 页返回（更早 50 条）→ 清在途，可请求下一页。
        let apply = pager.apply_page(1, 100, Some(51), 50, true);
        assert!(apply.prepended);
        assert!(apply.has_more);
        assert!(!loading(&pager, 1));
        let second = pager.request(1, 51).expect("下一页请求");
        assert_eq!(second.before_seq, 51);
        // 失败只清在途，保留 has_more（可重试）。
        pager.fail(1, 51);
        assert!(!loading(&pager, 1));
        assert!(has_more(&pager, 1));
        assert_eq!(pager.request(1, 51).map(|req| req.before_seq), Some(51));
    }

    #[test]
    fn empty_or_duplicate_page_converges_to_exhausted() {
        let mut pager = HistoryPager::new();
        pager.reset(1, 5, true);
        let request = pager.request(1, 5).expect("请求");
        // 空页 = 本地已无可前插的更早消息。
        let apply = pager.apply_page(1, request.before_seq, None, 0, false);
        assert!(!apply.prepended);
        assert!(!apply.has_more);
        assert_eq!(pager.request(1, 5), None, "到底后不再请求");
        assert!(!has_more(&pager, 1));

        pager.reset(2, 10, true);
        let request = pager.request(2, 10).expect("请求");
        // 重复页（head 不低于锚点）不再前插，也不再继续请求。
        let apply = pager.apply_page(2, request.before_seq, Some(10), 1, true);
        assert!(!apply.prepended);
        assert!(!apply.has_more);

        // 无更早（core 报文 has_more=false）同样收敛且不请求。
        pager.reset(3, 2, false);
        assert_eq!(pager.request(3, 2), None);
        assert!(!has_more(&pager, 3));
    }

    #[test]
    fn oldest_seq_helpers_ignore_optimistic_rows() {
        let window = vec![message(0, "乐观"), message(7, "七"), message(9, "九")];
        assert_eq!(oldest_confirmed_seq(&window), 7);
        assert_eq!(oldest_confirmed_seq(&[message(0, "只有乐观")]), 0);

        let mut pager = HistoryPager::new();
        pager.reset(1, 7, true);
        // 窗口最小 seq 前移（新窗口）后同步，避免用陈旧锚点。
        pager.sync_oldest(1, 4);
        assert_eq!(pager.state(1).map(|state| state.oldest_seq), Some(7));
        let request = pager.request(1, 7).expect("请求");
        assert_eq!(request.before_seq, 7);
        pager.sync_oldest(1, 6);
        assert_eq!(pager.request(1, 6), None, "在途时 sync 不改变去重语义");
    }

    #[test]
    fn prepend_messages_dedupes_and_keeps_display_order() {
        let mut window = vec![
            message(51, "五十一"),
            message(52, "五十二"),
            message(0, "乐观"),
        ];
        let older = vec![
            message(49, "四十九"),
            message(50, "五十"),
            message(51, "重复的五十一"),
        ];
        let count = prepend_messages(&mut window, older);
        assert_eq!(count, 2);
        let seqs: Vec<i64> = window.iter().map(|message| message.seq).collect();
        assert_eq!(
            seqs,
            vec![49, 50, 51, 52, 0],
            "前插 + seq 升序 + 乐观行末尾"
        );
        assert_eq!(window[2].text, "五十一", "重复消息保留窗口内旧行");

        // 同一页重复应用：全部重复 → 0 条、窗口不变。
        let again = prepend_messages(&mut window, vec![message(49, "四十九")]);
        assert_eq!(again, 0);
        assert_eq!(window.len(), 5);
        assert_eq!(prepend_messages(&mut window, Vec::new()), 0);
    }

    #[test]
    fn pager_reset_and_forget_cover_logout_paths() {
        let mut pager = HistoryPager::new();
        pager.reset(1, 100, true);
        pager.reset(2, 200, true);
        pager.forget(1);
        assert!(pager.state(1).is_none());
        assert!(pager.state(2).is_some());
        pager.clear();
        assert!(pager.state(2).is_none());
        assert!(!has_more(&pager, 2) && !loading(&pager, 2));
    }

    #[test]
    fn explicit_remote_older_is_used_after_local_exhausted_with_retry_and_exhausted() {
        let mut pager = HistoryPager::new();
        pager.reset(1, 100, true);
        let local = pager.request(1, 100).expect("本地在途");
        assert_eq!(local.before_seq, 100);
        assert_eq!(
            pager.request_remote(1, 100),
            None,
            "本地还有更早时不得走远端"
        );
        let applied = pager.apply_page(1, 100, Some(60), 40, false);
        assert!(applied.prepended);
        assert!(!applied.has_more, "本地页 has_more 保持本地语义");
        let state = pager.state(1).unwrap();
        assert!(!state.has_more);
        assert!(state.remote_available(), "本地耗尽后可显式远端回源");
        assert!(state.can_load_older());

        let remote = pager.request_remote(1, 60).expect("远端请求");
        assert_eq!(remote.limit, HISTORY_PAGE_LIMIT);
        assert!(loading(&pager, 1));
        assert_eq!(pager.request_remote(1, 60), None, "远端同会话在途去重");
        assert_eq!(pager.request(1, 60), None, "本地已耗尽不再走本地");

        let apply = pager.apply_remote_page(1, 60, Some(30), 30, true);
        assert!(apply.prepended);
        assert!(apply.has_more, "服务端 has_more=true 时还可继续回源");
        let state = pager.state(1).unwrap();
        assert_eq!(state.oldest_seq, 30);
        assert_eq!(state.remote_state, RemoteOlderState::HasMore);
        assert!(!loading(&pager, 1));

        let retry = pager.request_remote(1, 30).expect("下一远端页");
        assert_eq!(retry.before_seq, 30);
        pager.fail_remote(1, 30);
        assert!(!loading(&pager, 1));
        assert_eq!(
            pager.state(1).unwrap().remote_state,
            RemoteOlderState::Failed
        );
        assert!(
            pager.state(1).unwrap().remote_available(),
            "失败可再次上滑重试"
        );
        let retry = pager.request_remote(1, 30).expect("远端失败后可重试");
        assert_eq!(retry.before_seq, 30);
        let done = pager.apply_remote_page(1, 30, None, 0, true);
        assert!(!done.prepended);
        assert!(
            !done.has_more,
            "空页即使 server has_more=true 也收敛，避免循环"
        );
        assert_eq!(
            pager.state(1).unwrap().remote_state,
            RemoteOlderState::Exhausted
        );
        assert_eq!(pager.request_remote(1, 30), None, "exhausted 后不再请求");
    }

    #[test]
    fn stale_remote_result_does_not_clear_newer_request() {
        let mut pager = HistoryPager::new();
        pager.reset(2, 20, false);
        assert!(pager.state(2).unwrap().remote_available());
        assert_eq!(
            pager.request_remote(2, 20).map(|req| req.before_seq),
            Some(20)
        );
        let stale = pager.apply_remote_page(2, 19, Some(10), 10, true);
        assert!(!stale.prepended);
        assert!(loading(&pager, 2), "锚点不匹配的回包不得清在途");
        let applied = pager.apply_remote_page(2, 20, Some(10), 10, true);
        assert!(applied.prepended);
        assert_eq!(pager.state(2).unwrap().oldest_seq, 10);
    }

    #[test]
    fn reset_with_warm_pending_keeps_loading_flag_until_real_window_reset() {
        let mut pager = HistoryPager::new();
        pager.reset_with_warm_pending(5, 0, false, true);
        let pending = pager.state(5).expect("warm-pending history state");
        assert!(pending.warm_pending, "warm-pending 快照必须显式标记");
        assert!(
            !pending.loading(),
            "loading() 仅表示在途更早页，不能替代 loaded 证据"
        );
        // warm 成功/清空走普通 reset，清掉 warm_pending 并成为 loaded-empty。
        pager.reset(5, 0, false);
        assert!(!pager.state(5).unwrap().warm_pending);
    }
}
