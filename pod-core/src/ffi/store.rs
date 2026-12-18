//! 平台安全存储注入（Android Keystore）：foreign trait + Rust 适配器（core/03 §3/§6.2；android/05 §3.2）。
//!
//! 边界只传**不透明字节**与字符串：
//!
//! - [`FfiKeyStore`]：`load(key_id)` / `save(key_id, record_bytes)` / `delete(key_id)`；
//!   `record_bytes` 是 `DeviceKeyRecord::to_bytes()`（`PODK` + 版本 + keyId + 32B seed，共 61 B）；
//! - [`FfiSecretStore`]：`get/put/delete(namespace, name, value)`；`value` 是 token 记录等机密明文，
//!   由平台（AndroidKeyStore 主密钥 AES-256-GCM + AAD）加密后落盘。
//!
//! **core 的 `KeyStore`/`SecretStore` trait 一行不改**：本模块的 [`FfiKeyStoreAdapter`] /
//! [`FfiSecretStoreAdapter`] 把字节边界适配成 `crate::crypto::{KeyStore, SecretStore}`。
//!
//! 重试策略（core/03 §3.2）：仅 `Unavailable`/`Timeout` 退避 100 ms 重试 **1 次**；
//! `Invalidated`/`Corrupt`/`Io`/`Unsupported` 不重试。
//!
//! 安全约束：`#![forbid(unsafe_code)]` 对宏展开豁免（uniffi 生成的 VTable 胶水由宏产生）；
//! 本文件手写代码零 `unsafe`；`record_bytes`/`value` 不打印、不写日志、不落明文。

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use zeroize::Zeroizing;

use crate::crypto::{
    DeviceKeyRecord, KeyId, KeyStore, KeyStoreError, SecretNamespace, SecretStore,
};

/// 失败重试退避（仅 `Unavailable`/`Timeout`；core/03 §3.2）。
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// 平台安全存储错误分类（与 `crypto::KeyStoreError` 1:1；Kotlin `FfiKeyStoreException`）。
///
/// 命名约束：错误变体字段**不得叫 `message`**（uniffi 0.33 模板会生成 `override val message`）；
/// 故 I/O 与未实现分别用带字段变体 `Io { detail }` / `Unsupported { operation }`。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiKeyStoreError {
    /// 平台存储不可用（Keystore provider/Binder 瞬时异常；可重试一次）。
    #[error("key store unavailable")]
    Unavailable,
    /// 平台调用超时（可重试一次）。
    #[error("key store timeout")]
    Timeout,
    /// 平台密钥失效（Keystore key 被清除/作废）：**不可重试**，引导重新注册/入网。
    #[error("key store key invalidated")]
    Invalidated,
    /// 记录/密文损坏（AAD 校验失败、文件截断、magic/版本非法）；**不可重试**。
    #[error("key store record corrupt")]
    Corrupt,
    /// 底层 I/O 错误（`detail` 不含明文/密钥材料，仅路径/errno 级信息）。
    #[error("key store io error: {detail}")]
    Io {
        /// 可读错误说明（不含机密）。
        detail: String,
    },
    /// 未实现的操作（预留）。
    #[error("key store unsupported: {operation}")]
    Unsupported {
        /// 操作名（非用户文案）。
        operation: String,
    },
}

impl From<uniffi::UnexpectedUniFFICallbackError> for FfiKeyStoreError {
    /// Kotlin 回调里抛出的非 `FfiKeyStoreException` 异常（运行时错误等）走这里；
    /// **不实现时生成胶水会 panic**（android/05 §3.2 第 1 条）。按“存储不可用”处理，
    /// 不回传 Kotlin 异常文案（脱敏），也**不**误判为 `Invalidated`/`Corrupt`。
    fn from(_error: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Unavailable
    }
}

/// 机密命名空间（与 `crypto::SecretNamespace` 对应；稳定 wire 串 `token`/`cursor_hmac`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSecretNamespace {
    /// Bearer token。
    Token,
    /// 预留：本地游标 HMAC 密钥。
    CursorHmac,
}

impl From<FfiSecretNamespace> for SecretNamespace {
    fn from(namespace: FfiSecretNamespace) -> Self {
        match namespace {
            FfiSecretNamespace::Token => Self::Token,
            FfiSecretNamespace::CursorHmac => Self::CursorHmac,
        }
    }
}

impl From<SecretNamespace> for FfiSecretNamespace {
    fn from(namespace: SecretNamespace) -> Self {
        match namespace {
            SecretNamespace::Token => Self::Token,
            SecretNamespace::CursorHmac => Self::CursorHmac,
        }
    }
}

