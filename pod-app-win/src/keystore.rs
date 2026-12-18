//! 设备密钥持久化端口 + 运行时 `KeyStore` 桥（1.0.0 收尾 · task-91）。
//!
//! # 定位
//!
//! `pod-core` 只认 [`pod_core::crypto::KeyStore`] trait；本模块把它接到 Windows DPAPI
//! （[`crate::platform::dpapi::DpapiStore`]，每账号一个文件），并提供：
//!
//! - [`KeyVault`]：**按账号**读/写/删设备密钥的端口。生产实现 [`DpapiVault`]（DPAPI 加密
//!   落盘），测试实现 [`MemoryVault`]（内存，可注入 `Unavailable`/`Corrupt` 故障）；
//! - [`RuntimeKeyStore`]：交给 `Core::install_key_store` 的 `KeyStore` 实现。它总是把记录
//!   保留在内存（本次运行可用），在**账号已知**时（启动时 `Core::stored_identity` 或
//!   登录成功）把记录写进 [`KeyVault`]；DPAPI 不可用时降级为纯内存并记录
//!   [`KeyAvailability::MemoryOnly`]（**不阻断注册/登录**，只提示「本次登录不会持久化」）。
//!
//! # 不做的事
//!
//! - 不打印 seed/token/keyId 之外的内容：日志只有账号 id、protector 名称与错误分类；
//! - 不删用户数据：`Unavailable`/`Io` 只降级，删除只发生在显式 `forget`/换账号；
//! - 不改 DPAPI 语义：路径/加密/原子写全部复用 [`crate::platform::dpapi`]。
//!
//! # 状态机（账号 ↔ 密钥文件）
//!
//! ```text
//! 启动：Core::stored_identity() → bind_account(account)（只设目标，不读盘）
//! 自动登录：probe(account) → Present → Core::login 走 KeyVault.load
//! 注册成功：Core 调 KeyStore::save（账号未知 → 进 unsaved）→ bind/switch → persist_unsaved
//! 换账号：switch_account(new) → 删除旧账号 DPAPI 文件（core/03 §5.3 命名空间隔离）
//! 忘记密钥：forget(account) → 删除 DPAPI 文件 + 解绑 + 清内存
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use pod_core::crypto::{DeviceKeyRecord, KeyId, KeyStore, KeyStoreError};

use crate::platform::dpapi::DpapiStore;
use crate::session::KeyProbe;

/// 平台设备密钥持久化端口（按账号；生产 = Windows DPAPI，测试 = 内存/故障注入）。
///
/// 契约：`load/save/delete` 与 [`KeyStore`] 同错误分类（`Unavailable` 表示平台能力不可用，
/// 调用方回退内存）；`probe` 是**只读探测**（不创建/不删除密钥），供自动登录决策使用。
pub trait KeyVault: Send + Sync {
    /// 读取账号的设备密钥记录；不存在返回 `Ok(None)`。
    fn load(&self, account_id: &str) -> Result<Option<DeviceKeyRecord>, KeyStoreError>;
    /// 加密写入/覆盖账号的设备密钥记录。
    fn save(&self, account_id: &str, record: &DeviceKeyRecord) -> Result<(), KeyStoreError>;
    /// 删除账号的设备密钥文件；返回删除前是否存在。
    fn delete(&self, account_id: &str) -> Result<bool, KeyStoreError>;
    /// 只读探测（自动登录决策；不修改任何状态）。
    fn probe(&self, account_id: &str) -> KeyProbe;
    /// 端口名（日志/诊断用，不含机密）。
    fn name(&self) -> &'static str;
}

/// `KeyStoreError` → [`KeyProbe`]（只读探测的公共映射，保证分类一致）。
#[must_use]
fn probe_from_result(result: Result<Option<DeviceKeyRecord>, KeyStoreError>) -> KeyProbe {
    match result {
        Ok(Some(_)) => KeyProbe::Present,
        Ok(None) => KeyProbe::Missing,
        Err(
            KeyStoreError::Unavailable | KeyStoreError::Timeout | KeyStoreError::Unsupported(_),
        ) => KeyProbe::Unavailable,
        Err(KeyStoreError::Corrupt | KeyStoreError::Invalidated) => KeyProbe::Corrupt,
        Err(KeyStoreError::Io(message)) => KeyProbe::Io(message),
    }
}

