//! SSE 增量解帧：`bytes_stream()` 字节 → [`Frame`]（core/02 §6.2）。
//!
//! 线格式冻结（草案 §5.1）：服务端只发 `data: <单行 JSON>\n\n`，帧类型在 JSON 的
//! `kind` 字段；`event:` / `id:` / `retry:` 行被禁止（出现只记 WARN、不依赖）；
//! `Last-Event-ID` 不使用。本解码器额外容忍：
//!
//! - `\r\n` 与跨 chunk 的半行；
//! - 多行 `data:`（以 `\n` 连接后再解析；JSON 单行是常态）；
//! - `:` 开头的注释心跳（忽略，不改变任何状态）；
//! - 未知 `kind`（[`Frame::Unknown`]）、`friend` 帧（R1 不处理但不断流）；
//! - 单帧 ≤1 MiB、单行 ≤64 KiB（超限由调用方立即断连）；
//! - JSON 解析失败累计计数，**连续 20 次**判协议异常断连（成功一帧即清零）。
//!
//! 解码器只做「字节 → 帧」，不维护连接状态、不发事件（分层见 [`super`] 模块文档）。

use std::collections::VecDeque;

use tracing::{debug, warn};

use crate::protocol::frames::{Frame, FrameParseError, parse_frame};
use crate::protocol::{MAX_SSE_FRAME_BYTES, MAX_SSE_LINE_BYTES};

/// 连续解析失败上限（core/02 §6.2：连续 20 次视为协议异常并断连）。
pub const MAX_CONSECUTIVE_PARSE_ERRORS: u32 = 20;

/// 解码统计（诊断/测试用；未知帧与心跳不中断流）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DecoderStats {
    /// 输入字节数。
    pub bytes_in: u64,
    /// 成功解析的帧数（含未知 kind）。
    pub frames: u64,
    /// 注释心跳行数（`: keep-alive`）。
    pub heartbeats: u64,
    /// 被忽略的字段行数（`event:`/`id:`/`retry:`/其它）。
    pub ignored_lines: u64,
    /// JSON 解析失败累计次数。
    pub parse_errors: u64,
    /// 当前连续解析失败次数（成功一帧清零）。
    pub consecutive_parse_errors: u32,
    /// 未知 `kind` 帧数（向前兼容丢弃）。
    pub unknown_kinds: u64,
    /// `friend` 帧数（R1 按未处理帧计数丢弃）。
    pub friend_frames: u64,
}

/// 解帧错误：两类超限与「连续坏帧」；均视为协议异常 → 断连（由监督器处理）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SseError {
    /// 单行超过上限（`MAX_SSE_LINE_BYTES`，防异常服务端撑爆内存）。
    #[error("SSE 单行超过上限（{limit} 字节）")]
    LineTooLong {
        /// 上限（字节）。
        limit: usize,
    },
    /// 单帧超过上限（`MAX_SSE_FRAME_BYTES`）。
    #[error("SSE 单帧超过上限（{limit} 字节）")]
    FrameTooLong {
        /// 上限（字节）。
        limit: usize,
    },
    /// 连续解析失败达到上限。
    #[error("连续 {count} 帧解析失败，判定协议异常")]
    TooManyParseErrors {
        /// 连续失败次数。
        count: u32,
    },
}

/// 增量 SSE 解码器（`push` 字节 → `pop_frame` 取帧）。
#[derive(Debug)]
pub struct SseDecoder {
    pending: VecDeque<Frame>,
    line: Vec<u8>,
    data: Vec<u8>,
    stats: DecoderStats,
    max_line_bytes: usize,
    max_frame_bytes: usize,
    max_consecutive_parse_errors: u32,
}

