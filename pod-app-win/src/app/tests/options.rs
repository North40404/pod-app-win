//! 启动选项、登录表单默认值与 HTTP 设置。

use std::time::Duration;

use super::super::state::{
    AppOptions, DEFAULT_DEVICE_NAME, DEFAULT_SERVER_URL, DEVICE_NAME_MAX_CHARS, DeviceRenameDialog,
    HTTP_TIMEOUT_SECONDS, LoginForm, LoginMode, RecoverForm, device_name_display,
    device_name_sync_from_trust, validate_auth_form, validate_device_name_input,
};
use super::super::support::http_settings;

#[test]
fn app_options_parse_demo_flags() {
    assert_eq!(
        AppOptions::from_args(Vec::<String>::new()),
        AppOptions::default()
    );
    let demo = AppOptions::from_args(["--demo"]);
    assert!(demo.demo_mode);
    assert!(!demo.perf_demo);
    let perf = AppOptions::from_args(["--perf-demo"]);
    assert!(perf.demo_mode && perf.perf_demo);
    // `--minimized`（自启动静默到托盘）：不隐含演示模式。
    let minimized = AppOptions::from_args(["--minimized"]);
    assert!(minimized.minimized);
    assert!(!minimized.demo_mode);
    assert!(!AppOptions::default().minimized);
    // P2-G 诊断开关：`--notify-test` / `--tray-diag` 不隐含演示模式。
    let notify = AppOptions::from_args(["--notify-test"]);
    assert!(notify.notify_test);
    assert!(!notify.tray_diag && !notify.demo_mode && !notify.minimized);
    let tray_diag = AppOptions::from_args(["--tray-diag"]);
    assert!(tray_diag.tray_diag);
    assert!(!tray_diag.notify_test && !tray_diag.demo_mode);
    assert!(!AppOptions::default().notify_test);
    assert!(!AppOptions::default().tray_diag);
}

#[test]
fn http_settings_keep_legacy_single_request_timeout() {
    let settings = http_settings();
    assert_eq!(
        settings.request_timeout,
        Some(Duration::from_secs(HTTP_TIMEOUT_SECONDS))
    );
    assert_eq!(settings.connect_timeout, Duration::from_secs(4));
}

/// 登录表单默认态：账号 v2 的登录模式不需要 username/密码（登录用设备密钥挑战签名）。
#[test]
fn login_form_defaults_are_username_free() {
    let form = LoginForm::default();
    assert_eq!(form.mode, LoginMode::Login);
    assert!(form.password.is_empty());
    assert!(form.nickname.is_empty());
    assert!(form.invite_code.is_empty());
    assert_eq!(form.recover, RecoverForm::default());
    assert_eq!(form.server, DEFAULT_SERVER_URL);
}

/// 设备名显示缓存：`None` → 平台默认 `Pod桌面端`；`Some("")` 原样空；有值原样（不 trim）。
#[test]
fn device_name_display_uses_cache_verbatim_with_default_only_for_none() {
    assert_eq!(DEFAULT_DEVICE_NAME, "Pod桌面端");
    assert_eq!(device_name_display(None), "Pod桌面端");
    assert_eq!(
        device_name_display(Some("")),
        "",
        "手改成空串必须原样显示空"
    );
    assert_eq!(device_name_display(Some("  我的电脑  ")), "  我的电脑  ");
    assert_eq!(device_name_display(Some("Pod桌面端")), "Pod桌面端");
}

/// 登录成功同步缓存：只有「登录后一次性 pending 标志 + current 设备」才从 TrustState 取名字；
/// 普通/手动刷新（pending=false）不覆盖本地值（含空串），无 current 则保留旧缓存。
#[test]
fn login_sync_device_name_only_consumes_one_shot_trust_snapshot() {
    let device = |id: &str, name: &str, current: bool| pod_core::net::DeviceInfo {
        device_id: id.to_owned(),
        name: name.to_owned(),
        platform: Some("windows".to_owned()),
        created_at: 0,
        last_seen_at: None,
        current,
        revoked_at: None,
        roles: Vec::new(),
        fingerprint: String::new(),
    };
    let devices = [
        device("d1", "我的桌面", true),
        device("d2", "另一台", false),
    ];
    // 登录成功后：取 current 的权威名字（可用于覆盖手改的空串缓存）。
    assert_eq!(
        device_name_sync_from_trust(true, &devices),
        Some("我的桌面".to_owned())
    );
    assert_eq!(device_name_display(Some("")), "");
    // 普通/手动 trust 刷新：pending=false → 不消费、不覆盖本地值（空串仍显示空）。
    assert_eq!(device_name_sync_from_trust(false, &devices), None);
    // 仅非当前设备 / 空列表：不更新，保留旧缓存。
    assert_eq!(
        device_name_sync_from_trust(true, &[device("d2", "另一台", false)]),
        None
    );
    assert_eq!(device_name_sync_from_trust(true, &[]), None);
    // 服务端返回空名也原样接受（Some("")），不做默认名替换/校验。
    assert_eq!(
        device_name_sync_from_trust(true, &[device("d1", "", true)]),
        Some(String::new())
    );
}

