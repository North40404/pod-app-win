//! 统一按键动作层：`UiAction` / `KeyBinding` / `KeyMap(context)`（1.1 第一批）。
//!
//! 设计要点（`task-96`）：
//! 1. **事件 → KeyMap(context) → UiAction → 分发**：控件不再各自 `consume_key`；
//! 2. 三张表 [`KeyMap::global`] / [`KeyMap::composer`] / [`KeyMap::dialog`]，上下文专属绑定优先、
//!    全局绑定兜底（Alt+1..5 在输入框聚焦时仍可切页，保持 1.0.0 行为）；
//! 3. 匹配**精确修饰键**（[`egui::Modifiers::matches_exact`]）：Shift+Enter 绝不会被
//!    Enter→发送抢走（1.0.0-rc1/rc2 的 `matches_logically` 根因）；
//! 4. `ime_composing` 时跳过所有动作（Enter 上屏优先）；同一帧同一按键只产生一次动作
//!    （匹配到的事件被消费，重复事件在首帧合并）；
//! 5. [`UiAction::InsertNewline`] 是「控件自己处理」的占位绑定：不产生动作、不消费事件，
//!    交给 `TextEdit::return_key`。
//!
//! 任务书里的 `OpenSettings` / `OpenContacts` 由 [`UiAction::Navigate`] 表达（一级导航
//! Alt+1..5 是既有动作，不新增全局快捷键）；`ToggleSidebar` 无对应 UI（左侧导航常驻，
//! 不存在侧栏开关）故不引入；[`UiAction::FocusComposer`] 保留动作与分发实现，默认未绑定
//! （1.1 自定义键位再绑，当前没有真实触发入口，不发明新快捷键）。

use eframe::egui;

use crate::input::{composer_focused, frame_ime_composing};
use crate::route::NavSection;

/// 分发阶段：同一帧两次分发，保证「事件何时被消费」与 1.0.0-rc3 完全一致。
///
/// - [`DispatchPhase::BeforeUi`]：绘制前。弹窗上下文优先（Esc 关闭弹窗/查看器——必须在
///   `egui::Modal`/查看器自己处理 Esc 前消费），否则全局上下文（Alt+1..5 切一级导航）。
/// - [`DispatchPhase::AfterUi`]：绘制后。输入框上下文（Enter 发送）。放在 `TextEdit` 之后，
///   保证同帧输入的字符先进入草稿、Shift+Enter 已由 `return_key` 换行、IME 组合态已更新。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchPhase {
    /// 绘制前（弹窗 / 全局上下文）。
    BeforeUi,
    /// 绘制后（输入框上下文）。
    AfterUi,
}

/// 按键上下文：决定 [`KeyMap`] 用哪张绑定表（全局绑定始终作为兜底）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyContext {
    /// 全局（一级导航 Alt+1..5；后续自定义键位的家）。
    Global,
    /// 输入框（Enter 发送；Shift+Enter 换行属控件自身处理）。
    Composer,
    /// 弹窗/浮层（Esc 关闭；全屏查看器、新建/编辑 Agent 弹窗）。
    Dialog,
}

impl KeyContext {
    /// 设置页展示顺序（输入框 → 弹窗 → 全局：越常用越靠前）。
    pub const ALL: [Self; 3] = [Self::Composer, Self::Dialog, Self::Global];

    /// 上下文名（设置页只读清单用）。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Global => "全局",
            Self::Composer => "输入框",
            Self::Dialog => "弹窗",
        }
    }
}

/// 统一动作：按键语义的唯一表达（`app` 只对枚举分发，不再在控件里散判按键）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiAction {
    /// 发送输入框内容（Enter；输入框聚焦、草稿非空、无在途发送、非 IME 组合态）。
    SendMessage,
    /// 关闭当前弹窗/浮层（Esc；无效时不退出程序）。
    CancelOrClose,
    /// 聚焦输入框（1.1 预留动作：默认不绑定按键，后续自定义键位可绑）。
    #[allow(
        dead_code,
        reason = "1.1 预留动作：默认键位不绑定（不发明新快捷键），分发表已实现，settings v4 自定义键位可直接复用"
    )]
    FocusComposer,
    /// 切一级导航（Alt+1..5；含「打开设置/联系人」等既有入口）。
    Navigate(NavSection),
    /// 输入换行：由 `TextEdit::return_key` 自己处理，动作层不产生动作、不消费事件。
    InsertNewline,
}