/// 平台设备密钥存储（Kotlin `interface FfiKeyStore`；Kotlin `AndroidKeyStore` 实现）。
///
/// 调用约定：
/// - **同步**，只在 Rust 调用线程执行（Android：`Dispatchers.Default` 线程，见 §6.7）；
/// - 实现必须 `Send + Sync`、线程安全；**不得**在回调里再调 `FfiCore`（重入死锁）；
/// - 不得打印/持久化明文 `record`；文件布局/AAD/原子写由 Kotlin 实现负责（ffi-contract §5.4）。
#[uniffi::export(foreign)]
pub trait FfiKeyStore: Send + Sync + fmt::Debug {
    /// 读取 `key_id` 对应记录；不存在 → `Ok(None)`；密文损坏/解密失败 → `Err(Corrupt)`；
    /// Keystore 密钥失效 → `Err(Invalidated)`；其它平台异常 → `Err(Unavailable)`/`Err(Io)`。
    fn load(&self, key_id: String) -> Result<Option<Vec<u8>>, FfiKeyStoreError>;
    /// 加密落盘（覆盖写；原子写由平台实现保证）；`record` = `DeviceKeyRecord::to_bytes()`。
    fn save(&self, key_id: String, record: Vec<u8>) -> Result<(), FfiKeyStoreError>;
    /// 删除记录；返回是否确实删除了文件（不存在 → `Ok(false)`）。
    fn delete(&self, key_id: String) -> Result<bool, FfiKeyStoreError>;
}

/// 平台 token 机密存储（Kotlin `interface FfiSecretStore`；`AndroidSecretStore` 或与
/// `AndroidKeyStore` 同类的共享包裹器实现）。
#[uniffi::export(foreign)]
pub trait FfiSecretStore: Send + Sync + fmt::Debug {
    /// 读取机密；不存在 → `Ok(None)`；损坏 → `Err(Corrupt)`。
    fn get(
        &self,
        namespace: FfiSecretNamespace,
        name: String,
    ) -> Result<Option<Vec<u8>>, FfiKeyStoreError>;
    /// 写入/覆盖机密（加密落盘由平台实现保证）。
    fn put(
        &self,
        namespace: FfiSecretNamespace,
        name: String,
        value: Vec<u8>,
    ) -> Result<(), FfiKeyStoreError>;
    /// 删除机密；返回是否确实删除了记录。
    fn delete(&self, namespace: FfiSecretNamespace, name: String)
    -> Result<bool, FfiKeyStoreError>;
}

/// `FfiKeyStoreError` → core `KeyStoreError`（不在此层重试；重试由 [`with_retry`] 负责）。
fn map_key_store_error(error: FfiKeyStoreError) -> KeyStoreError {
    match error {
        FfiKeyStoreError::Unavailable => KeyStoreError::Unavailable,
        FfiKeyStoreError::Timeout => KeyStoreError::Timeout,
        FfiKeyStoreError::Invalidated => KeyStoreError::Invalidated,
        FfiKeyStoreError::Corrupt => KeyStoreError::Corrupt,
        FfiKeyStoreError::Io { detail } => KeyStoreError::Io(detail),
        // core 的 Unsupported 是 &'static str；动态 operation 不进入 core 错误，统一按不可用处理。
        FfiKeyStoreError::Unsupported { .. } => KeyStoreError::Unavailable,
    }
}

/// 调用平台回调；`Unavailable`/`Timeout` 首次失败时阻塞 100 ms 重试 1 次。
fn with_retry<T>(
    mut call: impl FnMut() -> Result<T, FfiKeyStoreError>,
) -> Result<T, KeyStoreError> {
    let mut attempt = 0_u8;
    loop {
        match call() {
            Ok(value) => return Ok(value),
            Err(FfiKeyStoreError::Unavailable | FfiKeyStoreError::Timeout) if attempt == 0 => {
                attempt += 1;
                std::thread::sleep(RETRY_DELAY);
            }
            Err(error) => return Err(map_key_store_error(error)),
        }
    }
}

/// `Arc<dyn FfiKeyStore>` → core `KeyStore`（字节 ↔ `DeviceKeyRecord`）。
pub(crate) struct FfiKeyStoreAdapter {
    inner: Arc<dyn FfiKeyStore>,
}

impl FfiKeyStoreAdapter {
    pub(crate) fn new(inner: Arc<dyn FfiKeyStore>) -> Self {
        Self { inner }
    }
}

