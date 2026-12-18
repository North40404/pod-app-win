//! 客户端恢复种子与 v0.4 消息 canonical（登录与设备信任规范 v0.4 §3/§5/§6）。
//!
//! 恢复种子是**客户端生成、永不离开客户端**的 128-bit 随机值：
//!
//! ```text
//! seed(16B) --Crockford 26 chars--> 用户抄写
//! seed --HKDF-SHA256(salt=32x00, info="pod-recovery-v1", L=32)--> ed25519 seed
//! ```
//!
//! 服务端只存恢复公钥；找回时用恢复私钥签 `pod-v4-recover` canonical。
//!
//! 本模块只提供纯函数/内存句柄；种子展示一次的 UI 责任在宿主，禁止落盘/日志。

use std::fmt;

use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};
use rand_core::{OsRng, RngCore};
use sha2::{Digest as _, Sha256};
use zeroize::{Zeroize, Zeroizing};

use super::{CryptoError, PUBLIC_KEY_BASE64URL_LEN, base64url_decode, base64url_encode};

/// 恢复种子字节数（128-bit）。
pub const RECOVERY_SEED_BYTES: usize = 16;
/// 恢复种子 Crockford 字符数（26 × 5 = 130 bit，末字符低 2 位为 0）。
pub const RECOVERY_SEED_CHARS: usize = 26;
/// 恢复种子 HKDF info（冻结；不要改成 v4，已有黄金向量按此生成）。
pub const RECOVERY_HKDF_INFO: &[u8] = b"pod-recovery-v1";

const RECOVERY_ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const RECOVERY_PROOF_DOMAIN: &str = "pod-v4-recovery-proof";
const PASSWORD_LOGIN_DOMAIN: &str = "pod-v4-password-login";
const DEVICE_REQUEST_DOMAIN: &str = "pod-v4-device-request";
const APPROVE_DEVICE_DOMAIN: &str = "pod-v4-approve-device";
const RECOVER_DOMAIN: &str = "pod-v4-recover";
const LOGIN_DOMAIN: &str = "pod-v4-login";

/// 恢复种子（内存中 Zeroize；`Debug` 脱敏）。
#[derive(Clone, PartialEq, Eq)]
pub struct RecoverySeed(Zeroizing<[u8; RECOVERY_SEED_BYTES]>);

impl RecoverySeed {
    /// 生成 128-bit CSPRNG 种子。
    #[must_use]
    pub fn generate() -> Self {
        let mut bytes = [0_u8; RECOVERY_SEED_BYTES];
        OsRng.fill_bytes(&mut bytes);
        Self(Zeroizing::new(bytes))
    }

    /// 从原始 16 字节构造（仅供测试/解码）。
    #[must_use]
    pub fn from_bytes(bytes: [u8; RECOVERY_SEED_BYTES]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// 原始字节视图（只用于派生；不得落盘/日志）。
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; RECOVERY_SEED_BYTES] {
        &self.0
    }

    /// 编码为 26 字符 Crockford base32 小写。
    #[must_use]
    pub fn encode(&self) -> String {
        encode_seed(self.as_bytes())
    }

    /// 展示形：`xxxxx-xxxxx-xxxxx-xxxxx-xxxxxx`。
    #[must_use]
    pub fn display(&self) -> String {
        format_seed(&self.encode())
    }

    /// 解析用户输入的种子：忽略大小写/空格/连字符，校验 26 字符与末字符低 2 位。
    pub fn parse(raw: &str) -> Result<Self, CryptoError> {
        decode_seed(raw).map(Self::from_bytes)
    }

    /// 派生恢复密钥。
    #[must_use]
    pub fn derive_key(&self) -> RecoveryKey {
        RecoveryKey::from_seed(self)
    }
}

impl fmt::Debug for RecoverySeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoverySeed(<redacted>)")
    }
}

