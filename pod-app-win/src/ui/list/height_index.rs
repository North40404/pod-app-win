//! S8 `HeightIndex`：槽位前缀和 + 按偏移反查 + 诊断（`desktop/02` §3.5.1/§3.5.3 S8）。
//!
//! 冻结契约见 `docs/pod-app/rust-rewrite/desktop/02-长列表与输入.md` §3.5.3 S8 与
//! `P2-冻结清单.md` §2/§3；本文件是该契约的**唯一实现**（U2 提供、U3 阅读器复用各自实例）。
//!
//! 实现选型（§3.3 允许 spike 选型、API 不变）：Fenwick 树（前缀和）。
//! - `set_height` / `height` / `top_of` / `total_height` / `slot_at`：O(log n)；
//! - `insert_front` / `truncate_back`：O(n) 重建（只在分页前插 / 内存窗口裁剪时发生，
//!   10,000 行量级为微秒级，且不落在滚动帧的每帧路径上）；
//! - 越界一律返回 `None`/`false`，不 panic；仅 UI 线程使用（不要求 `Send`）。
//!
//! 槽位（slot）是密集连续的 `u32`：聊天列表由 U2 维护 `key → slot`（见 [`super`]），
//! 阅读器直接用「块序号」当 slot、padding 为 0（S8 冻结约定）。

/// 高度索引的统计信息（S8 `HeightIndex::stats`，诊断用：条数/已测/估算/总高）。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HeightStats {
    /// 槽位总数（= 当前已加载行数）。
    pub slots: usize,
    /// 已由 U3 `measure` / U2 `measure_*` 实测过的行数。
    pub measured: usize,
    /// 仍为估算高度的行数。
    pub estimated: usize,
    /// 总高度（含 top/bottom padding）。
    pub total_height: f32,
}

/// `slot_at` 的返回：命中的槽位与其内部偏移（相对该槽顶部，允许为负/超过槽高——
/// 落在顶部/底部 padding 时按越界夹取语义返回边界槽，便于锚点偏移无损往返）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlotHit {
    /// 命中的槽位。
    pub slot: u32,
    /// 偏移落在该槽内部的相对位置。
    pub offset_in_slot: f32,
}

/// 单个槽位的高度条目。
#[derive(Clone, Copy, Debug)]
struct Entry {
    height: f32,
    measured: bool,
}

impl Entry {
    const fn estimate(height: f32) -> Self {
        Self {
            height,
            measured: false,
        }
    }
}

/// 高度索引（S8 冻结 API）。内部为 Fenwick 前缀和；结构可换、API 不变。
#[derive(Clone, Debug, Default)]
pub struct HeightIndex {
    /// 槽高（按 slot 顺序）。
    entries: Vec<Entry>,
    /// Fenwick 树：`tree[0]` 恒为 0，`tree[i]` 覆盖 `entries[i - 2^lowbit(i) .. i]`。
    tree: Vec<f32>,
    top_padding: f32,
    bottom_padding: f32,
}