impl UiAction {
    /// 动作说明（设置页只读清单用）。
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::SendMessage => "发送消息".to_owned(),
            Self::CancelOrClose => "关闭弹窗 / 查看器".to_owned(),
            Self::FocusComposer => "聚焦输入框（默认未绑定）".to_owned(),
            Self::Navigate(section) => format!("切换到「{}」", section.label()),
            Self::InsertNewline => "输入换行（由输入框自身处理）".to_owned(),
        }
    }
}

/// 一条按键绑定：`action` + 精确 `key`/`modifiers`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyBinding {
    /// 触发后的动作。
    pub action: UiAction,
    /// 逻辑键（egui 已按用户键位映射）。
    pub key: egui::Key,
    /// 必须**精确**匹配的修饰键（`matches_exact`，不忽略 Shift/Alt）。
    pub modifiers: egui::Modifiers,
}

impl KeyBinding {
    /// 构造一条绑定。
    #[must_use]
    pub const fn new(key: egui::Key, modifiers: egui::Modifiers, action: UiAction) -> Self {
        Self {
            action,
            key,
            modifiers,
        }
    }

    /// 是否由控件自己处理（`TextEdit::return_key`）：动作层不产生 action、不消费事件。
    #[must_use]
    pub const fn is_widget_handled(&self) -> bool {
        matches!(self.action, UiAction::InsertNewline)
    }

    /// 精确修饰键匹配（[`egui::Modifiers::matches_exact`]；等价于逐字段比较修饰键）。
    ///
    /// 不用 `matches_logically`：它会忽略事件上多余的 Shift/Alt，导致 Shift+Enter 同时被
    /// 当成「Enter 发送」（1.0.0-rc1/rc2 的根因）。
    #[must_use]
    pub fn matches(&self, event_key: egui::Key, event_modifiers: egui::Modifiers) -> bool {
        self.key == event_key && event_modifiers.matches_exact(self.modifiers)
    }

    /// 展示用键名：`Enter` / `Shift+Enter` / `Esc` / `Alt+1`（设置页与 README 同源）。
    #[must_use]
    pub fn label(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.modifiers.ctrl {
            parts.push("Ctrl");
        }
        if self.modifiers.alt {
            parts.push("Alt");
        }
        if self.modifiers.shift {
            parts.push("Shift");
        }
        if self.modifiers.mac_cmd {
            parts.push("Cmd");
        } else if self.modifiers.command && !self.modifiers.ctrl {
            parts.push("Ctrl/Cmd");
        }
        parts.push(key_label(self.key));
        parts.join("+")
    }
}

/// 键名（egui `Key::name` 是英文；Esc 用玩家更熟悉的缩写）。
fn key_label(key: egui::Key) -> &'static str {
    match key {
        egui::Key::Escape => "Esc",
        other => other.name(),
    }
}

/// 键位表：三张按上下文划分的绑定 + 全局兜底。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyMap {
    /// 全局绑定（任意上下文都生效；Alt+1..5 切一级导航）。
    pub global: Vec<KeyBinding>,
    /// 输入框聚焦时生效（Enter 发送；Shift+Enter 换行占位）。
    pub composer: Vec<KeyBinding>,
    /// 弹窗/浮层打开时生效（Esc 关闭）。
    pub dialog: Vec<KeyBinding>,
}

impl Default for KeyMap {
    fn default() -> Self {
        Self::default_bindings()
    }
}