impl KeyStore for FfiKeyStoreAdapter {
    fn load(&self, key_id: &KeyId) -> Result<Option<DeviceKeyRecord>, KeyStoreError> {
        let id = key_id.as_str().to_owned();
        let bytes = with_retry(|| self.inner.load(id.clone()))?;
        match bytes {
            None => Ok(None),
            Some(bytes) => DeviceKeyRecord::from_bytes(&bytes)
                .map(Some)
                // 解密后的记录不合法 → 按“平台存储内容损坏”处理（核心 → 重新注册设备）。
                .map_err(|_| KeyStoreError::Corrupt),
        }
    }

    fn save(&self, record: &DeviceKeyRecord) -> Result<(), KeyStoreError> {
        let id = record.key_id().as_str().to_owned();
        let bytes = record.to_bytes();
        with_retry(|| self.inner.save(id.clone(), bytes.to_vec()))
    }

    fn delete(&self, key_id: &KeyId) -> Result<bool, KeyStoreError> {
        let id = key_id.as_str().to_owned();
        with_retry(|| self.inner.delete(id.clone()))
    }
}

/// `Arc<dyn FfiSecretStore>` → core `SecretStore`（`Zeroizing` 包装）。
pub(crate) struct FfiSecretStoreAdapter {
    inner: Arc<dyn FfiSecretStore>,
}

impl FfiSecretStoreAdapter {
    pub(crate) fn new(inner: Arc<dyn FfiSecretStore>) -> Self {
        Self { inner }
    }
}

impl SecretStore for FfiSecretStoreAdapter {
    fn get(
        &self,
        namespace: SecretNamespace,
        name: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeyStoreError> {
        let name = name.to_owned();
        let value = with_retry(|| self.inner.get(namespace.into(), name.clone()))?;
        Ok(value.map(Zeroizing::new))
    }

    fn put(
        &self,
        namespace: SecretNamespace,
        name: &str,
        value: &[u8],
    ) -> Result<(), KeyStoreError> {
        let name = name.to_owned();
        let value = value.to_vec();
        with_retry(|| {
            self.inner
                .put(namespace.into(), name.clone(), value.clone())
        })
    }

    fn delete(&self, namespace: SecretNamespace, name: &str) -> Result<bool, KeyStoreError> {
        let name = name.to_owned();
        with_retry(|| self.inner.delete(namespace.into(), name.clone()))
    }
}

#[cfg(test)]
mod tests {
    //! 适配器单测（内存 fake foreign 实现；不依赖 Android/uniffi 运行时）。
    //!
    //! 覆盖：往返、缺失、删除、损坏、错误映射、Unavailable/Timeout 重试 1 次、
    //! Invalidated/Io 不重试、namespace 映射。

    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use crate::crypto::{
        DeviceKey, DeviceKeyRecord, KeyStore, KeyStoreError, SecretNamespace, SecretStore,
    };

    use super::{
        FfiKeyStore, FfiKeyStoreAdapter, FfiKeyStoreError, FfiSecretNamespace, FfiSecretStore,
        FfiSecretStoreAdapter, map_key_store_error,
    };

    #[derive(Debug, Default)]
    struct FakeState {
        keys: HashMap<String, Vec<u8>>,
        secrets: HashMap<(String, String), Vec<u8>>,
        fail_next: std::collections::VecDeque<FfiKeyStoreError>,
        key_calls: usize,
        secret_calls: usize,
    }

    #[derive(Debug, Default)]
    struct FakeStore {
        state: Mutex<FakeState>,
    }

    impl FakeStore {
        fn fail_next(&self, error: FfiKeyStoreError) {
            self.state.lock().expect("lock").fail_next.push_back(error);
        }

        fn key_calls(&self) -> usize {
            self.state.lock().expect("lock").key_calls
        }

        fn secret_calls(&self) -> usize {
            self.state.lock().expect("lock").secret_calls
        }
    }

    impl FfiKeyStore for FakeStore {
        fn load(&self, key_id: String) -> Result<Option<Vec<u8>>, FfiKeyStoreError> {
            let mut state = self.state.lock().expect("lock");
            state.key_calls += 1;
            if let Some(error) = state.fail_next.pop_front() {
                return Err(error);
            }
            Ok(state.keys.get(&key_id).cloned())
        }

        fn save(&self, key_id: String, record: Vec<u8>) -> Result<(), FfiKeyStoreError> {
            let mut state = self.state.lock().expect("lock");
            state.key_calls += 1;
            if let Some(error) = state.fail_next.pop_front() {
                return Err(error);
            }
            state.keys.insert(key_id, record);
            Ok(())
        }

