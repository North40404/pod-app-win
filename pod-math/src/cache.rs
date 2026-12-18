//! L1/L2 缓存（03 §9.4）：`Arc<MathLayout>` 正缓存 + 失败缓存。
//!
//! 键 = 规范化 LaTeX + 字号档（1/32 pt，已含 [`FormulaStyle::size_bump_px`]）+ display +
//! 颜色角色 + 调色板指纹 + 字体修订号（[`FONT_REV`]）+ 清晰度档指纹
//! （[`FormulaStyle::fingerprint`]，D-77：同一进程内 `legacy`/`clarity` A/B 不互相命中）。
//! 调色板指纹是 D-76-4 的落地方式：角色决定语义，
//! 主题决定该角色的具体颜色，二者一起决定 shapes。
//!
//! 容量用简单门限（16 MB 估算 / 256 条）：超限**整体清空**而不是逐条 LRU——公式
//! 集是长尾分布，清空后很快重建，而实现/测试成本最低（03 §9.4「上限（初始值）」）。

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use crate::engine::{FONT_REV, MathLayout, build, styled_size_q};
use crate::normalize::normalize;
use crate::palette::{ColorRole, Palette};
use crate::style::FormulaStyle;

/// 缓存内存预算（字节，粗估口径见 [`MathLayout::estimated_bytes`]）。
pub const CACHE_BYTE_BUDGET: usize = 16 * 1024 * 1024;

/// 正缓存条目上限。
pub const CACHE_ENTRY_LIMIT: usize = 256;

/// 失败缓存条目上限（03 §9.4 L2：失败结果缓存，避免每帧重试）。
pub const FAILURE_ENTRY_LIMIT: usize = 128;

/// 缓存统计（诊断/测试用）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// 当前正缓存条目数。
    pub entries: usize,
    /// 正缓存估算字节数。
    pub bytes: usize,
    /// 正缓存命中次数（累计）。
    pub hits: u64,
    /// 未命中并实际布局的次数（累计）。
    pub misses: u64,
    /// 当前失败缓存条目数。
    pub failure_entries: usize,
    /// 失败缓存命中次数（累计）。
    pub failure_hits: u64,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    latex: Box<str>,
    size_q: u32,
    display: bool,
    role: ColorRole,
    palette_fingerprint: u64,
    font_rev: u64,
    style_fingerprint: u64,
}

impl CacheKey {
    fn new(
        normalized: &str,
        size_q: u32,
        display: bool,
        role: ColorRole,
        palette: &Palette,
        style: &FormulaStyle,
    ) -> Self {
        Self {
            latex: normalized.into(),
            size_q,
            display,
            role,
            palette_fingerprint: palette.fingerprint(),
            font_rev: FONT_REV,
            style_fingerprint: style.fingerprint(),
        }
    }
}

struct Inner {
    layouts: HashMap<CacheKey, Arc<MathLayout>>,
    failures: HashMap<CacheKey, crate::MathError>,
    bytes: usize,
    hits: u64,
    misses: u64,
    failure_hits: u64,
}

impl Inner {
    fn new() -> Self {
        Self {
            layouts: HashMap::new(),
            failures: HashMap::new(),
            bytes: 0,
            hits: 0,
            misses: 0,
            failure_hits: 0,
        }
    }

    fn insert_layout(&mut self, key: CacheKey, layout: Arc<MathLayout>) {
        if self.layouts.contains_key(&key) {
            return;
        }
        let bytes = layout.estimated_bytes();
        // 单条超过预算 1/4 的公式不进缓存（仍返回给调用方），避免一条挤掉全部。
        if bytes > CACHE_BYTE_BUDGET / 4 {
            return;
        }
        if self.layouts.len() >= CACHE_ENTRY_LIMIT || self.bytes + bytes > CACHE_BYTE_BUDGET {
            self.layouts.clear();
            self.bytes = 0;
        }
        self.bytes += bytes;
        self.layouts.insert(key, layout);
    }

    fn insert_failure(&mut self, key: CacheKey, error: crate::MathError) {
        if self.failures.len() >= FAILURE_ENTRY_LIMIT {
            self.failures.clear();
        }
        self.failures.insert(key, error);
    }
}

static CACHE: LazyLock<Mutex<Inner>> = LazyLock::new(|| Mutex::new(Inner::new()));

