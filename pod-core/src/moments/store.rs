//! 本地动态存储：端口 trait、落库输入与内存实现（1.0.0「本地动态」）。
//!
//! # 口径（2026-12-13 决策）
//!
//! 1.0.0 先做**本地动态**：每账号一个本地动态空间（本地单账号），只本地读写、**不联网**；
//! 服务端 `GET/POST /moments`、SSE `moment` 帧与桥接工具为 1.0.0 后预留
//! （`protocol/07-moments-reserved.md` §2/§4/§5）。
//!
//! # 端口边界
//!
//! [`MomentStore`] 是纯持久化端口：本模块只定义 trait、输入模型与内存实现
//! [`InMemoryMomentStore`]（供测试）；SQLite 适配器由 `db` 模块实现
//! （`impl MomentStore for LocalDb`，见 `db::moments`），与 `messages::Outbox` 同一模式。
//!
//! 方法语义：
//!
//! - [`MomentStore::moment_page`]：按 `created_at DESC, moment_key DESC` 游标分页，
//!   过滤软删；`limit` 由调用方保证 1..=200；
//! - [`MomentStore::moment_get`]：单条读取（软删后不可见）；
//! - [`MomentStore::moment_insert`]：插入并分配 `mo{n}`（输入须已过
//!   [`crate::moments::validate_create`]）；
//! - [`MomentStore::moment_update`]：只改正文与 `updated_at`；目标不存在/已软删返回 `None`；
//! - [`MomentStore::moment_soft_delete`]：软删（幂等：已删/不存在返回 `false`）。
//!
//! 事务边界归 `db`：单条动态的读写各为一个本地事务提交（core/02 §2.1）。

use crate::moments::model::{
    Moment, MomentAuthor, MomentError, MomentPage, MomentVisibility, validate_moment_text,
};
use crate::moments::page::MomentCursor;
use crate::protocol::types::{AttachmentRef, MessageAttachment};

/// 本地账号本人的显示名（1.0.0 无账号资料，占位）。
pub const LOCAL_ACCOUNT_NAME: &str = "我";

/// 本地「自己的 agent」占位显示名（agent 资料属于 1.0.0 后预留）。
pub const LOCAL_AGENT_NAME: &str = "Pod 助手";

/// 本地 agent 头像占位（1.0.0 无语义，仅作者快照）。
pub const LOCAL_AGENT_AVATAR: &str = "P";

/// 发布一条本地动态的落库输入（校验后的形态；作者由账号/agent 解析）。
#[derive(Debug, Clone, PartialEq)]
pub struct NewMoment {
    /// 所属账号（每账号一个动态空间）。
    pub account_id: String,
    /// `None` = 账号本人；`Some(a{n})` = 自己的 agent（1.0.0 仅占位）。
    pub author_agent_id: Option<String>,
    /// 正文（≤4000 码点；纯图片动态可为空串，1.0.0 无图片上传）。
    pub text: String,
    /// 附件快照（1.0.0 恒空；后续接图片上传后写入）。
    pub attachments: Vec<MessageAttachment>,
    /// 创建时间（宿主本地时钟，毫秒）。
    pub created_at: i64,
    /// 更新时间（发布时 = `created_at`）。
    pub updated_at: i64,
}

/// 解析本地作者快照：`agent_id = None` → 账号本人；`Some(a{n})` → 自己的 agent。
#[must_use]
pub fn local_author(account_id: &str, agent_id: Option<&str>) -> MomentAuthor {
    match agent_id {
        Some(agent_id) => MomentAuthor::agent(agent_id, LOCAL_AGENT_NAME, LOCAL_AGENT_AVATAR),
        None => MomentAuthor::account(account_id, LOCAL_ACCOUNT_NAME, LOCAL_ACCOUNT_NAME),
    }
}

/// 附件引用 → 附件快照（服务端回填的 name/size/mime 在本地发布时未知，留空）。
#[must_use]
pub fn snapshot_from_ref(reference: &AttachmentRef) -> MessageAttachment {
    MessageAttachment {
        kind: reference.kind.clone(),
        id: reference.id.clone(),
        name: String::new(),
        size: 0,
        mime: String::new(),
        duration_ms: reference.duration_ms,
    }
}

