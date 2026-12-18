//! Windows DPAPI 设备密钥持久化（core/03 §3.3；1.0.0 收尾 · task-86）。
//!
//! **状态：平台/存储层已实现，接线由 task-91 完成**（`worker.rs` 通过 `keystore.rs`
//! 的 `RuntimeKeyStore` 注入 `Core::install_key_store`，登录/注册后落盘、重启自动登录；
//! 详见 `pod-app-win/README.md` §设备密钥 DPAPI 与自动登录）。
//!
//! # 实现选择：WinRT `DataProtectionProvider`（安全封装）而不是 `CryptProtectData`
//!
//! `windows` crate 0.62.2 的 `Win32_Security_Cryptography::CryptProtectData`/`CryptUnprotectData`
//! 是 **`unsafe fn`**（裸 `*const CRYPT_INTEGER_BLOB` 入参/出参 + `BOOL` 错误语义），与本 crate
//! `#![forbid(unsafe_code)]` 直接冲突；`core/00-内存安全约束` §1 也禁止手写 `unsafe {}` 块调用。
//! DPAPI 真正的安全封装在同一个 crate 的 WinRT 侧：
//! `Security_Cryptography_DataProtection::DataProtectionProvider`——`ProtectAsync`/
//! `UnprotectAsync` 都是安全方法（内部 `unsafe` 在 windows crate 内，符合 core/00 §1 第 3 条
//! 「例外只能来自平台 API 封装 crate 内部」）。
//!
//! 保护描述符 `LOCAL=user` 与 crypt32 DPAPI 的「CurrentUser + 本机」语义一致：
//! 绑定**当前用户 + 本机**（底层为 CNG DPAPI-NG `NCryptProtectSecret`），换用户/换机/
//! 用户配置文件损坏无法解密 → 重新注册设备（core/03 §11 R5 产品预期）。与 `CryptProtectData`
//! 的差异（已评估，不影响安全目标）：
//!
//! - 无 `pOptionalEntropy`（禁用参数）：本模块用 PODK 记录自校验（magic / 版本 / keyId 与 seed
//!   派生一致）承担域分离与完整性校验；descriptor 本身未绑定应用标识，属「同用户其它程序可
//!   尝试解密、但只有合法 PODK 记录会被接受」的既有威胁模型（core/03 §3.3 明确 entropy
//!   「提高门槛，非强隔离」）；
//! - 密文是 ASN.1/NCrypt blob（固定 +470 字节左右；61 字节 PODK 记录 → 约 532 字节文件）；
//! - 默认构造 `DataProtectionProvider::new()`（空 descriptor）在本机失败（`0x80090026`），
//!   必须显式 `CreateOverloadExplicit("LOCAL=user")`（见 [`activate_provider`]）。
//!
//! 若后续 lead 按 `core/00` §2 批准 `unsafe` 例外登记，可新增 `Crypt32Dpapi: Protector`
//! （带 static entropy）并替换 [`DpapiStore::new`] 的默认 protector，其余代码不动。
//!
//! # 落盘格式与路径
//!
//! - 文件内容 = DPAPI(明文 [`DeviceKeyRecord::to_bytes`])，即 `PODK` 记录（core/03 §3.3：
//!   `magic "PODK" | formatVersion=1 | alg=1 | keyIdLen=22 | keyId(22) | seed(32)`）被加密包裹；
//!   磁盘上**没有**明文 seed，也没有 `PODK` magic 原文（测试断言）；
//! - 路径 `%LOCALAPPDATA%\Pod\rust\keys\<account>.bin`（[`key_path`]；账号过滤到
//!   `[A-Za-z0-9._-]`，见 [`account_file_name`]）；目录创建失败回退 `%TEMP%\Pod\rust\keys`
//!   （与 [`super::paths`] 的受限环境降级同一逻辑）；`POD_STATE_DIR` 覆盖根目录仍走 paths 模块；
//! - 原子写：同目录 `<file>.tmp-<pid>-<seq>` → `File::sync_all` → `std::fs::rename`
//!   （Windows 上是 `MOVEFILE_REPLACE_EXISTING`）；失败清理临时文件，不留下半写文件。
//!
//! # 错误分类（core/03 §3.2；调用方据此决定降级）
//!
//! | 场景 | [`KeyStoreError`] | 调用方动作 |
//! |---|---|---|
//! | DPAPI 不可用（provider 激活/加密失败、非 Windows、受限账户） | `Unavailable` | 回退内存 KeyStore（本次运行可用，重启需重新登录） |
//! | 密文被篡改/损坏/非本用户加密、PODK 记录非法 | `Corrupt` | 按「需重新注册设备」处理（core/03 §5.2） |
//! | 文件读取/写入/删除 I/O 失败 | `Io(msg)` | 记日志（`platform` WARN），可重试 |
//!
//! 失败一律返回 `Result`，不 panic；日志只含路径/keyId 级信息，**不含 seed/token**。
//!
//! # 测试策略（core/03 §9.5）
//!
//! 存储逻辑（原子写/覆盖/删除/损坏/降级/路径）用注入的假 [`Protector`] 覆盖，不依赖真实
//! 用户 DPAPI（CI/服务账户同样可跑）；真实 DPAPI 往返另有一条 `#[cfg(windows)]` 测试，
//! DPAPI 不可用（`Unavailable`）时按设计跳过而不失败。

use std::fmt;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use pod_core::crypto::{DeviceKeyRecord, KeyId, KeyStore, KeyStoreError};
use zeroize::Zeroizing;

