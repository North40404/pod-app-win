//! 窗口状态持久化（`desktop/01` §2.3；格式按 `egui-winit 0.38` `WindowSettings` 语义，
//! `06-平台集成参考` §4）：`%APPDATA%\Pod\rust\window.json`。
//!
//! 存储要点：
//! - **位置 = 物理像素**（外框左上角）+ **保存时的 scale_factor**：Windows/Linux 用物理像素定位
//!   才跨不同缩放比的显示器无歧义；点坐标只能按「保存时 scale」转成物理再恢复（§4.1）；
//! - **尺寸 = 内容区点（pt）**：视觉尺寸跨 DPI 稳定（物理像素 = pt × zoom × scale）；
//! - **只保存「最后一次普通几何」**：最大化/全屏时只更新标志，不覆盖普通位置/尺寸，
//!   恢复顺序「先定位、后最大化/全屏」（最大化会重置位置，§4.1）；
//! - 多显示器 **clamp**：恢复位置不在任何显示器内 → 找重叠最大的显示器并夹进其工作区；
//!   完全无重叠 → 主显示器左上角 + 边距（§4.3）；
//! - 与 core 业务库解耦（库损坏不影响窗口恢复）；写入用「临时文件 + rename」避免半截 JSON；
//! - 读取失败/损坏/未知版本一律回默认值，不阻塞启动（§2.7 第 1 步）。
//!
//! 版本：schema v2（物理像素位置 + scale + 点尺寸 + maximized/fullscreen）；读取兼容 v1
//! （旧格式逻辑点坐标，按 scale 1.0 迁移，见 [`WindowState::from_json`]）。

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::paths;

/// 默认窗口宽度（内容区，点；单一来源：[`crate::layout`]）。
pub const DEFAULT_WIDTH: f32 = crate::layout::WINDOW_DEFAULT_WIDTH;
/// 默认窗口高度（内容区，点）。
pub const DEFAULT_HEIGHT: f32 = crate::layout::WINDOW_DEFAULT_HEIGHT;
/// 最小窗口宽（内容区，点；`desktop/01` §2.2 两栏下限）。
pub const MIN_WIDTH: f32 = crate::layout::WINDOW_MIN_WIDTH;
/// 最小窗口高（内容区，点）。
pub const MIN_HEIGHT: f32 = crate::layout::WINDOW_MIN_HEIGHT;
/// 当前 schema 版本（未来迁移用；未知版本回默认值）。
pub const SCHEMA_VERSION: u32 = 2;
/// 旧 schema 版本（逻辑点坐标；读取时迁移到 v2）。
pub const LEGACY_SCHEMA_VERSION: u32 = 1;
/// scale_factor 合法范围（防御坏文件；100%–400%）。
pub const MIN_SCALE_FACTOR: f32 = 0.5;
/// scale_factor 合法上限。
pub const MAX_SCALE_FACTOR: f32 = 4.0;
/// Windows 标题栏额外高度（物理像素，100% DPI）：clamp 位置时计入窗口外框（§4.3）。
pub const TITLEBAR_HEIGHT_PX: f32 = 32.0;

/// 显示器矩形（物理像素；多显示器 clamp 用，`06-平台集成参考` §4.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    /// 左上角 X（虚拟桌面物理坐标）。
    pub x: i32,
    /// 左上角 Y（虚拟桌面物理坐标）。
    pub y: i32,
    /// 宽（物理像素）。
    pub width: u32,
    /// 高（物理像素）。
    pub height: u32,
}

impl MonitorRect {
    /// 显示器宽（物理像素，`f32`）。
    fn width_px(self) -> f32 {
        self.width as f32
    }

    /// 显示器高（物理像素，`f32`）。
    fn height_px(self) -> f32 {
        self.height as f32
    }
}

