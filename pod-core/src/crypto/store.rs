//! 安全存储抽象：设备密钥（[`KeyStore`]）与 token/机密（[`SecretStore`]）注入点。
//!
//! 平台实现归属（core/03 §3.1/§3.5，避免 core 引入平台 feature）：
//!
//! | 平台 | `KeyStore` / `SecretStore` 实现 |
//! |---|---|
//! | Windows | 宿主 `pod-app-win`：DPAPI（CurrentUser scope，core/03 §3.3） |
//! | Android | Kotlin 实现经 UniFFI 注入：AndroidKeyStore AES-GCM 包裹 seed（core/03 §3.4） |
//! | 测试/CI | 本模块的 [`InMemoryKeyStore`] / [`InMemorySecretStore`] |
//!
//! 约束：
//!
//! - 两个 trait 均要求 `Send + Sync`，可被内核后台任务共享；**方法同步阻塞**，
//!   宿主实现内部可自带短超时（core/03 §3.2：单次 2s，仅 `Unavailable`/`Timeout` 重试一次）；
//! - 错误**不携带明文**（不回显 seed/token），`Invalidated`（Keystore key 失效）不得重试，
//!   直接转「需重新注册设备」（core/03 §3.2）；
//! - 私钥只以 [`DeviceKeyRecord`] 的编码字节进出平台存储（平台实现负责加密包裹），
//!   core 不做落盘、不猜路径（core/01 §10）。

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use zeroize::Zeroizing;

use super::CryptoError;
use super::keys::{DeviceKeyRecord, KeyId};

/// 平台安全存储错误分类（core/03 §3.2/§6.3；**永不回显明文**）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyStoreError {
    /// 平台存储不可用（DPAPI 失败 / Keystore provider 异常）。
    #[error("安全存储不可用")]
    Unavailable,
    /// 平台调用超时（Binder/系统调用；仅该分类与 `Unavailable` 允许重试一次）。
    #[error("安全存储超时")]
    Timeout,
    /// 密钥被平台作废（Keystore key 失效/用户清除）；**不可重试**，转重新注册设备。
    #[error("设备密钥已失效，需要重新注册设备")]
    Invalidated,
    /// 存储内容损坏（magic/版本/密文校验失败）；按「需重新注册设备」处理。
    #[error("安全存储内容损坏")]
    Corrupt,
    /// 底层 I/O 错误（只保留可读文本，不含机密）。
    #[error("安全存储 I/O 错误：{0}")]
    Io(String),
    /// 平台未实现该操作（可选方法/只读测试替身）。
    #[error("安全存储不支持该操作：{0}")]
    Unsupported(&'static str),
}

/// 把平台存储错误收敛为 [`CryptoError`]（不重试；重试策略在调用方，core/03 §3.2）。
#[must_use]
pub fn key_store_error(error: KeyStoreError) -> CryptoError {
    CryptoError::KeyStore(error)
}

/// 机密命名空间（core/03 §3.1：固定枚举，不开放任意字符串）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretNamespace {
    /// Bearer token（`name = base64url(sha256(serverOrigin+"\0"+accountId)[0..16])`）。
    Token,
    /// 预留：本地游标 HMAC 密钥。
    CursorHmac,
}

impl SecretNamespace {
    /// 命名空间在平台存储中的键前缀（稳定值，不含账号明文）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::CursorHmac => "cursor_hmac",
        }
    }
}

/// 设备密钥存储（core/03 §3.1：`load`/`save`/`delete`；**不提供 seed 导出**）。
///
/// 实现必须把 [`DeviceKeyRecord::to_bytes`] 的明文负载加密包裹后落盘
/// （Windows DPAPI / Android Keystore，core/03 §3.3/§3.4），并在读取时校验完整性。
pub trait KeyStore: Send + Sync {
    /// 读取指定 `keyId` 的设备密钥记录；不存在返回 `Ok(None)`。
    fn load(&self, key_id: &KeyId) -> Result<Option<DeviceKeyRecord>, KeyStoreError>;
    /// 写入/覆盖设备密钥记录（原子写由平台实现保证）。
    fn save(&self, record: &DeviceKeyRecord) -> Result<(), KeyStoreError>;
    /// 删除记录；返回是否确有记录被删除。
    fn delete(&self, key_id: &KeyId) -> Result<bool, KeyStoreError>;
}

