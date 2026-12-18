//! 桌面布局的统一 token / 默认值（`desktop-ui.md` §2「布局默认值」）。
//!
//! 这里只放**无 egui 依赖**的数值与纯规则：`theme.rs` 的 `Sizes` 默认值与
//! `platform/window_state.rs` 的窗口默认/最小尺寸都从这里取值，页面不再写魔法数。
//! 窗口位置/尺寸/最大化仍由 `window.json` 持久化；会话列表宽度是 UI 偏好，存
//! `settings.json`（缺字段按默认 260 读取）。

/// 窗口内容区默认宽（点；`desktop-ui.md` §2）。
pub const WINDOW_DEFAULT_WIDTH: f32 = 1100.0;
/// 窗口内容区默认高（点）。
pub const WINDOW_DEFAULT_HEIGHT: f32 = 720.0;
/// 窗口内容区最小宽（点；桌面两栏下限）。
pub const WINDOW_MIN_WIDTH: f32 = 900.0;
/// 窗口内容区最小高（点）。
pub const WINDOW_MIN_HEIGHT: f32 = 600.0;

/// 左侧一级导航固定宽（点）。
pub const NAV_WIDTH: f32 = 72.0;
/// 会话列表面板默认宽（点）。
pub const CONVERSATION_LIST_WIDTH_DEFAULT: f32 = 260.0;
/// 会话列表面板可拖最小宽（点）。
pub const CONVERSATION_LIST_WIDTH_MIN: f32 = 180.0;
/// 会话列表面板可拖最大宽（点）。
pub const CONVERSATION_LIST_WIDTH_MAX: f32 = 360.0;

/// 窗口内容区尺寸预设（设置页「布局」入口）。
///
/// 文档只给出默认 1100×720 与最小 900×600 两档，因此预设只暴露这两个基准值，
/// 不另造文档没有的「大屏」尺寸。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowSizePreset {
    /// 默认内容区 1100×720。
    Default,
    /// 最小内容区 900×600（紧凑）。
    Compact,
}

impl WindowSizePreset {
    /// 设置页展示顺序（默认在前）。
    pub const ALL: [Self; 2] = [Self::Default, Self::Compact];

    /// 内容区尺寸（点）。
    #[must_use]
    pub const fn size(self) -> (f32, f32) {
        match self {
            Self::Default => (WINDOW_DEFAULT_WIDTH, WINDOW_DEFAULT_HEIGHT),
            Self::Compact => (WINDOW_MIN_WIDTH, WINDOW_MIN_HEIGHT),
        }
    }

    /// 预设短名。
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Default => "默认",
            Self::Compact => "紧凑",
        }
    }

    /// 设置页按钮文案（带尺寸，避免界面与 token 脱节）。
    #[must_use]
    pub fn label(self) -> String {
        let (width, height) = self.size();
        format!("{}（{width:.0}×{height:.0}）", self.name())
    }
}

/// 会话列表宽度校验：非有限值回默认；其余夹到 180–360。
#[must_use]
pub fn sanitize_conversation_list_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(CONVERSATION_LIST_WIDTH_MIN, CONVERSATION_LIST_WIDTH_MAX)
    } else {
        CONVERSATION_LIST_WIDTH_DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_defaults_match_desktop_ui_doc() {
        assert_eq!(
            (WINDOW_DEFAULT_WIDTH, WINDOW_DEFAULT_HEIGHT),
            (1100.0, 720.0)
        );
        assert_eq!((WINDOW_MIN_WIDTH, WINDOW_MIN_HEIGHT), (900.0, 600.0));
        assert_eq!(NAV_WIDTH, 72.0);
        assert_eq!(
            (
                CONVERSATION_LIST_WIDTH_DEFAULT,
                CONVERSATION_LIST_WIDTH_MIN,
                CONVERSATION_LIST_WIDTH_MAX,
            ),
            (260.0, 180.0, 360.0)
        );
        const {
            assert!(WINDOW_MIN_WIDTH < WINDOW_DEFAULT_WIDTH);
            assert!(WINDOW_MIN_HEIGHT < WINDOW_DEFAULT_HEIGHT);
            assert!(CONVERSATION_LIST_WIDTH_MIN < CONVERSATION_LIST_WIDTH_DEFAULT);
            assert!(CONVERSATION_LIST_WIDTH_DEFAULT < CONVERSATION_LIST_WIDTH_MAX);
        }
    }

    #[test]
    fn conversation_list_width_is_clamped_and_non_finite_falls_back() {
        for (raw, expected) in [
            (260.0, 260.0),
            (180.0, 180.0),
            (360.0, 360.0),
            (10.0, CONVERSATION_LIST_WIDTH_MIN),
            (9999.0, CONVERSATION_LIST_WIDTH_MAX),
            (f32::NAN, CONVERSATION_LIST_WIDTH_DEFAULT),
            (f32::INFINITY, CONVERSATION_LIST_WIDTH_DEFAULT),
            (f32::NEG_INFINITY, CONVERSATION_LIST_WIDTH_DEFAULT),
        ] {
            assert_eq!(sanitize_conversation_list_width(raw), expected, "raw={raw}");
        }
    }

    #[test]
    fn window_size_presets_are_default_and_documented_minimum_only() {
        assert_eq!(WindowSizePreset::ALL.len(), 2);
        assert_eq!(
            WindowSizePreset::Default.size(),
            (WINDOW_DEFAULT_WIDTH, WINDOW_DEFAULT_HEIGHT)
        );
        assert_eq!(
            WindowSizePreset::Compact.size(),
            (WINDOW_MIN_WIDTH, WINDOW_MIN_HEIGHT)
        );
        assert_eq!(WindowSizePreset::Default.label(), "默认（1100×720）");
        assert_eq!(WindowSizePreset::Compact.label(), "紧凑（900×600）");
    }
}
