//! 设备密钥、登录签名与 token 安全存储（core/03 §2–§5；草案 §2）。
//!
//! # 边界（core/03 §1.2、core/01 §3）
//!
//! - **只做身份认证与本地机密保管**：不做 E2E 消息加密（v4 服务端明文，D12）、
//!   不保管账号密码、不提供私钥导出/备份 API；
//! - **不决定密钥存哪里**：平台实现（Windows DPAPI / Android Keystore）由宿主注入
//!   [`KeyStore`]/[`SecretStore`]；本模块只提供 trait、内存实现与存储记录格式；
//! - **私钥不打印/不序列化**：内存中种子由 [`zeroize::Zeroizing`] 包裹（drop 清零），
//!   `Debug` 一律脱敏；`format!`/`tracing` 不暴露 seed、token、签名原文（core/03 §8）；
//! - **不引入 `unsafe`**：依赖的 ed25519-dalek / sha2 / base64 / zeroize 均为安全 API。
//!
//! # 冻结口径（S4 §2.1/§2.3/§3.5；草案 §2.3）
//!
//! - `accountId`：固定 **13 字符 Crockford base32 小写**（`0123456789abcdefghjkmnpqrstvwxyz`），
//!   随机 65-bit、无前缀/语义；旧顺序 ID（`u` 前缀）不再合法；
//! - 登录 canonical string：`pod-v4-login\n<accountId>\n<deviceId>\n<nonce>\n<at>`
//!   （UTF-8、单 LF 分隔、结尾无换行、`at` 为十进制毫秒）；公钥为 32 字节 Ed25519 原始
//!   公钥的 base64url（无填充，43 字符），签名为 64 字节的 base64url（86 字符），
//!   `keyId = base64url(sha256(pubkey)[0..16])`（仅本地命名/日志用，不参与协议）；
//! - `recoveryCode` 归一化：去连字符/空白、ASCII 大写，仅用于找回请求上送（格式以服务端为准）。
//!
//! # 子模块
//!
//! - [`keys`]：`DeviceKey`（内存中的签名句柄）、`KeyId`、`DeviceKeyRecord`（可落盘格式）；
//! - [`store`]：`KeyStore` / `SecretStore` trait、错误分类与内存实现（平台实现归宿主）；
//! - [`signing`]：canonical string 构造、登录签名与验签、base64url 编码辅助；
//! - [`token`]：`Sensitive<T>`（脱敏 + drop 清零）、`TokenRecord` 与安全存储读写。
//!
//! 依赖方向：`crypto` 只依赖 `protocol`（域分离常量）与 `error`，**不依赖 `db`/`net`**
//! （core/03 §3.1、core/01 §2）。平台差异（DPAPI/Keystore）不进本 crate。

pub mod keys;
pub mod recovery;
pub mod signing;
pub mod store;
pub mod token;

use crate::error::CoreError;

pub use keys::{DeviceKey, DeviceKeyRecord, Ed25519Signature, KeyAlg, KeyId, derive_key_id};
pub use recovery::{
    RECOVERY_HKDF_INFO, RECOVERY_SEED_BYTES, RECOVERY_SEED_CHARS, RecoveryKey, RecoverySeed,
    build_approve_device_message, build_device_request_message, build_login_message_v4,
    build_password_login_message, build_recover_message, build_recovery_proof_message,
    canonical_roles, decode_seed, encode_seed, format_seed, parse_public_key_base64url,
    password_sha256_hex, recovery_fingerprint, verify_recovery_signature,
};
pub use signing::{
    ACCOUNT_ID_ALPHABET, ACCOUNT_ID_LEN, SignedLogin, build_login_message,
    build_login_message_with_role, is_valid_account_id, is_valid_device_id, is_valid_nonce,
    normalize_account_id, sign_login, sign_login_with_role, verify, verify_login,
};
pub use store::{
    InMemoryKeyStore, InMemorySecretStore, KeyStore, KeyStoreError, SecretNamespace, SecretStore,
    key_store_error,
};
pub use token::{Sensitive, TokenRecord, load_token, remove_token, save_token, token_secret_name};