#[cfg(windows)]
use windows::Security::Cryptography::CryptographicBuffer;
#[cfg(windows)]
use windows::Security::Cryptography::DataProtection::DataProtectionProvider;
#[cfg(windows)]
use windows::Storage::Streams::IBuffer;
#[cfg(windows)]
use windows::core::HSTRING;

/// 密钥子目录名：`<本地状态根>\keys`（`%LOCALAPPDATA%\Pod\rust\keys`）。
pub const KEYS_SUBDIR: &str = "keys";
/// 密钥文件扩展名：`<account>.bin`。
pub const KEY_FILE_EXTENSION: &str = "bin";
/// 账号无法安全映射为文件名时的默认文件名主干（`default.bin`）。
pub const DEFAULT_FILE_STEM: &str = "default";
/// 账号主干最大长度：超过则改用 `acct-<FNV-1a>`（避免超长名/截断碰撞）。
pub const MAX_ACCOUNT_STEM_LEN: usize = 64;
/// 原子写临时文件标记：`<file>.tmp-<pid>-<seq>`。
pub const TEMP_MARKER: &str = ".tmp-";

/// WinRT 保护描述符：当前用户 + 本机（不漫游）。
#[cfg(windows)]
const PROTECTION_DESCRIPTOR: &str = "LOCAL=user";

/// 临时文件序号（进程内单调；配合 pid 保证并发写不同临时文件）。
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// 平台 DPAPI 封装（可注入；测试用假实现，生产用 [`WinRtDpapi`]）。
///
/// 契约：`protect` 把明文加密为可落盘密文；`unprotect` 反向还原（调用方随后用法
/// [`DeviceKeyRecord::from_bytes`] 校验结构）。实现必须 `Send + Sync`（宿主可能跨线程共享）。
pub trait Protector: Send + Sync {
    /// 加密明文；失败返回分类错误（见模块文档「错误分类」）。
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, KeyStoreError>;
    /// 解密落盘密文；使用后由 [`Zeroizing`] 在 drop 时清零。
    fn unprotect(&self, ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyStoreError>;
    /// 保护器名称（日志/`Debug` 用；不含机密）。
    fn name(&self) -> &'static str;
}

/// Windows 用户级 DPAPI 保护器（WinRT `DataProtectionProvider`，`LOCAL=user`）。
///
/// 每次调用现场创建 provider（WinRT 激活工厂由 windows crate 内部缓存；本机实测首次约 3 ms、
/// 之后单次加/解密约 0.2–0.3 ms），不跨线程长期持有 COM 对象；main / worker / STA / MTA
/// 线程与 8 线程并发均验证通过（1.0.0 本机）。
#[derive(Debug, Default, Clone, Copy)]
pub struct WinRtDpapi;

#[cfg(windows)]
impl Protector for WinRtDpapi {
    fn name(&self) -> &'static str {
        "winrt-dpapi(LOCAL=user)"
    }

    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, KeyStoreError> {
        if plaintext.is_empty() {
            // PODK 记录至少 61 字节；空负载是调用方 bug，显式失败而不是让 DPAPI 报参数错误。
            return Err(KeyStoreError::Io(
                "拒绝加密空负载（DPAPI 不接受空输入）".to_owned(),
            ));
        }
        let provider = activate_provider()?;
        let buffer = CryptographicBuffer::CreateFromByteArray(plaintext)
            .map_err(|error| dpapi_unavailable("构造 DPAPI 输入缓冲", &error))?;
        let operation = provider
            .ProtectAsync(&buffer)
            .map_err(|error| dpapi_unavailable("发起 DPAPI 加密", &error))?;
        let protected = operation
            .join()
            .map_err(|error| dpapi_unavailable("DPAPI 加密", &error))?;
        copy_buffer_to_vec(&protected)
    }

    fn unprotect(&self, ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
        if ciphertext.is_empty() {
            return Err(KeyStoreError::Corrupt);
        }
        let provider = activate_provider()?;
        let buffer = CryptographicBuffer::CreateFromByteArray(ciphertext)
            .map_err(|error| dpapi_unavailable("构造 DPAPI 输入缓冲", &error))?;
        let operation = provider
            .UnprotectAsync(&buffer)
            .map_err(|error| dpapi_corrupt("发起 DPAPI 解密", &error))?;
        let unprotected = operation
            .join()
            .map_err(|error| dpapi_corrupt("DPAPI 解密", &error))?;
        copy_buffer_to_vec(&unprotected).map(Zeroizing::new)
    }
}

/// 非 Windows：DPAPI 是 Windows 能力，显式返回「不可用」（调用方回退内存 KeyStore）。
#[cfg(not(windows))]
impl Protector for WinRtDpapi {
    fn name(&self) -> &'static str {
        "unsupported(non-windows)"
    }

    fn protect(&self, _plaintext: &[u8]) -> Result<Vec<u8>, KeyStoreError> {
        Err(KeyStoreError::Unavailable)
    }

    fn unprotect(&self, _ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
        Err(KeyStoreError::Unavailable)
    }
}

/// 激活 WinRT DPAPI provider（`CreateOverloadExplicit`；默认空 descriptor 在本机不可用）。
#[cfg(windows)]
fn activate_provider() -> Result<DataProtectionProvider, KeyStoreError> {
    DataProtectionProvider::CreateOverloadExplicit(&HSTRING::from(PROTECTION_DESCRIPTOR))
        .map_err(|error| dpapi_unavailable("激活 DPAPI provider", &error))
}

