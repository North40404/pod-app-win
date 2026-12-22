//! UI 偏好持久化：`settings.json` v3（`desktop/10-主题与可配置UI.md` §4.1/§4.2/§4.4；
//! v2 增 `session` 会话记录（task-91），v3 增 `auto_login` 启动自动登录开关（1.0.0-rc2））。
//!
//! # 定位
//!
//! UI 侧偏好（字号缩放 / 桌内通知 / 关窗行为 / 主题预设 / 启动自动登录 / 会话记录 / 会话列表宽度）与 core
//! 业务库解耦：写 `%APPDATA%\Pod\rust\settings.json`（`platform::app_state_dir()`，与
//! `window.json` 同目录，受限环境随 platform 路径一起回退 `%TEMP%\Pod\rust`）。
//!
//! `session` 只存**会话元数据**（账号/设备/服务器/昵称；账号 v2 无 username），供启动自动登录
//! 使用；设备私钥与 token 均不在此文件（私钥只经 DPAPI 加密落盘，token 只在内存 `SecretStore`）。
//! `auto_login` 只控制**启动时是否尝试自动登录**：关闭后仍保留 `session` 与设备密钥，
//! 启动直接到登录页，可手动登录（1.0.0-rc2）。
//!
//! # 不变量
//!
//! - **原子写**：先写 `settings.json.tmp-<pid>` 再 `rename`，进程被杀不会留下半截 JSON；
//! - **坏文件回退默认**：解析失败/版本未知 → 默认值 + 原文件备份为 `settings.json.bad-<ts>`，
//!   启动不因偏好损坏失败（`desktop/10` §4.3）；
//! - **版本兼容**：v1（无 `session`）/ v2（无 `auto_login`）按 v3 读取并迁移
//!   （不备份、不清空用户设置；v2 缺失的 `auto_login` 取默认 `true`，与 v2 行为一致）；
//! - **逐字段校验**（[`UiSettings::sanitize`]）：字号按 0.125 档量化并夹取 `[0.875, 1.5]`，
//!   会话列表宽度夹取 `[180, 360]`（非有限值回默认 260），未知主题预设回 `pod-dark`，
//!   会话记录关键字段缺失则丢弃（不尝试自动登录）；
//! - **未知字段容忍**：`serde(default)` + 不拒绝未知字段，向前兼容（新版本写的字段旧版本忽略）。
//!
//! 生效方式见设置页文案：字号/主题/通知/关窗行为/自动登录开关**热生效**（自动登录开关只影响
//! 下次启动的尝试）；窗口位置/尺寸/最大化仍由 `window.json` 管理（重启恢复），
//! 会话列表宽度随本文件持久化。

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::session::{self, SessionRecord};

/// 偏好文件名（`%APPDATA%\Pod\rust\settings.json`）。
pub const SETTINGS_FILE: &str = "settings.json";
/// schema 版本（未知版本 → 默认值 + 备份，不猜测迁移）。
pub const SETTINGS_VERSION: u32 = 3;
/// 兼容的 schema v2 文件（无 `auto_login`）：按 v3 读取并迁移（missing → 默认 `true`）。
pub const SETTINGS_VERSION_V2: u32 = 2;
/// 兼容的最旧 schema 版本：v1 文件（无 `session`）→ 按 v3 读取并迁移。
pub const SETTINGS_VERSION_V1: u32 = 1;
/// 唯一已实现的主题预设（`desktop/10` §3.8：`pod-dark` P2 首发；亮色/跟随系统后续）。
pub const DEFAULT_THEME_PRESET: &str = "pod-dark";
/// 设置页暴露的字号档（`desktop/10` §3.3：0.125 整数倍，默认 1.0）。
pub const FONT_SCALES: [f32; 4] = [0.875, 1.0, 1.125, 1.25];
/// 字号合法下限（UI 范围，`desktop/10` §3.3）。
pub const FONT_SCALE_MIN: f32 = 0.875;
/// 字号合法上限（UI 范围，`desktop/10` §3.3；S5 协议范围更宽，UI 只暴露到 125%）。
pub const FONT_SCALE_MAX: f32 = 1.5;
/// 字号档步长（S5 冻结：`font.scale.step = 0.125`）。
pub const FONT_SCALE_STEP: f32 = 0.125;

