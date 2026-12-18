//! 平台路径约定（`desktop/01` §2.3/§2.5；P2-G 受限环境降级）：
//!
//! - **UI 偏好**（窗口状态）放 `%APPDATA%\Pod\rust`（Roaming，跟随用户配置）；
//! - **单实例唤醒队列/日志**放 `%LOCALAPPDATA%\Pod\rust`（瞬时 IPC/诊断，不漫游：域环境
//!   Roaming 会跨机同步，把别的机器的唤醒文件带过来，`06-平台集成参考` §3.2）；
//! - **受限环境回退**：状态根目录创建失败（沙箱/只读用户目录/无 Known Folder 权限）时，
//!   自动回退 `%TEMP%\Pod\rust` 并记日志；回退路径固定（同一用户多次启动一致），保证单实例
//!   唤醒队列与窗口状态仍可用（P2-G「路径降级」）；
//! - 诊断/测试可用 `POD_STATE_DIR` 覆盖两者根目录（沙箱/CI 无 `%APPDATA%` 写权限时用）。
//!
//! `directories::BaseDirs`（Known Folder API）优先，其次环境变量，最后系统临时目录；
//! 不读当前工作目录，避免随启动位置漂移。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// 应用目录名：`%APPDATA%\Pod` / `%LOCALAPPDATA%\Pod`。
pub const APP_DIR_NAME: &str = "Pod";
/// Rust 桌面端偏好子目录：`<base>\Pod\rust`。
pub const RUST_SUBDIR: &str = "rust";
/// 窗口状态文件名：`%APPDATA%\Pod\rust\window.json`。
pub const WINDOW_STATE_FILE: &str = "window.json";
/// 单实例唤醒子目录：`%LOCALAPPDATA%\Pod\rust\instance`。
pub const INSTANCE_SUBDIR: &str = "instance";
/// 诊断/测试用状态根目录覆盖（同时覆盖 Roaming 偏好与 Local 瞬时 IPC 的根）。
pub const STATE_DIR_ENV: &str = "POD_STATE_DIR";

/// 进程内缓存：偏好/本地状态目录只解析（含创建+回退判断）一次。
static APP_STATE_DIR: OnceLock<PathBuf> = OnceLock::new();
static LOCAL_STATE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 系统配置根目录（Roaming）：Windows 为 `%APPDATA%`（**不创建目录**，纯解析）。
pub fn roaming_base_dir() -> PathBuf {
    if let Some(base) = state_dir_override() {
        return base;
    }
    if let Some(base) = directories::BaseDirs::new() {
        return base.config_dir().to_path_buf();
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata);
    }
    super::log_warn("无法解析 %APPDATA%，平台偏好退回系统临时目录");
    std::env::temp_dir()
}

/// 本地数据根目录（Local）：Windows 为 `%LOCALAPPDATA%`（`BaseDirs::data_local_dir`；不创建）。
pub fn local_base_dir() -> PathBuf {
    if let Some(base) = state_dir_override() {
        return base;
    }
    if let Some(base) = directories::BaseDirs::new() {
        return base.data_local_dir().to_path_buf();
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local_app_data);
    }
    super::log_warn("无法解析 %LOCALAPPDATA%，瞬时 IPC 退回系统临时目录");
    std::env::temp_dir()
}

/// 受限环境稳定回退根目录：`%TEMP%\Pod\rust`（与 [`crate::logging`] 的回退根一致）。
///
/// 只在「首选状态目录创建失败」时使用；`%TEMP%` 按用户隔离，同一用户多次启动路径一致，
/// 不会随启动目录/版本变化。
#[must_use]
pub fn temp_fallback_state_dir() -> PathBuf {
    std::env::temp_dir().join(APP_DIR_NAME).join(RUST_SUBDIR)
}