/// token 等机密存储（core/03 §3.1/§5.2：`get`/`put`/`delete`）。
///
/// `value` 是**已加密前的明文负载**（token 记录 JSON，见 [`super::token::TokenRecord`]）；
/// 平台实现负责把负载用设备/用户级密钥包裹后落盘（DPAPI / Keystore AES-GCM）。
pub trait SecretStore: Send + Sync {
    /// 读取机密负载；不存在返回 `Ok(None)`。返回 [`Zeroizing`]（drop 清零）。
    fn get(
        &self,
        namespace: SecretNamespace,
        name: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyStoreError>;
    /// 写入/覆盖机密负载。
    fn put(
        &self,
        namespace: SecretNamespace,
        name: &str,
        value: &[u8],
    ) -> Result<(), KeyStoreError>;
    /// 删除机密；返回是否确有记录被删除。
    fn delete(&self, namespace: SecretNamespace, name: &str) -> Result<bool, KeyStoreError>;
}

/// 取锁并忽略 poison（只说明某次持锁线程 panic，数据仍可用；与 `sync` 模块约定一致）。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 内存实现（测试/`test-fakes`；**不加密、不落盘**，只用于单元测试与 CI）。
#[derive(Default)]
pub struct InMemoryKeyStore {
    entries: Mutex<HashMap<String, DeviceKeyRecord>>,
    fail_next: Mutex<Option<KeyStoreError>>,
}

impl InMemoryKeyStore {
    /// 空存储。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 让下一次操作失败一次（故障注入，模拟 `Unavailable`/`Invalidated`，core/03 §3.5）。
    pub fn fail_next(&self, error: KeyStoreError) {
        *lock(&self.fail_next) = Some(error);
    }

    /// 记录条数（诊断/断言）。
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 清空（登出/重新注册设备）。
    pub fn clear(&self) {
        lock(&self.entries).clear();
    }

    fn take_failure(&self) -> Result<(), KeyStoreError> {
        match lock(&self.fail_next).take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl KeyStore for InMemoryKeyStore {
    fn load(&self, key_id: &KeyId) -> Result<Option<DeviceKeyRecord>, KeyStoreError> {
        self.take_failure()?;
        Ok(lock(&self.entries).get(key_id.as_str()).cloned())
    }

    fn save(&self, record: &DeviceKeyRecord) -> Result<(), KeyStoreError> {
        self.take_failure()?;
        lock(&self.entries).insert(record.key_id().as_str().to_owned(), record.clone());
        Ok(())
    }

    fn delete(&self, key_id: &KeyId) -> Result<bool, KeyStoreError> {
        self.take_failure()?;
        Ok(lock(&self.entries).remove(key_id.as_str()).is_some())
    }
}

impl std::fmt::Debug for InMemoryKeyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryKeyStore")
            .field("entries", &self.len())
            .finish()
    }
}

/// 机密存储键：`(namespace, name)`（namespace 只取 [`SecretNamespace::as_str`]）。
type SecretKey = (String, String);
/// 内存机密存储的内部映射（值在 drop 时 `zeroize`）。
type SecretMap = HashMap<SecretKey, Zeroizing<Vec<u8>>>;

/// 内存机密存储（测试/`test-fakes`；值在 drop 时 `zeroize`）。
#[derive(Default)]
pub struct InMemorySecretStore {
    entries: Mutex<SecretMap>,
    fail_next: Mutex<Option<KeyStoreError>>,
}

impl InMemorySecretStore {
    /// 空存储。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 让下一次操作失败一次（故障注入）。
    pub fn fail_next(&self, error: KeyStoreError) {
        *lock(&self.fail_next) = Some(error);
    }

