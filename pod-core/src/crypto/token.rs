//! token 明文记录与脱敏容器（core/03 §5；草案 §2.4）。
//!
//! # 约束（core/03 §5.1）
//!
//! - token 为 32 字节 CSPRNG → base64url（**43 字符**），响应只返回一次；
//! - token **不出安全存储**：明文只存在于平台安全存储（DPAPI/Keystore 包裹）与鉴权瞬间
//!   的内存 [`Sensitive`]；不进 SQLite、日志、诊断包、事件/快照、URL/query、跨 FFI 边界；
//! - 客户端不解析 token 内容（不假定 JWT）；SQLite 只存「是否存在」标记（`db` 的 `meta`）。
//!
//! # 记录格式（core/03 §5.2）
//!
//! 明文负载（JSON，由平台 [`SecretStore`] 加密包裹后落盘）：
//!
//! ```json
//! {"formatVersion":1,"serverOrigin":"https://pod.example.com","accountId":"acc0000000001",
//!  "deviceId":"d1","keyId":"<22 字符>","role":"app","token":"<43 字符>","issuedAt":1766580000000}
//! ```
//!
//! 存储名 `base64url(sha256(serverOrigin+"\0"+accountId)[0..16])`（22 字符，避免账号
//! 明文进文件名）；读出校验 `keyId`/`deviceId`/`role`/`accountId` 一致，否则视为损坏
//! （丢弃 + 重登）。

use std::fmt;

use zeroize::Zeroize;

use crate::protocol::types::Role;

use super::keys::KeyId;
use super::store::{KeyStoreError, SecretNamespace, SecretStore};
use super::{CryptoError, TOKEN_BASE64URL_LEN, base64url_decode, base64url_encode, sha256};

/// 脱敏容器：`Debug` 输出 `Sensitive(<redacted>)`，**不实现 `Display`/`Serialize`**，
/// drop 时对内部值 `zeroize`（core/03 §5.2/§8）。
pub struct Sensitive<T: Zeroize> {
    value: T,
}

impl<T: Zeroize> Sensitive<T> {
    /// 包装一个敏感值。
    pub fn new(value: T) -> Self {
        Self { value }
    }

    /// 短暂读取内部值（只在鉴权中间件/序列化边界处调用，勿复制扩散）。
    pub fn expose(&self) -> &T {
        &self.value
    }
}

impl Sensitive<String> {
    /// token 明文字符串视图（鉴权 `Authorization` 头构造时短暂使用）。
    #[must_use]
    pub fn expose_str(&self) -> &str {
        &self.value
    }

    /// token 明文长度（诊断用，不暴露内容）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.value.len()
    }

    /// 是否为空（空 token 不会来自服务端，防御用）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }
}

impl<T: Zeroize> Drop for Sensitive<T> {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

impl<T: Zeroize> Zeroize for Sensitive<T> {
    /// 显式清零内部值（`drop` 之外也可由外部容器调用；幂等）。
    fn zeroize(&mut self) {
        self.value.zeroize();
    }
}

impl<T: Zeroize> fmt::Debug for Sensitive<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sensitive(<redacted>)")
    }
}

impl<T: Zeroize + PartialEq> PartialEq for Sensitive<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: Zeroize + Eq> Eq for Sensitive<T> {}

/// 一次登录拿到的 token 记录（`role` 为 app/harness，与 `deviceId` 绑定）。
pub struct TokenRecord {
    /// 记录格式版本（当前 1）。
    pub format_version: u8,
    /// 服务端 origin（`scheme://host[:port]`，用于命名空间隔离/换服不串 token）。
    pub server_origin: String,
    /// 账号 id（13 字符 Crockford base32）。
    pub account_id: String,
    /// 设备 id（`d{n}`）。
    pub device_id: String,
    /// 设备密钥 `keyId`（绑定校验，core/03 §5.2）。
    pub key_id: KeyId,
    /// 角色（`app` / `harness`）。
    pub role: Role,
    /// token 明文（**不打印/不序列化到日志**）。
    token: Sensitive<String>,
    /// 签发时间（毫秒）。
    pub issued_at: i64,
}

impl TokenRecord {
    /// 当前记录格式版本（升级时递增并兼容旧版本读取）。
    pub const FORMAT_VERSION: u8 = 1;

