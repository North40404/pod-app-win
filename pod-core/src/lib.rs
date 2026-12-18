//! pod-core：Pod App 共享 Rust 内核（P1 Batch 3：协议 + 本地库 + 消息逻辑 + 同步引擎 +
//! 文件/加密/运行时门面）。
//!
//! # 定位
//!
//! 本 crate 是**纯逻辑层**：不依赖 UI（egui）、不依赖平台 API（Windows / Android），
//! 以便桌面端（`pod-app-win`，Rust 直连）与安卓端（`pod-app-android`，UniFFI）共用同一份
//! 协议、同步、存储、文件与加密实现。设计见 `docs/pod-app/rust-rewrite/core/`。
//!
//! # 模块
//!
//! - [`protocol`]：协议 v4 DTO（`types`）、SSE 帧（`frames`）、错误码与失败信封
//!   （`errors`）、共享 fixtures 加载器（`fixtures`）——契约冻结，无 I/O 副作用。
//! - [`error`]：公共错误模型 `CoreError`（core/01 §8）。
//! - [`config`]：`CoreConfig` / `ServerProfile` 与启动校验（core/01 §10）。
//! - [`db`]：本地 SQLite（rusqlite bundled；唯一执行 SQL 的模块，core/02 §2–§5），
//!   并向 [`messages`] 提供 `Outbox` 端口的 SQLite 适配器。
//! - [`messages`]：消息纯逻辑（排序/去重、时间线合并、乐观发送、outbox 端口、分页窗口；
//!   core/02 §4–§5）。
//! - [`sync`]：SSE 同步引擎（连接状态机、解帧与帧分发、since 补拉、每设备游标与未读；
//!   core/02 §6–§11）。
//! - [`files`]：附件快照校验、下载缓存准入/LRU、本地字节映射与清理（core/02 §11）。
//! - [`crypto`]：设备密钥（Ed25519）、登录 canonical 签名/验签、token 安全存储抽象
//!   （core/03 §2–§5；`zeroize` 敏感数据，无 `unsafe`）。
//! - [`moments`]：动态（Moments）：1.0.0 **本地动态**（每账号一个本地动态空间，
//!   DTO/倒序游标分页/本地 SQLite store）；服务端同步与桥接工具为 1.0.0 后预留
//!   （`protocol/07-moments-reserved.md`）。
//! - [`runtime`]：`Core` 门面（Command/Query/Event 最小集 + 同步事件分发，core/01 §5–§7）。
//! - [`net`]：HTTP API 客户端（可注入 `HttpTransport`）、设备密钥挑战登录与认证会话
//!   （草案 §2/§4/§6/§10；`reqwest`+rustls 只在生产传输实现里）。
//!
//! # 契约来源
//!
//! - 协议权威：`docs/pod-app/rust-rewrite/protocol/protocol-v4-草案.md`
//!   （§1.2 信封、§1.5 错误码矩阵、§2 认证、§4 会话与消息、§5 SSE 帧、§9 附件）。
//! - 内核设计：`core/01-内核架构与API.md`、`core/02-本地存储与同步.md`、
//!   `core/03-密钥FFI与测试.md`。
//! - 对拍数据：`pod-server-go/testdata/fixtures/v4/`（路径策略见 [`protocol::fixtures`]）。
//!
//! # 约束
//!
//! - 平台差异（安全存储、通知、音频、文件选择器）不下沉到本 crate：`KeyStore`/`SecretStore`
//!   由宿主实现后注入（Windows DPAPI / Android Keystore），内核只定义 trait 与记录格式；
//! - 网络层可注入传输替身，单元/集成测试不联网（fixtures 作为验收输入）；
//! - **不得手写 `unsafe`**：crate 根声明 `#![forbid(unsafe_code)]`，约束与例外登记见
//!   `docs/pod-app/rust-rewrite/core/00-内存安全约束.md`（D15）。

#![forbid(unsafe_code)]

pub mod config;
pub mod crypto;
pub mod db;
pub mod error;
pub mod files;
pub mod messages;
pub mod moments;
pub mod net;
pub mod protocol;
pub mod runtime;
pub mod sync;

// UniFFI 边界（Android）：只在 `ffi` feature 下编译/导出；默认构建不包含该模块。
// 运行期与 Android 绑定生成器严格同版本（uniffi =0.33.0）。
#[cfg(feature = "ffi")]
uniffi::setup_scaffolding!("pod_core");

#[cfg(feature = "ffi")]
pub mod ffi;

/// crate 版本号，供桌面端启动日志与诊断使用（`pod-app-win` 直接引用该常量）。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
