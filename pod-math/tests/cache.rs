//! 缓存行为测试（03 §9.4、D-76-4）：
//! 命中复用 `Arc`、键包含规范化/字号档/display/颜色角色/调色板、失败结果缓存。
//!
//! 缓存是进程级全局状态，本文件内用一把测试锁串行化，避免并行测试互相污染计数。

#![forbid(unsafe_code)]

use std::sync::{Mutex, MutexGuard};

use pod_math::{
    ColorRole, MathError, Palette, cache_stats, clear_cache, measure, measure_with_palette,
};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn positive_cache_hits_reuse_arc() {
    let _guard = serial();
    clear_cache();

    let first = measure(r"\frac{a}{b}", 16.0, false, ColorRole::Body).expect("layout");
    let second = measure(r"\frac{a}{b}", 16.0, false, ColorRole::Body).expect("layout");
    assert!(std::sync::Arc::ptr_eq(&first, &second), "同 key 应复用 Arc");

    let stats = cache_stats();
    assert_eq!(stats.misses, 1, "只应真实布局一次");
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.entries, 1);
    assert!(stats.bytes > 0);
}

#[test]
fn normalized_whitespace_shares_cache_entry() {
    let _guard = serial();
    clear_cache();

    let first = measure(r"\frac{a}{b}", 16.0, false, ColorRole::Body).expect("layout");
    let padded = measure("   \\frac{a}{b}\n\t", 16.0, false, ColorRole::Body).expect("layout");
    assert!(
        std::sync::Arc::ptr_eq(&first, &padded),
        "空白差异不应产生新 key"
    );

    let stats = cache_stats();
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.entries, 1);
}

#[test]
fn size_is_quantized_to_1_32_px() {
    let _guard = serial();
    clear_cache();

    let base = measure(r"x^2", 16.0, false, ColorRole::Body).expect("layout");
    let same_bucket = measure(r"x^2", 16.01, false, ColorRole::Body).expect("layout");
    assert!(
        std::sync::Arc::ptr_eq(&base, &same_bucket),
        "16.0 与 16.01 应落在同一 1/32 档"
    );

    let other_bucket = measure(r"x^2", 17.0, false, ColorRole::Body).expect("layout");
    assert!(
        !std::sync::Arc::ptr_eq(&base, &other_bucket),
        "17.0 应是另一档"
    );
    assert_eq!(cache_stats().entries, 2);
}

#[test]
fn display_flag_differentiates_keys() {
    let _guard = serial();
    clear_cache();

    let text = measure(r"\sum_{i=1}^{n} i", 16.0, false, ColorRole::Body).expect("layout");
    let display = measure(r"\sum_{i=1}^{n} i", 16.0, true, ColorRole::Body).expect("layout");
    assert!(
        !std::sync::Arc::ptr_eq(&text, &display),
        "行内/块级必须分开缓存"
    );
}

#[test]
fn color_role_differentiates_keys() {
    let _guard = serial();
    clear_cache();

    let body = measure(r"\frac{a}{b}", 16.0, false, ColorRole::Body).expect("layout");
    let link = measure(r"\frac{a}{b}", 16.0, false, ColorRole::Link).expect("layout");
    assert!(
        !std::sync::Arc::ptr_eq(&body, &link),
        "颜色角色进缓存键（D-76-4）"
    );
    assert_eq!(cache_stats().entries, 2);
}

#[test]
fn palette_fingerprint_differentiates_keys() {
    let _guard = serial();
    clear_cache();

    let dark = measure(r"x", 16.0, false, ColorRole::Body).expect("layout");
    let mut light = Palette::LIGHT;
    light.body = egui::Color32::from_rgb(1, 2, 3);
    let themed = measure_with_palette(r"x", 16.0, false, ColorRole::Body, &light).expect("layout");
    assert!(
        !std::sync::Arc::ptr_eq(&dark, &themed),
        "调色板指纹应进缓存键"
    );

    // 同一调色板再次测量应命中。
    let themed_again =
        measure_with_palette(r"x", 16.0, false, ColorRole::Body, &light).expect("layout");
    assert!(std::sync::Arc::ptr_eq(&themed, &themed_again));
}

#[test]
fn failures_are_cached() {
    let _guard = serial();
    clear_cache();

    let first = measure(r"\foo{x}", 16.0, false, ColorRole::Body);
    let second = measure(r"\foo{x}", 16.0, false, ColorRole::Body);
    assert!(matches!(
        first,
        Err(MathError::Parse(_)) | Err(MathError::Unsupported(_))
    ));
    assert!(matches!(
        second,
        Err(MathError::Parse(_)) | Err(MathError::Unsupported(_))
    ));

    let stats = cache_stats();
    assert_eq!(stats.misses, 1, "失败结果不应重试");
    assert_eq!(stats.failure_hits, 1);
    assert_eq!(stats.failure_entries, 1);
    assert_eq!(stats.entries, 0);
}

#[test]
fn cjk_layouts_are_cached_by_content() {
    let _guard = serial();
    clear_cache();

    let first = measure(r"\text{中文}", 16.0, false, ColorRole::Body).expect("CJK layout");
    let second = measure(r"\text{中文}", 16.0, false, ColorRole::Body).expect("CJK layout");
    assert!(
        std::sync::Arc::ptr_eq(&first, &second),
        "CJK 布局也应命中缓存"
    );
    assert_eq!(first.text_overlays.len(), 2);
    assert_eq!(cache_stats().misses, 1);
    assert_eq!(cache_stats().hits, 1);

    // overlay 内容进缓存键：不同 CJK 文本是不同 key。
    let other = measure(r"\text{方程}", 16.0, false, ColorRole::Body).expect("CJK layout");
    assert!(!std::sync::Arc::ptr_eq(&first, &other));
    assert_eq!(cache_stats().entries, 2);
}

#[test]
fn clear_cache_resets_everything() {
    let _guard = serial();
    clear_cache();
    let _ = measure(r"x", 16.0, false, ColorRole::Body).expect("layout");
    let _ = measure(r"\foo", 16.0, false, ColorRole::Body);
    assert!(cache_stats().entries > 0);

    clear_cache();
    let stats = cache_stats();
    assert_eq!(stats, pod_math::CacheStats::default(), "clear 后统计应归零");

    // 清空后再测命中应重新布局。
    let _ = measure(r"x", 16.0, false, ColorRole::Body).expect("layout");
    assert_eq!(cache_stats().misses, 1);
}
