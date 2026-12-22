//! U3 富内容：Markdown 块模型 / 自绘布局 / 公式接入（`desktop/03`）。
//!
//! 三层结构（U3-D1）：
//! - [`parse`]：Markdown → 块模型（纯数据，无字体/像素；`pulldown-cmark` + GFM 表格/删除线/数学）；
//! - [`layout`]：块模型 + 宽度/字号/主题 → `RichLayout`（galley/表格列宽/公式盒，layout §3.3/§4/§9）；
//! - [`render`]：回放 `RichLayout` 到 UI（代码复制、表格横滚、链接仅展示）。
//!
//! # 缓存（`desktop/03` §12.2 / `desktop/05` §5）
//!
//! 自建两级 LRU（UI 线程 `thread_local`，不跨线程、不加锁）：
//! - L1 块模型：键 = 内容哈希（`DefaultHasher`，与 U2 `ContentSig` 同口径的替代实现），
//!   容量 256 条 / 4 MiB；
//! - L2 布局：键 = 内容哈希 + 内容宽（已按 8px 桶，来自 S1 `LayoutParams.avail_width`）+
//!   字号档 + 主题 rev（语义色烘焙进 `TextFormat`，见 `layout` 模块注释），容量 300 条 / 8 MiB。
//!
//! 只对 U2 传入的可见 ±overscan 行调用（U2 已虚拟化，本层不遍历消息窗口）；命中时零排版、
//! 零哈希全文（内容哈希每帧计算一次 O(n)，n = 单条消息字节数）。
//!
//! # 分派（§2.2 / 任务口径）
//!
//! 只有 **agent 消息**走富内容（user/system 保持纯文本，与旧行为一致）；
//! `LayoutParams.rich_text = false` 是排障降级开关（设置页/诊断可关）。
//! 正文 > [`parse::MAX_BODY_BYTES`] 不解析（整条纯文本 + 提示由 U2 层负责）。
//!
//! # 安全边界（§11）
//!
//! HTML 按纯文本、无图片语法、链接只放行 http/https/mailto 且**不自动打开**、代码复制为显式动作、
//! 所有上限（代码/表格/嵌套/块数）在解析层截断降级，任何路径都不 panic。

pub mod layout;
pub mod parse;
pub mod render;

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use eframe::egui;

use crate::demo::{Message, Role};
use crate::theme::ThemeTokens;
use crate::ui::list::{FontScale, LayoutParams};

use layout::RichLayout;

/// 块模型缓存条目上限（LRU）。
const MODEL_ENTRY_LIMIT: usize = 256;
/// 块模型缓存字节预算（粗估）。
const MODEL_BYTE_BUDGET: usize = 4 * 1024 * 1024;
/// 布局缓存条目上限（LRU；`desktop/03` §12.2「最近 300 条」）。
const LAYOUT_ENTRY_LIMIT: usize = 300;
/// 布局缓存字节预算（`desktop/03` §12.2：布局缓存 16 MiB，U3 取 8 MiB 留给块模型/公式）。
const LAYOUT_BYTE_BUDGET: usize = 8 * 1024 * 1024;

/// 富内容缓存统计（诊断/测试；`clear_cache` 同时清零）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RichCacheStats {
    /// 块模型缓存条目数。
    pub model_entries: usize,
    /// 布局缓存条目数。
    pub layout_entries: usize,
    /// 两级缓存估算字节数。
    pub bytes: usize,
    /// 布局缓存命中次数。
    pub hits: u64,
    /// 布局缓存未命中次数。
    pub misses: u64,
    /// 实际解析 Markdown 次数。
    pub parses: u64,
}

/// 布局缓存键（`desktop/05` §3.4：内容哈希 + 宽度档 + 字号档 + 主题 rev）。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct LayoutKey {
    content: u64,
    width: u32,
    font_scale: FontScale,
    theme: u64,
}

struct Entry<V> {
    value: Arc<V>,
    last_used: u64,
    bytes: usize,
}

struct Lru<K, V> {
    entries: HashMap<K, Entry<V>>,
    tick: u64,
    entry_limit: usize,
    byte_budget: usize,
    bytes: usize,
}

