//! 登录挑战签名：canonical string 构造、Ed25519 签名与验签（core/03 §4；草案 §2.3）。
//!
//! # 冻结 canonical string（草案 §2.3，逐字节 UTF-8）
//!
//! ```text
//! pod-v4-login\n<accountId>\n<deviceId>\n<nonce>\n<at>
//! ```
//!
//! 规则：字段顺序固定、单个 LF（`0x0A`）分隔、**结尾不加换行**、不做 JSON/URL 编码/
//! 大小写归一；`<at>` 为服务端下发毫秒整数（客户端原样使用，不本地取时间）；nonce
//! 一次性，签名后立即丢弃。字段含 `\n`/`\r`/控制字符一律拒绝（防字段拼接改签）。
//!
//! 域分离前缀复用 [`crate::protocol::LOGIN_SIGNING_DOMAIN`]（v4 只冻结登录用途；
//! `pod-v4-device-add` 等其它用途待 protocol/01 分册补，core/03 §4.3）。

use std::fmt;

use super::keys::{DeviceKey, Ed25519Signature, public_key_from_base64url, verify as verify_bytes};
use super::{CryptoError, base64url_encode};
use crate::protocol::LOGIN_SIGNING_DOMAIN;

/// `accountId` 长度（S4 §2.1：65-bit 随机 → 固定 13 个 Crockford base32 字符）。
pub const ACCOUNT_ID_LEN: usize = 13;

/// `accountId` 字符集（Crockford base32 小写，去掉 `i l o u`；S4 §2.1）。
pub const ACCOUNT_ID_ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// `accountId` 格式（S4 §2.1：`^[0-9abcdefghjkmnpqrstvwxyz]{13}$`，无前缀/无语义）。
#[must_use]
pub fn is_valid_account_id(raw: &str) -> bool {
    raw.len() == ACCOUNT_ID_LEN && raw.bytes().all(|byte| ACCOUNT_ID_ALPHABET.contains(&byte))
}

/// 归一化 `accountId` 输入：**trim + ASCII 小写**（S4 §4 的输入面口径：加好友/找回），
/// 再按冻结格式校验；非法返回 `None`（错误码映射由调用方按场景决定）。
#[must_use]
pub fn normalize_account_id(raw: &str) -> Option<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    is_valid_account_id(&normalized).then_some(normalized)
}

/// `deviceId` 格式（草案 §2.1：`d{n}`，服务端分配；S4 §11 明确保持不变）。
#[must_use]
pub fn is_valid_device_id(raw: &str) -> bool {
    is_valid_prefixed_id(raw, 'd')
}