/// 生产密钥端口：Windows 用户级 DPAPI（`%LOCALAPPDATA%\Pod\rust\keys\<account>.bin`）。
///
/// 非 Windows / 受限账户下 `save`/`load` 返回 `Unavailable`，[`RuntimeKeyStore`] 自动回退内存。
#[derive(Debug, Default, Clone, Copy)]
pub struct DpapiVault;

impl DpapiVault {
    /// 构造（无状态；真正的 provider 在首次加/解密时才激活）。
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl KeyVault for DpapiVault {
    fn load(&self, account_id: &str) -> Result<Option<DeviceKeyRecord>, KeyStoreError> {
        DpapiStore::for_account(account_id).load()
    }

    fn save(&self, account_id: &str, record: &DeviceKeyRecord) -> Result<(), KeyStoreError> {
        DpapiStore::for_account(account_id).save(record)
    }

    fn delete(&self, account_id: &str) -> Result<bool, KeyStoreError> {
        DpapiStore::for_account(account_id).delete()
    }

    fn probe(&self, account_id: &str) -> KeyProbe {
        let store = DpapiStore::for_account(account_id);
        // 文件不存在时 `load` 不触发 DPAPI（不会误报 Unavailable）。
        if !store.exists() {
            return KeyProbe::Missing;
        }
        probe_from_result(store.load())
    }

    fn name(&self) -> &'static str {
        "dpapi(LOCAL=user)"
    }
}

/// 测试/受限环境密钥端口：内存实现（可注入一次性故障，模拟 DPAPI 不可用/损坏）。
///
/// 与 `pod_core::crypto::InMemoryKeyStore` 不同：按**账号**索引（对齐 DPAPI 每账号一个文件），
/// 且带 `probe`，便于覆盖自动登录决策与降级路径。仅测试目标编译（生产用 [`DpapiVault`]）。
#[cfg(test)]
#[derive(Default)]
pub struct MemoryVault {
    entries: Mutex<HashMap<String, DeviceKeyRecord>>,
    failure: Mutex<Option<KeyStoreError>>,
}

#[cfg(test)]
impl MemoryVault {
    /// 空内存密钥库。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 让下一次操作失败一次（故障注入：`Unavailable`/`Corrupt`/`Io`）。
    pub fn fail_next(&self, error: KeyStoreError) {
        *lock(&self.failure) = Some(error);
    }

    /// 记录数（断言用）。
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 是否保存了账号的密钥。
    #[must_use]
    pub fn contains(&self, account_id: &str) -> bool {
        lock(&self.entries).contains_key(account_id)
    }

    fn take_failure(&self) -> Option<KeyStoreError> {
        lock(&self.failure).take()
    }
}

#[cfg(test)]
impl KeyVault for MemoryVault {
    fn load(&self, account_id: &str) -> Result<Option<DeviceKeyRecord>, KeyStoreError> {
        if let Some(error) = self.take_failure() {
            return Err(error);
        }
        Ok(lock(&self.entries).get(account_id).cloned())
    }

    fn save(&self, account_id: &str, record: &DeviceKeyRecord) -> Result<(), KeyStoreError> {
        if let Some(error) = self.take_failure() {
            return Err(error);
        }
        lock(&self.entries).insert(account_id.to_owned(), record.clone());
        Ok(())
    }

    fn delete(&self, account_id: &str) -> Result<bool, KeyStoreError> {
        if let Some(error) = self.take_failure() {
            return Err(error);
        }
        Ok(lock(&self.entries).remove(account_id).is_some())
    }

    fn probe(&self, account_id: &str) -> KeyProbe {
        if let Some(error) = self.take_failure() {
            return probe_from_result(Err(error));
        }
        if lock(&self.entries).contains_key(account_id) {
            KeyProbe::Present
        } else {
            KeyProbe::Missing
        }
    }

    fn name(&self) -> &'static str {
        "memory-test"
    }
}

/// 设备密钥持久化可用性（UI/日志提示用）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum KeyAvailability {
    /// 尚未尝试（启动后未登录/未写盘）。
    #[default]
    Unknown,
    /// 密钥只存内存：本次运行可用，重启需重新注册/登录（DPAPI `Unavailable`/写盘失败）。
    MemoryOnly(String),
    /// 已加密持久化（DPAPI 可写）。
    Persistent,
}

impl KeyAvailability {
    /// 是否真正持久化（`true` = 重启可用；`Unknown` 不算）。
    #[must_use]
    pub const fn is_persistent(&self) -> bool {
        matches!(self, Self::Persistent)
    }