fn lock() -> MutexGuard<'static, Inner> {
    // 布局过程不 panic（上游承诺 Err 而非 panic）；即使某处 panic 污染了锁，
    // 缓存只是优化，恢复内部数据继续用比再次 panic（UI 线程崩溃）更好。
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 走缓存布局一条公式（默认深色调色板），返回共享布局。
///
/// 命中时只做一次 `HashMap` 查找 + `Arc` 克隆（spike 实测回放 0.9–4.4 µs），
/// 未命中才执行 parse/layout/emit。同一 key 的失败结果也会缓存（03 §9.4 L2）。
///
/// # Errors
///
/// 同 [`crate::layout`]；错误为 [`crate::MathError`]（可克隆，失败缓存会复用）。
///
/// # Examples
///
/// ```
/// use pod_math::{measure, ColorRole, clear_cache};
///
/// clear_cache();
/// let a = measure(r"\frac{a}{b}", 16.0, false, ColorRole::Body).unwrap();
/// let b = measure(r"\frac{a}{b}", 16.0, false, ColorRole::Body).unwrap();
/// std::sync::Arc::ptr_eq(&a, &b);
/// ```
pub fn measure(
    latex: &str,
    size_px: f32,
    display: bool,
    role: ColorRole,
) -> Result<Arc<MathLayout>, crate::MathError> {
    measure_with_style(latex, size_px, display, role, &FormulaStyle::current())
}

/// 走缓存布局一条公式并使用指定调色板（主题切换时用）。
///
/// 调色板指纹进缓存键：换主题 = 新 key = 重排一次；同一主题内命中零重排。
/// 清晰度档使用进程默认（[`FormulaStyle::current`]）。
///
/// # Errors
///
/// 同 [`crate::layout`]。
pub fn measure_with_palette(
    latex: &str,
    size_px: f32,
    display: bool,
    role: ColorRole,
    palette: &Palette,
) -> Result<Arc<MathLayout>, crate::MathError> {
    measure_with_palette_and_style(
        latex,
        size_px,
        display,
        role,
        palette,
        &FormulaStyle::current(),
    )
}

/// 走缓存布局一条公式并使用显式清晰度档（A/B 对比 / 宿主固定档）。
///
/// # Errors
///
/// 同 [`crate::layout`]。
pub fn measure_with_style(
    latex: &str,
    size_px: f32,
    display: bool,
    role: ColorRole,
    style: &FormulaStyle,
) -> Result<Arc<MathLayout>, crate::MathError> {
    measure_with_palette_and_style(latex, size_px, display, role, &Palette::default(), style)
}

/// 完整显式入口：调色板 + 清晰度档都指定，仍走 L1/L2 缓存。
///
/// 风格指纹（[`FormulaStyle::fingerprint`]）与调色板指纹一起进键：同一进程内不同档
/// 位不会互相命中，同一档位内命中零重排。
///
/// # Errors
///
/// 同 [`crate::layout`]。
pub fn measure_with_palette_and_style(
    latex: &str,
    size_px: f32,
    display: bool,
    role: ColorRole,
    palette: &Palette,
    style: &FormulaStyle,
) -> Result<Arc<MathLayout>, crate::MathError> {
    let normalized = normalize(latex);
    let size_q = styled_size_q(size_px, style)?;
    let key = CacheKey::new(&normalized, size_q, display, role, palette, style);
    {
        let mut inner = lock();
        if let Some(hit) = inner.layouts.get(&key) {
            let hit = Arc::clone(hit);
            inner.hits += 1;
            return Ok(hit);
        }
        if let Some(error) = inner.failures.get(&key) {
            let error = error.clone();
            inner.failure_hits += 1;
            return Err(error);
        }
        inner.misses += 1;
    }

    // 布局期间不持锁（避免长任务阻塞其它 UI 线程/测试线程）。
    let result = build(&normalized, size_q, display, role, palette, style);
    let mut inner = lock();
    match result {
        Ok(layout) => {
            let layout = Arc::new(layout);
            inner.insert_layout(key, Arc::clone(&layout));
            Ok(layout)
        }
        Err(error) => {
            inner.insert_failure(key, error.clone());
            Err(error)
        }
    }
}

/// 清空正缓存、失败缓存与统计计数。
pub fn clear_cache() {
    let mut inner = lock();
    inner.layouts.clear();
    inner.failures.clear();
    inner.bytes = 0;
    inner.hits = 0;
    inner.misses = 0;
    inner.failure_hits = 0;
}

/// 读取当前缓存统计。
#[must_use]
pub fn cache_stats() -> CacheStats {
    let inner = lock();
    CacheStats {
        entries: inner.layouts.len(),
        bytes: inner.bytes,
        hits: inner.hits,
        misses: inner.misses,
        failure_entries: inner.failures.len(),
        failure_hits: inner.failure_hits,
    }
}