impl Drop for RecoverySeed {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// 恢复密钥对（ed25519）；只暴露公钥/签名，不暴露私钥字节。
#[derive(Clone)]
pub struct RecoveryKey {
    signing: SigningKey,
}

impl RecoveryKey {
    /// 从种子经 HKDF-SHA256 派生 ed25519 密钥对。
    #[must_use]
    pub fn from_seed(seed: &RecoverySeed) -> Self {
        let kdf = hkdf_sha256_32(seed.as_bytes(), &[0_u8; 32], RECOVERY_HKDF_INFO);
        Self {
            signing: SigningKey::from_bytes(&kdf),
        }
    }

    /// 恢复公钥 base64url（无填充，43 字符）。
    #[must_use]
    pub fn public_key_base64url(&self) -> String {
        base64url_encode(self.signing.verifying_key().as_bytes())
    }

    /// 恢复公钥原始字节。
    #[must_use]
    pub fn public_key_bytes(&self) -> [u8; 32] {
        *self.signing.verifying_key().as_bytes()
    }

    /// 恢复公钥指纹（SHA-256(raw32)[0:8] 小写 16 hex）。
    #[must_use]
    pub fn fingerprint(&self) -> String {
        recovery_fingerprint(&self.public_key_bytes())
    }

    /// 对任意 canonical 字节签名，返回 base64url（86 字符）。
    #[must_use]
    pub fn sign(&self, message: &str) -> String {
        base64url_encode(&self.signing.sign(message.as_bytes()).to_bytes())
    }
}

impl fmt::Debug for RecoveryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryKey(<redacted>)")
    }
}