    /// 一行说明（设置页/状态条）。
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Unknown => "设备密钥：尚未持久化（登录/注册后写入 DPAPI）",
            Self::MemoryOnly(_) => {
                "DPAPI 不可用：本次登录不会持久化（仅内存，重启需重新注册/登录）"
            }
            Self::Persistent => "设备密钥已由 Windows DPAPI 加密保存（重启可自动登录）",
        }
    }
}

/// `RuntimeKeyStore` 内部状态（数组/Mutex；UI 线程只读快照）。
#[derive(Default)]
struct StoreState {
    /// 本次运行已见到的设备密钥（`keyId → record`；内存回退/持久化来源）。
    memory: HashMap<String, DeviceKeyRecord>,
    /// 尚未写入 `KeyVault` 的记录（注册时账号未知；登录成功后 `persist_unsaved` 落盘）。
    unsaved: HashMap<String, DeviceKeyRecord>,
    /// 当前绑定的账号（DPAPI 文件名）；`None` = 未登录/未注册。
    bound_account: Option<String>,
    /// 最近一次持久化尝试的结果。
    availability: KeyAvailability,
}

/// 运行时 `KeyStore`：内存镜像 + 按账号的 DPAPI 持久化（`Core::install_key_store` 注入）。
///
/// 语义：
/// - `load`：优先账号 DPAPI 文件（`PodK` 记录、按 `keyId` 过滤），失败/不匹配回退内存；
/// - `save`：总是写内存（本次运行可用），账号已知时同时写 DPAPI；DPAPI 失败**不报错**
///   （降级为内存并记录 [`KeyAvailability::MemoryOnly`]），保证注册/登录不被存储问题阻断；
/// - `delete`：内存 + DPAPI 文件；不存在不算错误。
pub struct RuntimeKeyStore {
    vault: Arc<dyn KeyVault>,
    state: Mutex<StoreState>,
}

impl RuntimeKeyStore {
    /// 用注入的密钥端口构造（生产 [`DpapiVault`]；测试 [`MemoryVault`]）。
    #[must_use]
    pub fn new(vault: Arc<dyn KeyVault>) -> Self {
        Self {
            vault,
            state: Mutex::new(StoreState::default()),
        }
    }

