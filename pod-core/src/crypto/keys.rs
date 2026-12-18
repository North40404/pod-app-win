//! 设备密钥：Ed25519 私钥句柄、公钥/签名编码、`keyId` 与可落盘记录格式（core/03 §2）。
//!
//! # 内存形态
//!
//! [`DeviceKey`] 只在内存中持有 32 字节 seed（[`zeroize::Zeroizing`] 包裹，drop 清零）
//! 与派生的公钥；签名时临时构造 `ed25519_dalek::SigningKey`（同样在 drop 时清零）。
//! `Debug` 一律脱敏，**没有** `Display`/`Serialize`/`export_seed`（core/03 §3.1/§8）。
//!
//! # 落盘记录（[`DeviceKeyRecord`]）
//!
//! 平台实现（DPAPI/Keystore）负责把 [`DeviceKeyRecord::to_bytes`] 的输出**加密包裹**后
//! 落盘；本模块只定义明文负载格式，与 core/03 §3.3 对齐：
//!
//! ```text
//! magic "PODK"(4) | formatVersion(1)=1 | alg(1)=1(ed25519) | keyIdLen(1)=22
//! | keyId(22, base64url) | seed(32)
//! ```
//!
//! `keyId = base64url(sha256(pubkey)[0..16])`（22 字符）：**仅本地**文件命名/日志/关联，
//! 不参与协议（草案 §2.1）。

use std::fmt;
use std::str::FromStr;

use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};
use rand_core::OsRng;
use zeroize::Zeroizing;

use super::{
    CryptoError, KEY_RECORD_FORMAT_VERSION, KEY_RECORD_MAGIC, PUBLIC_KEY_BASE64URL_LEN,
    PUBLIC_KEY_LEN, SEED_LEN, SIGNATURE_BASE64URL_LEN, SIGNATURE_LEN, base64url_decode,
    base64url_encode, sha256,
};

/// Ed25519 公钥的本地标识（`base64url(sha256(pubkey)[0..16])`，22 字符）。
///
/// 只用于本地文件命名、日志关联与 keyId 校验；**不参与协议**（草案 §2.1）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyId(String);

impl KeyId {
    /// 由 32 字节原始公钥派生。
    #[must_use]
    pub fn from_public_key(public_key: &[u8; PUBLIC_KEY_LEN]) -> Self {
        derive_key_id(public_key)
    }