/// 当前设备重命名：唯一本地设备名校验入口（trim / 非空 / 1–32 码点 / 禁控制字符；可重名）。
#[test]
fn device_name_validation_trims_and_limits_to_32_codepoints() {
    assert_eq!(
        validate_device_name_input("  我的桌面  ").expect("trim 后合法"),
        "我的桌面"
    );
    assert!(
        validate_device_name_input("   ").is_err(),
        "trim 后空 → 错误"
    );
    assert!(validate_device_name_input("").is_err());
    let exactly_32 = "桌".repeat(DEVICE_NAME_MAX_CHARS);
    assert_eq!(
        validate_device_name_input(&exactly_32).expect("32 码点合法"),
        exactly_32
    );
    let too_long = "桌".repeat(DEVICE_NAME_MAX_CHARS + 1);
    let error = validate_device_name_input(&too_long).expect_err("33 码点拒绝");
    assert!(error.contains("最多 32"), "{error}");
    // emoji 按 Unicode 码点计数：17 个 emoji = 17 码点，合法（不是 UTF-16 的 34）。
    let emoji_17 = "😀".repeat(17);
    assert_eq!(
        validate_device_name_input(&emoji_17).expect("17 个 emoji 合法"),
        emoji_17
    );
    // 32 个 emoji 仍是 32 码点；33 个才拒绝。
    assert!(validate_device_name_input(&"😀".repeat(32)).is_ok());
    assert!(validate_device_name_input(&"😀".repeat(33)).is_err());
    assert!(
        validate_device_name_input("换\n行").is_err(),
        "控制字符拒绝"
    );
    assert!(validate_device_name_input("制\t表").is_err());
    // 允许重名：validator 不查重（同一名字两次都合法）。
    assert_eq!(
        validate_device_name_input("Pod桌面端").expect("重名合法"),
        "Pod桌面端"
    );
    assert_eq!(
        validate_device_name_input("Pod桌面端").expect("重名合法"),
        "Pod桌面端"
    );
}

/// 重命名弹窗预填服务端当前名字。
#[test]
fn device_rename_dialog_prefills_current_name() {
    let dialog = DeviceRenameDialog::for_current("d1", "我的桌面");
    assert_eq!(dialog.device_id, "d1");
    assert_eq!(dialog.original_name, "我的桌面");
    assert_eq!(dialog.name, "我的桌面");
    assert!(!dialog.submitting);
    assert!(dialog.error.is_none());
}

/// F01：登录/注册/找回的单一纯校验入口（只判空；设备名不再参与认证校验/上传）。
#[test]
fn auth_form_validation_is_single_entry_without_device_name() {
    let mut form = LoginForm::default();
    assert_eq!(
        validate_auth_form(&form, LoginMode::Login),
        Err("账号 ID 不能为空".to_owned())
    );
    form.account_id = "acc0000000001".to_owned();
    assert_eq!(
        validate_auth_form(&form, LoginMode::Login),
        Err("登录密码不能为空".to_owned())
    );
    form.password = "correct-horse-9".to_owned();
    assert_eq!(validate_auth_form(&form, LoginMode::Login), Ok(()));

    // 注册只需要密码（昵称/邀请码可选；不要求设备名）。
    let mut register = LoginForm {
        mode: LoginMode::Register,
        ..LoginForm::default()
    };
    assert_eq!(
        validate_auth_form(&register, LoginMode::Register),
        Err("注册密码不能为空".to_owned())
    );
    register.password = "correct-horse-9".to_owned();
    assert_eq!(validate_auth_form(&register, LoginMode::Register), Ok(()));

    // 找回：恢复种子 + 新密码；无需账号 ID/设备名。
    let mut recover = LoginForm {
        mode: LoginMode::Recover,
        ..LoginForm::default()
    };
    assert_eq!(
        validate_auth_form(&recover, LoginMode::Recover),
        Err("恢复种子不能为空（26 位，可带 - 或空格）".to_owned())
    );
    recover.recover.recovery_seed = "abcde-fghij-klmno-pqrst".to_owned();
    assert_eq!(
        validate_auth_form(&recover, LoginMode::Recover),
        Err("新密码不能为空".to_owned())
    );
    recover.recover.new_password = "new-password-9".to_owned();
    assert_eq!(validate_auth_form(&recover, LoginMode::Recover), Ok(()));

    // 服务器地址为空是三者共用的第一条错误。
    let no_server = LoginForm {
        server: "   ".to_owned(),
        ..LoginForm::default()
    };
    assert_eq!(
        validate_auth_form(&no_server, LoginMode::Login),
        Err("服务器地址不能为空".to_owned())
    );
    assert_eq!(
        validate_auth_form(&no_server, LoginMode::Register),
        Err("服务器地址不能为空".to_owned())
    );
    assert_eq!(
        validate_auth_form(&no_server, LoginMode::Recover),
        Err("服务器地址不能为空".to_owned())
    );
}

/// 认证成功后的敏感字段清理：密码 / 找回码 / 邀请码都要清；模式回登录。
#[test]
fn login_form_clears_invite_code_with_other_secrets_after_authentication() {
    let mut form = LoginForm {
        mode: LoginMode::Register,
        account_id: "acc0000000001".to_owned(),
        password: "correct-horse-9".to_owned(),
        nickname: "新用户".to_owned(),
        invite_code: "INV-2026-ABC".to_owned(),
        recover: RecoverForm {
            recovery_seed: "abcde-fghij-klmno-pqrst".to_owned(),
            new_password: "new-password-9".to_owned(),
        },
        ..LoginForm::default()
    };
    form.clear_sensitive_fields_after_authentication();
    assert_eq!(form.mode, LoginMode::Login);
    assert!(form.password.is_empty());
    assert!(form.invite_code.is_empty());
    assert_eq!(form.recover, RecoverForm::default());
    assert_eq!(form.account_id, "acc0000000001");
    assert_eq!(form.nickname, "新用户");
    assert_eq!(form.server, DEFAULT_SERVER_URL);
}