    /// 密钥端口名称（日志/诊断）。
    #[must_use]
    pub fn vault_name(&self) -> &'static str {
        self.vault.name()
    }

    /// 绑定账号（只设 DPAPI 文件目标，不做 IO）：启动时来自 `Core::stored_identity`，
    /// 登录成功后来自服务端返回的 `accountId`。
    pub fn bind_account(&self, account_id: &str) {
        let account_id = account_id.trim();
        if account_id.is_empty() {
            return;
        }
        let mut state = lock(&self.state);
        state.bound_account = Some(account_id.to_owned());
    }

    /// 当前绑定账号（设置页/日志展示）。
    #[must_use]
    pub fn bound_account(&self) -> Option<String> {
        lock(&self.state).bound_account.clone()
    }

    /// 只读探测账号的设备密钥（自动登录决策前调用）。
    #[must_use]
    pub fn probe(&self, account_id: &str) -> KeyProbe {
        self.vault.probe(account_id)
    }

    /// 持久化可用性快照。
    #[must_use]
    pub fn availability(&self) -> KeyAvailability {
        lock(&self.state).availability.clone()
    }

    /// 把本次运行已保存但尚未落盘的记录写入当前账号的 `KeyVault`。
    ///
    /// 登录/注册成功后调用；成功返回写入条数。
    pub fn persist_unsaved(&self) -> Result<usize, KeyStoreError> {
        let (account, records) = {
            let state = lock(&self.state);
            let Some(account) = state.bound_account.clone() else {
                return Ok(0);
            };
            let records: Vec<DeviceKeyRecord> = state.unsaved.values().cloned().collect();
            (account, records)
        };
        let mut saved = 0;
        let mut failure: Option<KeyStoreError> = None;
        for record in &records {
            match self.vault.save(&account, record) {
                Ok(()) => saved += 1,
                Err(error) => {
                    let text = format!("{}：{error}", self.vault.name());
                    crate::warn!(
                        "keystore",
                        "设备密钥写盘失败（{}，account={}，keyId={}）：{error}；回退内存（本次登录不会持久化）",
                        self.vault.name(),
                        crate::logging::mask_account_id(&account),
                        record.key_id()
                    );
                    failure = Some(error);
                    self.set_availability(KeyAvailability::MemoryOnly(text));
                    break;
                }
            }
        }
        if failure.is_none() && !records.is_empty() {
            let mut state = lock(&self.state);
            for record in &records {
                state.unsaved.remove(record.key_id().as_str());
            }
            state.availability = KeyAvailability::Persistent;
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(saved),
        }
    }

    /// 当前「已保存但尚未落盘」暂存记录的 keyId 快照（新设备入网 begin 前记录基线）。
    ///
    /// 用于在 `begin` 被超时/退出中断（future 被 drop，core 来不及回滚刚暂存的密钥）后，
    /// 只清理**本次新增**的孤儿密钥，而不误删此前 pending 请求仍在用的暂存密钥。
    pub fn unsaved_key_ids(&self) -> Vec<String> {
        lock(&self.state).unsaved.keys().cloned().collect()
    }

    /// 丢弃不在 `keep` 中的未落盘暂存记录（返回丢弃条数；**不删已落盘 vault 文件/内存镜像**）。
    ///
    /// 新设备入网 `begin` 被超时/退出中断后调用：`keep` = begin 前 [`Self::unsaved_key_ids`]
    /// 快照。`persist_unsaved` 会把所有 unsaved 记录写入同一账号文件（后写者覆盖），
    /// 孤儿密钥若不清掉可能与正确密钥竞争落盘。已有 pending 的暂存密钥（在 `keep` 里）保留。
    pub fn discard_unsaved_except(&self, keep: &[String]) -> usize {
        let mut state = lock(&self.state);
        let before = state.unsaved.len();
        state.unsaved.retain(|key_id, _| keep.contains(key_id));
        before - state.unsaved.len()
    }

    /// 换账号：绑定新账号并删除旧账号的 DPAPI 密钥文件（`core/03` §5.3 命名空间隔离）。
    ///
    /// 返回被删除的旧账号（`None` = 无旧账号或账号未变）。
    pub fn switch_account(&self, account_id: &str) -> Option<String> {
        let previous = self.bound_account();
        self.bind_account(account_id);
        let previous = previous.filter(|previous| previous != account_id)?;
        match self.vault.delete(&previous) {
            Ok(deleted) => {
                crate::info!(
                    "keystore",
                    "换账号：已删除旧账号 {} 的设备密钥（deleted={deleted}，{}）",
                    crate::logging::mask_account_id(&previous),
                    self.vault.name()
                );
            }
            Err(error) => {
                crate::warn!(
                    "keystore",
                    "换账号：删除旧账号 {} 的设备密钥失败（{error}）；不影响新账号登录",
                    crate::logging::mask_account_id(&previous)
                );
            }
        }
        Some(previous)
    }

    /// 忘记本机密钥：删除账号 DPAPI 文件、解绑并清空内存/待落盘记录。
    ///
    /// 返回删除前密钥文件是否存在；会尽力删除，错误向上抛给 UI 提示（不 panic）。
    pub fn forget(&self, account_id: &str) -> Result<bool, KeyStoreError> {
        let result = self.vault.delete(account_id);
        if result.is_ok() {
            let mut state = lock(&self.state);
            if state.bound_account.as_deref() == Some(account_id) {
                state.bound_account = None;
            }
            state.memory.clear();
            state.unsaved.clear();
            state.availability = KeyAvailability::Unknown;
        }
        result
    }

    fn set_availability(&self, availability: KeyAvailability) {
        lock(&self.state).availability = availability;
    }
}

impl std::fmt::Debug for RuntimeKeyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = lock(&self.state);
        f.debug_struct("RuntimeKeyStore")
            .field("vault", &self.vault.name())
            // 账号 id 脱敏（S4 §2.3：客户端日志/调试输出不写完整 accountId）。
            .field(
                "bound_account",
                &state
                    .bound_account
                    .as_deref()
                    .map(crate::logging::mask_account_id),
            )
            .field("memory_keys", &state.memory.len())
            .field("unsaved_keys", &state.unsaved.len())
            .field("availability", &state.availability)
            .finish()
    }
}