/// `POD_STATE_DIR` 覆盖（空值忽略；仅诊断/测试用）。
fn state_dir_override() -> Option<PathBuf> {
    std::env::var_os(STATE_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// `%APPDATA%\Pod\rust`；创建失败自动回退 [`temp_fallback_state_dir`]（记一次日志）。
///
/// 结果在进程内缓存：同一路径多次调用（窗口状态/图标/AUMID）不重复创建目录、也不重复告警。
pub fn app_state_dir() -> PathBuf {
    APP_STATE_DIR
        .get_or_init(|| resolve_state_dir(app_state_dir_in(&roaming_base_dir()), "偏好状态目录"))
        .clone()
}

/// 注入 base 的 `<base>\Pod\rust`（测试/多环境用；Roaming 偏好）。
pub fn app_state_dir_in(base: &Path) -> PathBuf {
    base.join(APP_DIR_NAME).join(RUST_SUBDIR)
}

/// `%LOCALAPPDATA%\Pod\rust`；创建失败自动回退 [`temp_fallback_state_dir`]（记日志）。
pub fn data_local_state_dir() -> PathBuf {
    resolve_state_dir(data_local_state_dir_in(&local_base_dir()), "本地状态目录")
}

/// 注入 base 的 `<base>\Pod\rust`（测试/多环境用；Local 瞬时 IPC）。
pub fn data_local_state_dir_in(base: &Path) -> PathBuf {
    base.join(APP_DIR_NAME).join(RUST_SUBDIR)
}

/// `%APPDATA%\Pod\rust\window.json`（目录创建失败时随之回退 `%TEMP%`）。
pub fn window_state_path() -> PathBuf {
    app_state_dir().join(WINDOW_STATE_FILE)
}

/// 注入 base 的 `<base>\Pod\rust\window.json`（测试/多环境用）。
pub fn window_state_path_in(base: &Path) -> PathBuf {
    app_state_dir_in(base).join(WINDOW_STATE_FILE)
}

/// 单实例唤醒目录：`%LOCALAPPDATA%\Pod\rust\instance\<app_id 稳定指纹>`。
pub fn instance_dir(app_id: &str) -> PathBuf {
    data_local_state_dir()
        .join(INSTANCE_SUBDIR)
        .join(stable_key(app_id))
}

/// 注入 base 的单实例唤醒目录（测试/多环境用）。
pub fn instance_dir_in(base: &Path, app_id: &str) -> PathBuf {
    data_local_state_dir_in(base)
        .join(INSTANCE_SUBDIR)
        .join(stable_key(app_id))
}

/// 解析并创建状态目录：首选可创建则用首选；否则回退 `%TEMP%\Pod\rust` 并记日志。
///
/// 回退目录本身也可能创建失败（极端受限），此时仍返回固定回退路径——路径稳定优先，
/// 具体读写失败由调用方（单实例/窗口状态/日志）按各自降级路径处理。
fn resolve_state_dir(preferred: PathBuf, label: &str) -> PathBuf {
    let fallback = temp_fallback_state_dir();
    let (dir, used_fallback) =
        choose_state_dir(&preferred, &fallback, |path| std::fs::create_dir_all(path));
    if used_fallback {
        super::log_warn(&format!(
            "{label}创建失败（{}），已回退 {}（沙箱/受限环境；路径跨启动稳定）",
            preferred.display(),
            dir.display()
        ));
    }
    dir
}

/// 纯决策（可单测）：注入建目录函数，返回 `(目录, 是否回退)`。
fn choose_state_dir(
    preferred: &Path,
    fallback: &Path,
    create: impl Fn(&Path) -> io::Result<()>,
) -> (PathBuf, bool) {
    if create(preferred).is_ok() {
        return (preferred.to_path_buf(), false);
    }
    let _ = create(fallback);
    (fallback.to_path_buf(), true)
}

/// 稳定指纹（FNV-1a 64，小写 16 位十六进制）：同一 `app_id` 跨版本/跨启动不变。
///
/// 用作目录名，避免 `app_id` 里的字符直接进路径；与 `std::collections::hash_map::DefaultHasher`
/// 不同，FNV-1a 不受 Rust 版本实现影响。
pub fn stable_key(value: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_state_path_is_appdata_pod_rust_window_json() {
        let base = Path::new(r"C:\Users\tester\AppData\Roaming");
        let path = window_state_path_in(base);
        assert_eq!(
            path,
            base.join("Pod").join("rust").join("window.json"),
            "窗口状态路径必须是 %APPDATA%\\Pod\\rust\\window.json"
        );
        assert_eq!(app_state_dir_in(base), base.join("Pod").join("rust"));
    }

    #[test]
    fn instance_dir_lives_under_local_appdata_not_roaming() {
        let local = Path::new(r"C:\Users\tester\AppData\Local");
        let path = instance_dir_in(local, "Pod.Desktop");
        assert_eq!(
            path,
            local
                .join("Pod")
                .join("rust")
                .join("instance")
                .join(stable_key("Pod.Desktop")),
            "唤醒队列是瞬时 IPC，必须放 %LOCALAPPDATA%，不能随 Roaming 漫游"
        );
        assert_ne!(
            path,
            instance_dir_in(Path::new(r"C:\Users\tester\AppData\Roaming"), "Pod.Desktop"),
            "Roaming base 得到的目录必须与 Local base 区分（路径由调用方注入）"
        );
    }

    #[test]
    fn default_paths_stay_under_their_bases_or_documented_fallback() {
        // 首选目录可用 → 在 base 下；不可用（沙箱/只读）→ 回退 `%TEMP%\Pod\rust`（P2-G）。
        let app_dir = app_state_dir();
        let preferred = app_state_dir_in(&roaming_base_dir());
        assert!(
            app_dir == preferred || app_dir == temp_fallback_state_dir(),
            "偏好状态目录只允许「首选」或「稳定回退」两种结果，实际 {}",
            app_dir.display()
        );
        assert_eq!(app_dir, app_state_dir(), "解析结果必须跨调用稳定");
        assert!(window_state_path().ends_with(Path::new("Pod").join("rust").join("window.json")));

        let local_dir = data_local_state_dir();
        let local_preferred = data_local_state_dir_in(&local_base_dir());
        assert!(
            local_dir == local_preferred || local_dir == temp_fallback_state_dir(),
            "本地状态目录只允许「首选」或「稳定回退」两种结果，实际 {}",
            local_dir.display()
        );
        assert_eq!(local_dir, data_local_state_dir(), "解析结果必须跨调用稳定");
    }

    #[test]
    fn unwritable_preferred_dir_falls_back_to_temp() {
        let preferred = Path::new(r"Z:\definitely-denied\Pod\rust");
        let fallback = Path::new(r"C:\Users\tester\AppData\Local\Temp\Pod\rust");
        let (dir, used_fallback) = choose_state_dir(preferred, fallback, |path| {
            if path == preferred {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "拒绝访问"))
            } else {
                Ok(())
            }
        });
        assert!(used_fallback, "首选不可用时必须标记回退（用于日志）");
        assert_eq!(dir, fallback, "回退到 %TEMP%\\Pod\\rust 形态的固定路径");

        let (dir, used_fallback) = choose_state_dir(preferred, fallback, |_| Ok(()));
        assert!(!used_fallback);
        assert_eq!(dir, preferred, "首选可用时不得回退");
    }

    #[test]
    fn temp_fallback_state_dir_is_stable_and_user_scoped() {
        let first = temp_fallback_state_dir();
        assert_eq!(first, temp_fallback_state_dir(), "回退路径必须跨启动稳定");
        assert!(first.ends_with(Path::new("Pod").join("rust")));
        assert!(first.starts_with(std::env::temp_dir()));
        assert!(
            first
                .join("window.json")
                .ends_with(Path::new("Pod").join("rust").join("window.json"))
        );
    }

    #[test]
    fn instance_dir_is_stable_and_fingerprinted() {
        let base = Path::new(r"D:\base");
        let first = instance_dir_in(base, "Pod.Desktop");
        let second = instance_dir_in(base, "Pod.Desktop");
        assert_eq!(first, second, "同一 app_id 的唤醒目录必须稳定");
        assert!(first.starts_with(base.join("Pod").join("rust").join("instance")));
        assert_ne!(first, instance_dir_in(base, "Pod.Desktop.Other"));

        let leaf = first
            .file_name()
            .and_then(|name| name.to_str())
            .expect("唤醒目录末段为指纹");
        assert_eq!(leaf.len(), 16);
        assert!(leaf.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn stable_key_is_fnv1a_64() {
        // FNV-1a 64 参考值。
        assert_eq!(stable_key(""), "cbf29ce484222325");
        assert_eq!(stable_key("a"), "af63dc4c8601ec8c");
        assert_eq!(stable_key("Pod.Desktop"), stable_key("Pod.Desktop"));
        assert_ne!(stable_key("Pod.Desktop"), stable_key("pod.desktop"));
    }
}
