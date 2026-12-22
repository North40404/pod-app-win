//! 会话持久信息与自动登录决策（1.0.0 收尾 · task-91；账号 v2 · task-102）。
//!
//! # 定位
//!
//! `settings.json` v2 的 `session` 字段记录「上次成功登录的服务器/账号/设备」，
//! 启动时据此尝试**设备密钥挑战登录**（无密码、无 UI 阻塞）：
//!
//! ```text
//! settings.json.session（accountId/deviceId/serverUrl/nickname/avatar）
//!   + DPAPI 设备密钥文件（%LOCALAPPDATA%\Pod\rust\keys\<account>.bin）
//!   → 自动登录（Core::login()：/auth/challenge → 设备密钥签名 → /auth/login）
//!   → 失败/无密钥/DPAPI 不可用 → 回登录页并提示（会话记录按需清除）
//! ```
//!
//! 账号系统 v2（S4 §1/§3.2）只有 `accountId` + `nickname`：**没有 username**；
//! `accountId` 是 13 字符 Crockford base32（公开联系方式、不是登录凭证），
//! `nickname` 只是展示名（可为空）。
//!
//! # 分层
//!
//! 本模块只放**纯数据 + 纯决策**（可单测、不碰 IO/网络）：
//! - [`SessionRecord`]：持久化 schema（字段向后兼容：缺失字段走 `serde(default)`）；
//! - [`should_attempt_auto_login`]：`settings.json` v3 `auto_login` 总开关 + 演示模式 +
//!   会话记录三者的启动门禁（1.0.0-rc2：自动登录改为可选）；
//! - [`plan_auto_login`]：输入「会话记录 + 密钥探测结果」，输出「自动登录 / 跳过 + 原因」；
//! - [`KeyProbe`]：平台密钥探测的分类（由 `keystore` 模块从 DPAPI 结果映射）。
//!
//! 真正的 DPAPI 读写见 [`crate::keystore`]，自动登录命令/事件接线见 [`crate::worker`]。
//! 安全：本模块不含 seed/token，`Debug` 输出只有 id/昵称/服务器（不含密钥）。

use serde::{Deserialize, Serialize};

/// DPAPI 不可用时的统一提示（登录页/状态条展示；core/03 §3.2）。
pub const MEMORY_ONLY_NOTE: &str = "DPAPI 不可用：本次登录不会持久化（重启需重新注册/登录）";

/// 会话持久信息（`settings.json` v2 `session`；v1 文件无此字段 → `None`）。
///
/// 只记录**可公开的会话元数据**（账号/设备/服务器/昵称/头像），**不含 token 与设备私钥**；
/// 设备私钥只经 DPAPI 加密落盘（[`crate::keystore`]）。账号 v2 起不再有 username 字段。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionRecord {
    /// 账号 id（13 字符 Crockford base32；S4 §2.1）。
    pub account_id: String,
    /// 设备 id（`d{n}`）。
    pub device_id: String,
    /// 服务端地址（`http(s)://host[:port]`）。
    pub server_url: String,
    /// 昵称（回填/设置页展示；可为空）。
    pub nickname: String,
    /// 头像（服务端 AccountProfile.avatar 快照；空串 = 无）。
    pub avatar: String,
}

impl SessionRecord {
    /// 由登录成功后的快照构造（设备名不再入会话记录：权威在服务端，展示缓存单独放
    /// `UiSettings.device_name`）。
    #[must_use]
    pub fn from_fields(
        account_id: &str,
        device_id: &str,
        server_url: &str,
        nickname: &str,
        avatar: &str,
    ) -> Self {
        Self {
            account_id: account_id.trim().to_owned(),
            device_id: device_id.trim().to_owned(),
            server_url: server_url.trim().to_owned(),
            nickname: nickname.trim().to_owned(),
            avatar: avatar.trim().to_owned(),
        }
    }

