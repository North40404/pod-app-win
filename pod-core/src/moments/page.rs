//! 动态游标分页纯逻辑（`protocol/07-moments-reserved.md` §2 `GET /moments?cursor=&limit=`）。
//!
//! 排序与游标口径与协议一致：`ORDER BY created_at DESC, id DESC`（protocol/07 §1 索引
//! `idx_moments_account_created`）。游标是上一页最后一条的 `(createdAt, momentId)`，
//! 下一页只取**严格更旧**的条目；本模块无 I/O、无时钟，输入即输出。

use crate::moments::model::{Moment, MomentError, MomentPage, validate_moment_id};

/// 动态分页游标：`(createdAt, momentId)`（protocol/07 §2 的倒序游标）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MomentCursor {
    /// 上页最后一条动态的 `createdAt`（毫秒）。
    pub created_at: i64,
    /// 上页最后一条动态的 `mo{n}`。
    pub id: String,
}

impl MomentCursor {
    /// 构造游标（校验 `createdAt` 非负与 id 形态）。
    pub fn new(created_at: i64, id: impl Into<String>) -> Result<Self, MomentError> {
        let id = id.into();
        validate_moment_id(&id)
            .map_err(|_| MomentError::InvalidCursor(format!("momentId 非法：{id}")))?;
        if created_at < 0 {
            return Err(MomentError::InvalidCursor(format!(
                "createdAt 必须非负：{created_at}"
            )));
        }
        Ok(Self { created_at, id })
    }

    /// 编码为线上 `cursor` 串：`<createdAt>:<momentId>`（两段均为安全字符，无需转义）。
    #[must_use]
    pub fn encode(&self) -> String {
        format!("{}:{}", self.created_at, self.id)
    }

    /// 解析线上 `cursor` 串；形态非法返回 [`MomentError::InvalidCursor`]。
    pub fn decode(raw: &str) -> Result<Self, MomentError> {
        let Some((created_at, id)) = raw.split_once(':') else {
            return Err(MomentError::InvalidCursor(raw.to_owned()));
        };
        let created_at = created_at
            .parse::<i64>()
            .map_err(|_| MomentError::InvalidCursor(raw.to_owned()))?;
        Self::new(created_at, id)
    }

    /// 该条动态是否严格位于游标之后（更旧）。
    #[must_use]
    fn is_after(&self, moment: &Moment) -> bool {
        (moment.created_at, moment.id.as_str()) < (self.created_at, self.id.as_str())
    }
}

/// 倒序排序：`createdAt` 降序，同刻按 `id` 字符串降序（与服务端 `ORDER BY` 一致）。
pub fn sort_desc(moments: &mut [Moment]) {
    moments.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
}