/// 窗口状态：最后一次「普通」几何（物理像素位置 + 保存时 scale + 点尺寸）+ 最大化/全屏标志。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowState {
    /// schema 版本。
    pub version: u32,
    /// 外框左上角 X（物理像素）。
    pub outer_x_px: Option<f32>,
    /// 外框左上角 Y（物理像素）。
    pub outer_y_px: Option<f32>,
    /// 保存时的窗口 scale_factor（不含 egui zoom；用于物理↔点换算）。
    pub saved_scale_factor: f32,
    /// 内容区宽（点）。
    pub inner_w_pt: f32,
    /// 内容区高（点）。
    pub inner_h_pt: f32,
    /// 是否最大化（恢复时在定位之后应用）。
    pub maximized: bool,
    /// 是否全屏（恢复时在定位之后应用）。
    pub fullscreen: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            outer_x_px: None,
            outer_y_px: None,
            saved_scale_factor: 1.0,
            inner_w_pt: DEFAULT_WIDTH,
            inner_h_pt: DEFAULT_HEIGHT,
            maximized: false,
            fullscreen: false,
        }
    }
}

impl WindowState {
    /// 由窗口物理几何构造（`maximized`/`fullscreen` 时调用方应保留之前的普通几何，见
    /// [`Self::with_flags`]），并按 [`Self::sanitized`] 夹取。
    pub fn from_physical(
        outer_x_px: f32,
        outer_y_px: f32,
        scale_factor: f32,
        inner_w_pt: f32,
        inner_h_pt: f32,
    ) -> Self {
        Self {
            version: SCHEMA_VERSION,
            outer_x_px: Some(outer_x_px),
            outer_y_px: Some(outer_y_px),
            saved_scale_factor: scale_factor,
            inner_w_pt,
            inner_h_pt,
            maximized: false,
            fullscreen: false,
        }
        .sanitized()
    }

    /// 只更新最大化/全屏标志（保留最后一次普通几何）。
    #[must_use]
    pub fn with_flags(self, maximized: bool, fullscreen: bool) -> Self {
        Self {
            maximized,
            fullscreen,
            ..self
        }
        .sanitized()
    }

    /// 窗口尺寸预设的初始状态：预设内容尺寸、无保存位置（交给恢复流程居中）、
    /// 未最大化/全屏。`window.json` 的旧位置不会带入预设。
    #[must_use]
    pub fn for_size_preset(preset: crate::layout::WindowSizePreset) -> Self {
        let (width, height) = preset.size();
        Self {
            inner_w_pt: width,
            inner_h_pt: height,
            ..Self::default()
        }
    }

    /// 写入普通几何的物理外框位置 + 保存时 scale（其它字段不变），并做统一校验。
    #[must_use]
    pub fn with_position_px(
        self,
        outer_x_px: f32,
        outer_y_px: f32,
        saved_scale_factor: f32,
    ) -> Self {
        Self {
            outer_x_px: Some(outer_x_px),
            outer_y_px: Some(outer_y_px),
            saved_scale_factor,
            ..self
        }
        .sanitized()
    }

    /// 夹到合法范围：尺寸 ≥ 最小值、非有限值回默认；坐标非有限回 `None`（交给系统居中）；
    /// scale_factor 夹到 [`MIN_SCALE_FACTOR`]..=[`MAX_SCALE_FACTOR`]。
    #[must_use]
    pub fn sanitized(self) -> Self {
        let inner_w_pt = if self.inner_w_pt.is_finite() {
            self.inner_w_pt.max(MIN_WIDTH)
        } else {
            DEFAULT_WIDTH
        };
        let inner_h_pt = if self.inner_h_pt.is_finite() {
            self.inner_h_pt.max(MIN_HEIGHT)
        } else {
            DEFAULT_HEIGHT
        };
        let saved_scale_factor = if self.saved_scale_factor.is_finite() {
            self.saved_scale_factor
                .clamp(MIN_SCALE_FACTOR, MAX_SCALE_FACTOR)
        } else {
            1.0
        };
        Self {
            inner_w_pt,
            inner_h_pt,
            saved_scale_factor,
            outer_x_px: self.outer_x_px.filter(|value| value.is_finite()),
            outer_y_px: self.outer_y_px.filter(|value| value.is_finite()),
            ..self
        }
    }

    /// 内容尺寸（点）。
    #[must_use]
    pub fn inner_size_points(&self) -> (f32, f32) {
        (self.inner_w_pt, self.inner_h_pt)
    }

    /// 保存位置 → 逻辑点（供 `ViewportBuilder::with_position` 初值；
    /// 精确恢复在首帧用物理像素校正，§4.1）。
    #[must_use]
    pub fn position_points(&self, egui_zoom_factor: f32) -> Option<(f32, f32)> {
        let (x, y) = (self.outer_x_px?, self.outer_y_px?);
        let divisor = (egui_zoom_factor * self.saved_scale_factor).max(f32::EPSILON);
        Some((x / divisor, y / divisor))
    }