    /// 是否足以尝试自动登录（三个关键字段非空；昵称可空）。
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.account_id.trim().is_empty()
            && !self.device_id.trim().is_empty()
            && !self.server_url.trim().is_empty()
    }

    /// 规范化并校验：去首尾空白；关键字段缺失 → `None`（不写脏记录、不尝试自动登录）。
    #[must_use]
    pub fn sanitized(mut self) -> Option<Self> {
        self.account_id = self.account_id.trim().to_owned();
        self.device_id = self.device_id.trim().to_owned();
        self.server_url = self.server_url.trim().to_owned();
        self.nickname = self.nickname.trim().to_owned();
        self.avatar = self.avatar.trim().to_owned();
        self.is_complete().then_some(self)
    }

    /// 一行账号摘要（设置页「自动登录记录」/登录页自动登录状态）。
    ///
    /// 只显示昵称 + accountId（本人设置页允许完整 accountId；S4 §2.3）。
    #[must_use]
    pub fn account_label(&self) -> String {
        let nickname = self.nickname.trim();
        if nickname.is_empty() {
            self.account_id.clone()
        } else {
            format!("{nickname}（{}）", self.account_id)
        }
    }

    /// 登录页「正在自动登录」一行（昵称优先；无昵称时用**脱敏** accountId，
    /// 登录页不展示完整 accountId——S4 §2.3）。
    #[must_use]
    pub fn auto_login_label(&self) -> String {
        let nickname = self.nickname.trim();
        if nickname.is_empty() {
            crate::logging::mask_account_id(&self.account_id)
        } else {
            nickname.to_owned()
        }
    }
}

/// 规范化可选会话记录（`ui_prefs::sanitize` 调用）。
#[must_use]
pub fn sanitize_session(session: Option<SessionRecord>) -> Option<SessionRecord> {
    session.and_then(SessionRecord::sanitized)
}

/// 平台设备密钥探测结果（由 [`crate::keystore::KeyVault`] 映射；不含密钥内容）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyProbe {
    /// 本机有该账号的设备密钥，且可解密（自动登录可行）。
    Present,
    /// 本机没有该账号的设备密钥文件（新安装/已清除/换用户）。
    Missing,
    /// DPAPI 不可用（服务账户/策略禁用/非 Windows）：只能回退内存，本次登录不持久化。
    Unavailable,
    /// 密钥文件存在但解密/记录校验失败（换用户/换机/被篡改）：按「需重新注册设备」。
    Corrupt,
    /// 读取失败（I/O；可重试，不清理用户数据）。
    Io(String),
}

/// 自动登录决策（纯函数输出）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoLoginPlan {
    /// 有可用设备密钥：走挑战→签名登录。
    Auto,
    /// 不尝试自动登录，回登录页并展示 `reason`。
    Skip {
        /// 可读原因（登录页错误条/状态条）。
        reason: String,
        /// 是否清除已过期的 `settings.json` 会话记录（避免每次启动重复失败）。
        clear_session: bool,
    },
}

/// 启动自动登录的门禁（纯函数；`settings.json` v3 的 `auto_login` 总开关）。
///
/// - `auto_login=false`（用户在设置页关闭）→ 不尝试，直接到登录页（设备密钥与 `session`
///   保留，可手动登录）；
/// - 演示模式不联网 → 不尝试；
/// - 无会话记录/字段不全（首次启动、已登出）→ 不尝试。
#[must_use]
pub fn should_attempt_auto_login(
    auto_login: bool,
    demo_mode: bool,
    session: Option<&SessionRecord>,
) -> bool {
    auto_login && !demo_mode && session.is_some_and(SessionRecord::is_complete)
}