    /// 线上字符串（22 字符 base64url，无填充）。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 由字符串还原并校验格式（22 字符 base64url 无填充）。
    pub fn parse(raw: impl Into<String>) -> Result<Self, CryptoError> {
        let raw = raw.into();
        if is_valid_key_id(&raw) {
            Ok(Self(raw))
        } else {
            Err(CryptoError::InvalidKeyRecord("keyId 格式非法"))
        }
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for KeyId {
    type Err = CryptoError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

/// `keyId` 格式校验：22 字符 base64url（`[A-Za-z0-9_-]`）无填充。
#[must_use]
pub fn is_valid_key_id(raw: &str) -> bool {
    raw.len() == 22
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// 由公钥派生 `keyId`：`base64url(sha256(pubkey)[0..16])`（core/03 §2.1）。
#[must_use]
pub fn derive_key_id(public_key: &[u8; PUBLIC_KEY_LEN]) -> KeyId {
    let digest = sha256(public_key);
    // 前 16 字节 → base64url 22 字符（16*8=128 bit → ceil(128/6)=22）。
    KeyId(base64url_encode(&digest[..16]))
}

/// Ed25519 签名（64 字节；线上为 base64url 86 字符，草案 §2.1）。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ed25519Signature([u8; SIGNATURE_LEN]);

impl Ed25519Signature {
    /// 由 64 字节原始签名构造。
    #[must_use]
    pub const fn from_bytes(bytes: [u8; SIGNATURE_LEN]) -> Self {
        Self(bytes)
    }

    /// 由 base64url 无填充串解码（结构非法的判定先于验签，草案 §2.3）。
    pub fn from_base64url(text: &str) -> Result<Self, CryptoError> {
        if text.len() != SIGNATURE_BASE64URL_LEN {
            return Err(CryptoError::InvalidSignature(format!(
                "长度应为 {SIGNATURE_BASE64URL_LEN} 字符"
            )));
        }
        let raw = base64url_decode(text)
            .map_err(|_| CryptoError::InvalidSignature("解码失败".to_owned()))?;
        let bytes: [u8; SIGNATURE_LEN] = raw.try_into().map_err(|_| {
            CryptoError::InvalidSignature(format!("解码后应为 {SIGNATURE_LEN} 字节"))
        })?;
        Ok(Self(bytes))
    }

    /// 原始签名字节。
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; SIGNATURE_LEN] {
        &self.0
    }

    /// 线上编码（base64url 无填充，86 字符）。
    #[must_use]
    pub fn to_base64url(&self) -> String {
        base64url_encode(&self.0)
    }
}

impl fmt::Debug for Ed25519Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 签名原文不进日志（core/03 §8）；只给长度。
        f.debug_struct("Ed25519Signature")
            .field("len", &SIGNATURE_LEN)
            .finish()
    }
}

/// 公钥 base64url → 32 字节原始公钥（43 字符、无填充，草案 §2.1）。
pub fn public_key_from_base64url(text: &str) -> Result<[u8; PUBLIC_KEY_LEN], CryptoError> {
    if text.len() != PUBLIC_KEY_BASE64URL_LEN {
        return Err(CryptoError::InvalidPublicKey(format!(
            "长度应为 {PUBLIC_KEY_BASE64URL_LEN} 字符"
        )));
    }
    let raw =
        base64url_decode(text).map_err(|error| CryptoError::InvalidPublicKey(error.to_string()))?;
    let bytes: [u8; PUBLIC_KEY_LEN] = raw
        .try_into()
        .map_err(|_| CryptoError::InvalidPublicKey(format!("解码后应为 {PUBLIC_KEY_LEN} 字节")))?;
    Ok(bytes)
}

/// 32 字节原始公钥 → base64url 无填充（43 字符）。
#[must_use]
pub fn public_key_to_base64url(public_key: &[u8; PUBLIC_KEY_LEN]) -> String {
    base64url_encode(public_key)
}

/// 设备密钥算法标识（当前只有 Ed25519；为升级留位，core/03 §2.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAlg {
    /// Ed25519 纯模式（RFC 8032）。
    Ed25519,
}

impl KeyAlg {
    /// 记录中的算法编号（1 = ed25519）。
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Ed25519 => 1,
        }
    }

    /// 由记录编号还原；未知返回 `None`（记录视为损坏）。
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Ed25519),
            _ => None,
        }
    }
}

/// 内存中的设备密钥句柄（seed 由 [`Zeroizing`] 包裹，drop 清零）。
///
/// **不暴露 seed**：只提供签名、公钥与 `keyId` 查询；公开 API 无 `export_seed`
/// （core/03 §3.1「私钥不出安全存储」的内存侧等价约束）。
pub struct DeviceKey {
    seed: Zeroizing<[u8; SEED_LEN]>,
    key_id: KeyId,
    public_key: [u8; PUBLIC_KEY_LEN],
}

impl DeviceKey {
    /// 由 32 字节 seed 构造（RFC 8032 私钥种子；测试/平台解包后使用）。
    #[must_use]
    pub fn from_seed(seed: [u8; SEED_LEN]) -> Self {
        let signing = SigningKey::from_bytes(&seed);
        let public_key = signing.verifying_key().to_bytes();
        Self {
            seed: Zeroizing::new(seed),
            key_id: derive_key_id(&public_key),
            public_key,
        }
    }

    /// 用操作系统 CSPRNG 生成新设备密钥（注册/首启用；core/03 §2.2 `absent → generated`）。
    #[must_use]
    pub fn generate() -> Self {
        let signing = SigningKey::generate(&mut OsRng);
        let seed = signing.to_bytes();
        let public_key = signing.verifying_key().to_bytes();
        Self {
            seed: Zeroizing::new(seed),
            key_id: derive_key_id(&public_key),
            public_key,
        }
    }