/// 取一页动态：先倒序，再按游标（可选）跳过已读部分，最后取 `limit` 条。
///
/// `limit` 由调用方保证 ≥1（`Core::list_moments` 走统一分页校验）；`limit = 0` 时返回空页且
/// `has_more` 表示源列表非空（保持纯函数语义，不 panic）。
#[must_use]
pub fn paginate(moments: &[Moment], cursor: Option<&MomentCursor>, limit: u32) -> MomentPage {
    let mut sorted = moments.to_vec();
    sort_desc(&mut sorted);

    if limit == 0 {
        return MomentPage {
            has_more: !sorted.is_empty(),
            items: Vec::new(),
            cursor: None,
        };
    }

    let start = cursor.map_or(0, |cursor| {
        sorted
            .iter()
            .position(|moment| cursor.is_after(moment))
            .unwrap_or(sorted.len())
    });
    let items: Vec<Moment> = sorted
        .iter()
        .skip(start)
        .take(limit as usize)
        .cloned()
        .collect();
    let has_more = start + items.len() < sorted.len();
    // 下一页游标 = 本页最后一条（id 形态异常时不产生游标，宁可提前结束分页）。
    let next_cursor = if has_more {
        items.last().and_then(|moment| {
            MomentCursor::new(moment.created_at, moment.id.as_str())
                .ok()
                .map(|cursor| cursor.encode())
        })
    } else {
        None
    };

    MomentPage {
        items,
        has_more,
        cursor: next_cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moments::model::{MomentAuthor, MomentVisibility};

    fn moment(id: &str, created_at: i64) -> Moment {
        Moment {
            id: id.to_owned(),
            author: MomentAuthor::agent("a1", "Pod 助手", "P"),
            text: format!("动态 {id}"),
            attachments: Vec::new(),
            created_at,
            visibility: MomentVisibility::Private,
        }
    }

    #[test]
    fn cursor_round_trip_and_rejects_invalid_forms() {
        let cursor = MomentCursor::new(1_766_580_000_000, "mo12").expect("合法游标");
        assert_eq!(cursor.encode(), "1766580000000:mo12");
        assert_eq!(MomentCursor::decode("1766580000000:mo12"), Ok(cursor));

        for raw in [
            "",
            "abc:mo1",
            "123",
            "123:",
            "123:x1",
            "-1:mo1",
            "123:mo1:extra",
        ] {
            assert!(
                matches!(
                    MomentCursor::decode(raw),
                    Err(MomentError::InvalidCursor(_))
                ),
                "游标 {raw:?} 应被拒绝"
            );
        }
        assert!(MomentCursor::new(0, "").is_err());
        assert!(MomentCursor::new(-5, "mo1").is_err());
    }

    #[test]
    fn paginate_orders_newest_first_and_walks_cursor_pages() {
        let items = vec![
            moment("mo1", 100),
            moment("mo2", 500),
            moment("mo3", 300),
            moment("mo4", 200),
            moment("mo5", 400),
        ];

        let page = paginate(&items, None, 2);
        assert_eq!(
            page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["mo2", "mo5"]
        );
        assert!(page.has_more);
        let cursor = page.cursor.clone().expect("有下一页应有游标");
        assert_eq!(cursor, "400:mo5");

        let cursor = MomentCursor::decode(&cursor).expect("游标可解析");
        let page = paginate(&items, Some(&cursor), 2);
        assert_eq!(
            page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["mo3", "mo4"]
        );
        assert!(page.has_more);

        let cursor =
            MomentCursor::decode(page.cursor.as_deref().expect("游标")).expect("游标可解析");
        let page = paginate(&items, Some(&cursor), 2);
        assert_eq!(
            page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["mo1"]
        );
        assert!(!page.has_more);
        assert_eq!(page.cursor, None);

        // 已到末尾再翻页：空页、无更多。
        let cursor = MomentCursor::new(100, "mo1").expect("游标");
        let page = paginate(&items, Some(&cursor), 2);
        assert!(page.items.is_empty());
        assert!(!page.has_more);
    }

    #[test]
    fn paginate_breaks_timestamp_ties_by_id_desc() {
        let items = vec![moment("mo1", 100), moment("mo2", 100), moment("mo10", 100)];
        let page = paginate(&items, None, 10);
        // 字符串降序：mo2 > mo10 > mo1（与服务端 `id DESC` 同口径）。
        assert_eq!(
            page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["mo2", "mo10", "mo1"]
        );
        assert!(!page.has_more);
    }

    #[test]
    fn paginate_zero_limit_is_empty_and_does_not_panic() {
        let items = vec![moment("mo1", 100)];
        let page = paginate(&items, None, 0);
        assert!(page.items.is_empty());
        assert!(page.has_more);
        assert_eq!(page.cursor, None);
        let page = paginate(&[], None, 50);
        assert!(page.items.is_empty());
        assert!(!page.has_more);
    }

    #[test]
    fn sort_desc_is_stable_total_order() {
        let mut items = vec![moment("mo1", 100), moment("mo2", 300), moment("mo3", 300)];
        sort_desc(&mut items);
        assert_eq!(
            items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["mo3", "mo2", "mo1"]
        );
    }
}