#[allow(
    dead_code,
    reason = "S8 冻结 API 全量实现：push_back/insert_front/truncate_back 等由 U2 分页与 U3 阅读器共用，本轮部分入口仅单测覆盖"
)]
impl HeightIndex {
    /// 新建空索引（padding 为 0）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            tree: vec![0.0],
            top_padding: 0.0,
            bottom_padding: 0.0,
        }
    }

    /// 槽位总数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 设置顶部/底部内边距（聊天列表用；阅读器为 0）。非法值（NaN/负数）按 0 处理。
    pub fn set_padding(&mut self, top: f32, bottom: f32) {
        self.top_padding = sanitize_padding(top);
        self.bottom_padding = sanitize_padding(bottom);
    }

    /// 头部插入 `n` 个估算高度的槽位，返回首槽位号（恒为 0）。
    ///
    /// 已存在槽位整体后移 `n`（U2 侧 `key → slot` 需同步）。O(n) 重建。
    pub fn insert_front(&mut self, n: usize, est_height: f32) -> u32 {
        let heights = vec![sanitize_height(est_height); n];
        self.insert_front_heights(&heights)
    }

    /// 尾部追加 `n` 个估算高度的槽位，返回追加后首槽位号（旧 `len`）。O(n log n)。
    pub fn push_back(&mut self, n: usize, est_height: f32) -> u32 {
        let heights = vec![sanitize_height(est_height); n];
        self.push_back_heights(&heights)
    }

    /// 尾部裁剪 `n` 个槽位（内存窗口；调用方负责不裁掉锚点）。O(n) 重建。
    pub fn truncate_back(&mut self, n: usize) {
        let keep = self.entries.len().saturating_sub(n);
        if keep == self.entries.len() {
            return;
        }
        self.entries.truncate(keep);
        self.rebuild_tree();
    }

    /// 设置单槽高度（O(log n)）。越界返回 `false`；`NaN`/负数按 0（契约「有限、>= 0」）处理。
    /// 成功写入后该槽标记为**已测**（用于 `stats` 的已测/估算计数）。
    #[must_use]
    pub fn set_height(&mut self, slot: u32, height: f32) -> bool {
        let Some(index) = self.index_of(slot) else {
            return false;
        };
        let next = sanitize_height(height);
        let delta = next - self.entries[index].height;
        self.entries[index] = Entry {
            height: next,
            measured: true,
        };
        if delta != 0.0 {
            self.fenwick_add(index, delta);
        }
        true
    }

    /// 读取单槽高度；越界返回 `None`。
    #[must_use]
    pub fn height(&self, slot: u32) -> Option<f32> {
        let index = self.index_of(slot)?;
        Some(self.entries[index].height)
    }

    /// 槽顶全局偏移（含 top padding）；越界返回 `None`。O(log n)。
    #[must_use]
    pub fn top_of(&self, slot: u32) -> Option<f32> {
        let index = self.index_of(slot)?;
        Some(self.top_padding + self.prefix(index))
    }

    /// 总高度 = 前缀和末值 + top + bottom padding。
    #[must_use]
    pub fn total_height(&self) -> f32 {
        self.top_padding + self.prefix(self.entries.len()) + self.bottom_padding
    }

    /// 按滚动偏移反查槽位（越界夹取，不 panic；空索引返回 `None`）。
    ///
    /// 语义：
    /// - 偏移落在 top padding → 槽 0，`offset_in_slot` 为负（保持 `top_of + offset_in_slot` 往返）；
    /// - 偏移恰好落在槽边界 → 返回下一槽（`offset_in_slot = 0`）；
    /// - 偏移超过内容底部 → 返回末槽，`offset_in_slot` 可大于槽高（底部 padding / 越界部分）。
    #[must_use]
    pub fn slot_at(&self, offset: f32) -> Option<SlotHit> {
        if self.entries.is_empty() {
            return None;
        }
        let total = self.total_height();
        let clamped = if offset.is_finite() {
            offset.clamp(0.0, total)
        } else {
            0.0
        };
        if clamped < self.top_padding {
            return Some(SlotHit {
                slot: 0,
                offset_in_slot: clamped - self.top_padding,
            });
        }

        let target = clamped - self.top_padding;
        let len = self.entries.len();
        // Fenwick 二分下降：找最大的 k，使前 k 个槽高之和 <= target。
        let mut index = 0usize;
        let mut sum = 0.0f32;
        let mut step = highest_power_of_two_at_most(len);
        while step > 0 {
            let next = index + step;
            if next <= len && sum + self.tree[next] <= target {
                index = next;
                sum += self.tree[next];
            }
            step >>= 1;
        }

        if index >= len {
            // 内容底部之后（bottom padding / 越界）：夹取到末槽。
            let slot = u32::try_from(len - 1).unwrap_or(u32::MAX);
            return Some(SlotHit {
                slot,
                offset_in_slot: clamped - (self.top_padding + self.prefix(len - 1)),
            });
        }

        let slot = u32::try_from(index).unwrap_or(u32::MAX);
        Some(SlotHit {
            slot,
            offset_in_slot: clamped - (self.top_padding + sum),
        })
    }

    /// 诊断统计（S8）。
    #[must_use]
    pub fn stats(&self) -> HeightStats {
        let measured = self.entries.iter().filter(|entry| entry.measured).count();
        HeightStats {
            slots: self.entries.len(),
            measured,
            estimated: self.entries.len() - measured,
            total_height: self.total_height(),
        }
    }

    // ------------------------------------------------------------------
    // U2 内部用法：逐行估算（公开 API 的 `insert_front(n, est)` /
    // `push_back(n, est)` 等价于把同一估算值重复 n 次；分页加载时每行文本长度不同，
    // 用这两个 pub(crate) 入口避免 n 次 O(n) 重建。**不改变 S8 公开契约**。
    // ------------------------------------------------------------------

    /// 头部插入一组逐行估算高度（见模块注释；U2 内部用）。
    pub(crate) fn insert_front_heights(&mut self, heights: &[f32]) -> u32 {
        if heights.is_empty() {
            return 0;
        }
        let block = heights
            .iter()
            .map(|height| Entry::estimate(sanitize_height(*height)));
        self.entries.splice(0..0, block);
        self.rebuild_tree();
        0
    }

    /// 尾部追加一组逐行估算高度（见模块注释；U2 内部用）。
    pub(crate) fn push_back_heights(&mut self, heights: &[f32]) -> u32 {
        let start = self.entries.len();
        let first_new = u32::try_from(start).unwrap_or(u32::MAX);
        if heights.is_empty() {
            return first_new;
        }
        self.entries.extend(
            heights
                .iter()
                .map(|height| Entry::estimate(sanitize_height(*height))),
        );
        // 追加会让 Fenwick 树新增节点（父链上旧值需重算），O(n) 重建；分页/发送都是低频路径。
        self.rebuild_tree();
        first_new
    }

    // ------------------------------------------------------------------
    // Fenwick 内部
    // ------------------------------------------------------------------

    fn index_of(&self, slot: u32) -> Option<usize> {
        let index = usize::try_from(slot).ok()?;
        (index < self.entries.len()).then_some(index)
    }

    fn rebuild_tree(&mut self) {
        let len = self.entries.len();
        self.tree.clear();
        self.tree.resize(len + 1, 0.0);
        for index in 1..=len {
            self.tree[index] += self.entries[index - 1].height;
            let parent = index + index.isolate_lowest_one();
            if parent <= len {
                // 先累加子节点、再向父节点传播：O(n) 建树（标准 Fenwick 线性构造）。
                self.tree[parent] += self.tree[index];
            }
        }
    }

    fn fenwick_add(&mut self, index: usize, delta: f32) {
        let len = self.entries.len();
        let mut cursor = index + 1;
        while cursor <= len {
            self.tree[cursor] += delta;
            cursor += cursor.isolate_lowest_one();
        }
    }

    /// 前 `count` 个槽高之和。
    fn prefix(&self, count: usize) -> f32 {
        let mut cursor = count.min(self.entries.len());
        let mut sum = 0.0f32;
        while cursor > 0 {
            sum += self.tree[cursor];
            cursor -= cursor.isolate_lowest_one();
        }
        sum
    }
}