/// 由落库输入与分配好的 `mo{n}` 构造 DTO（内存/测试实现与 db 适配器共用）。
#[must_use]
pub fn moment_from_new(input: &NewMoment, moment_id: String) -> Moment {
    Moment {
        id: moment_id,
        author: local_author(&input.account_id, input.author_agent_id.as_deref()),
        text: input.text.clone(),
        attachments: input.attachments.clone(),
        created_at: input.created_at,
        visibility: MomentVisibility::Private,
    }
}

/// 本地动态存储端口（SQLite 适配器由 `db` 实现）。
pub trait MomentStore {
    /// 适配器错误（db 侧为 [`crate::db::DbError`]，内存侧为 [`MomentError`]）。
    type Error: std::error::Error + Send + Sync + 'static;

    /// 游标分页（倒序、过滤软删；`cursor` 为上一页返回的游标）。
    fn moment_page(
        &self,
        account_id: &str,
        cursor: Option<&MomentCursor>,
        limit: u32,
    ) -> Result<MomentPage, Self::Error>;

    /// 单条读取（不存在/已软删返回 `None`）。
    fn moment_get(&self, account_id: &str, moment_id: &str) -> Result<Option<Moment>, Self::Error>;

    /// 插入一条动态并分配 `mo{n}`。
    fn moment_insert(&mut self, input: &NewMoment) -> Result<Moment, Self::Error>;

    /// 更新正文（只改 `text`/`updated_at`；不存在/已软删返回 `None`）。
    fn moment_update(
        &mut self,
        account_id: &str,
        moment_id: &str,
        text: &str,
        at_ms: i64,
    ) -> Result<Option<Moment>, Self::Error>;

    /// 软删（`true` = 本次真的删除；不存在/已删返回 `false`）。
    fn moment_soft_delete(
        &mut self,
        account_id: &str,
        moment_id: &str,
        at_ms: i64,
    ) -> Result<bool, Self::Error>;
}

/// 内存动态存储（测试/无持久化场景；语义与 SQLite 适配器一致）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InMemoryMomentStore {
    /// `(account_id, 可见动态)`：软删即移出（与 SQL 的 `deleted_at IS NULL` 等价）。
    items: Vec<(String, Moment)>,
    next_id_seq: u64,
}

impl InMemoryMomentStore {
    /// 空存储。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 全部可见动态条数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl MomentStore for InMemoryMomentStore {
    type Error = MomentError;

    fn moment_page(
        &self,
        account_id: &str,
        cursor: Option<&MomentCursor>,
        limit: u32,
    ) -> Result<MomentPage, Self::Error> {
        if limit == 0 {
            return Err(MomentError::InvalidCursor("limit 不能为 0".to_owned()));
        }
        let visible: Vec<Moment> = self
            .items
            .iter()
            .filter(|(owner, _)| owner == account_id)
            .map(|(_, moment)| moment.clone())
            .collect();
        Ok(crate::moments::paginate(&visible, cursor, limit))
    }

    fn moment_get(&self, account_id: &str, moment_id: &str) -> Result<Option<Moment>, Self::Error> {
        Ok(self
            .items
            .iter()
            .find(|(owner, moment)| owner == account_id && moment.id == moment_id)
            .map(|(_, moment)| moment.clone()))
    }

    fn moment_insert(&mut self, input: &NewMoment) -> Result<Moment, Self::Error> {
        validate_moment_text(&input.text)?;
        self.next_id_seq += 1;
        let moment = moment_from_new(input, format!("mo{}", self.next_id_seq));
        self.items.push((input.account_id.clone(), moment.clone()));
        Ok(moment)
    }

    fn moment_update(
        &mut self,
        account_id: &str,
        moment_id: &str,
        text: &str,
        _at_ms: i64,
    ) -> Result<Option<Moment>, Self::Error> {
        validate_moment_text(text)?;
        let Some((_, existing)) = self
            .items
            .iter_mut()
            .find(|(owner, moment)| owner == account_id && moment.id == moment_id)
        else {
            return Ok(None);
        };
        existing.text = text.to_owned();
        Ok(Some(existing.clone()))
    }

    fn moment_soft_delete(
        &mut self,
        account_id: &str,
        moment_id: &str,
        _at_ms: i64,
    ) -> Result<bool, Self::Error> {
        let Some(index) = self
            .items
            .iter()
            .position(|(owner, moment)| owner == account_id && moment.id == moment_id)
        else {
            return Ok(false);
        };
        self.items.remove(index);
        Ok(true)
    }
}