/// 加密/平台调用失败 → `Unavailable`（调用方回退内存 KeyStore）。
#[cfg(windows)]
fn dpapi_unavailable(step: &str, error: &windows::core::Error) -> KeyStoreError {
    super::log_warn(&format!(
        "{step}失败（HRESULT 0x{:08X}）：DPAPI 不可用，调用方可回退内存 KeyStore",
        error.code().0
    ));
    KeyStoreError::Unavailable
}

/// 解密失败 → `Corrupt`（密文损坏/非本用户加密；按「需重新注册设备」处理）。
#[cfg(windows)]
fn dpapi_corrupt(step: &str, error: &windows::core::Error) -> KeyStoreError {
    super::log_warn(&format!(
        "{step}失败（HRESULT 0x{:08X}）：密文损坏或非本用户加密，按需重新注册设备",
        error.code().0
    ));
    KeyStoreError::Corrupt
}

/// `IBuffer` → `Vec<u8>`；临时 `Array` 用后清零（unprotect 场景里它是明文缓冲）。
#[cfg(windows)]
fn copy_buffer_to_vec(buffer: &IBuffer) -> Result<Vec<u8>, KeyStoreError> {
    let mut array = windows::core::Array::<u8>::new();
    CryptographicBuffer::CopyToByteArray(buffer, &mut array)
        .map_err(|error| dpapi_unavailable("读取 DPAPI 输出缓冲", &error))?;
    let bytes = array.as_slice().to_vec();
    array.fill(0);
    Ok(bytes)
}

/// 设备密钥的 DPAPI 持久化存储：**一个账号一个文件**（[`DeviceKeyRecord`] 单槽）。
///
/// 单槽语义：`save` 覆盖该账号的密钥文件；[`KeyStore`] 实现按 `keyId` 过滤
/// （`load` 不匹配返回 `None`、`delete` 不匹配不动文件）。多账号隔离由
/// [`key_path`] 的 `<account>.bin` 文件名完成（账号切换=换 store 路径）。
pub struct DpapiStore {
    path: PathBuf,
    protector: Arc<dyn Protector>,
}

impl DpapiStore {
    /// 生产构造：`path` 为密钥文件完整路径，使用 Windows 用户级 DPAPI（非 Windows 必失败）。
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_protector(path, Arc::new(WinRtDpapi))
    }

    /// 按账号构造：`%LOCALAPPDATA%\Pod\rust\keys\<account>.bin`（目录解析/回退见 [`keys_dir`]）。
    #[must_use]
    pub fn for_account(account_id: &str) -> Self {
        Self::new(key_path(account_id))
    }

    /// 注入目录与账号构造（测试/多环境；不解析默认路径）。
    #[must_use]
    pub fn in_dir(dir: impl AsRef<Path>, account_id: &str) -> Self {
        Self::new(dir.as_ref().join(account_file_name(account_id)))
    }

    /// 注入 protector 构造（测试假实现 / 将来替换 crypt32 DPAPI）。
    #[must_use]
    pub fn with_protector(path: impl Into<PathBuf>, protector: Arc<dyn Protector>) -> Self {
        Self {
            path: path.into(),
            protector,
        }
    }

    /// 密钥文件完整路径（日志/诊断用；不含机密）。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 当前 protector 名称（日志/诊断用）。
    #[must_use]
    pub fn protector_name(&self) -> &'static str {
        self.protector.name()
    }

    /// 密钥文件是否存在（不读不写）。
    #[must_use]
    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    /// 读取并解密设备密钥记录；不存在返回 `Ok(None)`。
    ///
    /// 错误：`Unavailable`（DPAPI 不可用）、`Corrupt`（密文/记录损坏）、`Io`（读文件失败）。
    pub fn load(&self) -> Result<Option<DeviceKeyRecord>, KeyStoreError> {
        let ciphertext = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(KeyStoreError::Io(format!(
                    "读取密钥文件失败（{}）：{error}",
                    self.path.display()
                )));
            }
        };
        if ciphertext.is_empty() {
            super::log_warn(&format!(
                "密钥文件为空（{}），视为损坏",
                self.path.display()
            ));
            return Err(KeyStoreError::Corrupt);
        }
        let plaintext = self.protector.unprotect(&ciphertext)?;
        let record = DeviceKeyRecord::from_bytes(&plaintext[..]).map_err(|error| {
            super::log_warn(&format!(
                "密钥记录解析失败（{}）：{error}（按需重新注册设备）",
                self.path.display()
            ));
            KeyStoreError::Corrupt
        })?;
        super::log_info(&format!(
            "设备密钥已从 DPAPI 存储恢复：{}（keyId={}）",
            self.path.display(),
            record.key_id()
        ));
        Ok(Some(record))
    }

    /// 加密并原子落盘设备密钥记录（覆盖旧文件）。
    ///
    /// 错误：`Unavailable`（DPAPI 不可用）、`Io`（目录/写盘/rename 失败）。
    pub fn save(&self, record: &DeviceKeyRecord) -> Result<(), KeyStoreError> {
        let plaintext = record.to_bytes();
        let ciphertext = self.protector.protect(&plaintext[..])?;
        write_atomic(&self.path, &ciphertext).map_err(|error| {
            KeyStoreError::Io(format!(
                "写入密钥文件失败（{}）：{error}",
                self.path.display()
            ))
        })?;
        super::log_info(&format!(
            "设备密钥已加密落盘：{}（keyId={}，{}）",
            self.path.display(),
            record.key_id(),
            self.protector.name()
        ));
        Ok(())
    }

    /// 删除密钥文件；返回是否确有文件被删除（不存在不算错误）。
    pub fn delete(&self) -> Result<bool, KeyStoreError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {
                super::log_info(&format!("设备密钥已删除：{}", self.path.display()));
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(KeyStoreError::Io(format!(
                "删除密钥文件失败（{}）：{error}",
                self.path.display()
            ))),
        }
    }
}