/// 自动登录决策纯函数（有密钥/无密钥/DPAPI 失败/损坏/登出后）。
///
/// 规则：
/// - 无会话记录或字段不全（首次启动、已登出、v1 旧设置）→ `Skip`（不清除，保持现状）；
/// - 密钥存在 → `Auto`；
/// - 密钥缺失/损坏 → `Skip` + `clear_session`（过期记录每次启动都会失败，清掉后只留登录页）；
/// - DPAPI 不可用 → `Skip` + 保留会话（环境问题，下次环境恢复仍可自动登录；
///   本次登录走内存 KeyStore，提示「本次登录不会持久化」）；
/// - I/O 错误 → `Skip` + 保留会话（可重试，不删除用户数据）。
#[must_use]
pub fn plan_auto_login(session: Option<&SessionRecord>, probe: KeyProbe) -> AutoLoginPlan {
    let Some(session) = session.filter(|session| session.is_complete()) else {
        return AutoLoginPlan::Skip {
            reason: "没有已保存的会话（首次启动或已登出），请登录或注册".to_owned(),
            clear_session: false,
        };
    };
    match probe {
        KeyProbe::Present => AutoLoginPlan::Auto,
        KeyProbe::Missing => AutoLoginPlan::Skip {
            reason: format!(
                "本机没有 {} 的设备密钥（可能已清除或换了 Windows 用户），需要重新注册设备",
                crate::logging::mask_account_id(&session.account_id)
            ),
            clear_session: true,
        },
        KeyProbe::Unavailable => AutoLoginPlan::Skip {
            reason: MEMORY_ONLY_NOTE.to_owned(),
            clear_session: false,
        },
        KeyProbe::Corrupt => AutoLoginPlan::Skip {
            reason: "设备密钥损坏或不是本用户加密的（换用户/换机/策略变更），需要重新注册设备"
                .to_owned(),
            clear_session: true,
        },
        KeyProbe::Io(error) => AutoLoginPlan::Skip {
            reason: format!("读取设备密钥失败：{error}（可稍后重试）"),
            clear_session: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: &str = "acc0000000001";
    const ACCOUNT_2: &str = "acc0000000002";

    fn session() -> SessionRecord {
        SessionRecord::from_fields(
            ACCOUNT,
            "d1",
            "http://127.0.0.1:8800",
            "新用户",
            "https://cdn.example/a.png",
        )
    }

    #[test]
    fn session_record_roundtrips_through_json_and_rejects_incomplete() {
        let record = session();
        let json = serde_json::to_string(&record).expect("序列化");
        let decoded: SessionRecord = serde_json::from_str(&json).expect("反序列化");
        assert_eq!(decoded, record);
        assert_eq!(
            decoded.avatar, "https://cdn.example/a.png",
            "avatar 随 session 序列化往返"
        );
        assert!(decoded.is_complete());
        assert!(decoded.account_label().contains(ACCOUNT));
        assert_eq!(decoded.auto_login_label(), "新用户");

        // 缺字段由 serde(default) 补齐，关键字段缺失时规范化返回 None。
        let partial: SessionRecord =
            serde_json::from_str(r#"{"account_id":"acc0000000009"}"#).expect("缺字段容忍");
        assert!(!partial.is_complete());
        assert!(
            partial.avatar.is_empty(),
            "旧 session 无 avatar → serde(default) 空串"
        );
        assert_eq!(partial.sanitized(), None);
        // 账号 v2：旧文件里的 username 字段被忽略（未知字段容忍，不再读取）。
        let legacy: SessionRecord = serde_json::from_str(
            r#"{"account_id":"acc0000000009","device_id":"d9","server_url":"http://x","username":"old"}"#,
        )
        .expect("旧字段容忍");
        assert!(
            legacy.is_complete(),
            "旧 username 字段被忽略，不影响关键字段"
        );

        // 多余空白被清除；空昵称保持为空。
        let messy = SessionRecord::from_fields(
            " acc0000000002 ",
            " d2 ",
            " http://x ",
            " ",
            " https://cdn.example/a.png ",
        );
        let clean = messy.sanitized().expect("字段齐全");
        assert_eq!(clean.account_id, ACCOUNT_2);
        assert_eq!(clean.server_url, "http://x");
        assert!(clean.nickname.is_empty());
        assert_eq!(clean.avatar, "https://cdn.example/a.png");
        // 无昵称时账号摘要保留完整 accountId（设置页允许），自动登录名脱敏（登录页不展示完整 ID）。
        assert_eq!(clean.account_label(), ACCOUNT_2);
        assert_eq!(
            SessionRecord::from_fields(ACCOUNT_2, "d2", "http://x", " ", "").auto_login_label(),
            "acc0***"
        );
    }

    #[test]
    fn present_key_with_session_plans_auto_login() {
        assert_eq!(
            plan_auto_login(Some(&session()), KeyProbe::Present),
            AutoLoginPlan::Auto
        );
    }

    #[test]
    fn missing_key_skips_and_clears_stale_session() {
        let plan = plan_auto_login(Some(&session()), KeyProbe::Missing);
        let AutoLoginPlan::Skip {
            reason,
            clear_session,
        } = plan
        else {
            panic!("无密钥不得自动登录");
        };
        assert!(clear_session, "过期会话记录应清除（避免每次启动重复失败）");
        assert!(
            reason.contains("acc0***"),
            "原因应说明哪个账号（accountId 脱敏）：{reason}"
        );
        assert!(reason.contains("重新注册"), "原因应给出下一步：{reason}");
    }

    #[test]
    fn unavailable_dpapi_skips_without_clearing_session() {
        let plan = plan_auto_login(Some(&session()), KeyProbe::Unavailable);
        let AutoLoginPlan::Skip {
            reason,
            clear_session,
        } = plan
        else {
            panic!("DPAPI 不可用不得自动登录");
        };
        assert!(!clear_session, "环境问题不应删除会话记录");
        assert_eq!(reason, MEMORY_ONLY_NOTE);
        assert!(reason.contains("不会持久化"));
    }

    #[test]
    fn corrupt_key_skips_and_requests_reregistration() {
        let plan = plan_auto_login(Some(&session()), KeyProbe::Corrupt);
        let AutoLoginPlan::Skip {
            reason,
            clear_session,
        } = plan
        else {
            panic!("损坏密钥不得自动登录");
        };
        assert!(clear_session);
        assert!(reason.contains("重新注册设备"));
    }

    #[test]
    fn io_error_keeps_session_for_retry() {
        let plan = plan_auto_login(Some(&session()), KeyProbe::Io("拒绝访问".to_owned()));
        let AutoLoginPlan::Skip {
            reason,
            clear_session,
        } = plan
        else {
            panic!("读取失败不得自动登录");
        };
        assert!(!clear_session);
        assert!(reason.contains("读取设备密钥失败"));
    }

    #[test]
    fn logged_out_or_first_run_session_skips_without_clear() {
        // 登出后 `session` 为 None；v1 旧设置升级后也是 None（无自动登录）。
        for probe in [
            KeyProbe::Present,
            KeyProbe::Missing,
            KeyProbe::Unavailable,
            KeyProbe::Corrupt,
        ] {
            let plan = plan_auto_login(None, probe);
            let AutoLoginPlan::Skip {
                reason,
                clear_session,
            } = plan
            else {
                panic!("无会话记录不得自动登录");
            };
            assert!(!clear_session);
            assert!(reason.contains("请登录或注册"), "{reason}");
        }
        // 字段不全的记录同样视为「没有会话」。
        let partial = SessionRecord::from_fields("", "", "http://x", "", "");
        assert!(matches!(
            plan_auto_login(Some(&partial), KeyProbe::Present),
            AutoLoginPlan::Skip {
                clear_session: false,
                ..
            }
        ));
    }

    #[test]
    fn auto_login_switch_off_skips_startup_attempt() {
        let record = session();
        // 开关开 + 记录完整 + 非演示 → 尝试自动登录。
        assert!(should_attempt_auto_login(true, false, Some(&record)));
        // 开关关：即便会话记录与设备密钥都在，也不尝试（直接到登录页，可手动登录）。
        assert!(
            !should_attempt_auto_login(false, false, Some(&record)),
            "关闭 auto_login 后启动不得自动登录"
        );
        // 演示模式不联网。
        assert!(!should_attempt_auto_login(true, true, Some(&record)));
        // 无记录/字段不全。
        assert!(!should_attempt_auto_login(true, false, None));
        let partial = SessionRecord::from_fields(ACCOUNT, "", "http://x", "", "");
        assert!(!should_attempt_auto_login(true, false, Some(&partial)));
    }
}