impl KeyMap {
    /// 默认键位（1.1 第一批；设置页「快捷键（只读）」与 README 与本函数同源）。
    ///
    /// | 上下文 | 按键 | 动作 |
    /// |---|---|---|
    /// | 输入框 | Enter（无修饰键） | 发送消息 |
    /// | 输入框 | Shift+Enter | 换行（`TextEdit` 自身处理，不产生动作） |
    /// | 弹窗 | Esc（无修饰键） | 关闭弹窗/查看器（不退出程序） |
    /// | 全局 | Alt+1..5 | 切换一级导航（会话/联系人/动态/网盘/设置） |
    #[must_use]
    pub fn default_bindings() -> Self {
        const NAV_KEYS: [egui::Key; 5] = [
            egui::Key::Num1,
            egui::Key::Num2,
            egui::Key::Num3,
            egui::Key::Num4,
            egui::Key::Num5,
        ];
        let global = NavSection::ALL
            .into_iter()
            .zip(NAV_KEYS)
            .map(|(section, key)| {
                KeyBinding::new(key, egui::Modifiers::ALT, UiAction::Navigate(section))
            })
            .collect();
        Self {
            global,
            composer: vec![
                KeyBinding::new(
                    egui::Key::Enter,
                    egui::Modifiers::NONE,
                    UiAction::SendMessage,
                ),
                KeyBinding::new(
                    egui::Key::Enter,
                    egui::Modifiers::SHIFT,
                    UiAction::InsertNewline,
                ),
            ],
            dialog: vec![KeyBinding::new(
                egui::Key::Escape,
                egui::Modifiers::NONE,
                UiAction::CancelOrClose,
            )],
        }
    }

    /// 某上下文的绑定表。
    #[must_use]
    pub fn bindings(&self, context: KeyContext) -> &[KeyBinding] {
        match context {
            KeyContext::Global => &self.global,
            KeyContext::Composer => &self.composer,
            KeyContext::Dialog => &self.dialog,
        }
    }

    /// 设置页只读清单：按 [`KeyContext::ALL`] 顺序遍历全部绑定（含控件自处理占位项）。
    pub fn display_bindings(&self) -> impl Iterator<Item = (KeyContext, &KeyBinding)> + '_ {
        KeyContext::ALL.into_iter().flat_map(move |context| {
            self.bindings(context)
                .iter()
                .map(move |binding| (context, binding))
        })
    }

    /// 事件 → [`UiAction`]（纯匹配：不做焦点/IME 门禁，供单测与自定义分发复用）。
    ///
    /// 上下文专属绑定优先，全局绑定兜底；命中后消费该绑定的全部同帧事件并返回一次动作
    /// （「同一帧每个按键只触发一次」）。[`UiAction::InsertNewline`] 跳过：不产生动作、
    /// 不消费事件（交给 `TextEdit::return_key`）。
    pub fn resolve(&self, ctx: &egui::Context, context: KeyContext) -> Option<UiAction> {
        let mut candidates: Vec<&KeyBinding> = self.bindings(context).iter().collect();
        if context != KeyContext::Global {
            // 全局绑定兜底：输入框聚焦/弹窗打开时仍可用 Alt+1..5（1.0.0 既有行为）。
            candidates.extend(self.global.iter());
        }
        for binding in candidates {
            if binding.is_widget_handled() {
                continue;
            }
            if consume_binding(ctx, binding) {
                return Some(binding.action);
            }
        }
        None
    }

    /// 输入框上下文解析（绘制后调用）：输入框失焦或 IME 组合态时**不产生动作**。
    ///
    /// `TextEdit` 的同帧处理顺序：Shift+Enter 换行、IME 上屏都在控件内先完成；这里只认
    /// 无修饰键 Enter（[`UiAction::SendMessage`]）。
    pub fn resolve_composer_entry(&self, ctx: &egui::Context) -> Option<UiAction> {
        if !composer_focused(ctx) || frame_ime_composing(ctx) {
            return None;
        }
        self.resolve(ctx, KeyContext::Composer)
    }

    /// 非输入框上下文解析（绘制前调用）：弹窗打开 → [`KeyContext::Dialog`]，否则全局。
    ///
    /// IME 组合态跳过所有动作（Esc 先用于打断上屏，不关闭弹窗）。
    pub fn resolve_dialog_or_global(
        &self,
        ctx: &egui::Context,
        dialog_open: bool,
    ) -> Option<UiAction> {
        if frame_ime_composing(ctx) {
            return None;
        }
        let context = if dialog_open {
            KeyContext::Dialog
        } else {
            KeyContext::Global
        };
        self.resolve(ctx, context)
    }
}