impl fmt::Debug for DpapiStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DpapiStore")
            .field("path", &self.path)
            .field("protector", &self.protector.name())
            .finish()
    }
}

/// 单槽 [`KeyStore`] 适配：一个文件对应一个设备密钥（按 `keyId` 过滤，不匹配视为不存在）。
///
/// 接线时可直接把 `DpapiStore::for_account(<账号>)` 交给 `pod_core::runtime::Core`：
/// DPAPI 不可用返回 `Unavailable`，宿主据此回退 `InMemoryKeyStore`（core/03 §3.2）。
impl KeyStore for DpapiStore {
    fn load(&self, key_id: &KeyId) -> Result<Option<DeviceKeyRecord>, KeyStoreError> {
        Ok(DpapiStore::load(self)?.filter(|record| record.key_id() == key_id))
    }

    fn save(&self, record: &DeviceKeyRecord) -> Result<(), KeyStoreError> {
        DpapiStore::save(self, record)
    }

    fn delete(&self, key_id: &KeyId) -> Result<bool, KeyStoreError> {
        match DpapiStore::load(self)? {
            Some(record) if record.key_id() == key_id => DpapiStore::delete(self),
            _ => Ok(false),
        }
    }
}

/// 密钥目录：`%LOCALAPPDATA%\Pod\rust\keys`；首选目录创建失败回退 `%TEMP%\Pod\rust\keys`。
///
/// 与 [`super::paths::data_local_state_dir`] 的降级链一致（`POD_STATE_DIR` 覆盖 → Known Folder
/// → 环境变量 → `%TEMP%`），回退路径跨启动稳定；失败只记 WARN，不 panic。
#[must_use]
pub fn keys_dir() -> PathBuf {
    let preferred = super::paths::data_local_state_dir().join(KEYS_SUBDIR);
    let fallback = super::paths::temp_fallback_state_dir().join(KEYS_SUBDIR);
    resolve_keys_dir(&preferred, &fallback, |path| std::fs::create_dir_all(path))
}

/// 注入 base 的密钥目录 `<base>\Pod\rust\keys`（测试/多环境；不创建、不回退）。
#[must_use]
pub fn keys_dir_in(base: &Path) -> PathBuf {
    super::paths::data_local_state_dir_in(base).join(KEYS_SUBDIR)
}

/// 默认密钥文件路径：`<keys 目录>\<account>.bin`（见 [`account_file_name`]）。
#[must_use]
pub fn key_path(account_id: &str) -> PathBuf {
    keys_dir().join(account_file_name(account_id))
}

/// 注入 base 的密钥文件路径 `<base>\Pod\rust\keys\<account>.bin`（测试/多环境）。
#[must_use]
pub fn key_path_in(base: &Path, account_id: &str) -> PathBuf {
    keys_dir_in(base).join(account_file_name(account_id))
}

/// 删除密钥目录下**全部**设备密钥文件（`<keys>\*.bin`；S4 §7.3「清空本机数据」）。
///
/// 只删本模块写入的 `*.bin`（不删目录本身、不删其它文件）；返回删除数量与失败明细。
/// 调用方（[`super::wipe`]）在停 worker 之后调用；单个文件删除失败只记入 `errors`，不 panic。
#[must_use]
pub fn delete_all_key_files() -> (usize, Vec<String>) {
    delete_all_key_files_in(&keys_dir())
}

/// 注入目录的 [`delete_all_key_files`]（测试/多环境；不解析默认目录）。
#[must_use]
pub fn delete_all_key_files_in(keys_dir: &Path) -> (usize, Vec<String>) {
    let mut removed = 0_usize;
    let mut errors = Vec::new();
    let Ok(entries) = std::fs::read_dir(keys_dir) else {
        return (removed, errors);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || path.extension().is_none_or(|ext| ext != KEY_FILE_EXTENSION) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) => errors.push(format!("{}：{error}", path.display())),
        }
    }
    (removed, errors)
}

/// 账号 → 文件名 `<安全主干>.bin`：只保留 `[A-Za-z0-9._-]`，其它字符替换 `_`。
///
/// 规则（防路径穿越/超长名）：
/// - 空串 / `.` / `..` → [`DEFAULT_FILE_STEM`]（`default.bin`）；
/// - 超过 [`MAX_ACCOUNT_STEM_LEN`] → `acct-<FNV-1a 64 十六进制>`（跨版本稳定、不截断碰撞）；
/// - 结果永远是单个文件名（无 `\`、`/`、盘符），可直接 `Path::join`。
#[must_use]
pub fn account_file_name(account_id: &str) -> String {
    let trimmed = account_id.trim();
    let mut stem: String = trimmed
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if stem.is_empty() || stem == "." || stem == ".." {
        stem = DEFAULT_FILE_STEM.to_owned();
    } else if stem.len() > MAX_ACCOUNT_STEM_LEN {
        stem = format!("acct-{}", super::paths::stable_key(trimmed));
    }
    format!("{stem}.{KEY_FILE_EXTENSION}")
}