    /// 本地 `keyId`（不参与协议）。
    #[must_use]
    pub fn key_id(&self) -> &KeyId {
        &self.key_id
    }

    /// 32 字节原始公钥。
    #[must_use]
    pub const fn public_key(&self) -> &[u8; PUBLIC_KEY_LEN] {
        &self.public_key
    }

    /// 公钥线上编码（base64url 无填充，43 字符）。
    #[must_use]
    pub fn public_key_base64url(&self) -> String {
        public_key_to_base64url(&self.public_key)
    }

    /// 对任意消息签名（调用方须先用 [`super::signing::build_login_message`] 构造
    /// 域分离的 canonical string，**禁止**直接签 JSON 或已有签名）。
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> Ed25519Signature {
        let signing = SigningKey::from_bytes(&self.seed);
        let signature = signing.sign(message);
        Ed25519Signature::from_bytes(signature.to_bytes())
    }

    /// 导出可落盘记录（平台实现负责加密包裹，core/03 §3.3）。
    #[must_use]
    pub fn to_record(&self) -> DeviceKeyRecord {
        DeviceKeyRecord {
            format_version: KEY_RECORD_FORMAT_VERSION,
            alg: KeyAlg::Ed25519,
            key_id: self.key_id.clone(),
            seed: Zeroizing::new(*self.seed),
        }
    }

    /// 由落盘记录还原并校验 `keyId`（防文件被替换/挪用到别的 keyId）。
    pub fn from_record(record: &DeviceKeyRecord) -> Result<Self, CryptoError> {
        let key = Self::from_seed(*record.seed);
        if key.key_id != record.key_id {
            return Err(CryptoError::InvalidKeyRecord("keyId 与 seed 派生不一致"));
        }
        Ok(key)
    }
}

impl fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceKey")
            .field("key_id", &self.key_id)
            .field("public_key", &base64url_encode(&self.public_key))
            .finish_non_exhaustive()
    }
}

/// 明文设备密钥记录（平台实现负责加密包裹；格式见模块文档）。
///
/// `Debug` 不打印 seed；`PartialEq` 按编码后字节比较（测试/去重）。
#[derive(Clone)]
pub struct DeviceKeyRecord {
    format_version: u8,
    alg: KeyAlg,
    key_id: KeyId,
    seed: Zeroizing<[u8; SEED_LEN]>,
}

impl DeviceKeyRecord {
    /// 记录格式版本。
    #[must_use]
    pub const fn format_version(&self) -> u8 {
        self.format_version
    }

    /// 算法标识。
    #[must_use]
    pub const fn alg(&self) -> KeyAlg {
        self.alg
    }

    /// `keyId`。
    #[must_use]
    pub fn key_id(&self) -> &KeyId {
        &self.key_id
    }

    /// 编码为可落盘字节（平台实现随后加密；返回 [`Zeroizing`] 以在 drop 时清零）。
    #[must_use]
    pub fn to_bytes(&self) -> Zeroizing<Vec<u8>> {
        let mut out = Vec::with_capacity(KEY_RECORD_MAGIC.len() + 3 + 22 + SEED_LEN);
        out.extend_from_slice(&KEY_RECORD_MAGIC);
        out.push(self.format_version);
        out.push(self.alg.as_u8());
        out.push(22);
        out.extend_from_slice(self.key_id.as_str().as_bytes());
        out.extend_from_slice(&*self.seed);
        Zeroizing::new(out)
    }

