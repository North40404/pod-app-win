//! 性能 smoke（03 §9.7 / 08 §5.4）：
//! - 典型公式冷布局：目标 release < 2 ms（debug 下按比例放宽，测试主要是防退化）；
//! - 缓存回放：目标 ≤10 µs。

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use pod_math::{ColorRole, clear_cache, layout, measure};

/// 冷布局预算：release 2 ms（03 §9.7），debug 放宽到 500 ms（未优化 + 调试断言）。
fn cold_budget() -> Duration {
    if cfg!(debug_assertions) {
        Duration::from_millis(500)
    } else {
        Duration::from_millis(2)
    }
}

/// 缓存回放预算：release 10 µs（03 §9.7），debug 放宽。
fn replay_budget() -> Duration {
    if cfg!(debug_assertions) {
        Duration::from_micros(200)
    } else {
        Duration::from_micros(10)
    }
}

#[test]
fn cold_layout_of_typical_formula_is_within_budget() {
    // 预热：加载并解析内嵌 STIX 字体（一次性 ≈86 µs）。
    let _ = layout("x", 16.0, false, ColorRole::Body).expect("warmup");

    let latex = r"\frac{\partial f}{\partial x}+\sum_{i=1}^{n}\sqrt{x_i}";
    let reps = 5u32;
    let start = Instant::now();
    for _ in 0..reps {
        let out = layout(latex, 16.0, false, ColorRole::Body).expect("layout");
        assert!(out.width > 0.0);
    }
    let per_layout = start.elapsed() / reps;
    eprintln!(
        "[perf] cold layout r\"\\frac{{\\partial f}}{{\\partial x}}+\\sum...\": {per_layout:?} / 次（release={}）",
        !cfg!(debug_assertions)
    );
    assert!(
        per_layout < cold_budget(),
        "冷布局 {per_layout:?} 超过预算 {:?}（debug={}）",
        cold_budget(),
        cfg!(debug_assertions)
    );
}

#[test]
fn cached_replay_is_fast() {
    let latex = r"\frac{\partial f}{\partial x}+\sum_{i=1}^{n}\sqrt{x_i}";
    clear_cache();
    let layout = measure(latex, 16.0, false, ColorRole::Body).expect("layout");

    let hits = 1000u32;
    let start = Instant::now();
    for _ in 0..hits {
        let hit = measure(latex, 16.0, false, ColorRole::Body).expect("hit");
        assert!(std::sync::Arc::ptr_eq(&layout, &hit));
    }
    let per_hit = start.elapsed() / hits;
    eprintln!(
        "[perf] cache hit replay: {per_hit:?} / 次（release={}）",
        !cfg!(debug_assertions)
    );
    assert!(
        per_hit < replay_budget(),
        "缓存回放 {per_hit:?} 超过预算 {:?}（debug={}）",
        replay_budget(),
        cfg!(debug_assertions)
    );

    // 回放后仍然命中同一缓存条目（避免测出恒为 miss 的假乐观数字）。
    let stats = pod_math::cache_stats();
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, u64::from(hits));
}
