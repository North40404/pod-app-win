//! egui 页面与通用组件（U1 · `desktop/01` §3/§4）。
//!
//! 分层约束（`desktop/01` §1.3）：本层不出现 HTTP、磁盘路径、SQL、密钥类型；
//! 业务动作一律经 `crate::app` 的 UI 状态与（后续）core `Command`。

/// 统一按钮层级 / 尺寸 / 分组 helper（D11）。
pub mod buttons;
pub mod chat;
pub mod contacts;
pub mod conversations;
/// 通用对话框组件（ModalFrame / NumericConfirm；1.0.0-rc4 · task-105）。
pub mod dialog;
/// 新设备入网「等待老设备批准」面板（M2）。
pub mod enrollment;
pub mod list;
pub mod login;
/// 顶部栏「…」溢出菜单按钮（居中三点、常态无框）。
pub mod menu_button;

pub mod moments;
pub mod nav;
/// 网盘占位页（P2 后段「读」）。
pub mod placeholders;
/// 「Pod系统」本地只读会话 + 新设备请求弹窗（M4 §4.2）。
pub mod pod_system;
/// 文本附件只读预览阅读器（.txt/.md/.markdown）。
pub mod reader;
/// 一次性找回码模态（账号 v2 · S4 §3.4）。
pub mod recovery;
/// U3 富内容（Markdown 块模型 / 自绘布局 / 公式接入，`desktop/03`）。
pub mod rich;
pub mod settings;