        fn delete(&self, key_id: String) -> Result<bool, FfiKeyStoreError> {
            let mut state = self.state.lock().expect("lock");
            state.key_calls += 1;
            if let Some(error) = state.fail_next.pop_front() {
                return Err(error);
            }
            Ok(state.keys.remove(&key_id).is_some())
        }
    }

    impl FfiSecretStore for FakeStore {
        fn get(
            &self,
            namespace: FfiSecretNamespace,
            name: String,
        ) -> Result<Option<Vec<u8>>, FfiKeyStoreError> {
            let mut state = self.state.lock().expect("lock");
            state.secret_calls += 1;
            if let Some(error) = state.fail_next.pop_front() {
                return Err(error);
            }
            let key = (format!("{namespace:?}"), name);
            Ok(state.secrets.get(&key).cloned())
        }

        fn put(
            &self,
            namespace: FfiSecretNamespace,
            name: String,
            value: Vec<u8>,
        ) -> Result<(), FfiKeyStoreError> {
            let mut state = self.state.lock().expect("lock");
            state.secret_calls += 1;
            if let Some(error) = state.fail_next.pop_front() {
                return Err(error);
            }
            state
                .secrets
                .insert((format!("{namespace:?}"), name), value);
            Ok(())
        }

        fn delete(
            &self,
            namespace: FfiSecretNamespace,
            name: String,
        ) -> Result<bool, FfiKeyStoreError> {
            let mut state = self.state.lock().expect("lock");
            state.secret_calls += 1;
            if let Some(error) = state.fail_next.pop_front() {
                return Err(error);
            }
            Ok(state
                .secrets
                .remove(&(format!("{namespace:?}"), name))
                .is_some())
        }
    }

    fn adapter(store: &std::sync::Arc<FakeStore>) -> FfiKeyStoreAdapter {
        FfiKeyStoreAdapter::new(Arc::clone(store) as Arc<dyn FfiKeyStore>)
    }

    fn secret_adapter(store: &std::sync::Arc<FakeStore>) -> FfiSecretStoreAdapter {
        FfiSecretStoreAdapter::new(Arc::clone(store) as Arc<dyn FfiSecretStore>)
    }

    fn sample_record() -> DeviceKeyRecord {
        DeviceKey::generate().to_record()
    }

    #[test]
    fn key_roundtrip_and_missing_and_delete() {
        let store = Arc::new(FakeStore::default());
        let adapter = adapter(&store);
        let record = sample_record();
        let key_id = record.key_id().clone();

        assert_eq!(adapter.load(&key_id).expect("load empty"), None);
        assert!(!adapter.delete(&key_id).expect("delete missing"));

        adapter.save(&record).expect("save");
        let loaded = adapter.load(&key_id).expect("load").expect("present");
        assert_eq!(loaded.key_id(), record.key_id());
        assert_eq!(loaded.to_bytes().as_slice(), record.to_bytes().as_slice());

        assert!(adapter.delete(&key_id).expect("delete present"));
        assert_eq!(adapter.load(&key_id).expect("load after delete"), None);
    }

    #[test]
    fn corrupt_record_maps_to_corrupt() {
        let store = Arc::new(FakeStore::default());
        let record = sample_record();
        let key_id = record.key_id().clone();
        // 直接写入非法字节（模拟平台密文解出后损坏）。
        store
            .state
            .lock()
            .expect("lock")
            .keys
            .insert(key_id.as_str().to_owned(), b"not-a-record".to_vec());
        assert_eq!(
            adapter(&store).load(&key_id).expect_err("corrupt"),
            KeyStoreError::Corrupt
        );
    }

    #[test]
    fn error_mapping_table() {
        assert_eq!(
            map_key_store_error(FfiKeyStoreError::Unavailable),
            KeyStoreError::Unavailable
        );
        assert_eq!(
            map_key_store_error(FfiKeyStoreError::Timeout),
            KeyStoreError::Timeout
        );
        assert_eq!(
            map_key_store_error(FfiKeyStoreError::Invalidated),
            KeyStoreError::Invalidated
        );
        assert_eq!(
            map_key_store_error(FfiKeyStoreError::Corrupt),
            KeyStoreError::Corrupt
        );
        assert_eq!(
            map_key_store_error(FfiKeyStoreError::Io {
                detail: "disk".to_owned(),
            }),
            KeyStoreError::Io("disk".to_owned())
        );
        assert_eq!(
            map_key_store_error(FfiKeyStoreError::Unsupported {
                operation: "x".to_owned(),
            }),
            KeyStoreError::Unavailable
        );
    }