    /// 普通几何的物理外框位置（无保存位置返回 `None`）。
    #[must_use]
    pub fn outer_position_px(&self) -> Option<(f32, f32)> {
        Some((self.outer_x_px?, self.outer_y_px?))
    }

    /// 恢复位置 clamp 到显示器（§4.3）：返回物理外框左上角。
    ///
    /// 窗口尺寸按「普通几何点尺寸 × 当前 pixels_per_point」换算成物理尺寸后参与 clamp
    /// （`pixels_per_point` = egui zoom × 当前 scale；恢复发生在窗口已创建之后）。
    #[must_use]
    pub fn clamped_position_px(
        &self,
        pixels_per_point: f32,
        monitors: &[MonitorRect],
        primary: Option<MonitorRect>,
    ) -> Option<(f32, f32)> {
        let position = self.outer_position_px()?;
        if monitors.is_empty() {
            return Some(position);
        }
        Some(clamp_position_to_monitors(
            position,
            self.inner_size_points(),
            pixels_per_point,
            monitors,
            primary,
        ))
    }

    /// 从指定路径读取并夹取；文件缺失/JSON 损坏返回错误（由 [`Self::load_or_default`] 兜底）。
    pub fn load(path: &Path) -> Result<Self, WindowStateError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| WindowStateError::Io(path.into(), error))?;
        Self::from_json(&text)
    }

    /// 读取；任何失败（无文件/损坏/无权限）记一条告警并回默认值 —— 启动不阻塞。
    pub fn load_or_default(path: &Path) -> Self {
        match Self::load(path) {
            Ok(state) => state,
            Err(WindowStateError::Io(_, error)) if error.kind() == io::ErrorKind::NotFound => {
                Self::default()
            }
            Err(error) => {
                super::log_warn(&format!(
                    "窗口状态读取失败（{}），使用默认值：{error}",
                    path.display()
                ));
                Self::default()
            }
        }
    }

    /// 从默认路径（`%APPDATA%\Pod\rust\window.json`）读取，失败回默认值。
    pub fn load_default() -> Self {
        Self::load_or_default(&paths::window_state_path())
    }

    /// 原子写入指定路径（父目录自动创建；先写 `*.tmp-<pid>` 再 rename）。
    pub fn save(&self, path: &Path) -> Result<(), WindowStateError> {
        let json =
            serde_json::to_vec_pretty(&self.clone().sanitized()).map_err(WindowStateError::Json)?;
        write_atomic(path, &json).map_err(|error| WindowStateError::Io(path.into(), error))
    }

    /// 写入默认路径（退出前/关窗/隐藏到托盘时由 app 调用）。
    pub fn save_default(&self) -> Result<(), WindowStateError> {
        self.save(&paths::window_state_path())
    }

    /// 序列化为 JSON 字符串（诊断/测试用；同样先夹取）。
    pub fn to_json(&self) -> Result<String, WindowStateError> {
        serde_json::to_string(&self.clone().sanitized()).map_err(WindowStateError::Json)
    }

    /// 从 JSON 字符串解析（兼容 v1 → v2 迁移；未知版本报错回默认值）。
    pub fn from_json(text: &str) -> Result<Self, WindowStateError> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(WindowStateError::Json)?;
        let version = match value.get("version").and_then(serde_json::Value::as_u64) {
            Some(version) => u32::try_from(version).unwrap_or(u32::MAX),
            // 兼容无 `version` 字段的文件：含 v2 字段按 v2（缺省字段取默认），否则按 v1 迁移。
            None if has_v2_fields(&value) => SCHEMA_VERSION,
            None => LEGACY_SCHEMA_VERSION,
        };
        match version {
            SCHEMA_VERSION => serde_json::from_value::<Self>(value)
                .map(Self::sanitized)
                .map_err(WindowStateError::Json),
            LEGACY_SCHEMA_VERSION => migrate_v1(value).map_err(WindowStateError::Json),
            other => Err(WindowStateError::UnsupportedVersion(other)),
        }
    }
}