/// 关窗按钮行为（`desktop/01` §2.2/§2.8；默认隐藏到托盘，保持 SSE）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseBehavior {
    /// 隐藏到托盘（保留 SSE 收消息；托盘「退出 Pod」才真正退出）——默认。
    #[default]
    HideToTray,
    /// 关窗即退出（`desktop/01` §2.8 的「设置可改为关窗即退出」）。
    Quit,
}

impl CloseBehavior {
    /// 设置页显示名。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::HideToTray => "隐藏到托盘",
            Self::Quit => "退出程序",
        }
    }

    /// JSON 取值（与 `#[serde(rename_all = "snake_case")]` 一致，供设置页展示）。
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::HideToTray => "hide_to_tray",
            Self::Quit => "quit",
        }
    }
}

/// UI 偏好（`settings.json` v3；字段顺序 = 文件顺序）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    /// schema 版本（写入恒为 [`SETTINGS_VERSION`]）。
    pub version: u32,
    /// 字号缩放（0.875 / 1.0 / 1.125 / 1.25；默认 1.0 = 当前观感）。
    pub font_scale: f32,
    /// 桌内通知开关（窗口不可见/非当前会话时弹原生 toast，`desktop/01` §6.2）。
    pub notifications: bool,
    /// 关窗行为（默认隐藏到托盘）。
    pub close_behavior: CloseBehavior,
    /// 会话列表面板宽度（点；默认 260、可拖 180–360；缺字段按默认读取）。
    /// 窗口位置/尺寸/最大化仍在 `window.json`，这里只存 UI 分栏宽度。
    pub conversation_list_width: f32,
    /// 主题预设 id（1.0.0 只有 `pod-dark`）。
    pub theme_preset: String,
    /// **启动时自动登录**（1.0.0-rc2 新增；默认 `true`）。关闭后启动直接到登录页，
    /// 仍保留 `session` 与设备密钥，可手动登录（设备密钥挑战登录）。
    pub auto_login: bool,
    /// 上次成功登录的会话元数据（自动登录用；登出/忘记密钥时清除；不含 token/私钥）。
    pub session: Option<SessionRecord>,
    /// 本地设备名显示缓存（仅展示；权威在服务端）：`None` = 未存（显示 `Pod桌面端`），
    /// `Some("")` 原样显示空。只在登录成功同步当前设备名 / 重命名成功 / 清空本机数据时变化，
    /// **不做 trim/长度校验**（普通 trust/手动刷新不得覆盖）。
    #[serde(default)]
    pub device_name: Option<String>,
    /// 聊天页 U2/U3 性能诊断浮层（排障用；debug 默认开、release 默认关，可在设置→诊断切换）。
    pub diagnostics_hud: bool,
    /// 设置→诊断「启用手动刷新功能」（默认关）。关闭时隐藏会话页与联系人页的「刷新」入口；
    /// 只控制手动按钮，SSE / 15 秒兜底同步与联系人自动加载不受影响。
    pub manual_refresh_enabled: bool,
    /// 附件下载/保存目录（`None` = 默认 `%USERPROFILE%\Downloads\Pod`；设置→文件与缓存可改）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_dir: Option<String>,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            font_scale: 1.0,
            notifications: true,
            close_behavior: CloseBehavior::default(),
            conversation_list_width: crate::layout::CONVERSATION_LIST_WIDTH_DEFAULT,
            theme_preset: DEFAULT_THEME_PRESET.to_owned(),
            auto_login: true,
            session: None,
            device_name: None,
            diagnostics_hud: cfg!(debug_assertions),
            manual_refresh_enabled: false,
            download_dir: None,
        }
    }
}

impl UiSettings {
    /// 逐字段校验（越界夹取 + 量化，不整份丢弃；`desktop/10` §4.3）。
    pub fn sanitize(&mut self) {
        self.version = SETTINGS_VERSION;
        self.font_scale = quantize_font_scale(self.font_scale);
        self.conversation_list_width =
            crate::layout::sanitize_conversation_list_width(self.conversation_list_width);
        if self.theme_preset != DEFAULT_THEME_PRESET {
            self.theme_preset = DEFAULT_THEME_PRESET.to_owned();
        }
        // 会话记录：去空白；关键字段缺失（账号/设备/服务器）→ 丢弃（不自动登录）。
        self.session = session::sanitize_session(self.session.take());
        // `device_name` 是原样显示缓存（含用户手改的空串）：不清洗/不校验，保持原值。
        self.download_dir = self
            .download_dir
            .take()
            .map(|dir| dir.trim().to_owned())
            .filter(|dir| !dir.is_empty());
    }