    /// 记录条数。
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn take_failure(&self) -> Result<(), KeyStoreError> {
        match lock(&self.fail_next).take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl SecretStore for InMemorySecretStore {
    fn get(
        &self,
        namespace: SecretNamespace,
        name: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyStoreError> {
        self.take_failure()?;
        Ok(lock(&self.entries)
            .get(&(namespace.as_str().to_owned(), name.to_owned()))
            .map(|value| Zeroizing::new(value.to_vec())))
    }

    fn put(
        &self,
        namespace: SecretNamespace,
        name: &str,
        value: &[u8],
    ) -> Result<(), KeyStoreError> {
        self.take_failure()?;
        lock(&self.entries).insert(
            (namespace.as_str().to_owned(), name.to_owned()),
            Zeroizing::new(value.to_vec()),
        );
        Ok(())
    }

    fn delete(&self, namespace: SecretNamespace, name: &str) -> Result<bool, KeyStoreError> {
        self.take_failure()?;
        Ok(lock(&self.entries)
            .remove(&(namespace.as_str().to_owned(), name.to_owned()))
            .is_some())
    }
}

impl std::fmt::Debug for InMemorySecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemorySecretStore")
            .field("entries", &self.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::DeviceKey;

    fn key() -> DeviceKey {
        DeviceKey::from_seed([7_u8; 32])
    }

    #[test]
    fn key_store_roundtrips_save_load_delete() {
        let store = InMemoryKeyStore::new();
        assert!(store.is_empty());
        let device = key();
        let record = device.to_record();
        let key_id = device.key_id().clone();

        assert!(store.load(&key_id).expect("load").is_none());
        store.save(&record).expect("save");
        assert_eq!(store.len(), 1);
        let loaded = store.load(&key_id).expect("load").expect("记录存在");
        assert_eq!(loaded, record);
        assert_eq!(
            DeviceKey::from_record(&loaded).expect("还原").public_key(),
            device.public_key()
        );

        // 覆盖写同一 keyId 不新增行。
        store.save(&record).expect("save again");
        assert_eq!(store.len(), 1);

        assert!(store.delete(&key_id).expect("delete"));
        assert!(!store.delete(&key_id).expect("delete again"));
        assert!(store.load(&key_id).expect("load").is_none());
        store.clear();
        assert!(store.is_empty());
    }

    #[test]
    fn key_store_fault_injection_returns_classified_error() {
        let store = InMemoryKeyStore::new();
        let key_id = key().key_id().clone();
        store.fail_next(KeyStoreError::Unavailable);
        assert_eq!(store.load(&key_id), Err(KeyStoreError::Unavailable));
        // 只失败一次：下一次恢复正常。
        assert!(store.load(&key_id).expect("恢复").is_none());

        store.fail_next(KeyStoreError::Invalidated);
        let record = key().to_record();
        assert_eq!(store.save(&record), Err(KeyStoreError::Invalidated));
        assert!(store.is_empty());
    }

    #[test]
    fn secret_store_roundtrips_and_zeroizes() {
        let store = InMemorySecretStore::new();
        assert!(store.is_empty());
        store
            .put(SecretNamespace::Token, "name", b"secret-payload")
            .expect("put");
        assert_eq!(store.len(), 1);
        let value = store
            .get(SecretNamespace::Token, "name")
            .expect("get")
            .expect("存在");
        assert_eq!(&*value, b"secret-payload");
        // 不同 namespace 互不可见。
        assert!(
            store
                .get(SecretNamespace::CursorHmac, "name")
                .expect("get")
                .is_none()
        );
        assert!(
            store
                .delete(SecretNamespace::Token, "name")
                .expect("delete")
        );
        assert!(store.is_empty());

        // 故障注入 + Debug 不含机密值。
        store.fail_next(KeyStoreError::Timeout);
        assert_eq!(
            store.get(SecretNamespace::Token, "name"),
            Err(KeyStoreError::Timeout)
        );
        assert!(!format!("{store:?}").contains("secret-payload"));
    }

    #[test]
    fn namespace_keys_are_stable() {
        assert_eq!(SecretNamespace::Token.as_str(), "token");
        assert_eq!(SecretNamespace::CursorHmac.as_str(), "cursor_hmac");
    }
}
