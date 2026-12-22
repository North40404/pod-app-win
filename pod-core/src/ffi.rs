//! UniFFI 边界（Android）：M2 全量业务导出面（core/03 §6；android/05 §7；ffi-contract）。
//!
//! # 模块
//!
//! - [`export::FfiCore`]：内核门面（`start`/`startWithStores`、生命周期、认证/设备/入网、
//!   会话/消息/同步、agents、动态、事件拉取）；[`export::ffi_abi_info`] 启动自检；
//! - [`dto`]：全部边界 DTO 与事件 v2（`FfiEvent` 带完整 `FfiMessage`/`FfiMoment`）；
//! - [`error::FfiError`]：唯一业务错误（Kotlin `FfiException` sealed class）；
//! - [`store`]：平台安全存储 foreign traits（`FfiKeyStore`/`FfiSecretStore`）+ Rust 适配器；
//! - [`convert`]：内核类型 → 边界 DTO 的纯函数映射（唯一映射点）。
//!
//! # 硬规则
//!
//! 1. **ID 一律 `String`**；时间用 `i64` 毫秒；计数用 `i64`/`u32`，不导出 `usize`/内部 newtype。
//! 2. **事件带完整消息/动态**（M2 定稿，D4/D19）：正文 ≤4000 码点、附件仅元数据、mentions ≤32；
//!    单次 `pollEvents` 上限 [`MAX_POLL_EVENTS`]。
//! 3. **事件走同步拉取**（`pollEvents(max)`），不把 Rust 回调接进 Compose；`pollEvents` 先
//!    `apply_pending_sync_events()` → `reconcile_backfill_gaps_if_due()`（D-BF10）再 drain。
//! 4. **错误穷尽映射** `CoreError → FfiError`（[`error`]）；FFI 层不翻译文案、不重编码错误码。
//! 5. **线程**：`FfiCore` 自持 2-worker multi-thread tokio runtime；`Mutex<Core>` 串行化；
//!    Kotlin 侧 `ffiGate + Dispatchers.Default` 串行；回调/事件处理内禁止重入 `FfiCore`。
//!    **例外**：`downloadAttachmentToPath` 的网络下载/原子写盘期间不持 `Mutex<Core>`，
//!    Kotlin 侧也不得持 `ffiGate`（走独立下载通道；M4 §2.2）。
//! 6. **不导出 async fn**：同步门面 + `runtime.block_on`；Kotlin 用 `suspend` + 后台线程等待。
//! 7. **安全**：token 永不跨 FFI；恢复种子只在 `register/recover` 返回值出现（26 字符小写）；
//!    `requestToken` 仅在 core 内存；Keystore 只传不透明字节（加密/文件布局由 Kotlin 负责）。
//! 8. **不手写 `unsafe`**：`#![forbid(unsafe_code)]` 保留（uniffi 宏展开豁免）。
//!
//! # 类型映射风格
//!
//! | 边界类型 | 生成物 | 用途 |
//! |---|---|---|
//! | `uniffi::Record` | `data class` | 配置/快照/消息/会话/事件负载 |
//! | `uniffi::Enum`（无数据） | `enum class` | 内核自有的封闭状态集（会话状态/同步阶段/命名空间） |
//! | `uniffi::Enum`（带数据） | `sealed class` | 事件/登录结果（`when` 可穷尽） |
//! | `uniffi::Error` | `sealed class FfiException` | 业务错误（`Result::Err` 抛异常） |
//! | `uniffi::Error`（foreign 专用） | `sealed class FfiKeyStoreException` | 平台存储回调错误 |
//! | 协议线上字符串（可扩展） | `String` | 如 `state`/`kind`/`role`，原样透传 |
//!
//! # 生成与校验
//!
//! - Kotlin 配置在 `pod-core/uniffi.toml`（`package_name = "com.pod.core"`、
//!   `cdylib_name = "pod_core"`、`android = true`、`omit_checksums = false`）；
//! - 绑定生成器在 `project-dev/pod-app-android/rust/`（只调 uniffi CLI，版本与 `uniffi`
//!   严格一致）；兼容性由 UniFFI contract version + 每函数 checksum 保证；
//!   [`FFI_INTERFACE_VERSION`]（M1=1，M2=2，Backfill=3，Tail=4，M4=5，Cleanup=6，DevName=7，HideClear=8，AttachmentProgress=9，Profile=10，AgentAvatar=11，SyncWindow=12，GroupChat=13，AttachmentUpload=14，AttachmentCleanup=15，AttachmentDownloadScheduler=16，SyncScheduler=17，NotificationRules=18）
//!   只用于日志/诊断。
//!   M4（5）新增 `deleteAgent` / `purgeDevice` 导出与 `FfiEvent::DeviceRequest`；
//!   Cleanup（6）删除 `FfiEvent::DeviceRequest` 的冗余 `code` 字段。
//!   DevName（7）`register` / `recover` / `beginDeviceEnrollment` 去掉 `deviceName` 参数
//!   （客户端不再上送设备名；服务端按 `platform` 分配默认名）。
//!   HideClear（8）新增本地会话入口 `hideConversation` / `unhideConversation` /
//!   `clearConversationMessages` / `clearAllConversationMessages` /
//!   `conversationsIncludingHidden`（复用既有事件/DTO，不联网）。
//!   AttachmentProgress（9）新增可取消附件下载对象 `FfiAttachmentDownload`（`progress` /
//!   `cancel` / `waitResult`）与 `FfiAttachmentProgress`，由
//!   `startAttachmentDownloadToPath` 启动；旧 `downloadAttachmentToPath` 不变。
//!   Profile（10）新增 `updateProfile(nickname, avatar) -> FfiAccountInfo`
//!   （`PATCH /auth/me` 更新本人昵称/头像，至少一项）。
//!   AgentAvatar（11）`updateAgent` 新增 `avatar: String?` 参数（None = 不改，Some("") = 清空）。
//!   SyncWindow（12）新增 `pendingWarmStarts()` / `warmStartConversation()` / `loadOlderMessages()`
//!   与 FfiPendingWarm / FfiWarmStartOutcome / FfiOlderHistoryOutcome（同步窗口/warm-start）。
//!   GroupChat（13）新增 createGroup/renameGroup/updateGroupSettings/addGroupAgent/
//!   removeGroupMember/dissolveGroup 与 FfiGroupSettings / FfiGroupSettingsPatch；
//!   FfiConversationSummary.settings（仅 group）、FfiConversationMember.joinedAt。
//!   AttachmentCleanup（15）新增 attachmentCleanupPreview() / cleanupAttachments(scope) 与
//!   FfiAttachmentCleanupBucket/Preview/Result；usage 复用 FfiAttachmentUsage；旧 API 不变。
//!   DownloadScheduler（16）新增 `FfiDownloadClass` / `FfiDownloadOrigin` 与
//!   `FfiCore.start_attachment_download_with_class(...)`；`FfiAttachmentDownload` 增
//!   `ack_processed()`（B2 permit 生命周期）/`transfer_id()`/`subscription_id()`；
//!   旧 `startAttachmentDownloadToPath`/`downloadAttachmentToPath` 走共享 DownloadManager
//!   （ChatAttach+Explicit 兼容 wrapper）；同 key single-flight/多订阅/auto deferred。
//!   NotificationRules（18）新增 FfiCore.notification_dispatch(input, host, now_ms) 与
//!   FfiNotificationInput / Conversation / Host / Content / Action；共享 NotificationGate（纯规则内存状态机）。

