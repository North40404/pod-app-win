//! 统一按键动作层（1.1 第一批：`UiAction` + `KeyMap`，`desktop/01` §8 快捷键）。
//!
//! 数据流：**输入事件 → [`actions::KeyMap`](context) → [`actions::UiAction`] → `app` 分发**。
//! 按键不再散落在各控件里（本轮收口：`ui::chat` 的 Enter 发送、`app` 的 Alt+1..5 切导航、
//! 弹窗 Esc）；TextEdit 的 Shift+Enter 换行仍由控件自己的 `return_key` 处理，不产生动作。
//!
//! 职责边界：
//! - [`actions`]：动作/绑定/上下文/默认键位 + 纯匹配逻辑（可无头单测，不依赖 `PodApp`）；
//! - 本模块：输入框（composer）控件 Id 与 IME 组合态跨帧标记（动作层与 `ui::chat` 共用同一份
//!   焦点/IME 状态，避免两处各存一套）；
//! - 分发点：`crate::app::PodApp::dispatch_input_actions`（绘制前弹窗/全局、绘制后输入框）。
//!
//! 扩展方式：后续 `settings.json` v4 保存自定义键位时，只需替换 `PodApp.keymap`
//! （[`actions::KeyMap`] 由三张 `Vec<KeyBinding>` 组成），分发点与控件无需改动。
//!
//! 默认键位见 [`actions::KeyMap::default_bindings`]；设置页「快捷键（只读）」同源渲染。

pub mod actions;

pub use actions::{DispatchPhase, KeyMap, UiAction};

use eframe::egui;

/// 输入框（composer）控件的稳定 Id salt：焦点、IME 组合态、自动增高与无头测试跨帧绑定到
/// 同一个控件（`ui::chat` 的 `TextEdit` 与 `ScrollArea` 共用；1.0.0-rc3 起不变）。
pub const COMPOSER_ID_SALT: &str = "pod_chat_input_text";

/// IME 组合态跨帧标记 Id（存 egui 临时数据，不新增 App 字段）。
fn ime_state_id() -> egui::Id {
    egui::Id::unique("pod_chat_input_ime_composing")
}

/// 输入框的稳定控件 Id（焦点 / IME 组合态 / 测试请求焦点共用同一个控件）。
pub fn composer_id() -> egui::Id {
    egui::Id::unique(COMPOSER_ID_SALT)
}

/// 每帧更新输入框 IME 组合态（`desktop/02` §10 / U-02）。
///
/// 非空 `Preedit` 进入组合态；`Commit` / 空 `Preedit` / 输入框失焦退出。组合态下按 Enter
/// 是「上屏」而不是「发送」；egui 集成通常会过滤 IME 已处理的按键，这里仍显式兜底。
///
/// 调用时机：`ui::chat` 绘制输入框时（拿到焦点结果后）与动作层解析前各调用一次；
/// 事件重放是幂等的（同一帧重复调用结果相同）。
pub fn observe_composer_ime(ctx: &egui::Context, focused: bool) -> bool {
    let ime_events: Vec<egui::ImeEvent> = ctx.input(|input| {
        input
            .events
            .iter()
            .filter_map(|event| match event {
                egui::Event::Ime(ime) => Some(ime.clone()),
                _ => None,
            })
            .collect()
    });
    ctx.data_mut(|data| {
        let composing = data.get_temp_mut_or_default::<bool>(ime_state_id());
        if !focused {
            *composing = false;
            return false;
        }
        for event in &ime_events {
            match event {
                egui::ImeEvent::Preedit { text, .. } => *composing = !text.is_empty(),
                egui::ImeEvent::Commit(_) => *composing = false,
                _ => {}
            }
        }
        *composing
    })
}

/// 当前跨帧 IME 组合态标记（只读；由 [`observe_composer_ime`] 维护）。
pub fn composer_ime_composing(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<bool>(ime_state_id()).unwrap_or(false))
}

/// 本帧是否应视为 IME 组合态（动作层统一门禁：组合态下跳过所有动作）。
///
/// - 输入框聚焦：按本帧 IME 事件更新并返回（与 1.0.0-rc3 的 Enter 守卫一致）；
/// - 输入框失焦（例如 Esc 在 egui `Memory::begin_pass` 里先清焦点）：沿用上一帧标记，
///   这一帧仍跳过动作（Esc 只用于打断 IME 上屏，不关闭弹窗），随后清标记。
pub fn frame_ime_composing(ctx: &egui::Context) -> bool {
    if composer_focused(ctx) {
        observe_composer_ime(ctx, true)
    } else {
        let was_composing = composer_ime_composing(ctx);
        observe_composer_ime(ctx, false);
        was_composing
    }
}

/// 输入框当前是否有焦点（egui memory；动作层分发与 `ui::chat` 的 `response.has_focus()` 同源）。
pub fn composer_focused(ctx: &egui::Context) -> bool {
    ctx.memory(|memory| memory.has_focus(composer_id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 无头一帧：绘制一个与生产同 Id/同 `return_key` 的输入框（焦点跨帧由 egui 维护），
    /// 返回本帧 [`frame_ime_composing`] 的结果。
    fn frame(ctx: &egui::Context, events: Vec<egui::Event>) -> bool {
        let mut composing = false;
        let mut draft = String::new();
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1024.0, 768.0));
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..egui::RawInput::default()
            },
            |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut draft)
                        .id(composer_id())
                        .return_key(egui::KeyboardShortcut::new(
                            egui::Modifiers::SHIFT,
                            egui::Key::Enter,
                        )),
                );
                composing = frame_ime_composing(ui.ctx());
            },
        );
        output.drop_without_applying_deltas();
        composing
    }

    /// IME 组合态：Preedit 进入、Commit / 失焦退出；失焦帧仍按组合态跳过动作（Esc 打断场景）。
    #[test]
    fn ime_flag_tracks_preedit_commit_and_focus() {
        let ctx = egui::Context::default();
        ctx.memory_mut(|memory| memory.request_focus(composer_id()));

        // 组合中。
        let preedit = egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "nihao".to_owned(),
            active_range_chars: None,
        });
        assert!(frame(&ctx, vec![preedit]), "非空 Preedit 应进入组合态");

        // 组合态跨帧保持（本帧无 IME 事件）。
        assert!(frame(&ctx, Vec::new()), "组合态应跨帧保持");

        // 上屏（Commit）后退出。
        let commit = egui::Event::Ime(egui::ImeEvent::Commit("你好".to_owned()));
        assert!(!frame(&ctx, vec![commit]), "Commit 后应退出组合态");

        // 失焦：标记清零。
        ctx.memory_mut(|memory| memory.surrender_focus(composer_id()));
        assert!(!frame(&ctx, Vec::new()), "失焦时不应处于组合态");
        assert!(!composer_ime_composing(&ctx));
    }
}