    /// 启动时是否允许尝试自动登录（总开关；会话记录是否存在由调用方判断）。
    #[must_use]
    pub const fn auto_login_enabled(&self) -> bool {
        self.auto_login
    }

    /// 当前字号在 [`FONT_SCALES`] 里的档位下标（非整档时返回 `None`）。
    #[must_use]
    pub fn font_scale_index(&self) -> Option<usize> {
        FONT_SCALES
            .iter()
            .position(|scale| (scale - self.font_scale).abs() <= f32::EPSILON)
    }
}

/// 字号量化：非有限值 → 1.0；按 0.125 四舍五入并夹取 `[0.875, 1.5]`（`desktop/10` §3.3）。
#[must_use]
pub fn quantize_font_scale(value: f32) -> f32 {
    if !value.is_finite() {
        return 1.0;
    }
    let stepped = (value / FONT_SCALE_STEP).round() * FONT_SCALE_STEP;
    // 浮点乘法会带来 1.1250001 之类的尾巴：再按 1/8 的整数刻度收敛。
    let eighths = (stepped * 8.0).round() / 8.0;
    eighths.clamp(FONT_SCALE_MIN, FONT_SCALE_MAX)
}

/// 字号档显示文案（`87.5%` / `100%` / `112.5%` / `125%`）。
#[must_use]
pub fn font_scale_label(scale: f32) -> String {
    let percent = scale * 100.0;
    if (percent - percent.round()).abs() <= 0.01 {
        format!("{:.0}%", percent)
    } else {
        format!("{percent:.1}%")
    }
}

/// 读取结果（设置页/日志展示用；不影响启动）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsOutcome {
    /// 文件不存在：使用默认值（不写盘，直到首次修改）。
    Missing,
    /// 读取并按 [`UiSettings::sanitize`] 校正后使用。
    Loaded,
    /// 解析失败/读取失败：默认值 + （尽力）备份坏文件。
    Corrupt {
        /// 备份路径（备份失败为 `None`）。
        backup: Option<PathBuf>,
        /// 可读原因。
        reason: String,
    },
    /// 版本未知：默认值 + 备份（不猜测迁移）。
    UnsupportedVersion {
        /// 文件里的 `version`。
        found: u32,
        /// 备份路径（备份失败为 `None`）。
        backup: Option<PathBuf>,
    },
}

impl SettingsOutcome {
    /// 一行状态说明（设置页「关于」+ 日志）。
    #[must_use]
    pub fn note(&self) -> String {
        match self {
            Self::Missing => "settings.json 不存在：使用默认偏好（首次修改后落盘）".to_owned(),
            Self::Loaded => "settings.json 已载入".to_owned(),
            Self::Corrupt { backup, reason } => backup.as_ref().map_or_else(
                || format!("settings.json 无法读取（{reason}）：已回退默认偏好"),
                |backup| {
                    format!(
                        "settings.json 损坏（{reason}）：已回退默认偏好，原文件备份为 {}",
                        backup.display()
                    )
                },
            ),
            Self::UnsupportedVersion { found, backup } => backup.as_ref().map_or_else(
                || format!("settings.json 版本 {found} 未知：已回退默认偏好"),
                |backup| {
                    format!(
                        "settings.json 版本 {found} 未知：已回退默认偏好，原文件备份为 {}",
                        backup.display()
                    )
                },
            ),
        }
    }
}

/// `<state_dir>/settings.json`（`state_dir` 由宿主注入 `platform::app_state_dir()`）。
#[must_use]
pub fn settings_path_in(state_dir: &Path) -> PathBuf {
    state_dir.join(SETTINGS_FILE)
}