pub mod convert;
pub mod dto;
pub mod error;
pub mod export;
pub mod notification;
pub mod store;
pub mod sync_scheduler;
pub mod upload;

pub use dto::{
    FfiAbiInfo, FfiAccountInfo, FfiAgentSummary, FfiAttachmentCleanupBucket,
    FfiAttachmentCleanupPreview, FfiAttachmentCleanupResult, FfiAttachmentInfo,
    FfiAttachmentLimits, FfiAttachmentProgress, FfiAttachmentUploadError,
    FfiAttachmentUploadRequest, FfiAttachmentUploadView, FfiAttachmentUsage, FfiAuthSession,
    FfiBackfillResult, FfiConversationMember, FfiConversationSummary, FfiCoreConfig, FfiDeviceInfo,
    FfiDownloadClass, FfiDownloadOrigin, FfiEvent, FfiGroupSettings, FfiGroupSettingsPatch,
    FfiLoginResult, FfiMemberRef, FfiMessage, FfiMessagePage, FfiMessageSender, FfiMoment,
    FfiMomentAuthor, FfiMomentPage, FfiNewDeviceEnrollment, FfiOlderHistoryOutcome,
    FfiPendingRequest, FfiPendingWarm, FfiSessionState, FfiStoredIdentity, FfiSyncPhase,
    FfiWarmStartOutcome,
};
pub use error::{FfiError, FfiLocalErrorKind};
pub use export::{
    FFI_INTERFACE_VERSION, FfiAttachmentDownload, FfiCore, MAX_POLL_EVENTS, ffi_abi_info,
};
pub use notification::{
    FfiNotificationAction, FfiNotificationContent, FfiNotificationConversation,
    FfiNotificationHost, FfiNotificationInput,
};
pub use store::{FfiKeyStore, FfiKeyStoreError, FfiSecretNamespace, FfiSecretStore};
pub use sync_scheduler::{
    FfiBackfillDeferReason, FfiBackfillFailReason, FfiSyncAction, FfiSyncEffect, FfiSyncFailure,
    FfiSyncFailureKind, FfiSyncJobKind, FfiSyncPoll, FfiSyncTrigger,
};

#[cfg(test)]
mod tests;