/// 目录解析：首选可创建则用首选，否则回退（与 [`super::paths`] 的 `choose_state_dir` 同构）。
fn resolve_keys_dir(
    preferred: &Path,
    fallback: &Path,
    create: impl Fn(&Path) -> io::Result<()>,
) -> PathBuf {
    let (dir, used_fallback) = choose_keys_dir(preferred, fallback, create);
    if used_fallback {
        super::log_warn(&format!(
            "密钥目录创建失败（{}），已回退 {}（沙箱/受限环境；路径跨启动稳定）",
            preferred.display(),
            dir.display()
        ));
    }
    dir
}

/// 纯决策（可单测）：注入建目录函数，返回 `(目录, 是否回退)`。
fn choose_keys_dir(
    preferred: &Path,
    fallback: &Path,
    create: impl Fn(&Path) -> io::Result<()>,
) -> (PathBuf, bool) {
    if create(preferred).is_ok() {
        return (preferred.to_path_buf(), false);
    }
    let _ = create(fallback);
    (fallback.to_path_buf(), true)
}

/// 当前文件对应的临时兄弟路径：`<file>.tmp-<pid>-<seq>`（同目录，保证 rename 同卷原子）。
fn temp_sibling(path: &Path) -> PathBuf {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map_or_else(|| "key".into(), |name| name.to_string_lossy().into_owned());
    path.with_file_name(format!(
        "{name}{TEMP_MARKER}{}-{sequence}",
        std::process::id()
    ))
}

