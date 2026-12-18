//! 内嵌 STIX Two Math 字体的进程级单例。
//!
//! `MathFont::stix_two_math()` 每次调用都会解析内嵌的 OpenType face（spike 实测
//! release 约 86 µs）。布局路径每帧都可能走这里，所以在 `OnceLock` 里只加载一次；
//! 失败（理论上不可能）也缓存下来，避免重复尝试。

use std::sync::OnceLock;

use latex_rust::MathFont;

use crate::error::MathError;

static FONT: OnceLock<Result<MathFont, String>> = OnceLock::new();

/// 取全局共享的 STIX Two Math face。
pub(crate) fn font() -> Result<&'static MathFont, MathError> {
    let loaded = FONT.get_or_init(|| MathFont::stix_two_math().map_err(|error| error.to_string()));
    match loaded {
        Ok(font) => Ok(font),
        Err(message) => Err(MathError::Internal(message.clone())),
    }
}