    /// 从落盘字节解码；格式/版本/算法/keyId 校验失败返回
    /// [`CryptoError::InvalidKeyRecord`]（不 panic、不回显 seed）。
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        let header = KEY_RECORD_MAGIC.len() + 3;
        if bytes.len() < header {
            return Err(CryptoError::InvalidKeyRecord("记录过短"));
        }
        if bytes[..KEY_RECORD_MAGIC.len()] != KEY_RECORD_MAGIC {
            return Err(CryptoError::InvalidKeyRecord("magic 不匹配"));
        }
        let format_version = bytes[4];
        if format_version != KEY_RECORD_FORMAT_VERSION {
            return Err(CryptoError::InvalidKeyRecord("不支持的格式版本"));
        }
        let alg = KeyAlg::from_u8(bytes[5]).ok_or(CryptoError::InvalidKeyRecord("算法未知"))?;
        let key_id_len = usize::from(bytes[6]);
        if key_id_len != 22 {
            return Err(CryptoError::InvalidKeyRecord("keyId 长度非法"));
        }
        if bytes.len() != header + key_id_len + SEED_LEN {
            return Err(CryptoError::InvalidKeyRecord("记录长度不符"));
        }
        let key_id_text = std::str::from_utf8(&bytes[header..header + key_id_len])
            .map_err(|_| CryptoError::InvalidKeyRecord("keyId 非 UTF-8"))?;
        let key_id = KeyId::parse(key_id_text)?;
        let mut seed = [0_u8; SEED_LEN];
        seed.copy_from_slice(&bytes[header + key_id_len..]);
        let record = Self {
            format_version,
            alg,
            key_id,
            seed: Zeroizing::new(seed),
        };
        // 立即校验 keyId 与 seed 一致，损坏记录不进入 `KeyStore` 语义。
        let derived = DeviceKey::from_seed(*record.seed);
        if derived.key_id() != &record.key_id {
            return Err(CryptoError::InvalidKeyRecord("keyId 与 seed 派生不一致"));
        }
        Ok(record)
    }
}

impl fmt::Debug for DeviceKeyRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceKeyRecord")
            .field("format_version", &self.format_version)
            .field("alg", &self.alg)
            .field("key_id", &self.key_id)
            .field("seed", &"<redacted>")
            .finish()
    }
}

impl PartialEq for DeviceKeyRecord {
    fn eq(&self, other: &Self) -> bool {
        self.format_version == other.format_version
            && self.alg == other.alg
            && self.key_id == other.key_id
            && self.seed[..] == other.seed[..]
    }
}

impl Eq for DeviceKeyRecord {}