impl KeyStore for RuntimeKeyStore {
    fn load(&self, key_id: &KeyId) -> Result<Option<DeviceKeyRecord>, KeyStoreError> {
        let account = self.bound_account();
        if let Some(account) = account {
            match self.vault.load(&account) {
                Ok(Some(record)) => {
                    if record.key_id() == key_id {
                        self.set_availability(KeyAvailability::Persistent);
                        return Ok(Some(record));
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    // 不阻断登录：回退内存（最多 DeviceNotRegistered），并记录降级原因。
                    crate::warn!(
                        "keystore",
                        "读取设备密钥失败（{}，account={}）：{error}；回退内存 KeyStore",
                        self.vault.name(),
                        crate::logging::mask_account_id(&account)
                    );
                    self.set_availability(KeyAvailability::MemoryOnly(format!(
                        "{}：{error}",
                        self.vault.name()
                    )));
                }
            }
        }
        Ok(lock(&self.state).memory.get(key_id.as_str()).cloned())
    }

    fn save(&self, record: &DeviceKeyRecord) -> Result<(), KeyStoreError> {
        // 只进内存 + 待落盘队列：**不直接写盘**。注册时 `accountId` 要等 `/auth/register`
        // 响应才知道，此时绑定账号可能还是上一个账号（`Core::stored_identity`）——直接写
        // DPAPI 会把新密钥写进旧账号文件。落盘统一在认证成功后 `after_authenticated`：
        // `switch_account(new)` 绑定正确账号后 `persist_unsaved()`。
        let mut state = lock(&self.state);
        state
            .memory
            .insert(record.key_id().as_str().to_owned(), record.clone());
        state
            .unsaved
            .insert(record.key_id().as_str().to_owned(), record.clone());
        Ok(())
    }

    fn delete(&self, key_id: &KeyId) -> Result<bool, KeyStoreError> {
        let (existed, account) = {
            let mut state = lock(&self.state);
            state.unsaved.remove(key_id.as_str());
            let existed = state.memory.remove(key_id.as_str()).is_some();
            (existed, state.bound_account.clone())
        };
        let Some(account) = account else {
            return Ok(existed);
        };
        match self.vault.delete(&account) {
            Ok(deleted) => Ok(deleted || existed),
            Err(error) => {
                crate::warn!(
                    "keystore",
                    "删除设备密钥失败（{}，account={}）：{error}",
                    self.vault.name(),
                    crate::logging::mask_account_id(&account)
                );
                Ok(existed)
            }
        }
    }
}

/// 取锁并忽略 poison（与 crate 其它模块一致：数据仍可用）。
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pod_core::crypto::DeviceKey;

    fn record(seed: u8) -> DeviceKeyRecord {
        DeviceKey::from_seed([seed; 32]).to_record()
    }

    fn store_with_memory_vault() -> (RuntimeKeyStore, Arc<MemoryVault>) {
        let vault = Arc::new(MemoryVault::new());
        let cloned: Arc<MemoryVault> = Arc::clone(&vault);
        let vault_dyn: Arc<dyn KeyVault> = cloned;
        let store = RuntimeKeyStore::new(vault_dyn);
        (store, vault)
    }

    #[test]
    fn unbound_save_keeps_memory_then_persists_after_bind() {
        let (store, vault) = store_with_memory_vault();
        let record = record(0x11);
        store.save(&record).expect("保存");
        assert!(
            vault.is_empty(),
            "账号未知时不得写盘（注册请求尚未返回 accountId）"
        );
        assert_eq!(
            store.load(record.key_id()).expect("内存读取"),
            Some(record.clone())
        );

        store.bind_account("acc0000000001");
        assert_eq!(store.persist_unsaved().expect("落盘"), 1);
        assert!(
            vault.contains("acc0000000001"),
            "绑定账号后应写入该账号的密钥"
        );
        assert_eq!(
            vault.load("acc0000000001").expect("vault 读取"),
            Some(record.clone())
        );
        // 再次持久化不重复写（unsaved 已清空）。
        assert_eq!(store.persist_unsaved().expect("第二次落盘"), 0);
        assert!(store.availability().is_persistent());
    }

