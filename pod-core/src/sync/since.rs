//! `since=conversationId:seq,...` 编解码（草案 §5.6、core/02 §6.5）。
//!
//! 语义（冻结口径）：
//!
//! - 每项 = 该会话**本地已收最大 `seq`**（`syncedSeq`，**不是** `readSeq`）；
//! - 最多 [`MAX_SINCE_ITEMS`] 项；空项 / 尾逗号 / 缺 `:` / 非整数 / 负数 → 整请求非法
//!   （服务端 400 `invalid_since`）；
//! - 缺省（空列表）不带 `since` → 服务端不补发，也不发 `state{replay_complete}`；
//! - 会话不存在 / 非成员由服务端**逐项静默忽略**，客户端不做过滤（避免泄漏存在性）。
//!
//! 编码顺序即调用方插入顺序（[`Cursors::since`](super::Cursors::since) 按会话 id 排序，稳定可测）。

use crate::protocol::MAX_SINCE_ITEMS;

/// `since` 列表（有序、会话 id 唯一）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SinceList {
    items: Vec<(String, i64)>,
}

impl SinceList {
    /// 上限（草案 §5.6 冻结：≤100 项）。
    pub const MAX_ITEMS: usize = MAX_SINCE_ITEMS;

    /// 空列表（= 不带 `since`）。
    #[must_use]
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    /// 预留容量的空列表。
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            items: Vec::with_capacity(capacity.min(Self::MAX_ITEMS)),
        }
    }

    /// 由 `(conversationId, seq)` 迭代器构造；逐项校验（见 [`Self::push`]）。
    pub fn from_pairs<I, S>(pairs: I) -> Result<Self, SinceError>
    where
        I: IntoIterator<Item = (S, i64)>,
        S: Into<String>,
    {
        let mut list = Self::new();
        for (conversation_id, seq) in pairs {
            list.push(conversation_id, seq)?;
        }
        Ok(list)
    }

    /// 追加/更新一项：同一会话 id 保留较大 `seq`（幂等上升），超过 100 项报错。
    pub fn push(&mut self, conversation_id: impl Into<String>, seq: i64) -> Result<(), SinceError> {
        let conversation_id = conversation_id.into();
        if !is_valid_conversation_id(&conversation_id) {
            return Err(SinceError::InvalidConversationId(conversation_id));
        }
        if seq < 0 {
            return Err(SinceError::InvalidSeq(seq.to_string()));
        }
        if let Some(item) = self
            .items
            .iter_mut()
            .find(|(existing, _)| existing == &conversation_id)
        {
            if item.1 < seq {
                item.1 = seq;
            }
            return Ok(());
        }
        if self.items.len() >= Self::MAX_ITEMS {
            return Err(SinceError::TooManyItems {
                max: Self::MAX_ITEMS,
            });
        }
        self.items.push((conversation_id, seq));
        Ok(())
    }

    /// 某项的 `seq`。
    #[must_use]
    pub fn get(&self, conversation_id: &str) -> Option<i64> {
        self.items
            .iter()
            .find(|(existing, _)| existing == conversation_id)
            .map(|(_, seq)| *seq)
    }

    /// 项数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// 是否为空（= 不带 `since`）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// 迭代 `(conversationId, seq)`。
    pub fn iter(&self) -> impl Iterator<Item = (&str, i64)> + '_ {
        self.items.iter().map(|(id, seq)| (id.as_str(), *seq))
    }

    /// 编码为 `since=` 的查询串值：`c1:2,c2:3`；空列表返回空串（调用方应省略该参数）。
    #[must_use]
    pub fn encode(&self) -> String {
        let mut out = String::new();
        for (index, (conversation_id, seq)) in self.items.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str(conversation_id);
            out.push(':');
            out.push_str(&seq.to_string());
        }
        out
    }

    /// 严格解析 `since` 值（服务端契约：任一非法即整请求非法）。
    ///
    /// 空串视为空列表（客户端「不带 since」的等价表示）；`?since=`（参数存在但为空）
    /// 属于服务端 `invalid_since` 分支，本函数不模拟该区分。
    pub fn parse(raw: &str) -> Result<Self, SinceError> {
        if raw.is_empty() {
            return Ok(Self::new());
        }
        let mut list = Self::new();
        let mut raw_count = 0_usize;
        for item in raw.split(',') {
            raw_count += 1;
            if raw_count > Self::MAX_ITEMS {
                return Err(SinceError::TooManyItems {
                    max: Self::MAX_ITEMS,
                });
            }
            if item.is_empty() {
                // 空项：前导逗号 / 尾逗号 / 连续逗号（草案 §5.6，N2 #10）。
                return Err(SinceError::EmptyItem);
            }
            let Some((conversation_id, seq_text)) = item.split_once(':') else {
                return Err(SinceError::MissingColon(item.to_owned()));
            };
            if !is_valid_conversation_id(conversation_id) {
                return Err(SinceError::InvalidConversationId(
                    conversation_id.to_owned(),
                ));
            }
            let Ok(seq) = seq_text.parse::<i64>() else {
                return Err(SinceError::InvalidSeq(seq_text.to_owned()));
            };
            if seq < 0 {
                return Err(SinceError::InvalidSeq(seq_text.to_owned()));
            }
            if let Some(existing) = list
                .items
                .iter_mut()
                .find(|(existing, _)| existing == conversation_id)
            {
                if existing.1 < seq {
                    existing.1 = seq;
                }
            } else {
                list.items.push((conversation_id.to_owned(), seq));
            }
        }
        Ok(list)
    }
}

