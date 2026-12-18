//! 协议 v4 的纯数据类型与契约常量。
//!
//! 本模块只做「数据 ↔ JSON」映射与常量表，不发请求、不产生时间戳、不持有状态
//! （core/01 §3）。所有 serde 类型遵循：
//!
//! - 字段名一律协议 camelCase；
//! - **不使用** `deny_unknown_fields`：未知字段忽略且不失败（core/01 §4、fixtures README §7）；
//! - 线上枚举遇到未知取值不失败（前向兼容），落到 `Unknown` 并保留原始串。
//!
//! 子模块：
//!
//! - [`types`]：§4 会话/消息/附件/回执 DTO 与 `Role` 等基础枚举；
//! - [`frames`]：§5 SSE 帧 7 类 + 线格式辅助；
//! - [`errors`]：§1.2 失败信封、`details`、§1.5 错误码 `(code, status)` 表；
//! - [`fixtures`]：共享 fixtures 的定位、加载、结构校验与 `$now` 展开。

pub mod errors;
pub mod fixtures;
pub mod frames;
pub mod types;

/// 协议版本（草案 §1.1 冻结：`/info.protocol` 与 `hello.protocol` 均为 4）。
pub const PROTOCOL_VERSION: u32 = 4;

/// 登录签名域分离前缀（草案 §2.3 冻结；canonical = 前缀 + `\n` + accountId + ...）。
pub const LOGIN_SIGNING_DOMAIN: &str = "pod-v4-login";

/// `messageId` 冻结前缀（草案 §4.2：`m{n}`，只用于引用/跨设备定位，**不用于排序**）。
pub const MESSAGE_ID_PREFIX: &str = "m";

/// 单条消息附件上限（草案 §4.2 / §9.2 冻结：0..=10）。
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;

/// 单条消息 mention 上限（草案 §4.2 冻结：0..=32）。
pub const MAX_MENTIONS_PER_MESSAGE: usize = 32;

/// 消息正文上限（草案 §4.2：≤4000 Unicode 码点）。
pub const MAX_TEXT_CHARS: usize = 4000;

/// `clientMsgId` 上限（草案 §4.3：1–64 个 `[A-Za-z0-9_-]`）。
pub const MAX_CLIENT_MSG_ID_LEN: usize = 64;

/// 分页默认条数（草案 §4.5 / core/02 §5）。
pub const DEFAULT_PAGE_LIMIT: u32 = 50;

/// 分页条数上限（草案 §4.5 冻结）。
pub const MAX_PAGE_LIMIT: u32 = 200;

/// 单帧字节上限（core/02 §6.2：超限直接断连）。
pub const MAX_SSE_FRAME_BYTES: usize = 1024 * 1024;

/// 单行字节上限（core/02 §6.2）。
pub const MAX_SSE_LINE_BYTES: usize = 64 * 1024;

/// `since` 每会话项上限（草案 §5.6：最多 100 项）。
pub const MAX_SINCE_ITEMS: usize = 100;

/// 每会话补发上限（草案 §5.6：`hello.replayMax` 默认 500）。
pub const DEFAULT_REPLAY_MAX: u32 = 500;

/// SSE 帧 `kind` 全集（v0.4：8 类；`friend`/`device_request` 由解析器容忍）。
pub const KNOWN_FRAME_KINDS: [&str; 8] = [
    "hello",
    "message",
    "read",
    "typing",
    "state",
    "closed",
    "friend",
    "device_request",
];

/// 定义「线上字符串枚举」：已知取值强类型，未知取值不失败（前向兼容）。
///
/// 生成的类型包含：
///
/// - `Unknown(String)` 兜底变体（保留原始线上串）；
/// - `as_str()` / `from_wire()` / `is_known()` 辅助方法；
/// - `Display`、`Serialize`、`Deserialize` 实现（永远按线上字符串存取）。
///
/// 这样服务端后续新增枚举值不会让旧客户端解析失败（草案 §1.6 向前兼容原则）。
macro_rules! tolerant_str_enum {
    (
        $(#[$enum_meta:meta])*
        $vis:vis enum $name:ident {
            $( $variant:ident => $wire:literal ),+ $(,)?
        }
    ) => {
        $(#[$enum_meta])*
        #[derive(Debug, Clone, PartialEq, Eq)]
        $vis enum $name {
            $( $variant, )+
            /// 未识别的线上取值：保留原始串，不视为解析失败。
            Unknown(String),
        }

        impl $name {
            /// 线上字符串；未知取值返回原始串。
            $vis fn as_str(&self) -> &str {
                match self {
                    $( Self::$variant => $wire, )+
                    Self::Unknown(raw) => raw.as_str(),
                }
            }

            /// 由线上字符串构造；未知取值落到 `Unknown`，不做校验失败。
            #[must_use]
            $vis fn from_wire(raw: &str) -> Self {
                match raw {
                    $( $wire => Self::$variant, )+
                    _ => Self::Unknown(raw.to_owned()),
                }
            }

            /// 是否为协议已定义的已知取值。
            #[must_use]
            $vis fn is_known(&self) -> bool {
                !matches!(self, Self::Unknown(_))
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> ::std::result::Result<S::Ok, S::Error>
            where
                S: ::serde::Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> ::std::result::Result<Self, D::Error>
            where
                D: ::serde::Deserializer<'de>,
            {
                let raw =
                    <::std::string::String as ::serde::Deserialize>::deserialize(deserializer)?;
                Ok(Self::from_wire(&raw))
            }
        }
    };
}

pub(crate) use tolerant_str_enum;
