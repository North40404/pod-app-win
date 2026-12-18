//! 登录系统 v0.4 canonical 集成测试（公开 API 面）。
//!
//! 覆盖《登录与设备信任规范 v0.4》冻结的五个用途域：
//!
//! 1. `pod-v4-login`：v4 登录 canonical **包含 role**（app/harness），跨角色签名不可复用；
//! 2. `pod-v4-password-login`：密码登录域与自动登录域分离（role 固定 app）；
//! 3. `pod-v4-recovery-proof`：注册时恢复公钥持有证明；
//! 4. `pod-v4-recover`：找回 canonical（新旧公钥 + newPasswordHash + challenge nonce）；
//! 5. `pod-v4-device-request` / `pod-v4-approve-device`：新设备 pending 与老设备批准。
//!
//! 向量字段与 `crypto/recovery.rs` 的黄金向量一致（种子 `[0x00..=0x0f]`）。

#![forbid(unsafe_code)]

use pod_core::crypto::{
    DeviceKey, Ed25519Signature, RecoveryKey, RecoverySeed, build_approve_device_message,
    build_device_request_message, build_login_message_with_role, build_password_login_message,
    build_recover_message, build_recovery_proof_message, canonical_roles, password_sha256_hex,
    sign_login_with_role, verify, verify_login, verify_recovery_signature,
};

const ACCOUNT: &str = "acc0000000001";
const DEVICE: &str = "d6";
const NONCE: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA";
const AT: i64 = 1_766_580_000_000;
const RECOVERY_SEED_BYTES: [u8; 16] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
];

fn recovery_seed() -> RecoverySeed {
    RecoverySeed::from_bytes(RECOVERY_SEED_BYTES)
}

fn recovery_key() -> RecoveryKey {
    recovery_seed().derive_key()
}

fn device_key() -> DeviceKey {
    DeviceKey::from_seed([42_u8; 32])
}

/// v0.4 §3：登录 canonical 在 deviceId 之后插入 role（单 LF、结尾无换行）。
#[test]
fn v4_login_canonical_contains_role_and_is_exact() {
    let app = build_login_message_with_role(ACCOUNT, DEVICE, "app", NONCE, AT).expect("app");
    assert_eq!(
        app,
        format!("pod-v4-login\n{ACCOUNT}\n{DEVICE}\napp\n{NONCE}\n{AT}")
    );
    let harness =
        build_login_message_with_role(ACCOUNT, DEVICE, "harness", NONCE, AT).expect("harness");
    assert_eq!(
        harness,
        format!("pod-v4-login\n{ACCOUNT}\n{DEVICE}\nharness\n{NONCE}\n{AT}")
    );
    assert_ne!(app, harness, "role 进 canonical（防跨角色复用签名）");
    assert!(!app.ends_with('\n'));
    assert_eq!(app.matches('\n').count(), 5, "6 段 = 5 个 LF");
    // role 只允许 app/harness，其他取值必须在本地拒绝（不签名非法 canonical）。
    for invalid in ["", "agent", "APP", "app ", "app\nharness"] {
        assert!(
            build_login_message_with_role(ACCOUNT, DEVICE, invalid, NONCE, AT).is_err(),
            "非法 role 必须被拒绝：{invalid:?}"
        );
    }
}

/// v0.4 §3/§5：role canonical 签名可验；同一签名不能在另一 role 的 canonical 上复用。
#[test]
fn v4_login_signature_is_role_bound() {
    let key = device_key();
    let signed = sign_login_with_role(&key, ACCOUNT, DEVICE, "app", NONCE, AT).expect("签名");
    let signature =
        Ed25519Signature::from_base64url(&signed.signature_base64url()).expect("签名格式");
    verify(key.public_key(), signed.message().as_bytes(), &signature).expect("验签通过");

    let harness_canonical =
        build_login_message_with_role(ACCOUNT, DEVICE, "harness", NONCE, AT).expect("harness");
    assert!(
        verify(key.public_key(), harness_canonical.as_bytes(), &signature).is_err(),
        "app 签名不得通过 harness canonical"
    );
    // 旧版（无 role）canonical 也必须验签失败：v4 登录不再使用无 role 域内布局。
    assert!(
        verify_login(
            &key.public_key_base64url(),
            ACCOUNT,
            DEVICE,
            NONCE,
            AT,
            &signed.signature_base64url()
        )
        .is_err(),
        "v0.4 登录签名不得在旧 role-less canonical 上通过"
    );
}

/// v0.4 §5：密码登录 canonical 固定 role=app，且与自动登录域分离。
#[test]
fn password_login_canonical_is_separate_domain() {
    let canonical = build_password_login_message(ACCOUNT, DEVICE, NONCE, AT);
    assert_eq!(
        canonical,
        format!("pod-v4-password-login\n{ACCOUNT}\n{DEVICE}\napp\n{NONCE}\n{AT}")
    );
    assert_ne!(
        canonical,
        build_login_message_with_role(ACCOUNT, DEVICE, "app", NONCE, AT).expect("登录"),
        "密码登录与自动登录必须是不同域"
    );
    let key = device_key();
    let signature = key.sign(canonical.as_bytes());
    verify(key.public_key(), canonical.as_bytes(), &signature).expect("密码登录签名可验");
}