/// 无 `version` 字段时判断是否已是 v2 字段布局。
fn has_v2_fields(value: &serde_json::Value) -> bool {
    [
        "outer_x_px",
        "outer_y_px",
        "saved_scale_factor",
        "inner_w_pt",
        "inner_h_pt",
    ]
    .iter()
    .any(|key| value.get(*key).is_some())
}

/// v1（逻辑点坐标 + 逻辑宽高）→ v2：无 scale 信息，按 scale 1.0 迁移（位置可能在小数缩放
/// 显示器上偏移，但不会丢普通几何；首次保存后即写 v2）。
fn migrate_v1(value: serde_json::Value) -> Result<WindowState, serde_json::Error> {
    #[derive(Deserialize)]
    struct LegacyV1 {
        #[serde(default)]
        x: Option<f32>,
        #[serde(default)]
        y: Option<f32>,
        #[serde(default = "default_legacy_width")]
        width: f32,
        #[serde(default = "default_legacy_height")]
        height: f32,
        #[serde(default)]
        maximized: bool,
    }
    fn default_legacy_width() -> f32 {
        DEFAULT_WIDTH
    }
    fn default_legacy_height() -> f32 {
        DEFAULT_HEIGHT
    }
    let legacy: LegacyV1 = serde_json::from_value(value)?;
    Ok(WindowState {
        version: SCHEMA_VERSION,
        outer_x_px: legacy.x,
        outer_y_px: legacy.y,
        saved_scale_factor: 1.0,
        inner_w_pt: legacy.width,
        inner_h_pt: legacy.height,
        maximized: legacy.maximized,
        fullscreen: false,
    }
    .sanitized())
}

/// 把窗口居中到指定显示器（物理像素外框左上角；用于「恢复默认布局」/尺寸预设）。
///
/// 外框高按 [`TITLEBAR_HEIGHT_PX`] 计入（与 clamp 同口径）；窗口比显示器大时贴左上角，
/// 最终位置再经 [`clamp_position_to_monitors`] 夹取。
#[must_use]
pub fn centered_position_on_monitor(
    monitor: MonitorRect,
    inner_size_pt: (f32, f32),
    pixels_per_point: f32,
) -> (f32, f32) {
    let ppp = pixels_per_point.max(f32::EPSILON);
    let window_w_px = inner_size_pt.0 * ppp;
    let window_h_px = inner_size_pt.1 * ppp + TITLEBAR_HEIGHT_PX;
    let offset_x = ((monitor.width as f32 - window_w_px) * 0.5).max(0.0);
    let offset_y = ((monitor.height as f32 - window_h_px) * 0.5).max(0.0);
    (
        (monitor.x as f32 + offset_x).round(),
        (monitor.y as f32 + offset_y).round(),
    )
}

/// 把保存的物理位置 clamp 到显示器工作区（§4.3）：
///
/// 1. 找与窗口矩形交叠面积最大的显示器（无交叠时用主显示器/第一块）；
/// 2. 窗口（含标题栏）比显示器大时先让可移动范围为 0（位置贴显示器左上角）；
/// 3. 位置夹进 `[monitor.min, monitor.min + monitor.size - window.size]`。
#[must_use]
pub fn clamp_position_to_monitors(
    position_px: (f32, f32),
    inner_size_pt: (f32, f32),
    pixels_per_point: f32,
    monitors: &[MonitorRect],
    primary: Option<MonitorRect>,
) -> (f32, f32) {
    if monitors.is_empty() {
        return position_px;
    }
    let ppp = pixels_per_point.max(f32::EPSILON);
    let window_w_px = inner_size_pt.0 * ppp;
    let window_h_px = inner_size_pt.1 * ppp + TITLEBAR_HEIGHT_PX;
    let active = active_monitor(position_px, window_w_px, window_h_px, monitors)
        .or(primary)
        .unwrap_or(monitors[0]);
    let max_x = (active.width_px() - window_w_px).max(0.0);
    let max_y = (active.height_px() - window_h_px).max(0.0);
    let min_x = active.x as f32;
    let min_y = active.y as f32;
    (
        position_px.0.clamp(min_x, min_x + max_x),
        position_px.1.clamp(min_y, min_y + max_y),
    )
}