impl SseDecoder {
    /// 使用协议上限（1 MiB / 64 KiB / 连续 20 次）构造。
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(MAX_SSE_LINE_BYTES, MAX_SSE_FRAME_BYTES)
    }

    /// 自定义上限（测试用；生产用 [`Self::new`]）。
    #[must_use]
    pub fn with_limits(max_line_bytes: usize, max_frame_bytes: usize) -> Self {
        Self {
            pending: VecDeque::new(),
            line: Vec::new(),
            data: Vec::new(),
            stats: DecoderStats::default(),
            max_line_bytes,
            max_frame_bytes,
            max_consecutive_parse_errors: MAX_CONSECUTIVE_PARSE_ERRORS,
        }
    }

    /// 喂入一段字节（可任意切分）；返回 `Err` 时调用方必须断连。
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), SseError> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.stats.bytes_in = self.stats.bytes_in.saturating_add(chunk.len() as u64);
        let mut start = 0_usize;
        while start < chunk.len() {
            match chunk[start..].iter().position(|byte| *byte == b'\n') {
                Some(offset) => {
                    let end = start + offset;
                    self.append_to_line(&chunk[start..end])?;
                    let line = std::mem::take(&mut self.line);
                    self.handle_line(&line)?;
                    start = end + 1;
                }
                None => {
                    self.append_to_line(&chunk[start..])?;
                    start = chunk.len();
                }
            }
        }
        Ok(())
    }

    /// 取出一帧（按到达顺序）。
    pub fn pop_frame(&mut self) -> Option<Frame> {
        self.pending.pop_front()
    }

    /// 统计快照。
    #[must_use]
    pub fn stats(&self) -> DecoderStats {
        self.stats
    }

    /// 缓冲中尚未成帧的字节数（诊断/看门狗用）。
    #[must_use]
    pub fn buffered_bytes(&self) -> usize {
        self.line.len() + self.data.len()
    }

    fn append_to_line(&mut self, segment: &[u8]) -> Result<(), SseError> {
        if self.line.len() + segment.len() > self.max_line_bytes {
            return Err(SseError::LineTooLong {
                limit: self.max_line_bytes,
            });
        }
        self.line.extend_from_slice(segment);
        Ok(())
    }

    fn handle_line(&mut self, line: &[u8]) -> Result<(), SseError> {
        // 容忍 CRLF：行尾 '\r' 不计入内容。
        let line = if line.last() == Some(&b'\r') {
            &line[..line.len() - 1]
        } else {
            line
        };
        if line.is_empty() {
            return self.finish_frame();
        }
        if line[0] == b':' {
            // 注释/心跳行：`: keep-alive`。
            self.stats.heartbeats = self.stats.heartbeats.saturating_add(1);
            return Ok(());
        }
        if let Some(value) = strip_data_prefix(line) {
            if !self.data.is_empty() {
                self.data.push(b'\n');
            }
            if self.data.len() + value.len() > self.max_frame_bytes {
                return Err(SseError::FrameTooLong {
                    limit: self.max_frame_bytes,
                });
            }
            self.data.extend_from_slice(value);
            return Ok(());
        }
        // 被禁止/未知字段行：记录并忽略（不依赖，草案 §5.1）。
        self.stats.ignored_lines = self.stats.ignored_lines.saturating_add(1);
        if let Ok(text) = std::str::from_utf8(line) {
            warn!(line_prefix = %prefix_for_log(text), "忽略非 data 的 SSE 字段行");
        }
        Ok(())
    }

    fn finish_frame(&mut self) -> Result<(), SseError> {
        if self.data.is_empty() {
            return Ok(());
        }
        let data = std::mem::take(&mut self.data);
        let Ok(text) = std::str::from_utf8(&data) else {
            self.record_parse_error();
            debug!("SSE 帧不是合法 UTF-8，按解析失败计数");
            return self.check_parse_errors();
        };
        match parse_frame(text) {
            Ok(frame) => {
                self.stats.frames = self.stats.frames.saturating_add(1);
                self.stats.consecutive_parse_errors = 0;
                match &frame {
                    Frame::Unknown => {
                        self.stats.unknown_kinds = self.stats.unknown_kinds.saturating_add(1);
                        warn!("收到未知 kind 的 SSE 帧，按向前兼容丢弃");
                    }
                    Frame::Friend { .. } => {
                        self.stats.friend_frames = self.stats.friend_frames.saturating_add(1);
                        debug!("收到 friend 帧（R1 不处理，计数丢弃）");
                    }
                    _ => {}
                }
                self.pending.push_back(frame);
                Ok(())
            }
            Err(FrameParseError::Json(error)) => {
                self.record_parse_error();
                debug!(%error, "SSE 帧 JSON 解析失败");
                self.check_parse_errors()
            }
            Err(FrameParseError::NotDataLine { line }) => {
                // parse_frame 不会产生该变体；保持防御性分支（未来复用 parse_data_line 时）。
                self.record_parse_error();
                debug!(line = %prefix_for_log(&line), "非 data 行进入帧解析");
                self.check_parse_errors()
            }
        }
    }

    fn record_parse_error(&mut self) {
        self.stats.parse_errors = self.stats.parse_errors.saturating_add(1);
        self.stats.consecutive_parse_errors = self.stats.consecutive_parse_errors.saturating_add(1);
    }

    fn check_parse_errors(&self) -> Result<(), SseError> {
        if self.stats.consecutive_parse_errors >= self.max_consecutive_parse_errors {
            return Err(SseError::TooManyParseErrors {
                count: self.stats.consecutive_parse_errors,
            });
        }
        Ok(())
    }
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// 剥离 `data:` 前缀与紧随其后的一个空格（SSE 规范：字段值前的单个空格被移除）。
fn strip_data_prefix(line: &[u8]) -> Option<&[u8]> {
    let rest = line.strip_prefix(b"data:")?;
    Some(rest.strip_prefix(b" ").unwrap_or(rest))
}