    #[test]
    fn save_then_persist_writes_through_and_load_prefers_vault() {
        let (store, vault) = store_with_memory_vault();
        store.bind_account("acc0000000002");
        let record = record(0x22);
        store.save(&record).expect("保存");
        assert!(
            !vault.contains("acc0000000002"),
            "save 只进内存/待落盘队列（账号绑定时不直接写盘）"
        );
        assert_eq!(store.persist_unsaved().expect("落盘"), 1);
        assert!(vault.contains("acc0000000002"));
        // 新进程模拟：内存为空、只留 vault。
        let cloned: Arc<MemoryVault> = Arc::clone(&vault);
        let vault_dyn: Arc<dyn KeyVault> = cloned;
        let fresh = RuntimeKeyStore::new(vault_dyn);
        fresh.bind_account("acc0000000002");
        assert_eq!(
            fresh.load(record.key_id()).expect("从 vault 读取"),
            Some(record.clone())
        );
        assert!(fresh.availability().is_persistent());
    }

    #[test]
    fn dpapi_unavailable_degrades_to_memory_without_failing_save() {
        let (store, vault) = store_with_memory_vault();
        store.bind_account("acc0000000003");
        let record = record(0x33);
        store
            .save(&record)
            .expect("DPAPI 不可用不得阻断注册/登录（save 只进内存）");
        vault.fail_next(KeyStoreError::Unavailable);
        let error = store.persist_unsaved().expect_err("落盘应报 Unavailable");
        assert_eq!(error, KeyStoreError::Unavailable);
        assert!(vault.is_empty(), "降级时不应留下半写文件");
        assert_eq!(
            store.availability(),
            KeyAvailability::MemoryOnly("memory-test：安全存储不可用".to_owned())
        );
        assert!(!store.availability().is_persistent());
        assert!(store.availability().detail().contains("不会持久化"));
        // 本次运行仍可用（内存回退）。
        assert_eq!(
            store.load(record.key_id()).expect("内存回退"),
            Some(record.clone())
        );
        // 故障是一次性的：重试落盘成功（模拟 DPAPI 恢复/重试）。
        assert_eq!(store.persist_unsaved().expect("重试落盘"), 1);
        assert!(store.availability().is_persistent());
        // probe 同理分类为 Unavailable（自动登录决策据此回登录页）。
        vault.fail_next(KeyStoreError::Unavailable);
        assert_eq!(store.probe("acc0000000003"), KeyProbe::Unavailable);
    }

    #[test]
    fn probe_classification_maps_all_error_categories() {
        let (store, vault) = store_with_memory_vault();
        assert_eq!(store.probe("acc0000000004"), KeyProbe::Missing);
        store.bind_account("acc0000000004");
        store.save(&record(0x44)).expect("保存");
        store.persist_unsaved().expect("落盘");
        assert_eq!(store.probe("acc0000000004"), KeyProbe::Present);

        vault.fail_next(KeyStoreError::Unavailable);
        assert_eq!(store.probe("acc0000000004"), KeyProbe::Unavailable);
        vault.fail_next(KeyStoreError::Corrupt);
        assert_eq!(store.probe("acc0000000004"), KeyProbe::Corrupt);
        vault.fail_next(KeyStoreError::Io("拒绝访问".to_owned()));
        assert_eq!(
            store.probe("acc0000000004"),
            KeyProbe::Io("拒绝访问".to_owned())
        );
    }

    #[test]
    fn switch_account_deletes_previous_key_file_and_keeps_new_record() {
        let (store, vault) = store_with_memory_vault();
        store.bind_account("old");
        store.save(&record(0x51)).expect("旧账号密钥");
        assert_eq!(store.persist_unsaved().expect("旧账号落盘"), 1);
        assert!(vault.contains("old"));

        // 注册新账号：`Core` 调 save（新 keyId，此时绑定仍是旧账号 → 只进内存），
        // 成功后 switch_account 绑定新账号并删除旧账号文件，再 persist 新密钥。
        let new_record = record(0x52);
        store.save(&new_record).expect("新账号密钥");
        assert_eq!(
            vault.load("old").expect("旧账号文件"),
            Some(record(0x51)),
            "注册中不得覆盖旧账号的密钥文件"
        );
        assert_eq!(store.switch_account("new").as_deref(), Some("old"));
        assert!(
            !vault.contains("old"),
            "换账号必须删除旧账号密钥（命名空间隔离）"
        );
        assert_eq!(store.persist_unsaved().expect("落盘新账号"), 1);
        assert_eq!(vault.load("new").expect("新账号"), Some(new_record));
        assert_eq!(store.bound_account().as_deref(), Some("new"));
    }