impl<K: Eq + Hash + Copy, V> Lru<K, V> {
    fn new(entry_limit: usize, byte_budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
            entry_limit,
            byte_budget,
            bytes: 0,
        }
    }

    fn get(&mut self, key: &K) -> Option<Arc<V>> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(Arc::clone(&entry.value))
    }

    #[cfg(test)]
    fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    fn insert(&mut self, key: K, value: Arc<V>, bytes: usize) {
        if bytes > self.byte_budget / 4 {
            // 单条过大不进缓存（避免一条挤掉全部；仍返回给调用方）。
            return;
        }
        self.tick += 1;
        let tick = self.tick;
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        self.bytes += bytes;
        self.entries.insert(
            key,
            Entry {
                value,
                last_used: tick,
                bytes,
            },
        );
        self.evict();
    }

    fn evict(&mut self) {
        while self.entries.len() > self.entry_limit || self.bytes > self.byte_budget {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
            }
        }
    }

    #[cfg(test)]
    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

struct Cache {
    models: Lru<u64, parse::BlockModel>,
    layouts: Lru<LayoutKey, RichLayout>,
    hits: u64,
    misses: u64,
    parses: u64,
}

impl Cache {
    fn new() -> Self {
        Self {
            models: Lru::new(MODEL_ENTRY_LIMIT, MODEL_BYTE_BUDGET),
            layouts: Lru::new(LAYOUT_ENTRY_LIMIT, LAYOUT_BYTE_BUDGET),
            hits: 0,
            misses: 0,
            parses: 0,
        }
    }
}

thread_local! {
    /// U3 L1/L2 缓存：仅 UI 线程使用（S6：不跨线程、不加锁、不持滚动状态）。
    static CACHE: RefCell<Cache> = RefCell::new(Cache::new());
}

/// 清空 U3 缓存（测试/诊断/主题大改时调用）。
#[cfg(test)]
pub fn clear_cache() {
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.models.clear();
        cache.layouts.clear();
        *cache = Cache::new();
    });
}

/// 读缓存统计（诊断/测试）。
#[must_use]
pub fn cache_stats() -> RichCacheStats {
    CACHE.with(|cache| {
        let cache = cache.borrow();
        RichCacheStats {
            model_entries: cache.models.len(),
            layout_entries: cache.layouts.len(),
            bytes: cache.models.bytes + cache.layouts.bytes,
            hits: cache.hits,
            misses: cache.misses,
            parses: cache.parses,
        }
    })
}

/// 内容哈希（与 U2 `ContentSig` 同口径的替代实现：只喂正文，`DefaultHasher` 进程内稳定）。
#[must_use]
pub fn content_hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// 主题 rev：语义色/字号/布局 token 变化 → 布局缓存失效（颜色烘焙进 `TextFormat`）。
///
/// 实现已切换为 [`ThemeTokens::rev`] 的全量 token 指纹（`desktop/10` §5.1 / THEME-05），
/// 本函数签名保留给既有调用点与测试。
#[must_use]
pub fn theme_rev(theme: &ThemeTokens) -> u64 {
    theme.rev()
}

/// 是否走富内容（agent 消息 + 总开关 + 正文未超上限）。
#[must_use]
pub fn is_rich(message: &Message, params: &LayoutParams) -> bool {
    params.rich_text && message.role == Role::Agent && message.text.len() <= parse::MAX_BODY_BYTES
}

/// 布局一条消息的富内容（命中缓存返回 `Arc`；不满足分派条件返回 `None` = 调用方走纯文本）。
pub fn layout_message(
    painter: &egui::Painter,
    theme: &ThemeTokens,
    message: &Message,
    params: &LayoutParams,
) -> Option<Arc<RichLayout>> {
    if !is_rich(message, params) {
        return None;
    }
    let width = params.avail_width.clamp(96, 4096);
    let key = LayoutKey {
        content: content_hash(&message.text),
        width,
        font_scale: params.font_scale,
        theme: theme_rev(theme),
    };
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(hit) = cache.layouts.get(&key) {
            cache.hits += 1;
            return Some(hit);
        }
        cache.misses += 1;
        let model = if let Some(model) = cache.models.get(&key.content) {
            model
        } else {
            let parsed = Arc::new(parse::parse_markdown(&message.text));
            let bytes = 64 + parsed.blocks.len() * 96 + message.text.len();
            cache.models.insert(key.content, Arc::clone(&parsed), bytes);
            cache.parses += 1;
            parsed
        };
        let ctx = layout::LayoutCtx {
            painter,
            theme,
            font_scale: params.font_scale.as_ratio(),
            content_width: width as f32,
        };
        let rich = Arc::new(layout::measure_model(&ctx, &model));
        let bytes = rich.estimated_bytes();
        cache.layouts.insert(key, Arc::clone(&rich), bytes);
        Some(rich)
    })
}