    /// 构造 token 记录（校验 token 编码与字段格式；不联网、不落盘）。
    pub fn new(
        server_origin: impl Into<String>,
        account_id: impl Into<String>,
        device_id: impl Into<String>,
        key_id: KeyId,
        role: Role,
        token: impl Into<String>,
        issued_at: i64,
    ) -> Result<Self, CryptoError> {
        let server_origin = server_origin.into();
        let account_id = account_id.into();
        let device_id = device_id.into();
        let token = token.into();
        if server_origin.trim().is_empty() {
            return Err(CryptoError::InvalidTokenRecord("serverOrigin 为空"));
        }
        if account_id.trim().is_empty() || device_id.trim().is_empty() {
            return Err(CryptoError::InvalidTokenRecord("accountId/deviceId 为空"));
        }
        if !role.is_known() {
            return Err(CryptoError::InvalidTokenRecord("role 为未知取值"));
        }
        if !is_valid_token(&token) {
            return Err(CryptoError::InvalidTokenRecord(
                "token 应为 43 字符 base64url（草案 §2.4）",
            ));
        }
        if issued_at < 0 {
            return Err(CryptoError::InvalidTokenRecord("issuedAt 不能为负"));
        }
        Ok(Self {
            format_version: Self::FORMAT_VERSION,
            server_origin,
            account_id,
            device_id,
            key_id,
            role,
            token: Sensitive::new(token),
            issued_at,
        })
    }

    /// token 明文视图（仅鉴权瞬间使用；勿存入事件/日志/SQLite）。
    #[must_use]
    pub fn token(&self) -> &str {
        self.token.expose_str()
    }

    /// 校验记录与当前身份一致（不一致视为损坏：丢弃 + 重登，core/03 §5.2）。
    pub fn validate_for(
        &self,
        server_origin: &str,
        account_id: &str,
        device_id: &str,
        key_id: &KeyId,
        role: &Role,
    ) -> Result<(), CryptoError> {
        if self.format_version != Self::FORMAT_VERSION {
            return Err(CryptoError::InvalidTokenRecord("不支持的格式版本"));
        }
        if self.server_origin != server_origin {
            return Err(CryptoError::TokenIdentityMismatch("serverOrigin"));
        }
        if self.account_id != account_id {
            return Err(CryptoError::TokenIdentityMismatch("accountId"));
        }
        if self.device_id != device_id {
            return Err(CryptoError::TokenIdentityMismatch("deviceId"));
        }
        if &self.key_id != key_id {
            return Err(CryptoError::TokenIdentityMismatch("keyId"));
        }
        if &self.role != role {
            return Err(CryptoError::TokenIdentityMismatch("role"));
        }
        Ok(())
    }

    /// 序列化为机密负载（JSON 字节；返回 [`zeroize::Zeroizing`] 在 drop 时清零）。
    ///
    /// 这是 token 明文唯一允许的「序列化」出口：只能交给平台 [`SecretStore`]，
    /// **不得**写入普通文件/日志/事件。
    #[must_use]
    pub fn to_secret_bytes(&self) -> zeroize::Zeroizing<Vec<u8>> {
        let value = serde_json::json!({
            "formatVersion": self.format_version,
            "serverOrigin": self.server_origin,
            "accountId": self.account_id,
            "deviceId": self.device_id,
            "keyId": self.key_id.as_str(),
            "role": self.role.as_str(),
            "token": self.token(),
            "issuedAt": self.issued_at,
        });
        zeroize::Zeroizing::new(value.to_string().into_bytes())
    }

    /// 从机密负载解析记录；任何字段缺失/格式非法 → [`CryptoError::InvalidTokenRecord`]
    /// （调用方丢弃并重新登录，不重试）。
    pub fn from_secret_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        let value: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|error| CryptoError::InvalidTokenRecord(json_reason(&error)))?;
        let format_version = value
            .get("formatVersion")
            .and_then(serde_json::Value::as_u64)
            .and_then(|raw| u8::try_from(raw).ok())
            .ok_or(CryptoError::InvalidTokenRecord("缺少 formatVersion"))?;
        if format_version != Self::FORMAT_VERSION {
            return Err(CryptoError::InvalidTokenRecord("不支持的格式版本"));
        }
        let string_field = |name: &'static str| -> Result<String, CryptoError> {
            value
                .get(name)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .ok_or(CryptoError::InvalidTokenRecord(
                    "缺少必填字符串字段（不显示字段值）",
                ))
        };
        let server_origin = string_field("serverOrigin")?;
        let account_id = string_field("accountId")?;
        let device_id = string_field("deviceId")?;
        let key_id = KeyId::parse(string_field("keyId")?)?;
        let role = Role::from_wire(&string_field("role")?);
        let token = string_field("token")?;
        let issued_at = value
            .get("issuedAt")
            .and_then(serde_json::Value::as_i64)
            .ok_or(CryptoError::InvalidTokenRecord("缺少 issuedAt"))?;
        Self::new(
            server_origin,
            account_id,
            device_id,
            key_id,
            role,
            token,
            issued_at,
        )
    }
}