/// 用公钥验签（`verify_strict`，拒绝弱公钥/非规范签名；core/03 §9.3）。
pub fn verify(
    public_key: &[u8; PUBLIC_KEY_LEN],
    message: &[u8],
    signature: &Ed25519Signature,
) -> Result<(), CryptoError> {
    let verifying = VerifyingKey::from_bytes(public_key)
        .map_err(|error| CryptoError::InvalidPublicKey(error.to_string()))?;
    let signature = ed25519_dalek::Signature::from_bytes(signature.as_bytes());
    verifying
        .verify_strict(message, &signature)
        .map_err(|_| CryptoError::BadSignature)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_seed() -> [u8; SEED_LEN] {
        // 仅测试用固定 seed（RFC 8032 Test 1 seed）。
        let mut seed = [0_u8; SEED_LEN];
        seed[0] = 0x9d;
        seed[1] = 0x61;
        seed[2] = 0xb1;
        seed[3] = 0x9d;
        seed[4] = 0xef;
        seed[5] = 0xfd;
        seed[6] = 0x5a;
        seed[7] = 0x60;
        seed[8] = 0xba;
        seed[9] = 0x84;
        seed[10] = 0x4a;
        seed[11] = 0xf4;
        seed[12] = 0x92;
        seed[13] = 0xec;
        seed[14] = 0x2c;
        seed[15] = 0xc4;
        seed[16] = 0x44;
        seed[17] = 0x49;
        seed[18] = 0xc5;
        seed[19] = 0x69;
        seed[20] = 0x7b;
        seed[21] = 0x32;
        seed[22] = 0x69;
        seed[23] = 0x19;
        seed[24] = 0x70;
        seed[25] = 0x3b;
        seed[26] = 0xac;
        seed[27] = 0x03;
        seed[28] = 0x1c;
        seed[29] = 0xae;
        seed[30] = 0x7f;
        seed[31] = 0x60;
        seed
    }

    #[test]
    fn seed_derives_rfc8032_test1_public_key() {
        let key = DeviceKey::from_seed(fixed_seed());
        assert_eq!(
            key.public_key_base64url(),
            "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"
        );
        assert_eq!(key.public_key_base64url().len(), PUBLIC_KEY_BASE64URL_LEN);
        assert!(is_valid_key_id(key.key_id().as_str()));
        assert_eq!(key.key_id().as_str().len(), 22);
    }

    #[test]
    fn sign_and_verify_roundtrip_and_tamper_rejected() {
        let key = DeviceKey::from_seed(fixed_seed());
        let message = b"pod-v4-login\nu1\nd1\nnonce\n1766580000000";
        let signature = key.sign(message);
        assert_eq!(signature.to_base64url().len(), SIGNATURE_BASE64URL_LEN);
        verify(key.public_key(), message, &signature).expect("验签应通过");

        // 改一字节：验签必须失败。
        let mut tampered = *signature.as_bytes();
        tampered[0] ^= 0x01;
        let tampered = Ed25519Signature::from_bytes(tampered);
        assert_eq!(
            verify(key.public_key(), message, &tampered),
            Err(CryptoError::BadSignature)
        );
        // 换消息：验签必须失败。
        assert!(verify(key.public_key(), b"other", &signature).is_err());
    }

    #[test]
    fn signature_encoding_is_strict() {
        let key = DeviceKey::from_seed(fixed_seed());
        let encoded = key.sign(b"x").to_base64url();
        assert_eq!(
            Ed25519Signature::from_base64url(&encoded)
                .expect("86 字符 base64url")
                .to_base64url(),
            encoded
        );
        assert!(Ed25519Signature::from_base64url("").is_err());
        assert!(Ed25519Signature::from_base64url(&format!("{encoded}=")).is_err());
        assert!(Ed25519Signature::from_base64url(&encoded[..80]).is_err());

        let pubkey = key.public_key_base64url();
        assert_eq!(
            public_key_from_base64url(&pubkey).expect("43 字符公钥"),
            *key.public_key()
        );
        assert!(public_key_from_base64url("bad").is_err());
    }

    #[test]
    fn key_record_roundtrips_and_rejects_corruption() {
        let key = DeviceKey::from_seed(fixed_seed());
        let record = key.to_record();
        let bytes = record.to_bytes();
        let decoded = DeviceKeyRecord::from_bytes(&bytes).expect("记录应可解码");
        assert_eq!(decoded, record);
        assert_eq!(decoded.format_version(), KEY_RECORD_FORMAT_VERSION);
        assert_eq!(decoded.alg(), KeyAlg::Ed25519);
        assert_eq!(decoded.key_id(), key.key_id());

        let restored = DeviceKey::from_record(&decoded).expect("seed 应与 keyId 一致");
        assert_eq!(restored.key_id(), key.key_id());
        assert_eq!(restored.public_key(), key.public_key());
        // Debug 不泄露 seed。
        let debug = format!("{record:?}");
        assert!(debug.contains("<redacted>"), "debug={debug}");
        assert!(!debug.contains(&format!("{:?}", fixed_seed())[1..8]));

        // 破坏 magic / 版本 / 长度 / keyId 都必须拒绝。
        let mut bad = bytes.to_vec();
        bad[0] = b'X';
        assert!(DeviceKeyRecord::from_bytes(&bad).is_err());
        let mut bad = bytes.to_vec();
        bad[4] = 9;
        assert!(DeviceKeyRecord::from_bytes(&bad).is_err());
        let mut bad = bytes.to_vec();
        bad.pop();
        assert!(DeviceKeyRecord::from_bytes(&bad).is_err());
        let mut bad = bytes.to_vec();
        // 篡改 seed 最后一字节（保持 keyId 不变）→ keyId 校验失败。
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        assert!(DeviceKeyRecord::from_bytes(&bad).is_err());
    }

    #[test]
    fn generate_produces_distinct_keys() {
        let first = DeviceKey::generate();
        let second = DeviceKey::generate();
        assert_ne!(first.public_key(), second.public_key());
        assert_ne!(first.key_id(), second.key_id());
        // 生成的密钥自洽：seed→record→keyId 一致。
        let record = DeviceKeyRecord::from_bytes(&first.to_record().to_bytes()).expect("记录");
        assert_eq!(record.key_id(), first.key_id());
    }
}