/// 读取偏好：任何失败都回退默认值（**不**向上抛错，启动不因偏好损坏失败）。
///
/// 规则（`desktop/10` §4.3）：
/// - 不存在 → [`SettingsOutcome::Missing`]（不写盘）；
/// - IO 失败/JSON 坏 → 默认 + 备份 `*.bad-<ts>`；
/// - `version` 未知（∉ {v3, v2, v1}）→ 默认 + 备份；
/// - v1（无 `session`）/ v2（无 `auto_login`）→ 迁移为 v3 读取（保留用户偏好，不备份；
///   v2 缺失的 `auto_login` 由 `serde(default)` 取默认 `true`）；
/// - 其余 → [`UiSettings::sanitize`] 后使用。
#[must_use]
pub fn load_from(path: &Path) -> (UiSettings, SettingsOutcome) {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (UiSettings::default(), SettingsOutcome::Missing);
        }
        Err(error) => {
            let reason = format!("读取失败：{error}");
            return (
                UiSettings::default(),
                SettingsOutcome::Corrupt {
                    backup: None,
                    reason,
                },
            );
        }
    };
    let parsed: UiSettings = match serde_json::from_slice(&bytes) {
        Ok(settings) => settings,
        Err(error) => {
            let reason = format!("JSON 解析失败：{error}");
            let backup = backup_bad_file(path);
            return (
                UiSettings::default(),
                SettingsOutcome::Corrupt { backup, reason },
            );
        }
    };
    if !matches!(
        parsed.version,
        SETTINGS_VERSION | SETTINGS_VERSION_V2 | SETTINGS_VERSION_V1
    ) {
        let backup = backup_bad_file(path);
        return (
            UiSettings::default(),
            SettingsOutcome::UnsupportedVersion {
                found: parsed.version,
                backup,
            },
        );
    }
    // v1/v2 → v3：`#[serde(default)]` 已把缺失字段补为默认（`session` → None、
    // `auto_login` → true，与 v2 行为一致）；`sanitize` 统一写回 `version = 3`，
    // 下一次保存即完成迁移（不备份、不丢用户设置）。
    let mut settings = parsed;
    settings.sanitize();
    (settings, SettingsOutcome::Loaded)
}

/// 原子写偏好（父目录自动创建；先写 `*.tmp-<pid>` 再 rename）。
///
/// 返回可读错误（只读目录/磁盘满等）：调用方只记日志 + 设置页提示，不回滚内存状态
/// （用户可继续用本次运行，重启丢变更，`desktop/10` §4.4）。
pub fn save_to(path: &Path, settings: &UiSettings) -> Result<(), String> {
    let mut settings = settings.clone();
    settings.sanitize();
    let json = serde_json::to_vec_pretty(&settings)
        .map_err(|error| format!("序列化 preferences 失败：{error}"))?;
    write_atomic(path, &json).map_err(|error| format!("写入 {} 失败：{error}", path.display()))
}

/// 原子写文件（与 `platform/window_state.rs` 同模式：临时文件 + rename）。
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut temp_name = path
        .file_name()
        .map_or_else(|| std::ffi::OsString::from(SETTINGS_FILE), Into::into);
    temp_name.push(format!(".tmp-{}", std::process::id()));
    let temp_path = path.with_file_name(temp_name);
    std::fs::write(&temp_path, bytes)?;
    if let Err(error) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