impl fmt::Debug for TokenRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenRecord")
            .field("format_version", &self.format_version)
            .field("server_origin", &self.server_origin)
            .field("account_id", &self.account_id)
            .field("device_id", &self.device_id)
            .field("key_id", &self.key_id)
            .field("role", &self.role)
            .field("token", &"<redacted>")
            .field("issued_at", &self.issued_at)
            .finish()
    }
}

impl PartialEq for TokenRecord {
    fn eq(&self, other: &Self) -> bool {
        self.format_version == other.format_version
            && self.server_origin == other.server_origin
            && self.account_id == other.account_id
            && self.device_id == other.device_id
            && self.key_id == other.key_id
            && self.role == other.role
            && self.token == other.token
            && self.issued_at == other.issued_at
    }
}

impl Eq for TokenRecord {}

/// token 记录可被 [`Sensitive`] 包裹（`runtime::net` 的认证会话持有 `Sensitive<TokenRecord>`）：
/// `zeroize` 只清零 token 明文并复位元数据，其余字段不是机密。
impl Zeroize for TokenRecord {
    fn zeroize(&mut self) {
        self.token.zeroize();
        self.issued_at = 0;
        self.format_version = Self::FORMAT_VERSION;
        // 元数据非机密，置空以避免残留引用；`serverOrigin/accountId/deviceId` 均为公开标识。
        self.server_origin = String::new();
        self.account_id = String::new();
        self.device_id = String::new();
    }
}

/// 校验 token 明文格式（43 字符 base64url 无填充，草案 §2.4）。
#[must_use]
pub fn is_valid_token(raw: &str) -> bool {
    raw.len() == TOKEN_BASE64URL_LEN
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        && base64url_decode(raw).is_ok()
}

/// token 记录的存储名：`base64url(sha256(serverOrigin+"\0"+accountId)[0..16])`。
#[must_use]
pub fn token_secret_name(server_origin: &str, account_id: &str) -> String {
    let mut material = Vec::with_capacity(server_origin.len() + 1 + account_id.len());
    material.extend_from_slice(server_origin.as_bytes());
    material.push(0);
    material.extend_from_slice(account_id.as_bytes());
    let digest = sha256(&material);
    base64url_encode(&digest[..16])
}

/// 写入 token 记录（平台 [`SecretStore`] 负责加密包裹；不落明文）。
pub fn save_token(store: &dyn SecretStore, record: &TokenRecord) -> Result<(), CryptoError> {
    let name = token_secret_name(&record.server_origin, &record.account_id);
    let payload = record.to_secret_bytes();
    store
        .put(SecretNamespace::Token, &name, &payload)
        .map_err(|error: KeyStoreError| CryptoError::KeyStore(error))
}

/// 读取 token 记录（不存在/损坏/与当前身份不匹配由调用方决定丢弃 + 重登）。
pub fn load_token(
    store: &dyn SecretStore,
    server_origin: &str,
    account_id: &str,
) -> Result<Option<TokenRecord>, CryptoError> {
    let name = token_secret_name(server_origin, account_id);
    let Some(payload) = store
        .get(SecretNamespace::Token, &name)
        .map_err(|error: KeyStoreError| CryptoError::KeyStore(error))?
    else {
        return Ok(None);
    };
    TokenRecord::from_secret_bytes(&payload).map(Some)
}

/// 删除 token 记录（登出/401 终态/轮换前）。
pub fn remove_token(
    store: &dyn SecretStore,
    server_origin: &str,
    account_id: &str,
) -> Result<bool, CryptoError> {
    let name = token_secret_name(server_origin, account_id);
    store
        .delete(SecretNamespace::Token, &name)
        .map_err(|error: KeyStoreError| CryptoError::KeyStore(error))
}