/// 与窗口矩形交叠面积最大的显示器；全部无交叠返回 `None`。
fn active_monitor(
    position_px: (f32, f32),
    window_w_px: f32,
    window_h_px: f32,
    monitors: &[MonitorRect],
) -> Option<MonitorRect> {
    let (left, top) = position_px;
    let right = left + window_w_px;
    let bottom = top + window_h_px;
    let mut best: Option<(MonitorRect, f32)> = None;
    for monitor in monitors {
        let monitor_left = monitor.x as f32;
        let monitor_top = monitor.y as f32;
        let monitor_right = monitor_left + monitor.width_px();
        let monitor_bottom = monitor_top + monitor.height_px();
        let overlap_w = (right.min(monitor_right) - left.max(monitor_left)).max(0.0);
        let overlap_h = (bottom.min(monitor_bottom) - top.max(monitor_top)).max(0.0);
        let area = overlap_w * overlap_h;
        if area <= 0.0 {
            continue;
        }
        if best.is_none_or(|(_, best_area)| area > best_area) {
            best = Some((*monitor, area));
        }
    }
    best.map(|(monitor, _)| monitor)
}

/// 窗口状态读写错误（不 panic；损坏/缺失由上层回默认值）。
#[derive(Debug)]
pub enum WindowStateError {
    /// 文件 IO 失败。
    Io(PathBuf, io::Error),
    /// JSON 解析/序列化失败。
    Json(serde_json::Error),
    /// 未知 schema 版本（回默认值）。
    UnsupportedVersion(u32),
}

impl std::fmt::Display for WindowStateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(path, error) => write!(f, "{}：{error}", path.display()),
            Self::Json(error) => write!(f, "窗口状态 JSON 无效：{error}"),
            Self::UnsupportedVersion(version) => write!(f, "未知窗口状态版本：{version}"),
        }
    }
}