    #[test]
    fn unavailable_retries_once_then_succeeds() {
        let store = Arc::new(FakeStore::default());
        let adapter = adapter(&store);
        let record = sample_record();
        let key_id = record.key_id().clone();
        adapter.save(&record).expect("save");
        let calls_before = store.key_calls();

        store.fail_next(FfiKeyStoreError::Unavailable);
        let loaded = adapter.load(&key_id).expect("retry succeeds");
        assert!(loaded.is_some());
        assert_eq!(store.key_calls() - calls_before, 2, "Unavailable 重试一次");
    }

    #[test]
    fn timeout_retries_once_then_succeeds() {
        let store = Arc::new(FakeStore::default());
        let adapter = adapter(&store);
        let record = sample_record();
        let key_id = record.key_id().clone();
        adapter.save(&record).expect("save");
        let calls_before = store.key_calls();

        store.fail_next(FfiKeyStoreError::Timeout);
        assert!(adapter.load(&key_id).expect("retry succeeds").is_some());
        assert_eq!(store.key_calls() - calls_before, 2, "Timeout 重试一次");
    }

    #[test]
    fn unavailable_twice_maps_without_third_attempt() {
        let store = Arc::new(FakeStore::default());
        let adapter = adapter(&store);
        let record = sample_record();
        let key_id = record.key_id().clone();
        adapter.save(&record).expect("save");
        let calls_before = store.key_calls();

        store.fail_next(FfiKeyStoreError::Unavailable);
        store.fail_next(FfiKeyStoreError::Unavailable);
        assert_eq!(
            adapter.load(&key_id).expect_err("still unavailable"),
            KeyStoreError::Unavailable
        );
        assert_eq!(
            store.key_calls() - calls_before,
            2,
            "最多重试一次（共 2 次调用）"
        );
    }

    #[test]
    fn invalidated_and_io_do_not_retry() {
        let store = Arc::new(FakeStore::default());
        let adapter = adapter(&store);
        let record = sample_record();
        let key_id = record.key_id().clone();
        adapter.save(&record).expect("save");
        let calls_before = store.key_calls();

        store.fail_next(FfiKeyStoreError::Invalidated);
        assert_eq!(
            adapter.load(&key_id).expect_err("invalidated"),
            KeyStoreError::Invalidated
        );
        assert_eq!(store.key_calls() - calls_before, 1, "Invalidated 不重试");

        let calls_before = store.key_calls();
        store.fail_next(FfiKeyStoreError::Io {
            detail: "io".to_owned(),
        });
        assert_eq!(
            adapter.load(&key_id).expect_err("io"),
            KeyStoreError::Io("io".to_owned())
        );
        assert_eq!(store.key_calls() - calls_before, 1, "Io 不重试");
    }

    #[test]
    fn secret_roundtrip_uses_namespace_mapping() {
        let store = Arc::new(FakeStore::default());
        let adapter = secret_adapter(&store);

        assert_eq!(
            adapter
                .get(SecretNamespace::Token, "acct")
                .expect("get empty"),
            None
        );
        assert!(
            !adapter
                .delete(SecretNamespace::Token, "acct")
                .expect("delete missing")
        );

        adapter
            .put(SecretNamespace::Token, "acct", b"token-bytes")
            .expect("put");
        let value = adapter
            .get(SecretNamespace::Token, "acct")
            .expect("get")
            .expect("present");
        assert_eq!(value.as_slice(), b"token-bytes");

        // 不同 namespace 不串。
        assert_eq!(
            adapter
                .get(SecretNamespace::CursorHmac, "acct")
                .expect("other ns"),
            None
        );
        assert!(
            adapter
                .delete(SecretNamespace::Token, "acct")
                .expect("delete")
        );
    }

    #[test]
    fn secret_unavailable_retries_once() {
        let store = Arc::new(FakeStore::default());
        let adapter = secret_adapter(&store);
        adapter
            .put(SecretNamespace::Token, "acct", b"x")
            .expect("put");
        let calls_before = store.secret_calls();
        store.fail_next(FfiKeyStoreError::Unavailable);
        assert!(
            adapter
                .get(SecretNamespace::Token, "acct")
                .expect("retry")
                .is_some()
        );
        assert_eq!(store.secret_calls() - calls_before, 2);
    }
}