/// JSON 解析失败原因（serde 错误文本不含输入值，安全）。
fn json_reason(error: &serde_json::Error) -> &'static str {
    if error.is_syntax() {
        "JSON 语法非法"
    } else if error.is_data() {
        "JSON 字段类型非法"
    } else {
        "JSON 解析失败"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::DeviceKey;
    use crate::crypto::keys::is_valid_key_id;
    use crate::crypto::store::InMemorySecretStore;

    const ORIGIN: &str = "https://pod.example.com";
    const ACCOUNT: &str = "acc0000000001";
    const DEVICE: &str = "d1";
    /// 43 字符 base64url（32 字节测试 token，非真实凭据）。
    const TOKEN: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

    fn record() -> TokenRecord {
        let key = DeviceKey::from_seed([9_u8; 32]);
        TokenRecord::new(
            ORIGIN,
            ACCOUNT,
            DEVICE,
            key.key_id().clone(),
            Role::App,
            TOKEN,
            1_766_580_000_000,
        )
        .expect("token 记录")
    }

    #[test]
    fn token_record_roundtrips_through_secret_store() {
        let store = InMemorySecretStore::new();
        let record = record();
        save_token(&store, &record).expect("保存");
        assert_eq!(store.len(), 1);

        let loaded = load_token(&store, ORIGIN, ACCOUNT)
            .expect("读取")
            .expect("存在");
        assert_eq!(loaded, record);
        assert_eq!(loaded.token(), TOKEN);
        loaded
            .validate_for(ORIGIN, ACCOUNT, DEVICE, &record.key_id, &Role::App)
            .expect("身份一致");

        assert!(remove_token(&store, ORIGIN, ACCOUNT).expect("删除"));
        assert!(load_token(&store, ORIGIN, ACCOUNT).expect("读取").is_none());
    }

    #[test]
    fn token_record_validates_identity_and_format() {
        let record = record();
        assert!(matches!(
            record.validate_for(ORIGIN, "acc0000000002", DEVICE, &record.key_id, &Role::App),
            Err(CryptoError::TokenIdentityMismatch("accountId"))
        ));
        assert!(matches!(
            record.validate_for("https://other", ACCOUNT, DEVICE, &record.key_id, &Role::App),
            Err(CryptoError::TokenIdentityMismatch("serverOrigin"))
        ));
        assert!(matches!(
            record.validate_for(ORIGIN, ACCOUNT, "d2", &record.key_id, &Role::App),
            Err(CryptoError::TokenIdentityMismatch("deviceId"))
        ));
        assert!(matches!(
            record.validate_for(ORIGIN, ACCOUNT, DEVICE, &record.key_id, &Role::Harness),
            Err(CryptoError::TokenIdentityMismatch("role"))
        ));

        let key_id = record.key_id.clone();
        assert!(
            TokenRecord::new(
                ORIGIN,
                ACCOUNT,
                DEVICE,
                key_id.clone(),
                Role::App,
                "short",
                0
            )
            .is_err()
        );
        assert!(
            TokenRecord::new(
                ORIGIN,
                ACCOUNT,
                DEVICE,
                key_id,
                Role::App,
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                0
            )
            .is_err(),
            "带填充的 token 编码非法"
        );
        assert!(
            TokenRecord::new(
                "",
                ACCOUNT,
                DEVICE,
                record.key_id.clone(),
                Role::App,
                TOKEN,
                0
            )
            .is_err()
        );
    }

    #[test]
    fn secret_bytes_roundtrip_and_corruption_rejected() {
        let record = record();
        let bytes = record.to_secret_bytes();
        let decoded = TokenRecord::from_secret_bytes(&bytes).expect("解析");
        assert_eq!(decoded, record);

        assert!(TokenRecord::from_secret_bytes(b"{not json").is_err());
        assert!(TokenRecord::from_secret_bytes(br#"{"formatVersion":1}"#).is_err());
        let text = String::from_utf8(bytes.to_vec()).expect("utf8");
        let broken = text.replace("\"formatVersion\":1", "\"formatVersion\":2");
        assert!(TokenRecord::from_secret_bytes(broken.as_bytes()).is_err());
    }

    #[test]
    fn sensitive_redacts_and_hides_values() {
        let record = record();
        let debug = format!("{record:?}");
        assert!(!debug.contains(TOKEN), "Debug 不得泄露 token：{debug}");
        assert!(debug.contains("<redacted>"));
        let sensitive = Sensitive::new("hunter2".to_owned());
        assert_eq!(format!("{sensitive:?}"), "Sensitive(<redacted>)");
        assert_eq!(sensitive.expose_str(), "hunter2");

        // token 命名不含账号明文且稳定。
        let name = token_secret_name(ORIGIN, ACCOUNT);
        assert_eq!(name.len(), 22);
        assert!(!name.contains(ACCOUNT));
        assert_eq!(name, token_secret_name(ORIGIN, ACCOUNT));
        assert_ne!(name, token_secret_name(ORIGIN, "acc0000000002"));
    }

    #[test]
    fn valid_key_ids_are_accepted() {
        let key = DeviceKey::from_seed([1_u8; 32]);
        assert!(is_valid_key_id(key.key_id().as_str()));
        assert!(is_valid_token(TOKEN));
        assert!(!is_valid_token(""));
    }
}
