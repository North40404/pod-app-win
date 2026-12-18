//! 缓存统计（设置页「文件与缓存」）。

use super::super::support::{CacheStats, cache_stats};

/// 缓存统计：递归统计字节/文件数；空目录/不存在目录为 0；label 可读。
#[test]
fn cache_stats_walks_nested_files_and_labels() {
    let dir = crate::platform::test_support::TempDir::new("cache-stats");
    let root = dir.path().join("cache");
    assert_eq!(
        cache_stats(&root),
        CacheStats::default(),
        "缓存目录不存在时应为 0"
    );
    std::fs::create_dir_all(root.join("files").join("ab")).expect("建缓存目录");
    std::fs::create_dir_all(root.join("tmp")).expect("建临时目录");
    std::fs::write(root.join("files").join("ab").join("f1"), vec![0_u8; 1024]).expect("写缓存文件");
    std::fs::write(root.join("tmp").join("f2"), vec![0_u8; 24]).expect("写临时文件");
    let stats = cache_stats(&root);
    assert_eq!(stats.files, 2);
    assert_eq!(stats.bytes, 1048);
    assert!(stats.label().contains("1.0 KB") && stats.label().contains("2 个文件"));
    assert_eq!(CacheStats::default().label(), "空");
}
