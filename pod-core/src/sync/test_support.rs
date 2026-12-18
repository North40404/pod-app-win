//! 同步模块测试工具（仅 `cfg(test)`）：事件收集器与 fixtures 线格式构造。
//!
//! 放在 `src/sync/` 下而不是 `tests/`，便于单元测试直接使用 crate 私有类型；
//! 生产构建不包含本模块（`#[cfg(test)]`）。

use bytes::Bytes;
use serde_json::Value;

use crate::protocol::fixtures::{Fixtures, expand_now};

/// fixtures 的固定「现在」（README §5：测试不依赖真实时钟）。
pub(crate) const FIXTURE_NOW_MS: i64 = 1_766_580_000_000;

/// 测试用事件收集器：复用公开的 [`crate::sync::MemorySink`]（避免两份实现漂移）。
pub(crate) use super::MemorySink as CollectSink;

/// 加载共享 fixtures（默认路径或 `POD_FIXTURES_DIR`）。
pub(crate) fn fixtures() -> Fixtures {
    Fixtures::load().expect("共享 fixtures 应可加载（默认路径或 POD_FIXTURES_DIR）")
}

/// 取某个 fixtures case 的黄金帧（`$now` 已展开）。
pub(crate) fn fixture_case_frames(pack: &str, case: &str) -> Vec<Value> {
    let fixtures = fixtures();
    let fixture_pack = fixtures
        .pack(pack)
        .unwrap_or_else(|| panic!("fixtures 缺少 pack：{pack}"));
    let fixture_case = fixture_pack
        .case(case)
        .unwrap_or_else(|| panic!("fixtures {pack} 缺少 case：{case}"));
    fixture_case
        .frames
        .iter()
        .map(|value| expand_now(value, FIXTURE_NOW_MS))
        .collect()
}

/// 把帧样例数组拼成合法的 data-only SSE 线格式字节串。
///
/// `{"raw": "..."}` 形式的样例（心跳/注释）按原样写入一行。
pub(crate) fn wire_from_frames(frames: &[Value]) -> String {
    let mut wire = String::new();
    for frame in frames {
        if let Some(raw) = frame.get("raw").and_then(Value::as_str) {
            wire.push_str(raw);
            wire.push('\n');
            continue;
        }
        wire.push_str("data: ");
        wire.push_str(&serde_json::to_string(frame).expect("帧样例可序列化"));
        wire.push_str("\n\n");
    }
    wire
}

/// 把线格式字节按 `chunk_bytes` 切分成「网络 chunk」序列（覆盖跨 chunk 半行）。
pub(crate) fn chunked_wire(wire: &str, chunk_bytes: usize) -> Vec<Result<Bytes, std::io::Error>> {
    let chunk_bytes = chunk_bytes.max(1);
    wire.as_bytes()
        .chunks(chunk_bytes)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect()
}
