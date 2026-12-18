//! Windows accessibility helpers（CUA/AccessKit）。
//!
//! 语义名称直接挂在控件 Response 上，与现有 UI 状态同源；不维护独立的 accessibility 状态树。
//! 目前只先覆盖登录门禁表单的 TextEdit accessible name（UIA Name）；其余关键页面逐批补齐。

use eframe::egui;

/// 给输入框设置 accessible name（UIA Name）。可见标签仍由调用方单独绘制。
pub(crate) fn name_text_input(response: egui::Response, name: &str) -> egui::Response {
    response.accessible_name(name)
}