/// 原子写：同目录临时文件 → `write_all` → `sync_all` → `rename` 覆盖目标；失败清理临时文件。
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "密钥文件路径缺少父目录",
        ));
    };
    std::fs::create_dir_all(parent)?;
    let temp = temp_sibling(path);
    let result: io::Result<()> = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        // 先落盘再 rename：崩溃时最多丢新文件，不会出现半写的内容被当成合法密钥。
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::test_support::TempDir;
    use pod_core::crypto::DeviceKey;
    use std::sync::Mutex;

    /// 可逆假保护器（XOR + `XT` 前缀）：不依赖真实 DPAPI，用于存储逻辑测试。
    struct XorProtector;

    impl Protector for XorProtector {
        fn name(&self) -> &'static str {
            "xor-test"
        }

        fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, KeyStoreError> {
            let mut out = Vec::with_capacity(plaintext.len() + 2);
            out.extend_from_slice(b"XT");
            out.extend(plaintext.iter().map(|byte| byte ^ 0x5A));
            Ok(out)
        }

        fn unprotect(&self, ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
            let body = ciphertext
                .strip_prefix(b"XT")
                .ok_or(KeyStoreError::Corrupt)?;
            Ok(Zeroizing::new(
                body.iter().map(|byte| byte ^ 0x5A).collect(),
            ))
        }
    }

    /// 故障注入保护器：每次调用都返回指定错误（模拟 DPAPI 不可用）。
    struct FailingProtector(KeyStoreError);

    impl Protector for FailingProtector {
        fn name(&self) -> &'static str {
            "failing-test"
        }

        fn protect(&self, _plaintext: &[u8]) -> Result<Vec<u8>, KeyStoreError> {
            Err(self.0.clone())
        }

        fn unprotect(&self, _ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
            Err(self.0.clone())
        }
    }

    /// 解密固定返回指定明文的保护器：模拟「密文能解密但 PODK 记录非法」。
    struct FixedPlaintextProtector(&'static [u8]);

    impl Protector for FixedPlaintextProtector {
        fn name(&self) -> &'static str {
            "fixed-test"
        }

        fn protect(&self, _plaintext: &[u8]) -> Result<Vec<u8>, KeyStoreError> {
            Ok(b"opaque-ciphertext".to_vec())
        }

        fn unprotect(&self, _ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
            Ok(Zeroizing::new(self.0.to_vec()))
        }
    }

    fn key(seed: u8) -> DeviceKey {
        DeviceKey::from_seed([seed; 32])
    }

    fn record(seed: u8) -> DeviceKeyRecord {
        key(seed).to_record()
    }

    fn xor_store(dir: &Path, account: &str) -> DpapiStore {
        DpapiStore::with_protector(dir.join(account_file_name(account)), Arc::new(XorProtector))
    }

    #[test]
    fn save_load_roundtrip_keeps_record_and_encrypts_at_rest() {
        let dir = TempDir::new("dpapi-roundtrip");
        let store = xor_store(dir.path(), "acct-1");
        let device = key(0x11);
        let record = device.to_record();

        assert!(!store.exists());
        assert_eq!(store.load().expect("空存储读取"), None);

        store.save(&record).expect("保存");
        assert!(store.exists());

        let loaded = store.load().expect("读取").expect("记录存在");
        assert_eq!(loaded, record);
        assert_eq!(loaded.key_id(), device.key_id());
        let restored = DeviceKey::from_record(&loaded).expect("seed 与 keyId 自洽");
        assert_eq!(restored.public_key(), device.public_key());
        assert_eq!(restored.sign(b"msg"), device.sign(b"msg"));

        // 磁盘上不得出现 PODK magic 原文与 seed 明文。
        let on_disk = std::fs::read(store.path()).expect("读密文");
        assert!(!on_disk.is_empty());
        assert!(
            !on_disk.windows(4).any(|window| window == b"PODK"),
            "磁盘上不得出现 PODK 明文 magic"
        );
        let seed = [0x11_u8; 32];
        assert!(
            !on_disk.windows(seed.len()).any(|window| window == seed),
            "磁盘上不得出现明文 seed"
        );
        assert_eq!(
            on_disk.len(),
            record.to_bytes().len() + 2,
            "假保护器只加 2 字节前缀（真实 DPAPI 为 ASN.1 包裹）"
        );
    }

    #[test]
    fn overwrite_replaces_previous_record_atomically() {
        let dir = TempDir::new("dpapi-overwrite");
        let store = xor_store(dir.path(), "acct-2");
        let first = record(0x21);
        let second = record(0x22);
        assert_ne!(first.key_id(), second.key_id());

        store.save(&first).expect("首次保存");
        store.save(&second).expect("覆盖保存");
        assert_eq!(store.load().expect("读取").expect("记录存在"), second);

        // 目录里只有最终密钥文件：没有 `.tmp-*` 残留。
        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .expect("列目录")
            .map(|entry| {
                entry
                    .expect("目录项")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(entries.len(), 1, "目录只应有密钥文件：{entries:?}");
        assert!(!entries[0].contains(TEMP_MARKER), "不得残留临时文件");
    }

    #[test]
    fn delete_reports_whether_file_existed() {
        let dir = TempDir::new("dpapi-delete");
        let store = xor_store(dir.path(), "acct-3");
        assert!(!store.delete().expect("删除不存在"));
        store.save(&record(0x31)).expect("保存");
        assert!(store.exists());
        assert!(store.delete().expect("删除"));
        assert!(!store.exists());
        assert_eq!(store.load().expect("删除后读取"), None);
        assert!(!store.delete().expect("再次删除"));
    }

    #[test]
    fn corrupt_ciphertext_is_reported_as_corrupt() {
        let dir = TempDir::new("dpapi-corrupt");
        let store = xor_store(dir.path(), "acct-4");

        // 任意垃圾字节（假保护器校验 `XT` 前缀失败）。
        std::fs::write(store.path(), b"garbage-not-a-cipher").expect("写垃圾");
        assert_eq!(store.load(), Err(KeyStoreError::Corrupt));

        // 空文件（截断/掉电）也必须报损坏，不能当成「不存在」。
        std::fs::write(store.path(), b"").expect("写空");
        assert_eq!(store.load(), Err(KeyStoreError::Corrupt));
        // 损坏文件不应被静默删除（由调用方决定是否重新注册设备）。
        assert!(store.path().exists());
    }

    #[test]
    fn valid_ciphertext_with_invalid_podk_record_is_corrupt() {
        let dir = TempDir::new("dpapi-bad-podk");
        let store = DpapiStore::with_protector(
            dir.path().join("keys.bin"),
            Arc::new(FixedPlaintextProtector(b"not-a-podk-record")),
        );
        std::fs::write(store.path(), b"opaque-ciphertext").expect("写密文");
        assert_eq!(store.load(), Err(KeyStoreError::Corrupt));
    }

    #[test]
    fn unavailable_protector_surfaces_unavailable_not_panic() {
        let dir = TempDir::new("dpapi-unavailable");
        let store = DpapiStore::with_protector(
            dir.path().join("keys.bin"),
            Arc::new(FailingProtector(KeyStoreError::Unavailable)),
        );
        assert_eq!(store.save(&record(0x41)), Err(KeyStoreError::Unavailable));
        assert!(!store.exists(), "DPAPI 失败时不得落半成品文件");
        std::fs::write(store.path(), b"opaque").expect("写密文");
        assert_eq!(store.load(), Err(KeyStoreError::Unavailable));
    }

    #[test]
    fn delete_in_missing_directory_is_not_an_error() {
        let dir = TempDir::new("dpapi-missing-dir");
        let store = xor_store(&dir.path().join("no-such-subdir"), "acct-5");
        assert!(!store.delete().expect("父目录不存在"));
        assert_eq!(store.load().expect("父目录不存在"), None);
    }

    #[test]
    fn save_creates_missing_parent_directories() {
        let dir = TempDir::new("dpapi-create-parent");
        let path = dir.path().join("nested").join("deeper").join("keys.bin");
        let store = DpapiStore::with_protector(path.clone(), Arc::new(XorProtector));
        assert!(!path.parent().expect("父目录").exists());
        store.save(&record(0x51)).expect("保存自动建目录");
        assert!(path.is_file(), "自动创建父目录后应成功落盘");
    }

    #[test]
    fn key_store_trait_filters_by_key_id() {
        let dir = TempDir::new("dpapi-keystore-trait");
        let store = xor_store(dir.path(), "acct-6");
        let record = record(0x61);
        let key_id = record.key_id().clone();
        let other = key(0x62).key_id().clone();
        assert_ne!(key_id, other);

        KeyStore::save(&store, &record).expect("trait 保存");
        assert_eq!(
            KeyStore::load(&store, &key_id).expect("读取"),
            Some(record.clone())
        );
        assert_eq!(
            KeyStore::load(&store, &other).expect("不匹配 keyId"),
            None,
            "单槽存储：keyId 不匹配必须视为不存在"
        );
        assert!(
            !KeyStore::delete(&store, &other).expect("不匹配删除"),
            "keyId 不匹配不得删除文件"
        );
        assert!(store.exists());
        assert!(KeyStore::delete(&store, &key_id).expect("匹配删除"));
        assert!(!store.exists());
    }

    #[test]
    fn account_file_name_sanitizes_and_stays_a_single_component() {
        assert_eq!(account_file_name("u_123-abc.d"), "u_123-abc.d.bin");
        assert_eq!(account_file_name("a1/b2"), "a1_b2.bin");
        assert_eq!(account_file_name(r"a1\b2"), "a1_b2.bin");
        assert_eq!(account_file_name(".."), "default.bin");
        assert_eq!(account_file_name("."), "default.bin");
        assert_eq!(account_file_name("   "), "default.bin");
        assert_eq!(account_file_name(""), "default.bin");
        assert_eq!(
            account_file_name("中 文"),
            "___.bin",
            "非 ASCII 字符替换为 _"
        );
        assert_eq!(account_file_name("C:evil"), "C_evil.bin", "盘符冒号被替换");

        // 超长账号 → `acct-<16 位 FNV-1a>`，稳定且不截断碰撞。
        let long = "x".repeat(200);
        let name = account_file_name(&long);
        assert!(name.starts_with("acct-"), "超长账号应使用稳定指纹：{name}");
        assert_eq!(name.len(), "acct-".len() + 16 + ".bin".len());
        assert_eq!(name, account_file_name(&long));

        // 每个结果都是单段文件名（可直接 join，无路径穿越）。
        let long_account = "x".repeat(200);
        let accounts: [&str; 5] = ["a/b", "..", "", long_account.as_str(), "中文"];
        for account in accounts {
            let file_name = account_file_name(account);
            let path = Path::new(&file_name);
            assert_eq!(
                path.components().count(),
                1,
                "账号 {account:?} 必须是单段文件名"
            );
            assert!(path.is_relative());
        }
    }

    #[test]
    fn key_paths_use_documented_shape() {
        let base = Path::new(r"C:\Users\tester\AppData\Local");
        assert_eq!(
            keys_dir_in(base),
            base.join("Pod").join("rust").join("keys"),
            "密钥目录必须是 %LOCALAPPDATA%\\Pod\\rust\\keys"
        );
        assert_eq!(
            key_path_in(base, "acct-1"),
            base.join("Pod")
                .join("rust")
                .join("keys")
                .join("acct-1.bin"),
            "密钥文件必须是 <keys>\\<account>.bin"
        );
    }

    /// 账号 v2（S4 §2.1/§11）：13 字符 Crockford base32 原样成为 DPAPI 文件名（Sanitizer
    /// 允许的小写字母数字都在白名单内，不替换、不哈希、长度不变）。
    #[test]
    fn thirteen_char_account_id_is_used_verbatim_as_key_file_name() {
        for account in ["0bx7km2n9qrtv", "acc0000000001"] {
            assert_eq!(account.len(), 13, "用例必须是 13 字符 ID");
            assert_eq!(
                account_file_name(account),
                format!("{account}.bin"),
                "13 字符 accountId 必须原样作为 DPAPI 文件名（不做前缀/哈希）"
            );
        }
        assert_eq!(
            key_path_in(Path::new(r"C:\L"), "0bx7km2n9qrtv"),
            Path::new(r"C:\L")
                .join("Pod")
                .join("rust")
                .join("keys")
                .join("0bx7km2n9qrtv.bin")
        );
    }

    /// 清空本机数据：只删除 `keys` 目录下的 `*.bin`（不动目录本身/其它文件）。
    #[test]
    fn delete_all_key_files_removes_only_bin_key_files() {
        let dir = TempDir::new("dpapi-wipe");
        let keys = dir.path().join(KEYS_SUBDIR);
        std::fs::create_dir_all(&keys).expect("建 keys 目录");
        std::fs::write(keys.join("0bx7km2n9qrtv.bin"), b"k1").expect("写密钥 1");
        std::fs::write(keys.join("acc0000000001.bin"), b"k2").expect("写密钥 2");
        std::fs::write(keys.join("notes.txt"), b"keep").expect("写非密钥文件");
        std::fs::write(dir.path().join("other.bin"), b"keep").expect("写目录外文件");

        let (removed, errors) = delete_all_key_files_in(&keys);
        assert_eq!(removed, 2, "应删除两个 .bin 设备密钥：{errors:?}");
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!keys.join("0bx7km2n9qrtv.bin").exists());
        assert!(!keys.join("acc0000000001.bin").exists());
        assert!(keys.join("notes.txt").is_file(), "非 *.bin 文件不得删除");
        assert!(
            dir.path().join("other.bin").is_file(),
            "keys 目录外不得删除"
        );
        // 目录不存在：不报错、返回 0（清空流程可重复执行）。
        let (removed, errors) = delete_all_key_files_in(&dir.path().join("missing"));
        assert_eq!((removed, errors.len()), (0, 0));
    }

    #[test]
    fn keys_dir_prefers_writable_and_falls_back_to_temp() {
        let preferred = Path::new(r"Z:\definitely-denied\Pod\rust\keys");
        let fallback = Path::new(r"C:\Users\tester\AppData\Local\Temp\Pod\rust\keys");
        let (dir, used_fallback) = choose_keys_dir(preferred, fallback, |path| {
            if path == preferred {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "拒绝访问"))
            } else {
                Ok(())
            }
        });
        assert!(used_fallback, "首选不可用时必须标记回退（用于 WARN 日志）");
        assert_eq!(
            dir, fallback,
            "回退到 %TEMP%\\Pod\\rust\\keys 形态的固定路径"
        );

        let (dir, used_fallback) = choose_keys_dir(preferred, fallback, |_| Ok(()));
        assert!(!used_fallback, "首选可创建时不得回退");
        assert_eq!(dir, preferred);

        // 回退目录也创建失败（极端受限）：仍返回固定回退路径，读写失败由调用方处理。
        let (dir, used_fallback) = choose_keys_dir(preferred, fallback, |_| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "拒绝访问"))
        });
        assert!(used_fallback);
        assert_eq!(dir, fallback, "回退路径必须稳定，不能 panic/空路径");
    }

    #[test]
    fn default_keys_dir_is_stable_and_under_documented_roots() {
        let dir = keys_dir();
        assert_eq!(dir, keys_dir(), "密钥目录必须跨调用稳定");
        assert!(dir.ends_with(Path::new("Pod").join("rust").join("keys")));
        let preferred = keys_dir_in(&super::super::local_base_dir());
        let fallback = super::super::temp_fallback_state_dir().join(KEYS_SUBDIR);
        assert!(
            dir == preferred || dir == fallback,
            "密钥目录只允许「首选」或「稳定回退」两种结果，实际 {}",
            dir.display()
        );
        assert!(
            key_path("acct-1").ends_with(Path::new("acct-1.bin")),
            "默认密钥路径应以 <account>.bin 结尾"
        );
    }

    #[test]
    fn store_debug_does_not_leak_secret_material() {
        let dir = TempDir::new("dpapi-debug");
        let store = xor_store(dir.path(), "acct-7");
        let debug = format!("{store:?}");
        assert!(debug.contains("DpapiStore"));
        assert!(debug.contains("xor-test"));
        assert!(!debug.contains("PODK"), "Debug 不得包含记录内容：{debug}");
    }

    /// 真实 DPAPI 往返（仅 Windows）：DPAPI 不可用时按设计跳过，不视为失败。
    #[cfg(windows)]
    #[test]
    fn windows_dpapi_real_roundtrip() {
        let dir = TempDir::new("dpapi-real");
        let store = DpapiStore::new(dir.path().join("acct-real.bin"));
        let device = key(0x71);
        let record = device.to_record();

        match store.save(&record) {
            Ok(()) => {}
            Err(KeyStoreError::Unavailable) => {
                // 受限环境（服务账户/DPAPI 策略禁用）：按设计回退内存 KeyStore，测试跳过。
                return;
            }
            Err(error) => panic!("真实 DPAPI 保存失败（非 Unavailable）：{error:?}"),
        }
        let loaded = store.load().expect("真实 DPAPI 解密").expect("记录存在");
        assert_eq!(loaded, record, "真实 DPAPI 往返必须保持 PODK 记录一致");
        assert_eq!(
            DeviceKey::from_record(&loaded).expect("还原").public_key(),
            device.public_key()
        );
        let ciphertext_len = std::fs::read(store.path()).expect("读密文").len();
        let plaintext_len = record.to_bytes().len();
        assert!(
            ciphertext_len > plaintext_len,
            "DPAPI 密文必须大于明文（ASN.1 包裹）：{ciphertext_len} vs {plaintext_len}"
        );
        assert!(
            ciphertext_len < plaintext_len + 4096,
            "DPAPI 固定开销应远小于 4 KiB：{ciphertext_len} vs {plaintext_len}"
        );
        assert!(store.delete().expect("删除"));
        assert_eq!(store.load().expect("删除后读取"), None);
    }

    /// 真实 DPAPI 下的损坏密文必须分类为 `Corrupt`（不 panic、不误判为不存在）。
    #[cfg(windows)]
    #[test]
    fn windows_dpapi_corrupt_ciphertext_is_corrupt() {
        let dir = TempDir::new("dpapi-real-corrupt");
        let store = DpapiStore::new(dir.path().join("acct-real-corrupt.bin"));
        std::fs::write(store.path(), b"not-a-dpapi-blob").expect("写垃圾密文");
        match store.load() {
            Err(KeyStoreError::Corrupt) => {}
            Err(KeyStoreError::Unavailable) => {
                // DPAPI 不可用环境：跳过（该路径由假保护器单测覆盖）。
            }
            other => panic!("损坏密文应分类为 Corrupt 或 Unavailable，实际 {other:?}"),
        }
    }

    /// 真实 DPAPI 拒绝空负载（保护器层的前置条件，不进入系统调用）。
    #[cfg(windows)]
    #[test]
    fn windows_dpapi_rejects_empty_plaintext() {
        assert!(matches!(
            WinRtDpapi.protect(&[]),
            Err(KeyStoreError::Io(message)) if message.contains("空负载")
        ));
        assert!(matches!(
            WinRtDpapi.unprotect(&[]),
            Err(KeyStoreError::Corrupt)
        ));
    }

    /// 并发写同一文件：所有调用都成功，最终文件是某一次完整写入（不出现半写/损坏）。
    #[test]
    fn concurrent_saves_never_leave_half_written_file() {
        let dir = TempDir::new("dpapi-concurrent");
        let store = Arc::new(xor_store(dir.path(), "acct-8"));
        let records: Vec<DeviceKeyRecord> = (0..8_u8).map(record).collect();
        let results = Arc::new(Mutex::new(Vec::new()));
        let handles: Vec<_> = records
            .iter()
            .cloned()
            .enumerate()
            .map(|(index, record)| {
                let store = Arc::clone(&store);
                let results = Arc::clone(&results);
                std::thread::spawn(move || {
                    let result = store.save(&record);
                    results.lock().expect("锁").push((index, result));
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("并发写线程");
        }
        assert!(
            results
                .lock()
                .expect("锁")
                .iter()
                .all(|(_, result)| result.is_ok()),
            "并发写必须全部成功（rename 原子替换）"
        );
        let loaded = store.load().expect("读取").expect("记录存在");
        assert!(
            records.contains(&loaded),
            "最终文件必须是某一次完整写入的记录"
        );
        let temp_files = std::fs::read_dir(dir.path())
            .expect("列目录")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(TEMP_MARKER))
            .count();
        assert_eq!(temp_files, 0, "并发写不得遗留临时文件");
    }
}