/// v0.4 §3.2：注册恢复公钥持有证明 canonical 精确且可验签。
#[test]
fn recovery_proof_canonical_is_exact_and_verifiable() {
    let key = recovery_key();
    let pubkey = key.public_key_base64url();
    assert_eq!(
        pubkey, "FLLiv4m0ouFBXf9EKBpEGMKLOU9YtSKLy1nT6LHtO90",
        "种子 [0x00..=0x0f] 的恢复公钥黄金向量"
    );
    let message = build_recovery_proof_message(&pubkey, AT);
    assert_eq!(message, format!("pod-v4-recovery-proof\n{pubkey}\n{AT}"));
    let signature = key.sign(&message);
    assert!(verify_recovery_signature(
        &key.public_key_bytes(),
        &message,
        &signature
    ));
    // 篡改 at 必须验签失败（服务端 ±120s 窗口之外的 proof 不接受）。
    let tampered = build_recovery_proof_message(&pubkey, AT + 1);
    assert!(!verify_recovery_signature(
        &key.public_key_bytes(),
        &tampered,
        &signature
    ));
}

/// v0.4 §3.3：找回 canonical 含新旧公钥、newPasswordHash 与 challenge nonce。
#[test]
fn recover_canonical_binds_new_keys_and_password_hash() {
    let old_key = recovery_key();
    let new_device_pubkey = DeviceKey::from_seed([43_u8; 32]).public_key_base64url();
    let new_recovery_seed = RecoverySeed::from_bytes([7_u8; 16]);
    let new_recovery_pubkey = new_recovery_seed.derive_key().public_key_base64url();
    let password_hash = password_sha256_hex("recovered-horse-9");
    let canonical = build_recover_message(
        ACCOUNT,
        &new_device_pubkey,
        &new_recovery_pubkey,
        &password_hash,
        NONCE,
        AT,
    );
    assert_eq!(
        canonical,
        format!(
            "pod-v4-recover\n{ACCOUNT}\n{new_device_pubkey}\n{new_recovery_pubkey}\n{password_hash}\n{NONCE}\n{AT}"
        )
    );
    assert_eq!(password_hash.len(), 64, "SHA-256 UTF-8 原样密码的小写 hex");
    let signature = old_key.sign(&canonical);
    assert!(
        verify_recovery_signature(&old_key.public_key_bytes(), &canonical, &signature),
        "旧恢复私钥签找回 canonical 可验"
    );
    // 任一绑定字段变化 → 旧签名失效（防客户端换公钥/换密码重放）。
    let changed_password_hash = password_sha256_hex("another-horse-9");
    let changed = build_recover_message(
        ACCOUNT,
        &new_device_pubkey,
        &new_recovery_pubkey,
        &changed_password_hash,
        NONCE,
        AT,
    );
    assert!(!verify_recovery_signature(
        &old_key.public_key_bytes(),
        &changed,
        &signature
    ));
}

/// v0.4 §6.1/§6.4：pending proof 与批准 canonical 精确；roles 固定为字典序逗号串。
#[test]
fn device_request_and_approve_canonicals_are_exact() {
    let roles = canonical_roles(&["harness".to_owned(), "app".to_owned(), "app".to_owned()])
        .expect("roles 规范化");
    assert_eq!(roles, "app,harness", "去重 + 字典序");

    let pending_device = DeviceKey::from_seed([44_u8; 32]);
    let pubkey = pending_device.public_key_base64url();
    let request = build_device_request_message(ACCOUNT, &roles, &pubkey, AT);
    assert_eq!(
        request,
        format!("pod-v4-device-request\n{ACCOUNT}\napp,harness\n{pubkey}\n{AT}")
    );
    let proof = pending_device.sign(request.as_bytes());
    verify(pending_device.public_key(), request.as_bytes(), &proof)
        .expect("pending proof 由新设备私钥签名");

    let fingerprint = "a1b2c3d4e5f67890";
    let approve = build_approve_device_message(ACCOUNT, "dr1", &pubkey, fingerprint, &roles, AT);
    assert_eq!(
        approve,
        format!(
            "pod-v4-approve-device\n{ACCOUNT}\ndr1\n{pubkey}\n{fingerprint}\napp,harness\n{AT}"
        )
    );
    let approver = device_key();
    let signature = approver.sign(approve.as_bytes());
    verify(approver.public_key(), approve.as_bytes(), &signature)
        .expect("批准 canonical 由老设备私钥签名");

    // roles 非法/为空必须本地失败（不为非法集合签名）。
    assert!(canonical_roles(&[]).is_err());
    assert!(canonical_roles(&["owner".to_owned()]).is_err());
}

/// v0.4 §3.1：恢复种子 26 字符 Crockford 黄金向量 + HKDF→Ed25519 派生。
#[test]
fn recovery_seed_vector_matches_frozen_encoding() {
    let seed = recovery_seed();
    assert_eq!(seed.encode(), "000g40r40m30e209185gr38e1w");
    assert_eq!(seed.display(), "000g4-0r40m-30e20-9185g-r38e1w");
    assert_eq!(
        RecoverySeed::parse(&seed.display()).expect("解析展示形"),
        seed,
        "输入允许分组连字符"
    );
    let key = seed.derive_key();
    assert_eq!(
        key.public_key_base64url(),
        "FLLiv4m0ouFBXf9EKBpEGMKLOU9YtSKLy1nT6LHtO90"
    );
    assert_eq!(key.fingerprint(), "6c2b7711c242dfc3");
    // 末字符低 2 位非 0 的种子必须拒绝。
    assert!(RecoverySeed::parse("000g40r40m30e209185gr38e1x").is_err());
    assert!(RecoverySeed::parse("too-short").is_err());
}
