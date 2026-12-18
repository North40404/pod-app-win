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

/// 单会话的历史分页状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConversationHistory {
    /// 本地是否还有更早一页（`false` = 已到最早 / 尚未装载）。
    pub has_more: bool,
    /// 在途请求的 `beforeSeq`（去重键；`None` = 没有在途请求）。
    pub in_flight: Option<i64>,
    /// 当前窗口最小已确认 `seq`（`0` = 还没有已确认消息，不能前插）。
    pub oldest_seq: i64,
}

impl ConversationHistory {
    /// 是否正在加载更早一页（UI 显示「加载更早中…」并阻止重复请求）。
    #[must_use]
    pub const fn loading(&self) -> bool {
        self.in_flight.is_some()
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
        self.states.insert(
            conversation_id,
            ConversationHistory {
                has_more,
                in_flight: None,
                oldest_seq: oldest_seq.max(0),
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
        let before_seq = match (oldest_seq, state.oldest_seq) {
            (left, right) if left > 0 && right > 0 => left.min(right),
            (left, _) if left > 0 => left,
            (_, right) if right > 0 => right,
            _ => return None,
        };
        state.in_flight = Some(before_seq);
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
}