/// 富内容缓存条目数（测试断言用：模型 `/` 布局）。
#[cfg(test)]
#[must_use]
pub fn cached_entries() -> (usize, usize) {
    CACHE.with(|cache| {
        let cache = cache.borrow();
        (cache.models.len(), cache.layouts.len())
    })
}

/// 该内容是否已在布局缓存中（诊断/测试：`measure` 后 `paint` 必须命中）。
#[cfg(test)]
#[must_use]
pub fn is_layout_cached(message: &Message, params: &LayoutParams, theme: &ThemeTokens) -> bool {
    let width = params.avail_width.clamp(96, 4096);
    let key = LayoutKey {
        content: content_hash(&message.text),
        width,
        font_scale: params.font_scale,
        theme: theme_rev(theme),
    };
    CACHE.with(|cache| cache.borrow().layouts.contains(&key))
}

#[cfg(test)]
mod tests {
    use eframe::egui;

    use super::*;
    use crate::demo::DeliveryState;
    use crate::theme::ThemeTokens;
    use crate::ui::list::{DprBucket, FontScale, LayoutParams, measure_row};

    fn theme() -> ThemeTokens {
        ThemeTokens::dark()
    }

    fn params(width: u32, rich: bool) -> LayoutParams {
        LayoutParams {
            avail_width: width,
            font_scale: FontScale::IDENTITY,
            dpr: DprBucket::D100,
            rich_text: rich,
        }
    }

    fn agent_message(text: &str) -> Message {
        Message {
            role: Role::Agent,
            author: "Pod 助手".to_owned(),
            at: "10:00".to_owned(),
            text: text.to_owned(),
            divider: None,
            media: None,
            attachments: Vec::new(),
            mentions: Vec::new(),
            seq: 1,
            delivery: DeliveryState::Synced,
            client_msg_id: None,
            message_id: None,
            reply_to_id: None,
            reply_to_seq: None,
            quote_preview: None,
        }
    }