fn is_valid_prefixed_id(raw: &str, prefix: char) -> bool {
    raw.strip_prefix(prefix).is_some_and(|digits| {
        !digits.is_empty() && digits.len() <= 12 && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// nonce 格式（草案 §2.3：32 字节 CSPRNG → base64url 43 字符；本函数接受 16–128 个
/// base64url/hex 字符，兼容服务端实现差异但不放松控制字符约束）。
#[must_use]
pub fn is_valid_nonce(raw: &str) -> bool {
    (16..=128).contains(&raw.len())
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// `at` 合理区间：非负毫秒且不超过 `9999-12-31`（防御溢出/注入，core/03 §4.1）。
const MAX_AT_MS: i64 = 253_402_300_799_999;

/// 校验 canonical 字段不含控制字符（防拼接改签）。
fn reject_control(field: &'static str, value: &str) -> Result<(), CryptoError> {
    if value
        .chars()
        .any(|ch| ch == '\n' || ch == '\r' || ch.is_control())
    {
        return Err(CryptoError::InvalidCanonicalField {
            field,
            reason: "含换行/控制字符",
        });
    }
    Ok(())
}

/// 构造登录待签串（**纯函数**：不读环境/时间/随机；core/03 §4.2）。
///
/// 字段非法时返回 [`CryptoError::InvalidCanonicalField`]，**不得**把非法字段签名后发往
/// 服务端（服务端会因 canonical 重建不一致拒绝，且可能掩盖注入问题）。
pub fn build_login_message(
    account_id: &str,
    device_id: &str,
    nonce: &str,
    at: i64,
) -> Result<String, CryptoError> {
    reject_control("accountId", account_id)?;
    reject_control("deviceId", device_id)?;
    reject_control("nonce", nonce)?;
    if !is_valid_account_id(account_id) {
        return Err(CryptoError::InvalidCanonicalField {
            field: "accountId",
            reason: "应为 13 字符 Crockford base32（小写）",
        });
    }
    if !is_valid_device_id(device_id) {
        return Err(CryptoError::InvalidCanonicalField {
            field: "deviceId",
            reason: "应为 d{n}（1–12 位十进制）",
        });
    }
    if !is_valid_nonce(nonce) {
        return Err(CryptoError::InvalidCanonicalField {
            field: "nonce",
            reason: "应为 16–128 个 base64url/hex 字符",
        });
    }
    if !(0..=MAX_AT_MS).contains(&at) {
        return Err(CryptoError::InvalidCanonicalField {
            field: "at",
            reason: "应为非负毫秒整数",
        });
    }
    Ok(format!(
        "{domain}\n{account_id}\n{device_id}\n{nonce}\n{at}",
        domain = LOGIN_SIGNING_DOMAIN
    ))
}

/// v0.4 登录 canonical：在 accountId/deviceId 之后加入 role（app/harness）。
pub fn build_login_message_with_role(
    account_id: &str,
    device_id: &str,
    role: &str,
    nonce: &str,
    at: i64,
) -> Result<String, CryptoError> {
    reject_control("role", role)?;
    if role != "app" && role != "harness" {
        return Err(CryptoError::InvalidCanonicalField {
            field: "role",
            reason: "只允许 app/harness",
        });
    }
    Ok(format!(
        "{domain}\n{account_id}\n{device_id}\n{role}\n{nonce}\n{at}",
        domain = LOGIN_SIGNING_DOMAIN
    ))
}

/// 一次登录签名结果：canonical 明文 + Ed25519 签名。
///
/// `Debug` 只打印 canonical 与签名长度：签名原文只回传服务端，不落盘/不进日志
/// （core/03 §2.3/§8）。
#[derive(Clone, PartialEq, Eq)]
pub struct SignedLogin {
    message: String,
    signature: Ed25519Signature,
}

impl SignedLogin {
    /// 待签 canonical 明文（非机密；服务端按同一规则重建后验签）。
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 签名（调用方通常只需 [`Self::signature_base64url`]）。
    #[must_use]
    pub fn signature(&self) -> &Ed25519Signature {
        &self.signature
    }

    /// 签名线上编码（base64url 无填充，86 字符）。
    #[must_use]
    pub fn signature_base64url(&self) -> String {
        self.signature.to_base64url()
    }
}

impl fmt::Debug for SignedLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedLogin")
            .field("message", &self.message)
            .field("signature_len", &crate::crypto::SIGNATURE_LEN)
            .finish()
    }
}

/// 构造 canonical 并用设备密钥签名（登录流程唯一签名入口）。
pub fn sign_login(
    key: &DeviceKey,
    account_id: &str,
    device_id: &str,
    nonce: &str,
    at: i64,
) -> Result<SignedLogin, CryptoError> {
    let message = build_login_message(account_id, device_id, nonce, at)?;
    let signature = key.sign(message.as_bytes());
    Ok(SignedLogin { message, signature })
}

/// v0.4 登录签名（role 入 canonical）。
pub fn sign_login_with_role(
    key: &DeviceKey,
    account_id: &str,
    device_id: &str,
    role: &str,
    nonce: &str,
    at: i64,
) -> Result<SignedLogin, CryptoError> {
    let message = build_login_message_with_role(account_id, device_id, role, nonce, at)?;
    let signature = key.sign(message.as_bytes());
    Ok(SignedLogin { message, signature })
}

/// 通用验签（公钥/消息/签名结构自动校验；`verify_strict`）。
pub fn verify(
    public_key: &[u8; crate::crypto::PUBLIC_KEY_LEN],
    message: &[u8],
    signature: &Ed25519Signature,
) -> Result<(), CryptoError> {
    verify_bytes(public_key, message, signature)
}

/// 登录验签（服务端/对拍测试用）：由公钥 base64url + canonical 字段 + 签名 base64url 重建
/// canonical 后验签。结构非法的签名**先于**验签返回格式错误（草案 §2.3 判定顺序）。
pub fn verify_login(
    public_key_base64url: &str,
    account_id: &str,
    device_id: &str,
    nonce: &str,
    at: i64,
    signature_base64url: &str,
) -> Result<(), CryptoError> {
    let public_key = public_key_from_base64url(public_key_base64url)?;
    let signature = Ed25519Signature::from_base64url(signature_base64url)?;
    let message = build_login_message(account_id, device_id, nonce, at)?;
    verify(&public_key, message.as_bytes(), &signature)
}

/// 公钥 base64url（供诊断/注册设备上送）。
#[must_use]
pub fn encode_public_key(public_key: &[u8; crate::crypto::PUBLIC_KEY_LEN]) -> String {
    base64url_encode(public_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::keys::public_key_to_base64url;

    const ACCOUNT: &str = "acc0000000001";
    const DEVICE: &str = "d7";
    const NONCE: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const AT: i64 = 1_766_580_000_000;

    fn key() -> DeviceKey {
        DeviceKey::from_seed([42_u8; 32])
    }

    #[test]
    fn canonical_login_is_exact_and_unterminated() {
        let message = build_login_message(ACCOUNT, DEVICE, NONCE, AT).expect("canonical");
        assert_eq!(
            message,
            format!("pod-v4-login\n{ACCOUNT}\n{DEVICE}\n{NONCE}\n{AT}")
        );
        assert!(!message.ends_with('\n'));
        assert!(!message.contains('\r'));
        // 域分离常量来自 protocol 冻结值（不在本模块重复字面量）。
        assert!(message.starts_with(LOGIN_SIGNING_DOMAIN));
    }

    #[test]
    fn sign_login_verifies_with_public_key() {
        let device = key();
        let signed = sign_login(&device, ACCOUNT, DEVICE, NONCE, AT).expect("签名");
        assert_eq!(
            signed.message(),
            build_login_message(ACCOUNT, DEVICE, NONCE, AT).expect("canonical")
        );
        assert_eq!(signed.signature_base64url().len(), 86);
        verify_login(
            &device.public_key_base64url(),
            ACCOUNT,
            DEVICE,
            NONCE,
            AT,
            &signed.signature_base64url(),
        )
        .expect("验签应通过");

        // 另一把钥匙验签失败；Debug 不含签名原文。
        let other = DeviceKey::from_seed([43_u8; 32]);
        assert!(
            verify_login(
                &other.public_key_base64url(),
                ACCOUNT,
                DEVICE,
                NONCE,
                AT,
                &signed.signature_base64url()
            )
            .is_err()
        );
        let debug = format!("{signed:?}");
        assert!(!debug.contains(&signed.signature_base64url()));
        assert_eq!(
            public_key_to_base64url(device.public_key()),
            device.public_key_base64url()
        );
    }

    #[test]
    fn canonical_fields_are_validated() {
        // 字段拼接改签：含换行必须拒绝，而不是签名。
        assert!(matches!(
            build_login_message("acc0000000001\nx", DEVICE, NONCE, AT),
            Err(CryptoError::InvalidCanonicalField { .. })
        ));
        assert!(matches!(
            build_login_message(ACCOUNT, "d1\r", NONCE, AT),
            Err(CryptoError::InvalidCanonicalField { .. })
        ));
        // 格式非法：旧顺序 ID（u 前缀）、长度不符、大写、含 i/l/o/u。
        assert!(build_login_message("u1", DEVICE, NONCE, AT).is_err());
        assert!(build_login_message("u1234567890123", DEVICE, NONCE, AT).is_err());
        assert!(build_login_message("acc000000000", DEVICE, NONCE, AT).is_err());
        assert!(build_login_message("acc00000000011", DEVICE, NONCE, AT).is_err());
        assert!(build_login_message("ACC0000000001", DEVICE, NONCE, AT).is_err());
        assert!(build_login_message("acc000000000i", DEVICE, NONCE, AT).is_err());
        assert!(build_login_message(ACCOUNT, "x1", NONCE, AT).is_err());
        assert!(build_login_message(ACCOUNT, DEVICE, "short", AT).is_err());
        assert!(build_login_message(ACCOUNT, DEVICE, NONCE, -1).is_err());
        assert!(build_login_message(ACCOUNT, DEVICE, NONCE, i64::MAX).is_err());
        // 合法边界。
        let nonce = "a".repeat(128);
        assert!(build_login_message(ACCOUNT, DEVICE, &nonce, 0).is_ok());
        assert!(build_login_message("0bx7km2n9qrtv", DEVICE, NONCE, AT).is_ok());
    }

    #[test]
    fn malformed_signature_is_rejected_before_verification() {
        let device = key();
        let pubkey = device.public_key_base64url();
        assert!(matches!(
            verify_login(&pubkey, ACCOUNT, DEVICE, NONCE, AT, "not-base64!"),
            Err(CryptoError::InvalidSignature(_))
        ));
        assert!(matches!(
            verify_login(&pubkey, ACCOUNT, DEVICE, NONCE, AT, "AAAA"),
            Err(CryptoError::InvalidSignature(_))
        ));
        // 公钥非法。
        assert!(matches!(
            verify_login(
                "bad",
                ACCOUNT,
                DEVICE,
                NONCE,
                AT,
                &key().sign(b"x").to_base64url()
            ),
            Err(CryptoError::InvalidPublicKey(_))
        ));
    }

    #[test]
    fn id_validators_match_frozen_formats() {
        // accountId：固定 13 字符 Crockford base32（S4 §2.1）。
        assert!(is_valid_account_id("acc0000000001"));
        assert!(is_valid_account_id("0bx7km2n9qrtv"));
        assert!(!is_valid_account_id("u1"), "旧 u{{n}} 不再合法");
        assert!(!is_valid_account_id("u123456789012"));
        assert!(!is_valid_account_id("acc000000000"), "12 字符非法");
        assert!(!is_valid_account_id("acc00000000012"), "14 字符非法");
        assert!(!is_valid_account_id("ACC0000000001"), "只接受小写");
        assert!(!is_valid_account_id("0bx7km2n9qrtu"), "u 不在字符集");
        assert!(!is_valid_account_id("0bx7km2n9qltv"), "l 不在字符集");
        assert!(!is_valid_account_id("0bx7km2n9qotv"), "o 不在字符集");
        assert!(!is_valid_account_id("0bx7km2n9qitv"), "i 不在字符集");
        assert!(!is_valid_account_id(""));
        assert!(is_valid_device_id("d42"));
        assert!(!is_valid_device_id("u42"));
        assert!(is_valid_nonce(NONCE));
        assert!(!is_valid_nonce("abc"));
        assert!(!is_valid_nonce(&"a".repeat(129)));
        assert!(!is_valid_nonce("aaaa+bbbb/cccc=dddd"));
    }

    #[test]
    fn normalize_account_id_trims_and_lowercases() {
        assert_eq!(
            normalize_account_id("  ACC0000000001  ").as_deref(),
            Some("acc0000000001")
        );
        assert_eq!(
            normalize_account_id("0bx7km2n9qrtv").as_deref(),
            Some("0bx7km2n9qrtv")
        );
        assert_eq!(normalize_account_id("u1"), None);
        assert_eq!(normalize_account_id("acc000000000"), None);
        assert_eq!(normalize_account_id(""), None);
        // 非 ASCII 只做 trim，不参与大小写折叠（交服务端格式校验）。
        assert_eq!(normalize_account_id("账号账号账号账号账号账号账号"), None);
    }
}