impl std::fmt::Display for SinceList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.encode())
    }
}

/// `since` 编解码错误（全部映射服务端 400 `invalid_since`）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SinceError {
    /// 空项（前导/尾随/连续逗号）。
    #[error("since 项为空（前导/尾随/连续逗号）")]
    EmptyItem,
    /// 项缺少 `:`。
    #[error("since 项缺少 ':'：{0}")]
    MissingColon(String),
    /// 会话 id 非法（空 / 含分隔符 / 含空白）。
    #[error("since 会话 id 非法：{0}")]
    InvalidConversationId(String),
    /// `seq` 非法（非整数或负数）。
    #[error("since seq 非法：{0}")]
    InvalidSeq(String),
    /// 项数超过上限。
    #[error("since 项数超上限（最多 {max} 项）")]
    TooManyItems {
        /// 允许的最大项数。
        max: usize,
    },
}

fn is_valid_conversation_id(conversation_id: &str) -> bool {
    !conversation_id.is_empty()
        && !conversation_id.contains(':')
        && !conversation_id.contains(',')
        && !conversation_id
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::fixtures::{Fixtures, expand_now};

    const FIXTURE_NOW_MS: i64 = 1_766_580_000_000;

    fn fixture_pack() -> crate::protocol::fixtures::FixturePack {
        // FixturePack 不含 Copy/Clone；测试只读取，用加载后的借用作用域内断言。
        Fixtures::load()
            .expect("共享 fixtures 应可加载（默认路径或 POD_FIXTURES_DIR）")
            .pack("sse/02-reconnect-since")
            .expect("fixtures 应包含 sse/02-reconnect-since")
            .clone()
    }

    fn since_value(path: &str) -> Option<&str> {
        path.split_once("since=").map(|(_, value)| value)
    }

    #[test]
    fn encodes_two_conversations_in_insertion_order() {
        let mut list = SinceList::new();
        list.push("c1", 2).expect("c1 合法");
        list.push("c2", 3).expect("c2 合法");
        assert_eq!(list.encode(), "c1:2,c2:3");
        assert_eq!(list.len(), 2);
        assert!(!list.is_empty());
    }

    #[test]
    fn duplicate_conversation_keeps_max_seq() {
        let mut list = SinceList::new();
        list.push("c1", 2).expect("合法");
        list.push("c1", 5).expect("合法");
        list.push("c1", 1).expect("合法");
        assert_eq!(list.encode(), "c1:5");
        assert_eq!(list.get("c1"), Some(5));
    }

    #[test]
    fn rejects_invalid_items() {
        assert_eq!(
            SinceList::parse("c1"),
            Err(SinceError::MissingColon("c1".to_owned()))
        );
        assert_eq!(
            SinceList::parse("c1:abc"),
            Err(SinceError::InvalidSeq("abc".to_owned()))
        );
        assert_eq!(
            SinceList::parse("c1:-1"),
            Err(SinceError::InvalidSeq("-1".to_owned()))
        );
        assert_eq!(SinceList::parse("c1:2,"), Err(SinceError::EmptyItem));
        assert_eq!(SinceList::parse(",c1:2"), Err(SinceError::EmptyItem));
        assert_eq!(SinceList::parse("c1:2,,c2:3"), Err(SinceError::EmptyItem));
        assert_eq!(
            SinceList::parse("c1:2:c3:4"),
            Err(SinceError::InvalidSeq("2:c3:4".to_owned()))
        );
        assert!(matches!(
            SinceList::parse(":2"),
            Err(SinceError::InvalidConversationId(_))
        ));
        let mut list = SinceList::new();
        assert_eq!(
            list.push("c1", -1),
            Err(SinceError::InvalidSeq("-1".to_owned()))
        );
        assert!(matches!(list.push("c1", 0), Ok(())));
    }

    #[test]
    fn empty_string_is_empty_list() {
        let list = SinceList::parse("").expect("空串 = 空列表");
        assert!(list.is_empty());
        assert_eq!(list.encode(), "");
    }

    #[test]
    fn enforces_hundred_item_limit() {
        let mut ok = SinceList::new();
        for index in 1..=100 {
            ok.push(format!("c{index}"), 0).expect("100 项以内合法");
        }
        assert_eq!(ok.len(), 100);
        assert!(matches!(
            ok.push("c101", 0),
            Err(SinceError::TooManyItems { max: 100 })
        ));

        let mut raw = String::new();
        for index in 1..=101 {
            if index > 1 {
                raw.push(',');
            }
            raw.push_str(&format!("c{index}:0"));
        }
        assert_eq!(
            SinceList::parse(&raw),
            Err(SinceError::TooManyItems { max: 100 })
        );

        // 100 项整串（正好在上限）应通过。
        let mut raw_ok = String::new();
        for index in 1..=100 {
            if index > 1 {
                raw_ok.push(',');
            }
            raw_ok.push_str(&format!("c{index}:0"));
        }
        assert_eq!(SinceList::parse(&raw_ok).expect("100 项合法").len(), 100);
    }

    #[test]
    fn round_trips_through_encode_and_parse() {
        let parsed = SinceList::parse("c1:2,c2:3").expect("合法");
        assert_eq!(parsed.encode(), "c1:2,c2:3");
        let reparsed = SinceList::parse(&parsed.encode()).expect("可往返");
        assert_eq!(parsed, reparsed);
    }

    /// fixtures `sse/02-reconnect-since`：合法用例的 `since` 可往返，`invalid_since` 用例必须报错。
    #[test]
    fn fixture_since_values_match_contract() {
        let pack = fixture_pack();
        let mut checked = 0_usize;
        for case in &pack.cases {
            let Some(request) = &case.request else {
                continue;
            };
            let Some(path) = request.get("path").and_then(|value| value.as_str()) else {
                continue;
            };
            let Some(raw) = since_value(path) else {
                continue;
            };
            if raw.contains("${") {
                // `${sinceTooManyItems}` 由本测试另行合成（见 enforces_hundred_item_limit）。
                continue;
            }
            let expects_invalid = case.expect_code() == Some("invalid_since");
            let parsed = SinceList::parse(raw);
            if expects_invalid {
                assert!(
                    parsed.is_err(),
                    "用例 {} 的 since={raw} 应判非法，实际 {parsed:?}",
                    case.name
                );
            } else {
                let list = parsed.unwrap_or_else(|error| {
                    panic!("用例 {} 的 since={raw} 应合法：{error}", case.name)
                });
                assert_eq!(list.encode(), raw, "用例 {} 的 since 应可往返", case.name);
            }
            checked += 1;
        }
        assert!(
            checked >= 3,
            "sse/02 至少应有 3 个 since 用例，实际 {checked}"
        );
        // 用例中的 $now 占位不应影响本测试；expand_now 仅用于保证 fixtures 读取链路一致。
        let _ = expand_now(&serde_json::Value::Null, FIXTURE_NOW_MS);
    }
}