    fn with_ctx<R>(mut run: impl FnMut(&egui::Painter) -> R) -> R {
        let ctx = egui::Context::default();
        let mut result = None;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            result = Some(run(ui.painter()));
        });
        output.drop_without_applying_deltas();
        result.expect("闭包应执行")
    }

    const RICH: &str = "# 标题\n\n- 列表项一\n- 列表项二\n\n| 列 | 值 |\n|---|---:|\n| a | 1 |\n\n```rust\nlet x = 1;\n```\n\n公式 $E=mc^2$ 与块级：\n\n$$\\frac{a}{b}$$\n\n一段用于演示换行的较长正文。\n";

    #[test]
    fn dispatch_only_rich_for_agent_and_switch() {
        let message = agent_message(RICH);
        with_ctx(|painter| {
            assert!(layout_message(painter, &theme(), &message, &params(480, true)).is_some());
            assert!(layout_message(painter, &theme(), &message, &params(480, false)).is_none());
            let mut user = message.clone();
            user.role = Role::User;
            assert!(layout_message(painter, &theme(), &user, &params(480, true)).is_none());
            let mut system = message.clone();
            system.role = Role::System;
            assert!(layout_message(painter, &theme(), &system, &params(480, true)).is_none());
        });
    }

    #[test]
    fn cache_hits_reuse_model_and_layout() {
        clear_cache();
        let message = agent_message(RICH);
        let theme = theme();
        with_ctx(|painter| {
            let first = layout_message(painter, &theme, &message, &params(480, true)).unwrap();
            let stats = cache_stats();
            assert_eq!(stats.misses, 1);
            assert_eq!(stats.parses, 1);
            assert_eq!(cached_entries(), (1, 1));
            let second = layout_message(painter, &theme, &message, &params(480, true)).unwrap();
            assert!(Arc::ptr_eq(&first, &second), "缓存命中应返回同一份布局");
            let stats = cache_stats();
            assert_eq!(stats.hits, 1);
            assert_eq!(stats.parses, 1);
            assert!(is_layout_cached(&message, &params(480, true), &theme));
            // 宽度档变化 → 新布局条目，但块模型复用（不重新解析）。
            let wide = layout_message(painter, &theme, &message, &params(520, true)).unwrap();
            assert!(!Arc::ptr_eq(&first, &wide));
            let stats = cache_stats();
            assert_eq!(stats.parses, 1, "宽度变化不应重新解析 Markdown");
            assert_eq!(stats.layout_entries, 2);
            assert!(is_layout_cached(&message, &params(520, true), &theme));
        });
    }

    #[test]
    fn rich_measure_is_finite_and_includes_block_content() {
        clear_cache();
        let message = agent_message(RICH);
        let theme = theme();
        with_ctx(|painter| {
            let rich = measure_row(painter, &theme, &message, &params(480, true));
            let plain = measure_row(painter, &theme, &message, &params(480, false));
            assert!(rich.height > 0.0 && rich.height.is_finite());
            // 纯文本退化会把 Markdown 源码整段当正文（行数更多），富内容按块排版：
            // 两者不比较大小，但都不允许是零/NaN。
            assert!(plain.height > 0.0 && plain.height.is_finite());
            // 简单段落消息的富/纯文本高度应接近（同一字号 token；富内容多 21px 行高量化）。
            let simple = agent_message("一条没有 Markdown 语法的普通消息");
            let rich_simple = measure_row(painter, &theme, &simple, &params(480, true)).height;
            let plain_simple = measure_row(painter, &theme, &simple, &params(480, false)).height;
            let delta = (rich_simple - plain_simple).abs();
            assert!(delta <= 12.0, "简单段落富/纯文本高度差应很小：{delta}");
            // 富布局里必须出现表格/代码等块级元素。
            let layout = layout_message(painter, &theme, &message, &params(480, true)).unwrap();
            assert!(layout.has_block_level);
            assert!(
                layout.blocks.iter().any(|block| matches!(
                    block.kind,
                    crate::ui::rich::layout::BlockKind::Table(_)
                ))
            );
            assert!(
                layout
                    .blocks
                    .iter()
                    .any(|block| matches!(block.kind, crate::ui::rich::layout::BlockKind::Code(_)))
            );
        });
    }

    #[test]
    fn headless_frame_paints_rich_content_without_panic() {
        clear_cache();
        let message = agent_message(RICH);
        let theme = theme();
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter().clone();
            let rich = layout_message(&painter, &theme, &message, &params(480, true)).unwrap();
            let origin = egui::pos2(8.0, 8.0);
            render::paint_blocks(ui, &theme, origin, 480.0, &rich, 42);
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn oversized_body_skips_rich_pipeline() {
        let mut message = agent_message("x");
        message.text = "a".repeat(parse::MAX_BODY_BYTES + 1);
        with_ctx(|painter| {
            assert!(!is_rich(&message, &params(480, true)));
            assert!(layout_message(painter, &theme(), &message, &params(480, true)).is_none());
        });
    }

    #[test]
    fn lru_evicts_oldest_layout_entry() {
        clear_cache();
        let theme = theme();
        with_ctx(|painter| {
            for index in 0..(LAYOUT_ENTRY_LIMIT + 20) {
                let message = agent_message(&format!("消息 {index}"));
                let _ = layout_message(painter, &theme, &message, &params(480, true));
            }
            let (models, layouts) = cached_entries();
            assert!(layouts <= LAYOUT_ENTRY_LIMIT, "布局 LRU 应淘汰：{layouts}");
            assert!(models <= MODEL_ENTRY_LIMIT, "模型 LRU 应淘汰：{models}");
        });
    }

    #[test]
    fn theme_rev_tracks_colors_and_sizes() {
        let base = ThemeTokens::dark();
        assert_eq!(theme_rev(&base), theme_rev(&base));
        let mut other = ThemeTokens::dark();
        other.colors.accent = egui::Color32::RED;
        assert_ne!(theme_rev(&base), theme_rev(&other));
        let mut bigger = ThemeTokens::dark();
        bigger.sizes.font_size_body = 16.0;
        assert_ne!(theme_rev(&base), theme_rev(&bigger));
    }
}