fn sanitize_height(height: f32) -> f32 {
    if height.is_finite() {
        height.max(0.0)
    } else {
        0.0
    }
}

fn sanitize_padding(padding: f32) -> f32 {
    sanitize_height(padding)
}

fn highest_power_of_two_at_most(value: usize) -> usize {
    if value == 0 {
        return 0;
    }
    1usize << (usize::BITS - 1 - value.leading_zeros())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() <= 1e-3,
            "实际 {actual}，期望 {expected}"
        );
    }

    #[test]
    fn empty_index() {
        let index = HeightIndex::new();
        assert!(index.is_empty());
        assert_eq!(index.len(), 0);
        assert_eq!(index.total_height(), 0.0);
        assert_eq!(index.slot_at(0.0), None);
        assert_eq!(index.height(0), None);
        assert_eq!(index.top_of(0), None);
        assert_eq!(index.stats().slots, 0);
    }

    #[test]
    fn push_back_prefix_sums_and_padding() {
        let mut index = HeightIndex::new();
        index.set_padding(10.0, 5.0);
        let first = index.push_back(3, 40.0);
        assert_eq!(first, 0);
        assert_eq!(index.len(), 3);
        assert!(!index.is_empty());
        approx(index.top_of(0).unwrap(), 10.0);
        approx(index.top_of(1).unwrap(), 50.0);
        approx(index.top_of(2).unwrap(), 90.0);
        assert_eq!(index.top_of(3), None);
        approx(index.total_height(), 10.0 + 120.0 + 5.0);
        assert_eq!(index.stats().estimated, 3);
        assert_eq!(index.stats().measured, 0);
    }

    #[test]
    fn set_height_updates_prefix_and_stats() {
        let mut index = HeightIndex::new();
        index.set_padding(0.0, 0.0);
        index.push_back(3, 20.0);
        assert!(index.set_height(1, 50.0));
        assert!(!index.set_height(3, 50.0));
        approx(index.top_of(2).unwrap(), 70.0);
        approx(index.total_height(), 20.0 + 50.0 + 20.0);
        let stats = index.stats();
        assert_eq!(stats.measured, 1);
        assert_eq!(stats.estimated, 2);
        // 非法高度按 0 处理，不 panic。
        assert!(index.set_height(0, f32::NAN));
        approx(index.height(0).unwrap(), 0.0);
        approx(index.total_height(), 70.0);
    }

    #[test]
    fn insert_front_shifts_slots() {
        let mut index = HeightIndex::new();
        index.set_padding(4.0, 4.0);
        index.push_back(2, 30.0); // slot0=30@4, slot1=30@34
        let first = index.insert_front(2, 10.0);
        assert_eq!(first, 0);
        assert_eq!(index.len(), 4);
        approx(index.top_of(0).unwrap(), 4.0);
        approx(index.top_of(1).unwrap(), 14.0);
        // 原 slot0 → 新 slot2
        approx(index.top_of(2).unwrap(), 24.0);
        approx(index.top_of(3).unwrap(), 54.0);
        approx(index.total_height(), 4.0 + 20.0 + 60.0 + 4.0);
    }

    #[test]
    fn insert_front_heights_keeps_estimated_stats() {
        let mut index = HeightIndex::new();
        index.push_back(1, 10.0);
        index.insert_front_heights(&[5.0, 15.0]);
        approx(index.height(0).unwrap(), 5.0);
        approx(index.height(1).unwrap(), 15.0);
        approx(index.height(2).unwrap(), 10.0);
        assert_eq!(index.stats().measured, 0);
        assert_eq!(index.stats().estimated, 3);
    }

    #[test]
    fn truncate_back_removes_tail() {
        let mut index = HeightIndex::new();
        index.push_back(4, 10.0);
        index.truncate_back(2);
        assert_eq!(index.len(), 2);
        approx(index.total_height(), 20.0);
        index.truncate_back(10); // 超过条数：裁到空，不 panic
        assert!(index.is_empty());
        approx(index.total_height(), 0.0);
    }

    #[test]
    fn slot_at_boundaries() {
        let mut index = HeightIndex::new();
        index.set_padding(8.0, 8.0);
        index.push_back_heights(&[100.0, 50.0, 25.0]);
        // top padding 内：负的内部偏移，往返一致。
        let hit = index.slot_at(3.0).unwrap();
        assert_eq!(hit.slot, 0);
        approx(hit.offset_in_slot, -5.0);
        approx(8.0 + hit.offset_in_slot, 3.0);

        // 行内偏移。
        let hit = index.slot_at(130.0).unwrap();
        assert_eq!(hit.slot, 1);
        approx(hit.offset_in_slot, 22.0);

        // 恰好行边界 → 下一行 offset 0。
        let hit = index.slot_at(108.0).unwrap();
        assert_eq!(hit.slot, 1);
        approx(hit.offset_in_slot, 0.0);

        // 内容底部（bottom padding 内）→ 末槽，往返一致。
        let total = index.total_height();
        let hit = index.slot_at(total).unwrap();
        assert_eq!(hit.slot, 2);
        approx(index.top_of(2).unwrap() + hit.offset_in_slot, total);

        // 越界夹取。
        assert_eq!(index.slot_at(-100.0).unwrap().slot, 0);
        assert_eq!(index.slot_at(1e9).unwrap().slot, 2);
        assert_eq!(index.slot_at(f32::NAN).unwrap().slot, 0);
    }

    #[test]
    fn slot_at_matches_linear_scan() {
        // 线性同余伪随机高度（确定性，无需 rand 依赖）。
        let mut seed = 0x1234_5678u32;
        let mut heights = Vec::new();
        for _ in 0..1000 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            heights.push((seed % 200) as f32 + 1.0);
        }
        let mut index = HeightIndex::new();
        index.set_padding(12.0, 7.0);
        index.push_back_heights(&heights);

        let mut top = 12.0;
        for (slot, height) in heights.iter().enumerate() {
            let expected = index.top_of(u32::try_from(slot).unwrap()).unwrap();
            approx(expected, top);
            // 行内任意偏移反查回同一槽。
            let hit = index.slot_at(top + height * 0.5).unwrap();
            assert_eq!(hit.slot, u32::try_from(slot).unwrap());
            top += height;
        }
        approx(index.total_height(), top + 7.0);

        // 伪随机偏移对拍：反查结果的线性累计与解析值一致。
        for _ in 0..500 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let offset = (seed % 20_000) as f32;
            let hit = index.slot_at(offset).unwrap();
            let hit_top = index.top_of(hit.slot).unwrap();
            approx(hit_top + hit.offset_in_slot, offset.max(0.0));
        }
    }

    /// 冻结契约的 13 个方法都有对应行为（防止后续重构把 API 改窄）。
    #[test]
    fn frozen_api_surface_round_trip() {
        let mut index = HeightIndex::new();
        index.set_padding(1.0, 2.0);
        assert_eq!(index.insert_front(2, 3.0), 0);
        assert_eq!(index.push_back(1, 4.0), 2);
        assert_eq!(index.len(), 3);
        assert!(!index.is_empty());
        assert!(index.set_height(0, 5.0));
        assert_eq!(index.height(0), Some(5.0));
        assert!(index.top_of(0).is_some());
        assert!(index.total_height() > 0.0);
        assert!(index.slot_at(0.0).is_some());
        assert_eq!(index.stats().slots, 3);
        index.truncate_back(1);
        assert_eq!(index.len(), 2);
    }
}