fn prefix_for_log(line: &str) -> String {
    line.chars().take(16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::fixtures::{Fixtures, expand_now};
    use serde_json::Value;

    const FIXTURE_NOW_MS: i64 = 1_766_580_000_000;

    fn data_frame(json: &str) -> String {
        format!("data: {json}\n\n")
    }

    fn drain(decoder: &mut SseDecoder) -> Vec<Frame> {
        let mut frames = Vec::new();
        while let Some(frame) = decoder.pop_frame() {
            frames.push(frame);
        }
        frames
    }

    #[test]
    fn parses_single_frame_at_once() {
        let mut decoder = SseDecoder::new();
        decoder
            .push(data_frame(r#"{"kind":"state","rev":101,"reason":"rev_changed"}"#).as_bytes())
            .expect("合法帧");
        let frames = drain(&mut decoder);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind(), "state");
        assert_eq!(decoder.stats().frames, 1);
        assert_eq!(decoder.stats().parse_errors, 0);
    }

    #[test]
    fn tolerates_arbitrary_chunk_boundaries() {
        let wire = data_frame(
            r#"{"kind":"read","conversationId":"c1","readSeq":2,"deviceId":"d1","at":1766580000000}"#,
        );
        let mut decoder = SseDecoder::new();
        for byte in wire.as_bytes() {
            decoder.push(std::slice::from_ref(byte)).expect("逐字节");
        }
        let frames = drain(&mut decoder);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind(), "read");
    }

    #[test]
    fn tolerates_crlf_line_endings() {
        let mut decoder = SseDecoder::new();
        decoder
            .push(b"data: {\"kind\":\"state\",\"rev\":100,\"reason\":\"replay_complete\"}\r\n\r\n")
            .expect("CRLF");
        let frames = drain(&mut decoder);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind(), "state");
    }

    #[test]
    fn joins_multiline_data_with_newline() {
        let mut decoder = SseDecoder::new();
        decoder
            .push(b"data: {\"kind\":\"state\",\ndata: \"rev\":100,\"reason\":\"replay_complete\"}\n\n")
            .expect("多行 data");
        let frames = drain(&mut decoder);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind(), "state");
    }

    #[test]
    fn ignores_heartbeats_and_blank_lines() {
        let mut decoder = SseDecoder::new();
        decoder
            .push(b": keep-alive\n\n:keep-alive\n\n")
            .expect("心跳");
        assert!(drain(&mut decoder).is_empty());
        let stats = decoder.stats();
        assert_eq!(stats.heartbeats, 2);
        assert_eq!(stats.frames, 0);
        assert_eq!(stats.parse_errors, 0);
    }

    #[test]
    fn ignores_forbidden_field_lines() {
        let mut decoder = SseDecoder::new();
        decoder
            .push(
                b"event: message\nid: 42\nretry: 1000\ndata: {\"kind\":\"state\",\"rev\":1,\"reason\":\"rev_changed\"}\n\n",
            )
            .expect("容忍被禁止的行");
        let frames = drain(&mut decoder);
        assert_eq!(frames.len(), 1);
        let stats = decoder.stats();
        assert_eq!(stats.ignored_lines, 3);
        assert_eq!(stats.frames, 1);
        assert_eq!(stats.parse_errors, 0);
    }

    #[test]
    fn unknown_kind_is_tolerated_and_counted() {
        let mut decoder = SseDecoder::new();
        decoder
            .push(data_frame(r#"{"kind":"future_thing","payload":{"a":1}}"#).as_bytes())
            .expect("未知 kind 不断流");
        let frames = drain(&mut decoder);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0], Frame::Unknown);
        assert_eq!(decoder.stats().unknown_kinds, 1);
        assert_eq!(decoder.stats().parse_errors, 0);

        // 后续合法帧照常解析（向前兼容）。
        decoder
            .push(data_frame(r#"{"kind":"state","rev":2,"reason":"rev_changed"}"#).as_bytes())
            .expect("后续帧");
        assert_eq!(drain(&mut decoder).len(), 1);
    }

    #[test]
    fn friend_frame_is_tolerated_and_counted() {
        let mut decoder = SseDecoder::new();
        decoder
            .push(
                data_frame(
                    r#"{"kind":"friend","sub":"request","at":1766580000000,"request":{"requestId":"fr1"}}"#,
                )
                .as_bytes(),
            )
            .expect("friend 帧不断流");
        let frames = drain(&mut decoder);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind(), "friend");
        assert_eq!(decoder.stats().friend_frames, 1);
    }

    #[test]
    fn consecutive_parse_errors_disconnect_after_twenty() {
        let mut decoder = SseDecoder::new();
        for index in 1..MAX_CONSECUTIVE_PARSE_ERRORS {
            decoder
                .push(data_frame("{not json").as_bytes())
                .unwrap_or_else(|error| panic!("第 {index} 次坏帧不应断连：{error}"));
            assert_eq!(decoder.stats().consecutive_parse_errors, index);
        }
        let error = decoder
            .push(data_frame("{not json").as_bytes())
            .expect_err("第 20 次坏帧应断连");
        assert_eq!(
            error,
            SseError::TooManyParseErrors {
                count: MAX_CONSECUTIVE_PARSE_ERRORS
            }
        );
        assert_eq!(decoder.stats().frames, 0);
    }

    #[test]
    fn good_frame_resets_consecutive_parse_errors() {
        let mut decoder = SseDecoder::new();
        decoder
            .push(data_frame("{bad").as_bytes())
            .expect("坏帧计数");
        decoder
            .push(data_frame(r#"{"kind":"state","rev":1,"reason":"rev_changed"}"#).as_bytes())
            .expect("好帧");
        assert_eq!(decoder.stats().consecutive_parse_errors, 0);
        assert_eq!(decoder.stats().parse_errors, 1);
    }

    #[test]
    fn rejects_oversized_line() {
        let mut decoder = SseDecoder::with_limits(32, 1024);
        let mut wire = b"data: ".to_vec();
        wire.extend(std::iter::repeat_n(b'a', 40));
        wire.push(b'\n');
        assert_eq!(
            decoder.push(&wire),
            Err(SseError::LineTooLong { limit: 32 })
        );
    }

    #[test]
    fn rejects_oversized_frame() {
        let mut decoder = SseDecoder::with_limits(1024, 16);
        let error = decoder
            .push(b"data: {\"kind\":\"state\",\ndata: \"rev\":1}\n\n")
            .expect_err("单帧累计超限");
        assert_eq!(error, SseError::FrameTooLong { limit: 16 });
    }

    /// fixtures `sse/01-frames`：全部黄金帧样例都能按线格式解码，kind 一致。
    #[test]
    fn fixture_sse01_frames_decode() {
        let fixtures = Fixtures::load().expect("共享 fixtures 应可加载");
        let pack = fixtures.pack("sse/01-frames").expect("sse/01-frames");
        let mut total = 0_usize;
        for case in &pack.cases {
            if case.frames.is_empty() {
                continue;
            }
            let mut wire = String::new();
            let mut expected_kinds = Vec::new();
            for sample in &case.frames {
                if let Some(raw) = sample.get("raw").and_then(Value::as_str) {
                    wire.push_str(raw);
                    wire.push('\n');
                    continue;
                }
                let expanded = expand_now(sample, FIXTURE_NOW_MS);
                let json = serde_json::to_string(&expanded).expect("帧样例可序列化");
                wire.push_str("data: ");
                wire.push_str(&json);
                wire.push_str("\n\n");
                expected_kinds.push(
                    expanded
                        .get("kind")
                        .and_then(Value::as_str)
                        .expect("帧样例含 kind")
                        .to_owned(),
                );
            }
            // 任意切分：按 7 字节一段喂入，覆盖跨 chunk 半行。
            let mut decoder = SseDecoder::new();
            for chunk in wire.as_bytes().chunks(7) {
                decoder
                    .push(chunk)
                    .unwrap_or_else(|error| panic!("用例 {} 解帧失败：{error}", case.name));
            }
            let frames = drain(&mut decoder);
            let kinds: Vec<&str> = frames.iter().map(Frame::kind).collect();
            let expected: Vec<&str> = expected_kinds.iter().map(String::as_str).collect();
            assert_eq!(kinds, expected, "用例 {} 的帧序列不一致", case.name);
            total += frames.len();
            assert_eq!(
                decoder.stats().parse_errors,
                0,
                "用例 {} 不应有解析失败",
                case.name
            );
        }
        assert!(total >= 10, "sse/01 至少应解出 10 帧，实际 {total}");

        // 枚举契约：13 项 closed.reason / 8 项 friend.sub 均能映射为已知枚举。
        let reasons = pack.raw_array("closedReasons");
        assert_eq!(reasons.len(), 13);
        for reason in reasons {
            let raw = reason.as_str().expect("reason 为字符串");
            assert!(
                crate::protocol::frames::ClosedReason::from_wire(raw).is_known(),
                "未知 closed.reason：{raw}"
            );
        }
        assert_eq!(pack.raw_array("friendSubs").len(), 8);
    }
}