impl std::error::Error for WindowStateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(_, error) => Some(error),
            Self::Json(error) => Some(error),
            Self::UnsupportedVersion(_) => None,
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut temp_name = path.file_name().map_or_else(
        || std::ffi::OsString::from(paths::WINDOW_STATE_FILE),
        Into::into,
    );
    temp_name.push(format!(".tmp-{}", std::process::id()));
    let temp_path = path.with_file_name(temp_name);

    std::fs::write(&temp_path, bytes)?;
    if let Err(error) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::TempDir;

    #[test]
    fn default_window_is_1100x720_centered() {
        let state = WindowState::default();
        assert_eq!(state.version, SCHEMA_VERSION);
        assert_eq!(state.inner_size_points(), (1100.0, 720.0));
        assert_eq!(state.outer_position_px(), None);
        assert!(!state.maximized);
        assert!(!state.fullscreen);
        assert_eq!(state.saved_scale_factor, 1.0);
    }

    #[test]
    fn size_presets_reset_geometry_flags_and_come_from_layout_tokens() {
        for (preset, expected) in [
            (crate::layout::WindowSizePreset::Default, (1100.0, 720.0)),
            (crate::layout::WindowSizePreset::Compact, (900.0, 600.0)),
        ] {
            let state = WindowState::for_size_preset(preset);
            assert_eq!(state.inner_size_points(), expected);
            assert_eq!(state.version, SCHEMA_VERSION);
            assert_eq!(state.outer_position_px(), None, "预设重置后由恢复流程居中");
            assert!(!state.maximized);
            assert!(!state.fullscreen);
        }
        let moved = WindowState::from_physical(10.0, 20.0, 1.25, 1200.0, 800.0)
            .with_flags(true, true)
            .with_position_px(30.0, 40.0, 1.5);
        assert_eq!(moved.inner_size_points(), (1200.0, 800.0));
        assert_eq!(moved.outer_position_px(), Some((30.0, 40.0)));
        assert_eq!(moved.saved_scale_factor, 1.5);
        assert!(moved.maximized && moved.fullscreen);
    }

    #[test]
    fn centered_position_accounts_for_titlebar_and_clamps_to_monitor() {
        let monitor = MonitorRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        // (1080 - 720 - 32) / 2 = 164；x = (1920 - 1100) / 2 = 410。
        assert_eq!(
            centered_position_on_monitor(monitor, (1100.0, 720.0), 1.0),
            (410.0, 164.0)
        );
        // 副屏偏移保留。
        let secondary = MonitorRect {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            centered_position_on_monitor(secondary, (900.0, 600.0), 1.0),
            (2430.0, 224.0)
        );
        // 窗口比显示器大（2× 缩放）→ 贴显示器左上角。
        assert_eq!(
            centered_position_on_monitor(monitor, (1100.0, 720.0), 2.0),
            (0.0, 0.0)
        );
    }

    #[test]
    fn json_roundtrip_keeps_physical_position_scale_and_points() {
        let state =
            WindowState::from_physical(120.0, 64.0, 1.25, 1280.0, 800.0).with_flags(true, false);
        let json = state.to_json().expect("序列化");
        let parsed = WindowState::from_json(&json).expect("反序列化");
        assert_eq!(parsed, state);

        // 关键字段名是外部契约（写盘格式，改动需同步 README/迁移）。
        assert!(json.contains("\"version\":2"), "{json}");
        assert!(json.contains("\"outer_x_px\":120.0"), "{json}");
        assert!(json.contains("\"outer_y_px\":64.0"), "{json}");
        assert!(json.contains("\"saved_scale_factor\":1.25"), "{json}");
        assert!(json.contains("\"inner_w_pt\":1280.0"), "{json}");
        assert!(json.contains("\"inner_h_pt\":800.0"), "{json}");
        assert!(json.contains("\"maximized\":true"), "{json}");
        assert!(json.contains("\"fullscreen\":false"), "{json}");
    }

    #[test]
    fn legacy_v1_file_is_migrated() {
        let legacy =
            r#"{"version":1,"x":100.0,"y":50.0,"width":1200.0,"height":800.0,"maximized":true}"#;
        let migrated = WindowState::from_json(legacy).expect("v1 迁移");
        assert_eq!(migrated.version, SCHEMA_VERSION);
        assert_eq!(migrated.outer_position_px(), Some((100.0, 50.0)));
        assert_eq!(migrated.inner_size_points(), (1200.0, 800.0));
        assert_eq!(migrated.saved_scale_factor, 1.0);
        assert!(migrated.maximized);
    }

    #[test]
    fn unknown_version_falls_back_to_default_on_load() {
        let dir = TempDir::new("window-future");
        let path = dir.path().join("window.json");
        std::fs::write(
            &path,
            br#"{"version":99,"inner_w_pt":1200.0,"inner_h_pt":800.0}"#,
        )
        .expect("写入未来版本");
        assert!(matches!(
            WindowState::load(&path),
            Err(WindowStateError::UnsupportedVersion(99))
        ));
        assert_eq!(WindowState::load_or_default(&path), WindowState::default());
    }

    #[test]
    fn save_and_load_file_roundtrip() {
        let dir = TempDir::new("window-state");
        let path = dir.path().join("nested").join("window.json");
        let state = WindowState::from_physical(-100.0, 40.0, 1.5, 1000.0, 700.0);
        state.save(&path).expect("保存");
        assert!(path.is_file(), "保存必须落盘（含父目录创建）");
        assert_eq!(WindowState::load(&path).expect("读取"), state);
        // 原子写：不得残留 .tmp 文件。
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().expect("父目录"))
            .expect("读目录")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "原子写不得残留临时文件");
    }

    #[test]
    fn missing_file_falls_back_to_default() {
        let dir = TempDir::new("window-missing");
        let path = dir.path().join("window.json");
        assert!(WindowState::load(&path).is_err());
        assert_eq!(WindowState::load_or_default(&path), WindowState::default());
    }

    #[test]
    fn corrupt_file_falls_back_to_default() {
        let dir = TempDir::new("window-corrupt");
        let path = dir.path().join("window.json");
        std::fs::write(&path, b"{ not json").expect("写入坏文件");
        assert!(WindowState::load(&path).is_err());
        assert_eq!(WindowState::load_or_default(&path), WindowState::default());
    }

    #[test]
    fn missing_fields_and_unknown_fields_are_tolerated() {
        let partial = WindowState::from_json(r#"{"inner_w_pt":1200.0,"inner_h_pt":800.0}"#)
            .expect("缺省字段");
        assert_eq!(partial.inner_size_points(), (1200.0, 800.0));
        assert_eq!(partial.outer_position_px(), None);
        assert!(!partial.maximized);
        assert_eq!(partial.version, SCHEMA_VERSION);

        let unknown = WindowState::from_json(
            r#"{"version":2,"inner_w_pt":1200.0,"inner_h_pt":800.0,"future":true}"#,
        )
        .expect("未知字段");
        assert_eq!(unknown.inner_size_points(), (1200.0, 800.0));
    }

    #[test]
    fn sanitized_clamps_min_size_scale_and_drops_invalid_position() {
        let state = WindowState {
            version: SCHEMA_VERSION,
            outer_x_px: Some(f32::INFINITY),
            outer_y_px: Some(f32::NAN),
            saved_scale_factor: 0.0,
            inner_w_pt: 100.0,
            inner_h_pt: f32::NAN,
            maximized: false,
            fullscreen: false,
        }
        .sanitized();
        assert_eq!(state.inner_w_pt, MIN_WIDTH);
        assert_eq!(state.inner_h_pt, DEFAULT_HEIGHT);
        assert_eq!(state.outer_position_px(), None);
        assert_eq!(state.saved_scale_factor, MIN_SCALE_FACTOR);
    }

    #[test]
    fn position_points_convert_physical_pixels_to_logical_units() {
        let state = WindowState::from_physical(1250.0, 640.0, 1.25, 1100.0, 720.0);
        // zoom=1.0, scale=1.25 → 逻辑点 = px / 1.25。
        assert_eq!(state.position_points(1.0), Some((1000.0, 512.0)));
        // egui zoom 2.0 时再除 2。
        assert_eq!(state.position_points(2.0), Some((500.0, 256.0)));
    }

    #[test]
    fn restore_position_is_unchanged_when_inside_a_monitor() {
        let monitors = [
            MonitorRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            MonitorRect {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        let clamped = clamp_position_to_monitors(
            (200.0, 100.0),
            (1100.0, 720.0),
            1.0,
            &monitors,
            Some(monitors[0]),
        );
        assert_eq!(clamped, (200.0, 100.0));

        // 副屏内也保持不变（多显示器不误移）。
        let on_secondary =
            clamp_position_to_monitors((2000.0, 100.0), (900.0, 600.0), 1.0, &monitors, None);
        assert_eq!(on_secondary, (2000.0, 100.0));
    }

    #[test]
    fn restore_position_is_clamped_onto_nearest_monitor() {
        let monitors = [MonitorRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }];
        // 部分出屏（右侧/下方）：夹回可用范围（含标题栏额外高度）。
        let clamped =
            clamp_position_to_monitors((1500.0, 900.0), (900.0, 600.0), 1.0, &monitors, None);
        assert_eq!(clamped, (1020.0, 448.0));

        // 窗口比显示器还大：允许范围归零 → 贴显示器左上角。
        let too_large =
            clamp_position_to_monitors((-500.0, -300.0), (3000.0, 2000.0), 1.0, &monitors, None);
        assert_eq!(too_large, (0.0, 0.0));
    }

    #[test]
    fn disconnected_monitor_position_falls_back_to_primary() {
        let monitors = [MonitorRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }];
        let primary = monitors[0];
        // 旧位置在已拔掉的 4K 副屏上（5000,300）：无交叠 → clamp 进主显示器
        // （x 夹到显示器右边界，y=300 本身在可用范围内，保持不变）。
        let clamped = clamp_position_to_monitors(
            (5000.0, 300.0),
            (900.0, 600.0),
            1.0,
            &monitors,
            Some(primary),
        );
        assert_eq!(clamped, (1020.0, 300.0));
    }

    #[test]
    fn no_monitor_information_keeps_saved_position() {
        let state = WindowState::from_physical(5000.0, 300.0, 1.0, 900.0, 600.0);
        assert_eq!(
            state.clamped_position_px(1.0, &[], None),
            Some((5000.0, 300.0))
        );
    }

    #[test]
    fn maximized_flags_keep_last_normal_geometry() {
        let normal = WindowState::from_physical(100.0, 60.0, 1.0, 1100.0, 720.0);
        let maximized = normal.clone().with_flags(true, false);
        assert_eq!(maximized.outer_position_px(), Some((100.0, 60.0)));
        assert_eq!(maximized.inner_size_points(), (1100.0, 720.0));
        assert!(maximized.maximized);
        assert!(!maximized.fullscreen);

        let restored =
            WindowState::from_json(&maximized.to_json().expect("序列化")).expect("反序列化");
        assert_eq!(restored, maximized);
    }
}
