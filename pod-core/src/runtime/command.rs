//! Command（写意图）最小集（core/01 §6.3；P1 只落地本地可执行子集）。
//!
//! 约定（core/01 §6.3）：
//!
//! - 命令幂等由 `clientMsgId` 保证；`RetrySend` 复用同值（core/02 §4.4）；
//! - 命令只在 [`crate::runtime::Core`] 单线程上同步执行（内核持 `LocalDb` 单连接，
//!   core/02 §2.2），UI 线程只 `send` 不等待（本批次把执行放在宿主调用的 `send` 内，
//!   真正的非阻塞队列在 P2 接入 `tokio` 后替换，语义不变）；
//! - 网络类命令（真正发送消息/回执上报）在 P1 只落本地队列/游标，出站由宿主用
//!   `sync`/HTTP 层驱动；内核不直接联网。
//!
//! P1 最小集：`SendText` / `RetrySend` / `MarkRead` / `Shutdown`；其余命令
//! （`Login`/`Logout`/`LoadOlder`/`UploadAttachment`/`UpdateSettings`…）按 core/01 §6.3
//! 在 P2/P3 补齐。

use crate::protocol::types::{MemberRef, MessageAttachment};

/// Command：UI 发给内核的写意图（非阻塞语义由宿主保证，见模块文档）。
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// 发送文本（本地乐观落库 + outbox 入队；出站由宿主驱动）。
    SendText {
        /// 客户端幂等键（1–64 个 `[A-Za-z0-9_-]`，草案 §4.3）。
        client_msg_id: String,
        /// 会话 id（`c{n}` / `g{n}`）。
        conversation_id: String,
        /// 正文（可为空串，与附件至少一个非空）。
        text: String,
        /// 附件快照（须已上传拿到协议 id；≤10）。
        attachments: Vec<MessageAttachment>,
        /// mention 快照（≤32）。
        mentions: Vec<MemberRef>,
        /// 引用消息 `messageId`（`m{n}`，可选）。
        reply_to_id: Option<String>,
        /// 本地时钟（毫秒；结算后由服务端 `at` 覆盖）。
        at_ms: i64,
    },
    /// 重试一条失败发送（复用同 `clientMsgId`，不新增行；core/02 §4.4）。
    RetrySend {
        /// 原消息的客户端幂等键。
        client_msg_id: String,
    },
    /// 标记已读（本地游标推进；上报由宿主在拿到 `POST .../read` 回包后处理）。
    MarkRead {
        /// 会话 id。
        conversation_id: String,
        /// 已读 `seq`（只进不退）。
        read_seq: i64,
        /// 本地时钟（毫秒）。
        at_ms: i64,
    },
    /// 关闭内核（等价 [`crate::runtime::Core::stop`]）。
    Shutdown,
}

impl Command {
    /// 稳定短名（日志/诊断用；不含正文/token）。
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::SendText { .. } => "SendText",
            Self::RetrySend { .. } => "RetrySend",
            Self::MarkRead { .. } => "MarkRead",
            Self::Shutdown => "Shutdown",
        }
    }
}