/// 尽力备份坏文件为 `<path>.bad-<unix_ms>`；失败返回 `None`（不阻断启动）。
fn backup_bad_file(path: &Path) -> Option<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_millis());
    let mut backup_name = path.file_name()?.to_os_string();
    backup_name.push(format!(".bad-{stamp}"));
    let backup = path.with_file_name(backup_name);
    std::fs::copy(path, &backup).ok().map(|_| backup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::TempDir;

    fn roundtrip_dir() -> (TempDir, PathBuf) {
        let dir = TempDir::new("ui-prefs");
        let path = settings_path_in(dir.path());
        (dir, path)
    }

    #[test]
    fn defaults_match_desktop_10_schema() {
        let settings = UiSettings::default();
        assert_eq!(settings.version, 3);
        assert!((settings.font_scale - 1.0).abs() <= f32::EPSILON);
        assert!(settings.notifications);
        assert_eq!(settings.close_behavior, CloseBehavior::HideToTray);
        assert_eq!(settings.conversation_list_width, 260.0);
        assert_eq!(settings.theme_preset, DEFAULT_THEME_PRESET);
        assert!(
            settings.auto_login,
            "v3 默认开启自动登录（与 v1/v2 行为一致）"
        );
        assert!(settings.auto_login_enabled());
        assert_eq!(settings.session, None, "首次启动不保存会话（不自动登录）");
        assert_eq!(
            settings.device_name, None,
            "未存设备名缓存 → 展示层回退 Pod桌面端"
        );
        assert_eq!(
            settings.diagnostics_hud,
            cfg!(debug_assertions),
            "调试版默认显示诊断浮层，正式版默认关闭（设置→诊断可切换）"
        );
        assert!(
            !settings.manual_refresh_enabled,
            "手动刷新入口必须默认隐藏（设置→诊断可按需开启）"
        );
        assert_eq!(settings.font_scale_index(), Some(1));
        // JSON 字段名是冻结的 snake_case（settings.json v3 = v2 + auto_login）。
        let json = serde_json::to_value(&settings).expect("序列化");
        assert_eq!(json["version"], 3);
        assert_eq!(json["font_scale"], 1.0);
        assert_eq!(json["notifications"], true);
        assert_eq!(json["close_behavior"], "hide_to_tray");
        assert_eq!(json["conversation_list_width"], 260.0);
        assert_eq!(json["theme_preset"], "pod-dark");
        assert_eq!(json["auto_login"], true);
        assert!(json["session"].is_null());
        assert!(json["device_name"].is_null());
        assert_eq!(json["diagnostics_hud"], cfg!(debug_assertions));
        assert_eq!(json["manual_refresh_enabled"], false);
    }

    #[test]
    fn save_load_roundtrip_preserves_every_field_including_session() {
        let (_dir, path) = roundtrip_dir();
        let session = crate::session::SessionRecord::from_fields(
            "acc0000000001",
            "d1",
            "http://127.0.0.1:8800",
            "新用户",
            "data:image/png;base64,AAAA",
        );
        let settings = UiSettings {
            font_scale: 1.125,
            notifications: false,
            close_behavior: CloseBehavior::Quit,
            auto_login: false,
            session: Some(session.clone()),
            device_name: Some("自定义桌面".to_owned()),
            ..UiSettings::default()
        };
        save_to(&path, &settings).expect("写入");
        assert!(path.is_file(), "应当写到 <dir>/settings.json");
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("读文件")).expect("JSON");
        assert_eq!(raw["version"], 3);
        assert_eq!(raw["auto_login"], false, "自动登录开关必须持久化");
        assert_eq!(raw["session"]["account_id"], "acc0000000001");
        assert_eq!(raw["session"]["device_id"], "d1");
        assert!(
            raw["session"].get("device_name").is_none(),
            "会话记录不再保存 device_name（显示缓存独立）"
        );
        assert_eq!(raw["session"]["server_url"], "http://127.0.0.1:8800");
        assert_eq!(raw["session"]["nickname"], "新用户");
        assert_eq!(
            raw["session"]["avatar"], "data:image/png;base64,AAAA",
            "avatar 随 session 持久化"
        );
        assert_eq!(raw["device_name"], "自定义桌面", "设备名显示缓存独立持久化");
        // 账号 v2：settings.json 里不再有 username 字段。
        assert!(
            raw["session"].get("username").is_none(),
            "会话记录不得再写 username：{}",
            raw["session"]
        );
        // 会话记录不得包含 token / 私钥字段。
        let session_json = raw["session"].as_object().expect("session 对象");
        assert!(!session_json.contains_key("token"));
        assert!(!session_json.contains_key("seed"));
        assert!(!session_json.contains_key("private_key"));

        let (loaded, outcome) = load_from(&path);
        assert_eq!(outcome, SettingsOutcome::Loaded);
        assert_eq!(loaded, settings);
        assert_eq!(loaded.session, Some(session));
        // 原子写不得残留 .tmp 文件。
        let leftovers: Vec<String> = std::fs::read_dir(path.parent().expect("父目录"))
            .expect("读目录")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件：{leftovers:?}");
    }

    #[test]
    fn missing_file_falls_back_to_defaults_without_writing() {
        let (_dir, path) = roundtrip_dir();
        let (settings, outcome) = load_from(&path);
        assert_eq!(outcome, SettingsOutcome::Missing);
        assert_eq!(settings, UiSettings::default());
        assert!(!path.exists(), "读取缺失文件不得顺手写盘");
        assert!(outcome.note().contains("默认"));
    }

    #[test]
    fn corrupt_json_falls_back_and_backs_up() {
        let (_dir, path) = roundtrip_dir();
        std::fs::write(&path, b"{ this is not json ").expect("写坏文件");
        let (settings, outcome) = load_from(&path);
        assert_eq!(settings, UiSettings::default());
        let SettingsOutcome::Corrupt { backup, reason } = outcome else {
            panic!("坏 JSON 必须回退默认");
        };
        assert!(reason.contains("JSON"));
        let backup = backup.expect("坏文件应有备份");
        assert!(backup.is_file(), "备份文件应存在：{}", backup.display());
        let name = backup
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        assert!(name.starts_with("settings.json.bad-"), "备份名：{name}");
        // 原文件保留（不销毁用户数据），下次保存会被正常覆盖。
        assert!(path.is_file());
    }

    #[test]
    fn unknown_version_falls_back_and_backs_up() {
        let (_dir, path) = roundtrip_dir();
        std::fs::write(
            &path,
            br#"{"version": 99, "font_scale": 1.25, "notifications": false, "close_behavior": "quit", "theme_preset": "custom/x"}"#,
        )
        .expect("写未知版本文件");
        let (settings, outcome) = load_from(&path);
        assert_eq!(settings, UiSettings::default(), "未知版本不猜测迁移");
        match outcome {
            SettingsOutcome::UnsupportedVersion { found, backup } => {
                assert_eq!(found, 99);
                assert!(backup.is_some_and(|path| path.is_file()));
            }
            other => panic!("期望 UnsupportedVersion，实际 {other:?}"),
        }
    }

    #[test]
    fn version_1_file_is_migrated_without_backup_or_data_loss() {
        let (_dir, path) = roundtrip_dir();
        // 旧版本（v1）真实格式：无 `session` 字段、version=1。
        std::fs::write(
            &path,
            br#"{"version": 1, "font_scale": 1.25, "notifications": false, "close_behavior": "quit", "theme_preset": "pod-dark"}"#,
        )
        .expect("写 v1 文件");
        let (settings, outcome) = load_from(&path);
        assert_eq!(
            outcome,
            SettingsOutcome::Loaded,
            "v1 必须兼容读取，不能回退默认"
        );
        assert!((settings.font_scale - 1.25).abs() <= f32::EPSILON);
        assert!(!settings.notifications);
        assert_eq!(settings.close_behavior, CloseBehavior::Quit);
        assert_eq!(settings.session, None, "v1 无会话记录 → 不自动登录");
        assert!(settings.auto_login, "v1 无 auto_login → 迁移默认开启");
        assert_eq!(settings.version, SETTINGS_VERSION, "读入即迁移为 v3");

        // 迁移结果写回后仍是合法 v3；原文件没有被备份（不是「坏文件」）。
        save_to(&path, &settings).expect("写回 v3");
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("读文件")).expect("JSON");
        assert_eq!(raw["version"], 3);
        assert_eq!(raw["auto_login"], true);
        let backups = std::fs::read_dir(path.parent().expect("父目录"))
            .expect("读目录")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".bad-"))
            .count();
        assert_eq!(backups, 0, "v1 迁移不是坏文件，不应产生备份");
    }

    #[test]
    fn version_2_file_is_migrated_with_auto_login_default_true() {
        let (_dir, path) = roundtrip_dir();
        // v2 真实格式：有 session、无 auto_login；迁移后必须保留全部 v2 设置。
        std::fs::write(
            &path,
            r#"{"version": 2, "font_scale": 1.125, "notifications": false, "close_behavior": "quit",
                 "theme_preset": "pod-dark",
                 "session": {"account_id": "acc0000000001", "device_id": "d1", "device_name": "Windows 桌面",
                             "server_url": "http://127.0.0.1:8800", "nickname": "新用户"}}"#,
        )
        .expect("写 v2 文件");
        let (settings, outcome) = load_from(&path);
        assert_eq!(outcome, SettingsOutcome::Loaded, "v2 必须兼容读取");
        assert_eq!(settings.version, SETTINGS_VERSION, "v2 → v3 迁移");
        assert!((settings.font_scale - 1.125).abs() <= f32::EPSILON);
        assert!(!settings.notifications);
        assert_eq!(settings.close_behavior, CloseBehavior::Quit);
        assert!(
            settings.auto_login,
            "v2 无 auto_login → 默认 true（不改变 v2 的自动登录行为）"
        );
        let session = settings.session.as_ref().expect("v2 会话记录保留");
        assert_eq!(session.account_id, "acc0000000001");
        assert_eq!(session.nickname, "新用户");
        assert_eq!(
            settings.device_name, None,
            "旧 session.device_name 只被忽略，不得当作新的显示缓存"
        );
        // 写回后是 v3，且 auto_login 落盘。
        save_to(&path, &settings).expect("写回 v3");
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("读文件")).expect("JSON");
        assert_eq!(raw["version"], 3);
        assert_eq!(raw["auto_login"], true);
    }

    #[test]
    fn conversation_list_width_roundtrips_clamps_and_defaults_when_missing() {
        let (_dir, path) = roundtrip_dir();
        for width in [180.0, 312.5, 360.0] {
            let settings = UiSettings {
                conversation_list_width: width,
                ..UiSettings::default()
            };
            save_to(&path, &settings).expect("写入");
            let (loaded, outcome) = load_from(&path);
            assert_eq!(outcome, SettingsOutcome::Loaded);
            assert_eq!(loaded.conversation_list_width, width);
        }
        // 旧 settings.json 没有该字段：按默认 260 读取，不破坏其它偏好。
        let legacy: UiSettings =
            serde_json::from_str(r#"{"version":3,"font_scale":1.125,"notifications":false}"#)
                .expect("旧 settings.json 缺少布局字段应可读取");
        assert_eq!(legacy.conversation_list_width, 260.0);
        assert!((legacy.font_scale - 1.125).abs() <= f32::EPSILON);
        // 越界/坏值在 sanitize（读盘与写盘共用）校正到可拖范围。
        for (raw, expected) in [
            (1.0, 180.0),
            (9999.0, 360.0),
            (f32::NAN, 260.0),
            (f32::INFINITY, 260.0),
        ] {
            let mut settings = UiSettings {
                conversation_list_width: raw,
                ..UiSettings::default()
            };
            settings.sanitize();
            assert_eq!(settings.conversation_list_width, expected, "raw={raw}");
        }
    }

    #[test]
    fn auto_login_switch_roundtrips_both_values() {
        let (_dir, path) = roundtrip_dir();
        for enabled in [false, true] {
            let settings = UiSettings {
                auto_login: enabled,
                ..UiSettings::default()
            };
            save_to(&path, &settings).expect("写入");
            let (loaded, outcome) = load_from(&path);
            assert_eq!(outcome, SettingsOutcome::Loaded);
            assert_eq!(
                loaded.auto_login, enabled,
                "auto_login={enabled} 必须原样回环"
            );
            assert_eq!(loaded.auto_login_enabled(), enabled);
        }
    }

    #[test]
    fn diagnostics_hud_roundtrips_both_values() {
        let (_dir, path) = roundtrip_dir();
        for enabled in [false, true] {
            let settings = UiSettings {
                diagnostics_hud: enabled,
                ..UiSettings::default()
            };
            save_to(&path, &settings).expect("写入");
            let (loaded, outcome) = load_from(&path);
            assert_eq!(outcome, SettingsOutcome::Loaded);
            assert_eq!(loaded.diagnostics_hud, enabled);
        }
    }

    #[test]
    fn manual_refresh_enabled_roundtrips_both_values_and_missing_defaults_false() {
        let (_dir, path) = roundtrip_dir();
        for enabled in [false, true] {
            let settings = UiSettings {
                manual_refresh_enabled: enabled,
                ..UiSettings::default()
            };
            save_to(&path, &settings).expect("写入");
            let (loaded, outcome) = load_from(&path);
            assert_eq!(outcome, SettingsOutcome::Loaded);
            assert_eq!(loaded.manual_refresh_enabled, enabled);
        }
        // 旧 settings.json 没有该字段：按默认关闭读取（不会把刷新入口暴露出来）。
        let legacy: UiSettings =
            serde_json::from_str(r#"{"version":3}"#).expect("旧 settings.json 缺少新字段应可读取");
        assert!(!legacy.manual_refresh_enabled);
    }

    /// 设备名显示缓存：None/空串/带空白/普通值均原样回环，`sanitize` 不清洗不校验。
    #[test]
    fn device_name_cache_roundtrips_verbatim_and_survives_sanitize() {
        let (_dir, path) = roundtrip_dir();
        for cache in [
            None,
            Some(String::new()),
            Some("  前后空白  ".to_owned()),
            Some("我的桌面 🖥️".to_owned()),
            Some("x".repeat(100)),
        ] {
            let settings = UiSettings {
                device_name: cache.clone(),
                ..UiSettings::default()
            };
            let mut sanitized = settings.clone();
            sanitized.sanitize();
            assert_eq!(
                sanitized.device_name, cache,
                "sanitize 必须保持设备名缓存原样（含空串/超长/空白）"
            );
            save_to(&path, &settings).expect("写入");
            let (loaded, outcome) = load_from(&path);
            assert_eq!(outcome, SettingsOutcome::Loaded);
            assert_eq!(loaded.device_name, cache);
        }
        // 旧版本的 session.device_name 被忽略（不会迁移成显示缓存）。
        let legacy: UiSettings = serde_json::from_str(
            r#"{"version":3,"session":{"account_id":"acc0000000001","device_id":"d1","device_name":"Windows 桌面","server_url":"http://127.0.0.1:8800","nickname":"新用户"}}"#,
        )
        .expect("旧 session 格式兼容");
        assert_eq!(legacy.device_name, None);
        assert_eq!(
            legacy.session.expect("会话记录仍有效").account_id,
            "acc0000000001"
        );
    }

    #[test]
    fn incomplete_session_is_dropped_by_sanitize() {
        let (_dir, path) = roundtrip_dir();
        std::fs::write(
            &path,
            br#"{"version": 2, "session": {"account_id": "acc0000000001", "server_url": "http://127.0.0.1:8800"}}"#,
        )
        .expect("写不完整会话");
        let (settings, outcome) = load_from(&path);
        assert_eq!(outcome, SettingsOutcome::Loaded);
        assert_eq!(
            settings.session, None,
            "缺 device_id 的会话记录必须丢弃（不自动登录）"
        );
    }

    #[test]
    fn sanitize_quantizes_and_clamps_font_scale() {
        for (raw, expected) in [
            (1.0, 1.0),
            (0.875, 0.875),
            (1.125, 1.125),
            (1.25, 1.25),
            (0.9, 0.875),
            (1.24, 1.25),
            (2.0, FONT_SCALE_MAX),
            (0.1, FONT_SCALE_MIN),
            (f32::NAN, 1.0),
            (f32::INFINITY, 1.0),
            (0.0, FONT_SCALE_MIN),
        ] {
            let mut settings = UiSettings {
                font_scale: raw,
                ..UiSettings::default()
            };
            settings.sanitize();
            assert!(
                (settings.font_scale - expected).abs() <= f32::EPSILON,
                "font_scale {raw} → {}，期望 {expected}",
                settings.font_scale
            );
            settings.sanitize();
        }
        // 未知主题预设回 pod-dark；非法关窗行为由 serde 拒绝（不会走到这里）。
        let mut settings = UiSettings {
            theme_preset: "pod-light".to_owned(),
            ..UiSettings::default()
        };
        settings.sanitize();
        assert_eq!(settings.theme_preset, DEFAULT_THEME_PRESET);
    }

    #[test]
    fn missing_fields_take_defaults() {
        let (_dir, path) = roundtrip_dir();
        // 只写字体缩放：其余字段走 serde(default)，并保留用户设置的字号。
        std::fs::write(&path, br#"{"font_scale": 1.25}"#).expect("写最小文件");
        let (settings, outcome) = load_from(&path);
        assert_eq!(outcome, SettingsOutcome::Loaded);
        assert!((settings.font_scale - 1.25).abs() <= f32::EPSILON);
        assert_eq!(settings.close_behavior, CloseBehavior::HideToTray);
        assert!(settings.notifications);
        assert_eq!(settings.version, SETTINGS_VERSION);
    }

    #[test]
    fn font_scale_labels_cover_the_four_ui_steps() {
        assert_eq!(
            FONT_SCALES.map(font_scale_label),
            ["87.5%", "100%", "112.5%", "125%"]
        );
        assert_eq!(FONT_SCALES.map(quantize_font_scale), FONT_SCALES);
        for scale in FONT_SCALES {
            let mut settings = UiSettings {
                font_scale: scale,
                ..UiSettings::default()
            };
            settings.sanitize();
            assert_eq!(settings.font_scale, scale, "四档必须幂等");
            assert!(settings.font_scale_index().is_some());
        }
    }

    #[test]
    fn close_behavior_serializes_both_values() {
        for (behavior, wire) in [
            (CloseBehavior::HideToTray, "hide_to_tray"),
            (CloseBehavior::Quit, "quit"),
        ] {
            assert_eq!(
                serde_json::to_string(&behavior).expect("序列化"),
                format!("\"{wire}\"")
            );
            assert_eq!(behavior.key(), wire);
            assert!(!behavior.label().is_empty());
        }
    }

    #[test]
    fn settings_path_is_under_injected_state_dir() {
        // `settings_path_in` 的入参是**状态目录**（宿主传 `platform::app_state_dir()`，
        // 即 `%APPDATA%\Pod\rust`），与 `window.json` 同目录。
        let state_dir = Path::new(r"C:\Users\tester\AppData\Roaming\Pod\rust");
        assert_eq!(
            settings_path_in(state_dir),
            state_dir.join("settings.json"),
            "偏好文件必须是 <状态目录>\\settings.json（%APPDATA%\\Pod\\rust\\settings.json）"
        );
        assert!(
            settings_path_in(state_dir)
                .ends_with(Path::new("Pod").join("rust").join("settings.json"))
        );
    }
}