/// Ed25519 私钥种子长度（32 字节，core/03 §2.1）。
pub const SEED_LEN: usize = 32;
/// Ed25519 原始公钥长度（32 字节）。
pub const PUBLIC_KEY_LEN: usize = 32;
/// Ed25519 签名长度（64 字节）。
pub const SIGNATURE_LEN: usize = 64;
/// base64url 无填充编码后的公钥长度（43 字符，草案 §2.1）。
pub const PUBLIC_KEY_BASE64URL_LEN: usize = 43;
/// base64url 无填充编码后的签名长度（86 字符，草案 §2.1）。
pub const SIGNATURE_BASE64URL_LEN: usize = 86;
/// token 明文长度（32 字节 CSPRNG → 43 字符 base64url，草案 §2.4）。
pub const TOKEN_BASE64URL_LEN: usize = 43;
/// 本地密钥记录格式版本（core/03 §2.1/§3.3：`formatVersion=1`，为算法升级留位）。
pub const KEY_RECORD_FORMAT_VERSION: u8 = 1;
/// 本地密钥记录魔数（core/03 §3.3：`magic "PODK"`，平台实现原样包裹）。
pub const KEY_RECORD_MAGIC: [u8; 4] = *b"PODK";

/// 密码学/密钥存储错误（不携带 seed、token、签名等敏感值，core/03 §8）。
///
/// 由 [`CoreError::Crypto`] 收敛为公共错误；UI 文案由宿主决定。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    /// 种子/公钥/签名长度或内容非法。
    #[error("密钥材料格式非法：{0}")]
    InvalidKeyMaterial(&'static str),
    /// 公钥 base64url 解码/长度非法。
    #[error("公钥编码非法：{0}")]
    InvalidPublicKey(String),
    /// 签名 base64url 解码/长度非法（结构非法先于验签，草案 §2.3）。
    #[error("签名编码非法：{0}")]
    InvalidSignature(String),
    /// canonical 字段非法（含换行/控制字符、格式不符等，防字段拼接改签）。
    #[error("canonical 字段 {field} 非法：{reason}")]
    InvalidCanonicalField {
        /// 字段名（`accountId`/`deviceId`/`nonce`/`at`）。
        field: &'static str,
        /// 原因（不含字段原值，避免敏感数据进日志）。
        reason: &'static str,
    },
    /// 本地密钥记录损坏（格式/版本/算法/keyId 校验失败）。
    #[error("本地密钥记录损坏：{0}")]
    InvalidKeyRecord(&'static str),
    /// 服务端/平台密钥存储错误（分类见 [`KeyStoreError`]）。
    #[error("密钥存储不可用：{0}")]
    KeyStore(#[from] KeyStoreError),
    /// token 记录损坏或与当前身份不匹配（读出即丢弃 + 重新登录，core/03 §5.2）。
    #[error("token 记录非法：{0}")]
    InvalidTokenRecord(&'static str),
    /// token 记录与当前身份不一致（`serverOrigin`/`accountId`/`deviceId`/`keyId`/`role`）。
    #[error("token 与当前身份不匹配：{0}")]
    TokenIdentityMismatch(&'static str),
    /// 验签失败（对端公钥/消息/签名不匹配）。
    #[error("Ed25519 验签失败")]
    BadSignature,
    /// JSON 编解码失败（token 记录/密钥存储负载）。
    #[error("JSON 编解码失败：{0}")]
    Json(String),
}

impl From<CryptoError> for CoreError {
    fn from(error: CryptoError) -> Self {
        Self::Crypto(error.to_string())
    }
}

/// base64url（无填充）编码；公钥/签名/token/keyId 统一用该编码（草案 §2.1/§2.4）。
#[must_use]
pub(crate) fn base64url_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// base64url（无填充）解码；拒绝带填充/非法字符（与冻结编码一致）。
pub(crate) fn base64url_decode(text: &str) -> Result<Vec<u8>, CryptoError> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|error| CryptoError::InvalidPublicKey(error.to_string()))
}

/// SHA-256 摘要（keyId / token 记录名派生用；不用于密码学协议签名）。
#[must_use]
pub(crate) fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_is_unpadded_and_roundtrips() {
        let bytes = [0_u8, 1, 2, 250, 251, 252, 253, 254, 255];
        let encoded = base64url_encode(&bytes);
        assert!(!encoded.contains('='), "base64url 不得带填充：{encoded}");
        assert_eq!(base64url_decode(&encoded).expect("解码"), bytes);
        // 带填充的形式必须被拒绝（格式冻结，避免两套编码混用）。
        assert!(base64url_decode(&format!("{encoded}=")).is_err());
    }

    #[test]
    fn sha256_matches_known_vector() {
        // RFC 6234 / 常见测试向量：空串 SHA-256。
        let digest = sha256(b"");
        let hex = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(
            hex,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