    #[test]
    fn forget_deletes_key_unbinds_and_clears_memory() {
        let (store, vault) = store_with_memory_vault();
        store.bind_account("acc0000000005");
        let record = record(0x55);
        store.save(&record).expect("保存");
        store.persist_unsaved().expect("落盘");
        assert!(vault.contains("acc0000000005"));

        assert!(store.forget("acc0000000005").expect("忘记密钥"));
        assert!(!vault.contains("acc0000000005"));
        assert_eq!(store.bound_account(), None);
        assert_eq!(store.load(record.key_id()).expect("内存已清"), None);
        // 再删一次：不存在不算错误。
        assert!(!store.forget("acc0000000005").expect("重复忘记"));
        assert_eq!(store.availability(), KeyAvailability::Unknown);
    }

    #[test]
    fn key_store_trait_delete_reports_and_memory_is_cleared() {
        let (store, _vault) = store_with_memory_vault();
        let record = record(0x66);
        store.save(&record).expect("保存");
        assert!(KeyStore::delete(&store, record.key_id()).expect("删除"));
        assert_eq!(store.load(record.key_id()).expect("删除后读取"), None);
    }

    /// 新设备入网 begin 被中断后：只清理「本次新增」的孤儿暂存记录（按基线快照 keep），
    /// 不误删此前 pending 仍在用的暂存密钥，也不动已落盘 vault / 内存镜像。
    #[test]
    fn discard_unsaved_except_removes_only_new_orphans() {
        let (store, vault) = store_with_memory_vault();
        store.bind_account("acc0000000001");
        let first = record(0x61);
        store.save(&first).expect("暂存 1");
        assert_eq!(store.persist_unsaved().expect("落盘 1"), 1);
        assert!(vault.contains("acc0000000001"));
        // 已有 pending 的暂存密钥（基线里）：必须保留。
        let pending_key = record(0x62);
        store.save(&pending_key).expect("暂存 2（pending 在用）");
        let baseline = store.unsaved_key_ids();
        assert_eq!(baseline, vec![pending_key.key_id().as_str().to_owned()]);
        // 模拟 begin 被中断：core 已把新 key 写入 KeyStore，但 future 被 drop 来不及回滚。
        let orphan = record(0x63);
        store.save(&orphan).expect("暂存 3（孤儿）");
        assert_eq!(store.unsaved_key_ids().len(), 2);
        assert_eq!(
            store.discard_unsaved_except(&baseline),
            1,
            "只丢弃本次新增的孤儿密钥"
        );
        assert_eq!(
            store.unsaved_key_ids(),
            vec![pending_key.key_id().as_str().to_owned()],
            "基线内 pending 在用的暂存密钥必须保留"
        );
        assert_eq!(store.discard_unsaved_except(&baseline), 0, "再次清理为 0");
        // 落盘时只写 pending 那把（孤儿不得覆盖已落盘密钥）。
        assert_eq!(store.persist_unsaved().expect("落盘 pending key"), 1);
        assert_eq!(
            vault.load("acc0000000001").expect("vault 读取"),
            Some(pending_key.clone())
        );
        // 内存里的既有记录均保留（不破坏当前可用设备密钥）。
        assert_eq!(
            store.load(first.key_id()).expect("内存记录仍在"),
            Some(first)
        );
        assert_eq!(
            store.load(orphan.key_id()).expect("孤儿内存记录无害保留"),
            Some(orphan)
        );
    }

    #[test]
    fn debug_never_contains_record_material_or_full_account_id() {
        let (store, _vault) = store_with_memory_vault();
        store.bind_account("acc0000000007");
        store.save(&record(0x77)).expect("保存");
        let debug = format!("{store:?}");
        assert!(debug.contains("RuntimeKeyStore"));
        assert!(
            debug.contains("acc0***"),
            "Debug 中 accountId 必须脱敏：{debug}"
        );
        assert!(
            !debug.contains("acc0000000007"),
            "Debug 不得包含完整 accountId：{debug}"
        );
        assert!(!debug.contains("PODK"), "Debug 不得包含记录内容：{debug}");
        assert!(!debug.contains("0x77"));
    }

    #[test]
    fn real_dpapi_vault_roundtrip_or_graceful_unavailable() {
        // 真实 DPAPI 由 dpapi 模块测试覆盖；这里只验证端口映射不 panic。
        let vault = DpapiVault::new();
        assert_eq!(vault.name(), "dpapi(LOCAL=user)");
        // 用不可写的账号名探测：不存在文件 → Missing（不会触发 DPAPI 调用）。
        let _ = vault.probe("__pod_keystore_probe__");
    }
}
