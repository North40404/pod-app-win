//! 动态（Moments）模块：1.0.0 **本地动态** + 服务端接口预留。
//!
//! # 现状（2026-12-13 决策：1.0.0 先做本地动态）
//!
//! - **本地动态可用**：每账号一个本地动态空间（本地单账号），动态落本地 SQLite
//!   `moments` 表（`db` v2 迁移），支持 新建 / 列表（倒序游标分页）/ 编辑 / 软删；
//! - **不联网**：服务端 `GET/POST /moments`、SSE `moment` 帧、桥接工具
//!   （`pod_post_moment` / `pod_list_moments`）都是 **1.0.0 后预留**，见
//!   `protocol/07-moments-reserved.md` §2/§4/§5；
//! - **可见性固定 `private`**（仅本机），不暴露设置项；friends/group 随 R2 再做；
//! - **无图片上传**：附件字段按冻结 DTO 预留（`attachments_json`），1.0.0 恒空。
//!
//! # 模块
//!
//! - [`model`]：协议 DTO（`MomentAuthor` / `Moment` / `MomentPage` / `CreateMomentRequest`）
//!   与本地预校验；
//! - [`page`]：`createdAt + id` 倒序游标分页纯逻辑（[`MomentCursor`] / [`paginate`]）；
//! - [`store`]：本地存储端口 [`MomentStore`] + 落库输入 [`NewMoment`] + 内存实现
//!   [`InMemoryMomentStore`]；SQLite 适配器在 `db::moments`。
//!
//! # 非目标（1.0.0）
//!
//! 评论/点赞、`friends`/`group` 可见性判定、动态专用媒体通道、多账号切换均不在本模块
//! （protocol/07 §7 与 00-重构方案 §10）。

pub mod model;
pub mod page;
pub mod store;

pub use model::{
    AGENT_ID_PREFIX, CreateMomentRequest, MAX_CLIENT_MOMENT_ID_LEN, MAX_MOMENT_ATTACHMENTS,
    MAX_MOMENT_TEXT_CHARS, MOMENT_ID_PREFIX, Moment, MomentAuthor, MomentAuthorKind, MomentError,
    MomentPage, MomentVisibility, is_valid_agent_id, is_valid_client_moment_id, validate_create,
    validate_moment_id, validate_moment_text,
};
pub use page::{MomentCursor, paginate, sort_desc};
pub use store::{
    InMemoryMomentStore, LOCAL_ACCOUNT_NAME, LOCAL_AGENT_AVATAR, LOCAL_AGENT_NAME, MomentStore,
    NewMoment, local_author, moment_from_new, snapshot_from_ref,
};

#[cfg(test)]
mod tests;