/// 恢复公钥指纹：SHA-256(raw 32B)[0:8] 小写 16 hex。
#[must_use]
pub fn recovery_fingerprint(public_key: &[u8; 32]) -> String {
    let digest = super::sha256(public_key);
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 恢复 challenge 绑定的 `newPasswordHash`：SHA-256(UTF-8 原样密码) 小写 hex 64。
#[must_use]
pub fn password_sha256_hex(password: &str) -> String {
    let digest = super::sha256(password.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 校验恢复公钥 base64url 并返回原始 32 字节。
pub fn parse_public_key_base64url(raw: &str) -> Result<[u8; 32], CryptoError> {
    if raw.len() != PUBLIC_KEY_BASE64URL_LEN {
        return Err(CryptoError::InvalidPublicKey("长度应为 43".to_owned()));
    }
    let bytes = base64url_decode(raw)?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| CryptoError::InvalidPublicKey("解码后不是 32 字节".to_owned()))?;
    Ok(bytes)
}

/// 用恢复公钥校验 canonical 签名（签名必须是 86 字符 base64url）。
pub fn verify_recovery_signature(public_key: &[u8; 32], message: &str, signature: &str) -> bool {
    let Ok(key) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    let Ok(raw) = base64url_decode(signature) else {
        return false;
    };
    let Ok(sig_bytes) = <[u8; 64]>::try_from(raw.as_slice()) else {
        return false;
    };
    key.verify_strict(
        message.as_bytes(),
        &ed25519_dalek::Signature::from_bytes(&sig_bytes),
    )
    .is_ok()
}

/// 构造注册时的恢复公钥持有证明 canonical。
#[must_use]
pub fn build_recovery_proof_message(recovery_pubkey: &str, at: i64) -> String {
    format!("{RECOVERY_PROOF_DOMAIN}\n{recovery_pubkey}\n{at}")
}

/// 构造密码+设备登录 canonical（角色固定字面量 app）。
#[must_use]
pub fn build_password_login_message(
    account_id: &str,
    device_id: &str,
    nonce: &str,
    at: i64,
) -> String {
    format!("{PASSWORD_LOGIN_DOMAIN}\n{account_id}\n{device_id}\napp\n{nonce}\n{at}")
}

/// 构造 v0.4 设备登录 canonical（含 role）。
#[must_use]
pub fn build_login_message_v4(
    account_id: &str,
    device_id: &str,
    role: &str,
    nonce: &str,
    at: i64,
) -> String {
    format!("{LOGIN_DOMAIN}\n{account_id}\n{device_id}\n{role}\n{nonce}\n{at}")
}

/// 构造新设备 pending proof canonical；roles 必须已规范化为字典序逗号串。
#[must_use]
pub fn build_device_request_message(
    account_id: &str,
    roles: &str,
    pubkey: &str,
    at: i64,
) -> String {
    format!("{DEVICE_REQUEST_DOMAIN}\n{account_id}\n{roles}\n{pubkey}\n{at}")
}

/// 构造老设备批准 pending canonical。
#[must_use]
pub fn build_approve_device_message(
    account_id: &str,
    request_id: &str,
    pubkey: &str,
    fingerprint: &str,
    roles: &str,
    at: i64,
) -> String {
    format!(
        "{APPROVE_DEVICE_DOMAIN}\n{account_id}\n{request_id}\n{pubkey}\n{fingerprint}\n{roles}\n{at}"
    )
}

/// 构造恢复 canonical。
#[must_use]
pub fn build_recover_message(
    account_id: &str,
    new_device_pubkey: &str,
    new_recovery_pubkey: &str,
    new_password_hash: &str,
    nonce: &str,
    at: i64,
) -> String {
    format!(
        "{RECOVER_DOMAIN}\n{account_id}\n{new_device_pubkey}\n{new_recovery_pubkey}\n{new_password_hash}\n{nonce}\n{at}"
    )
}

/// 把角色集合规范化为字典序逗号串（只允许 app/harness）。
pub fn canonical_roles(raw: &[String]) -> Result<String, CryptoError> {
    let mut roles: Vec<&str> = Vec::with_capacity(raw.len());
    for role in raw {
        if role != "app" && role != "harness" {
            return Err(CryptoError::InvalidCanonicalField {
                field: "roles",
                reason: "只允许 app/harness",
            });
        }
        if !roles.contains(&role.as_str()) {
            roles.push(role);
        }
    }
    if roles.is_empty() {
        return Err(CryptoError::InvalidCanonicalField {
            field: "roles",
            reason: "不能为空",
        });
    }
    roles.sort_unstable();
    Ok(roles.join(","))
}

/// 把 16 字节种子编码为 26 字符 Crockford（末字符低 2 位补 0）。
#[must_use]
pub fn encode_seed(seed: &[u8; RECOVERY_SEED_BYTES]) -> String {
    let mut bits = [0_u8; RECOVERY_SEED_CHARS * 5];
    for (index, byte) in seed.iter().enumerate() {
        for bit in 0..8 {
            bits[index * 8 + bit] = (byte >> (7 - bit)) & 1;
        }
    }
    // 128..130 已经是 0（末 2 bit padding）。
    let mut out = String::with_capacity(RECOVERY_SEED_CHARS);
    for chunk in bits.as_chunks::<5>().0 {
        let mut value = 0_u8;
        for bit in chunk {
            value = (value << 1) | *bit;
        }
        out.push(char::from(RECOVERY_ALPHABET[value as usize]));
    }
    out
}

/// 解析 26 字符 Crockford 种子；忽略大小写/空格/连字符，校验末字符低 2 位为 0。
pub fn decode_seed(raw: &str) -> Result<[u8; RECOVERY_SEED_BYTES], CryptoError> {
    let normalized: String = raw
        .chars()
        .filter(|ch| !matches!(ch, '-' | ' ' | '\t' | '\n' | '\r'))
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if normalized.len() != RECOVERY_SEED_CHARS {
        return Err(CryptoError::InvalidKeyMaterial("恢复种子应为 26 字符"));
    }
    let mut values = [0_u8; RECOVERY_SEED_CHARS];
    for (index, ch) in normalized.bytes().enumerate() {
        let Some(value) = RECOVERY_ALPHABET
            .iter()
            .position(|candidate| *candidate == ch)
        else {
            return Err(CryptoError::InvalidKeyMaterial("恢复种子含非法字符"));
        };
        values[index] = value as u8;
    }
    if values[RECOVERY_SEED_CHARS - 1] & 0b11 != 0 {
        return Err(CryptoError::InvalidKeyMaterial("恢复种子末字符填充位非法"));
    }
    let mut bits = [0_u8; RECOVERY_SEED_CHARS * 5];
    for (index, value) in values.iter().enumerate() {
        for bit in 0..5 {
            bits[index * 5 + bit] = (value >> (4 - bit)) & 1;
        }
    }
    let mut seed = [0_u8; RECOVERY_SEED_BYTES];
    for (index, byte) in seed.iter_mut().enumerate() {
        let mut value = 0_u8;
        for bit in 0..8 {
            value = (value << 1) | bits[index * 8 + bit];
        }
        *byte = value;
    }
    Ok(seed)
}

/// 展示形：5+5+5+5+6，用连字符连接。
#[must_use]
pub fn format_seed(encoded: &str) -> String {
    if encoded.len() != RECOVERY_SEED_CHARS {
        return encoded.to_owned();
    }
    [
        &encoded[0..5],
        &encoded[5..10],
        &encoded[10..15],
        &encoded[15..20],
        &encoded[20..26],
    ]
    .join("-")
}

/// HKDF-SHA256，L=32；salt 传 32 个 0 表示空 salt（RFC 5869）。
#[must_use]
fn hkdf_sha256_32(ikm: &[u8], salt: &[u8; 32], info: &[u8]) -> [u8; 32] {
    let prk = hmac_sha256(salt, ikm);
    let mut input = Vec::with_capacity(info.len() + 1);
    input.extend_from_slice(info);
    input.push(1);
    hmac_sha256(&prk, &input)
}

/// 最小 HMAC-SHA256（只在本模块使用；不引入额外 crate）。
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut key_block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = [0_u8; BLOCK];
    let mut outer = [0_u8; BLOCK];
    for index in 0..BLOCK {
        inner[index] = key_block[index] ^ 0x36;
        outer[index] = key_block[index] ^ 0x5c;
    }
    let mut inner_hasher = Sha256::new();
    inner_hasher.update(inner);
    inner_hasher.update(data);
    let inner_digest = inner_hasher.finalize();
    let mut outer_hasher = Sha256::new();
    outer_hasher.update(outer);
    outer_hasher.update(inner_digest);
    let digest = outer_hasher.finalize();
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_vector_roundtrips_and_matches_frozen_encoding() {
        let seed = RecoverySeed::from_bytes([
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ]);
        assert_eq!(seed.encode(), "000g40r40m30e209185gr38e1w");
        assert_eq!(seed.display(), "000g4-0r40m-30e20-9185g-r38e1w");
        assert_eq!(RecoverySeed::parse(&seed.display()).expect("解析"), seed);
        assert!(RecoverySeed::parse("000g40r40m30e209185gr38e1x").is_err());
    }

    #[test]
    fn hkdf_and_ed25519_vector_match_external_vector() {
        let seed = RecoverySeed::from_bytes([
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ]);
        let key = seed.derive_key();
        assert_eq!(
            key.public_key_base64url(),
            "FLLiv4m0ouFBXf9EKBpEGMKLOU9YtSKLy1nT6LHtO90"
        );
        assert_eq!(key.fingerprint(), "6c2b7711c242dfc3");
        let message = build_recovery_proof_message(&key.public_key_base64url(), 123);
        let signature = key.sign(&message);
        assert!(verify_recovery_signature(
            &key.public_key_bytes(),
            &message,
            &signature
        ));
    }

    #[test]
    fn canonical_roles_are_sorted_and_deduplicated() {
        let roles = vec!["harness".to_owned(), "app".to_owned(), "app".to_owned()];
        assert_eq!(canonical_roles(&roles).expect("roles"), "app,harness");
    }
}
