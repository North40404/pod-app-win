//! 清空本机数据（账号 v2 / S4 §7.3 客户端重置 runbook；task-102）。
//!
//! # 定位
//!
//! 桌面「设置 → 账号与设备 → 清空本机数据」的**存储层**实现：删除本机账号数据与设备密钥，
//! 让客户端回到「全新安装」状态（随后才能重新注册；core 的 register 守卫在本地已绑定时会
//! 返回 `NotReady`，S4 §3.1 / core 设计 §3.2 裁决 B）。
//!
//! 只做文件系统操作，不做 UI 决策：
//! - **本地数据目录**（`data_dir`：本地库 `profile.db` + `-wal/-shm`、动态/消息、`cache/`）整体删除；
//! - **DPAPI 设备密钥**（`%LOCALAPPDATA%\Pod\rust\keys\*.bin`）全部删除（见 [`super::dpapi`]）；
//! - `settings.json` 的 `session` 记录由 app 清（同一状态文件里还有偏好，不能整份删）；
//! - **停 worker**（释放 SQLite/文件句柄）与回登录页由 app 按顺序调用，本模块不感知线程。
//!
//! # 安全
//!
//! - **不可恢复**：调用方必须先完成 6 位数字二次确认（[`crate::app::PodApp`] 的
//!   `clear_local_data` 流程）；
//! - 失败逐项收集（不存在视为成功），不 panic；返回 [`ClearLocalDataReport`] 供 UI 展示；
//! - 日志只含路径级信息，不含 accountId/密钥内容。

use std::path::Path;

use super::dpapi;

/// 清空结果（设置页提示用）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClearLocalDataReport {
    /// 本地数据目录原本存在且已删除。
    pub removed_data_dir: bool,
    /// 已删除的 DPAPI 设备密钥文件数。
    pub removed_key_files: usize,
    /// 失败明细（逐项可读；空 = 全部成功）。
    pub errors: Vec<String>,
}

impl ClearLocalDataReport {
    /// 是否完全成功。
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty()
    }

    /// 设置页/状态条一行摘要。
    #[must_use]
    pub fn summary(&self) -> String {
        if self.is_clean() {
            format!(
                "已清空本机数据（{} 个设备密钥；本地库/动态/缓存已删除）",
                self.removed_key_files
            )
        } else {
            format!(
                "清空部分失败：{}（可关闭 Pod 后重试）",
                self.errors.join("；")
            )
        }
    }
}

/// 清空本机数据（生产入口）：`data_dir` + 默认 DPAPI 密钥目录。
///
/// 调用前必须已停 worker（否则 Windows 上本地库文件可能被占用而删除失败）。
#[must_use]
pub fn clear_local_data(data_dir: &Path) -> ClearLocalDataReport {
    clear_local_data_in(data_dir, &dpapi::keys_dir())
}

/// 注入密钥目录的清空实现（测试/多环境；不解析默认 DPAPI 目录）。
#[must_use]
pub fn clear_local_data_in(data_dir: &Path, keys_dir: &Path) -> ClearLocalDataReport {
    let mut report = ClearLocalDataReport::default();

    // 1) DPAPI 设备密钥（先删，避免本地数据删了密钥还留着）。
    let (removed_keys, key_errors) = dpapi::delete_all_key_files_in(keys_dir);
    report.removed_key_files = removed_keys;
    report.errors.extend(key_errors);

    // 2) 本地数据目录（本地库 + wal/shm + 缓存 + 动态/消息全部在 data_dir 下）。
    match std::fs::remove_dir_all(data_dir) {
        Ok(()) => report.removed_data_dir = true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => report
            .errors
            .push(format!("{}：{error}", data_dir.display())),
    }
    if report.is_clean() {
        crate::info!(
            "wipe",
            "已清空本机数据：data_dir={}（删除={}）keys={}（删除 {} 个 *{} 文件）",
            data_dir.display(),
            report.removed_data_dir,
            keys_dir.display(),
            report.removed_key_files,
            dpapi::KEY_FILE_EXTENSION
        );
    } else {
        crate::warn!(
            "wipe",
            "清空本机数据部分失败：data_dir={} keys={} 错误={:?}",
            data_dir.display(),
            keys_dir.display(),
            report.errors
        );
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::TempDir;

    #[test]
    fn clears_data_dir_and_key_files_and_is_idempotent() {
        let root = TempDir::new("wipe");
        let data_dir = root.path().join("data");
        let keys_dir = root.path().join("keys");
        std::fs::create_dir_all(data_dir.join("cache").join("files")).expect("建数据目录");
        std::fs::write(data_dir.join("profile.db"), b"db").expect("写本地库");
        std::fs::write(data_dir.join("profile.db-wal"), b"wal").expect("写 wal");
        std::fs::create_dir_all(&keys_dir).expect("建密钥目录");
        std::fs::write(keys_dir.join("0bx7km2n9qrtv.bin"), b"key").expect("写密钥");

        let report = clear_local_data_in(&data_dir, &keys_dir);
        assert!(report.removed_data_dir);
        assert_eq!(report.removed_key_files, 1);
        assert!(report.is_clean(), "{:?}", report.errors);
        assert!(!data_dir.exists(), "本地数据目录必须整体删除");
        assert!(!keys_dir.join("0bx7km2n9qrtv.bin").exists());
        assert!(report.summary().contains("已清空本机数据"));

        // 再执行一次：不存在不算错误（可重复点按/失败重试）。
        let again = clear_local_data_in(&data_dir, &keys_dir);
        assert!(!again.removed_data_dir);
        assert_eq!(again.removed_key_files, 0);
        assert!(again.is_clean());
    }

    #[test]
    fn report_lists_errors_readably() {
        let report = ClearLocalDataReport {
            removed_data_dir: false,
            removed_key_files: 0,
            errors: vec!["C:\\x：拒绝访问".to_owned()],
        };
        assert!(!report.is_clean());
        let summary = report.summary();
        assert!(summary.contains("清空部分失败") && summary.contains("拒绝访问"));
    }
}
