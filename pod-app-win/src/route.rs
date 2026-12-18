//! 导航与页面模型（U1 · `desktop/01` §3）。
//!
//! P2-A/P2-A2 只落「一级导航 + 列表/详情」两段，暂不实现完整 `enum Route` + `Vec<Route>`
//! 栈（`desktop/01` §3.1）：
//! - 一级导航 = [`NavSection`]，栈底元素不入栈；
//! - 详情区由「一级导航 + 选中会话」决定，等价于路由栈只有一层；
//! - TODO(P2-B)：引入 `enum Route { Conversations, Chat{conversationId}, Settings{category}, ... }`
//!   + 导航栈，支持 Esc/Alt+Left 返回与待处理深链（`desktop/01` §3.3/§3.4）。

/// 顶层屏幕：登录门禁 or 主界面（`desktop/01` §2.7 启动序列第 5 步）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Screen {
    #[default]
    Login,
    Shell,
}

/// 一级导航项（`desktop/01` §3.2：会话 / 联系人 / **动态** / 网盘 / 设置）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NavSection {
    #[default]
    Conversations,
    Contacts,
    /// 动态（1.0.0「本地动态」；位于联系人与网盘之间，`desktop/01` §3.2/§3.3）。
    Moments,
    Drive,
    Settings,
}

impl NavSection {
    /// 左侧导航的固定顺序（`desktop/01` §3.2 表格顺序；Alt+1..5 一一对应）。
    pub const ALL: [Self; 5] = [
        Self::Conversations,
        Self::Contacts,
        Self::Moments,
        Self::Drive,
        Self::Settings,
    ];

    /// 导航项文字。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Conversations => "会话",
            Self::Contacts => "联系人",
            Self::Moments => "动态",
            Self::Drive => "网盘",
            Self::Settings => "设置",
        }
    }

    /// 导航项图标（egui 默认字体 + 注入的中文字体回退）。
    pub const fn icon(self) -> &'static str {
        match self {
            Self::Conversations => "💬",
            Self::Contacts => "👤",
            Self::Moments => "📰",
            Self::Drive => "📁",
            Self::Settings => "⚙",
        }
    }

    /// `desktop/01` §4.1：会话页是「列表 + 详情」两段式，其余页面整页型（隐藏列表面板）。
    pub const fn has_list_panel(self) -> bool {
        matches!(self, Self::Conversations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nav_order_matches_frozen_desktop_01() {
        // `desktop/01` §3.2：会话、联系人、动态（联系人下方）、网盘、设置；Alt+1..5。
        assert_eq!(
            NavSection::ALL.map(NavSection::label),
            ["会话", "联系人", "动态", "网盘", "设置"]
        );
        assert_eq!(NavSection::ALL.len(), 5);
        assert_eq!(NavSection::ALL[2], NavSection::Moments, "动态是第 3 项");
    }

    #[test]
    fn only_conversations_has_list_panel() {
        for section in NavSection::ALL {
            assert_eq!(
                section.has_list_panel(),
                section == NavSection::Conversations
            );
        }
    }
}