/// 消费本帧所有匹配该绑定的事件；返回本帧是否至少匹配一次（一次动作）。
fn consume_binding(ctx: &egui::Context, binding: &KeyBinding) -> bool {
    ctx.input_mut(|input| {
        let mut matched = false;
        input.events.retain(|event| {
            let is_match = matches!(
                event,
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if binding.matches(*key, *modifiers)
            );
            matched |= is_match;
            !is_match
        });
        matched
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input;

    /// 一帧里的按键事件（`pressed`，可指定 `repeat`）。
    fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn screen() -> egui::Rect {
        egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0))
    }

    /// 默认键位表：与设计文档/README 表格一致（composer 2 + dialog 1 + global 5）。
    #[test]
    fn default_bindings_match_designed_keymap() {
        let map = KeyMap::default();
        assert_eq!(
            map.composer.len(),
            2,
            "输入框：Enter 发送 + Shift+Enter 换行占位"
        );
        assert_eq!(map.dialog.len(), 1, "弹窗：Esc 关闭");
        assert_eq!(map.global.len(), 5, "全局：Alt+1..5");
        assert_eq!(
            map.composer[0],
            KeyBinding::new(
                egui::Key::Enter,
                egui::Modifiers::NONE,
                UiAction::SendMessage
            )
        );
        assert_eq!(
            map.composer[1],
            KeyBinding::new(
                egui::Key::Enter,
                egui::Modifiers::SHIFT,
                UiAction::InsertNewline
            )
        );
        assert_eq!(
            map.dialog[0],
            KeyBinding::new(
                egui::Key::Escape,
                egui::Modifiers::NONE,
                UiAction::CancelOrClose
            )
        );
        for (index, section) in NavSection::ALL.into_iter().enumerate() {
            assert_eq!(
                map.global[index].action,
                UiAction::Navigate(section),
                "Alt+{} 对应「{}」",
                index + 1,
                section.label()
            );
            assert_eq!(map.global[index].modifiers, egui::Modifiers::ALT);
        }
        // 展示标签与设置页同源。
        assert_eq!(map.composer[0].label(), "Enter");
        assert_eq!(map.composer[1].label(), "Shift+Enter");
        assert_eq!(map.dialog[0].label(), "Esc");
        assert_eq!(map.global[0].label(), "Alt+1");
        assert_eq!(
            KeyContext::ALL.map(KeyContext::label),
            ["输入框", "弹窗", "全局"]
        );
        assert_eq!(map.display_bindings().count(), 8);
    }

    /// 无头一帧：解析一次（或多次）并返回结果与本帧剩余事件。
    fn frame_actions(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        resolve: impl FnMut(&egui::Context) -> Option<UiAction>,
        calls: usize,
    ) -> (Vec<Option<UiAction>>, Vec<egui::Event>) {
        let mut results = Vec::new();
        let mut remaining = Vec::new();
        let mut resolve = resolve;
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen()),
                events,
                ..egui::RawInput::default()
            },
            |ui| {
                for _ in 0..calls {
                    results.push(resolve(ui.ctx()));
                }
                remaining = ui.input(|input| input.events.clone());
            },
        );
        output.drop_without_applying_deltas();
        (results, remaining)
    }

    /// 给无头上下文一个「输入框有焦点」的状态（与 `ui::chat` 的 TextEdit 同一 Id）。
    fn focused_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.memory_mut(|memory| memory.request_focus(input::composer_id()));
        ctx
    }

    fn press_with(
        ctx: &egui::Context,
        key: egui::Key,
        modifiers: egui::Modifiers,
    ) -> Vec<Option<UiAction>> {
        let map = KeyMap::default();
        frame_actions(
            ctx,
            vec![key_event(key, modifiers)],
            |ctx| map.resolve_composer_entry(ctx),
            1,
        )
        .0
    }

    /// Enter（无修饰键、输入框聚焦）→ 发送；Shift/Ctrl/Alt/Ctrl+Shift+Enter 都不发送。
    #[test]
    fn composer_enter_sends_only_without_modifiers() {
        let ctx = focused_ctx();
        assert_eq!(
            press_with(&ctx, egui::Key::Enter, egui::Modifiers::NONE),
            vec![Some(UiAction::SendMessage)]
        );
        for modifiers in [
            egui::Modifiers::SHIFT,
            egui::Modifiers::CTRL,
            egui::Modifiers::ALT,
            egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
            egui::Modifiers::ALT | egui::Modifiers::SHIFT,
        ] {
            let ctx = focused_ctx();
            assert_eq!(
                press_with(&ctx, egui::Key::Enter, modifiers),
                vec![None],
                "带修饰键 {modifiers:?} 的 Enter 不能发送（精确匹配，不忽略 Shift/Alt）"
            );
        }
    }

    /// Shift+Enter 是控件自处理占位：不产生动作、**不消费事件**（`TextEdit` 需要它来换行）。
    #[test]
    fn shift_enter_is_widget_handled_without_action_or_consumption() {
        let ctx = focused_ctx();
        let map = KeyMap::default();
        let (results, remaining) = frame_actions(
            &ctx,
            vec![key_event(egui::Key::Enter, egui::Modifiers::SHIFT)],
            |ctx| map.resolve_composer_entry(ctx),
            1,
        );
        assert_eq!(results, vec![None], "Shift+Enter 不产生发送动作");
        assert!(
            remaining.iter().any(|event| binding_event(
                event,
                egui::Key::Enter,
                egui::Modifiers::SHIFT
            )),
            "Shift+Enter 事件必须留给 TextEdit（return_key）"
        );
    }

    fn binding_event(event: &egui::Event, key: egui::Key, modifiers: egui::Modifiers) -> bool {
        matches!(
            event,
            egui::Event::Key {
                key: event_key,
                pressed: true,
                modifiers: event_modifiers,
                ..
            } if *event_key == key && *event_modifiers == modifiers
        )
    }

    /// 输入框失焦时 Enter 不产生发送动作（事件也不被动作层吞掉）。
    #[test]
    fn unfocused_composer_enter_does_not_send() {
        let ctx = egui::Context::default();
        let map = KeyMap::default();
        let (results, remaining) = frame_actions(
            &ctx,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            |ctx| map.resolve_composer_entry(ctx),
            1,
        );
        assert_eq!(results, vec![None], "输入框失焦不能发送");
        assert_eq!(remaining.len(), 1, "失焦时事件不应被动作层消费");
    }

    /// 弹窗上下文：Esc → 关闭并消费；无弹窗时 Esc 不产生动作（不退出程序）。
    #[test]
    fn dialog_escape_closes_and_global_escape_is_inert() {
        let map = KeyMap::default();
        let ctx = egui::Context::default();
        let (results, remaining) = frame_actions(
            &ctx,
            vec![key_event(egui::Key::Escape, egui::Modifiers::NONE)],
            |ctx| map.resolve_dialog_or_global(ctx, true),
            1,
        );
        assert_eq!(results, vec![Some(UiAction::CancelOrClose)]);
        assert!(
            remaining.is_empty(),
            "关闭弹窗的 Esc 应被动作层消费（避免重复处理）"
        );

        let ctx = egui::Context::default();
        let (results, remaining) = frame_actions(
            &ctx,
            vec![key_event(egui::Key::Escape, egui::Modifiers::NONE)],
            |ctx| map.resolve_dialog_or_global(ctx, false),
            1,
        );
        assert_eq!(results, vec![None], "无弹窗时 Esc 不产生动作（不退出程序）");
        assert_eq!(remaining.len(), 1, "无匹配动作时不消费事件");
    }

    /// 上下文隔离：弹窗里的 Enter 不发送；输入框里的 Esc 不关闭。
    #[test]
    fn contexts_are_isolated() {
        let map = KeyMap::default();
        let ctx = focused_ctx();
        let (results, _) = frame_actions(
            &ctx,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            |ctx| map.resolve_dialog_or_global(ctx, true),
            1,
        );
        assert_eq!(results, vec![None], "弹窗上下文不处理输入框 Enter");

        let ctx = focused_ctx();
        let (results, _) = frame_actions(
            &ctx,
            vec![key_event(egui::Key::Escape, egui::Modifiers::NONE)],
            |ctx| map.resolve_composer_entry(ctx),
            1,
        );
        assert_eq!(results, vec![None], "输入框上下文没有 Esc 绑定");
    }

    /// 全局兜底：Alt+1..5 在输入框聚焦时仍切导航（1.0.0 既有行为）。
    #[test]
    fn global_alt_digits_navigate_in_any_context() {
        let map = KeyMap::default();
        for (index, section) in NavSection::ALL.into_iter().enumerate() {
            let ctx = focused_ctx();
            let key = [
                egui::Key::Num1,
                egui::Key::Num2,
                egui::Key::Num3,
                egui::Key::Num4,
                egui::Key::Num5,
            ][index];
            let (results, remaining) = frame_actions(
                &ctx,
                vec![key_event(key, egui::Modifiers::ALT)],
                |ctx| map.resolve_composer_entry(ctx),
                1,
            );
            assert_eq!(
                results,
                vec![Some(UiAction::Navigate(section))],
                "Alt+{} 应切到「{}」",
                index + 1,
                section.label()
            );
            assert!(remaining.is_empty(), "导航快捷键应被消费");
        }
    }

    /// IME 组合态：跳过所有动作，且 Enter 事件不被消费（上屏优先）。
    #[test]
    fn ime_composing_skips_actions_and_keeps_events() {
        let ctx = focused_ctx();
        let map = KeyMap::default();
        let preedit = egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "nihao".to_owned(),
            active_range_chars: None,
        });
        let (results, remaining) = frame_actions(
            &ctx,
            vec![preedit, key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            |ctx| map.resolve_composer_entry(ctx),
            1,
        );
        assert_eq!(results, vec![None], "IME 组合态下 Enter 只上屏、不发送");
        assert!(
            remaining.iter().any(|event| binding_event(
                event,
                egui::Key::Enter,
                egui::Modifiers::NONE
            )),
            "IME 组合态的 Enter 不应被动作层消费"
        );
    }

    /// 同一帧同一按键只触发一次动作（重复事件在首次匹配时全部消费）。
    #[test]
    fn each_key_triggers_at_most_once_per_frame() {
        let ctx = focused_ctx();
        let map = KeyMap::default();
        let mut repeated = key_event(egui::Key::Enter, egui::Modifiers::NONE);
        if let egui::Event::Key { repeat, .. } = &mut repeated {
            *repeat = true;
        }
        let (results, remaining) = frame_actions(
            &ctx,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE), repeated],
            |ctx| map.resolve_composer_entry(ctx),
            2,
        );
        assert_eq!(
            results,
            vec![Some(UiAction::SendMessage), None],
            "同一帧第二次解析不能再触发"
        );
        assert!(
            !remaining.iter().any(|event| binding_event(
                event,
                egui::Key::Enter,
                egui::Modifiers::NONE
            )),
            "命中的重复 Enter 事件应一并消费"
        );
    }

    /// 非默认绑定：自定义 `KeyMap`（后续 settings v4）走同一解析与分发路径。
    #[test]
    fn custom_binding_resolves_through_same_path() {
        let map = KeyMap {
            global: Vec::new(),
            composer: vec![KeyBinding::new(
                egui::Key::S,
                egui::Modifiers::CTRL,
                UiAction::SendMessage,
            )],
            dialog: Vec::new(),
        };
        let ctx = focused_ctx();
        let (results, _) = frame_actions(
            &ctx,
            vec![key_event(egui::Key::S, egui::Modifiers::CTRL)],
            |ctx| map.resolve_composer_entry(ctx),
            1,
        );
        assert_eq!(results, vec![Some(UiAction::SendMessage)]);
        // 精确修饰键：Ctrl+Shift+S 不匹配 Ctrl+S。
        let ctx = focused_ctx();
        let (results, _) = frame_actions(
            &ctx,
            vec![key_event(
                egui::Key::S,
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
            )],
            |ctx| map.resolve_composer_entry(ctx),
            1,
        );
        assert_eq!(results, vec![None]);
    }
}
