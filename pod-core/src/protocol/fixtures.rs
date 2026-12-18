//! 共享协议 fixtures 的定位、加载与结构校验。
//!
//! # 路径策略
//!
//! 1. 环境变量 `POD_FIXTURES_DIR` 非空时优先使用其值（支持绝对/相对路径）；
//! 2. 否则默认 `<CARGO_MANIFEST_DIR>/../pod-server-go/testdata/fixtures/v4`
//!    （即仓库内 `pod-server-go/testdata/fixtures/v4/`，三端唯一契约数据根目录）。
//!
//! 默认路径相对 **crate 根**解析，因此 `cargo test -p pod-core` 与工作区根执行
//! `cargo test` 都得到同一结果；不依赖当前工作目录。
//!
//! # 校验规则（fixtures README §2/§8）
//!
//! - 顶层的 `kind`（`seed|pack|frames|matrix`）、`pack`（= 相对路径去扩展名）、
//!   `fixturesVersion`（所有 pack 必须一致，`4.x.y`）、`protocol`（= 4）必须存在且合法；
//! - 非 `seed` pack 必须有非空 `cases`，case 必须有唯一 `name`；
//! - `pendingProtocol`（case 级或 pack 级）**只记录、不失败**：P1-D 会在协议裁决后
//!   删除该字段，加载器两种形态都必须可用；
//! - `$now` / `$now+N` / `$now-N` 占位符由 [`expand_now`] 展开（README §5），
//!   加载器本身不猜测时间。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// 覆盖 fixtures 根目录的环境变量名。
pub const ENV_FIXTURES_DIR: &str = "POD_FIXTURES_DIR";

/// 默认 fixtures 目录（相对 `CARGO_MANIFEST_DIR`）。
pub const DEFAULT_FIXTURES_DIR: &str = "../pod-server-go/testdata/fixtures/v4";

/// fixtures 版本前缀（协议 4 对应 `4.<minor>.<patch>`）。
pub const FIXTURES_VERSION_PREFIX: &str = "4.";

/// 时间占位符基准（README §5）。
pub const NOW_PLACEHOLDER: &str = "$now";

/// 种子 pack 的实体数组键（用于统计与遍历，README §6）。
pub const SEED_ENTITY_KEYS: [&str; 14] = [
    "accounts",
    "devices",
    "tokens",
    "friendships",
    "friendRequests",
    "blocked",
    "socialPrivacy",
    "harnesses",
    "agents",
    "agentGrants",
    "conversations",
    "messages",
    "cursors",
    "unreadDerived",
];

/// 默认 fixtures 目录（按 `CARGO_MANIFEST_DIR` 解析，与当前工作目录无关）。
#[must_use]
pub fn default_fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(DEFAULT_FIXTURES_DIR)
}

/// 纯函数：给定环境变量覆盖值，决定实际 fixtures 目录。
///
/// `Some("")` 视为未设置（回落到默认目录）。
#[must_use]
pub fn resolve_fixtures_dir(env_override: Option<&Path>) -> PathBuf {
    match env_override {
        Some(path) if !path.as_os_str().is_empty() => path.to_path_buf(),
        _ => default_fixtures_dir(),
    }
}

/// 解析当前进程使用的 fixtures 目录：`POD_FIXTURES_DIR` 优先，否则默认路径。
#[must_use]
pub fn fixtures_dir() -> PathBuf {
    let from_env = std::env::var_os(ENV_FIXTURES_DIR).map(PathBuf::from);
    resolve_fixtures_dir(from_env.as_deref())
}

/// 展开 fixtures 中的时间占位符（README §5）。
///
/// 支持：`"$now"`、`"$now+<非负整数>"`、`"$now-<非负整数>"`（整体字符串才展开，
/// 混在文本中的 `$now` 保持不变）；递归处理对象与数组。
#[must_use]
pub fn expand_now(value: &Value, now_ms: i64) -> Value {
    match value {
        Value::Object(map) => {
            let mut expanded = serde_json::Map::with_capacity(map.len());
            for (key, item) in map {
                expanded.insert(key.clone(), expand_now(item, now_ms));
            }
            Value::Object(expanded)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| expand_now(item, now_ms)).collect())
        }
        Value::String(text) => match expand_now_string(text, now_ms) {
            Some(number) => Value::Number(number.into()),
            None => Value::String(text.clone()),
        },
        other => other.clone(),
    }
}

fn expand_now_string(text: &str, now_ms: i64) -> Option<i64> {
    if text == NOW_PLACEHOLDER {
        return Some(now_ms);
    }
    let rest = text.strip_prefix(NOW_PLACEHOLDER)?;
    let (sign, digits) = if let Some(digits) = rest.strip_prefix('+') {
        (1_i64, digits)
    } else {
        let digits = rest.strip_prefix('-')?;
        (-1_i64, digits)
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let offset: i64 = digits.parse().ok()?;
    let delta = sign.checked_mul(offset)?;
    now_ms.checked_add(delta)
}

/// pack 种类（fixtures README §2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackKind {
    /// 种子数据（`seed/base.json`，`kind:"seed"`）。
    Seed,
    /// 普通 HTTP 场景 pack。
    Pack,
    /// SSE 帧 pack。
    Frames,
    /// 错误码矩阵 pack。
    Matrix,
}

impl PackKind {
    /// 由线上 `kind` 字符串构造；未知值返回 `None`（结构非法）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "seed" => Some(Self::Seed),
            "pack" => Some(Self::Pack),
            "frames" => Some(Self::Frames),
            "matrix" => Some(Self::Matrix),
            _ => None,
        }
    }

    /// 线上 `kind` 字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Seed => "seed",
            Self::Pack => "pack",
            Self::Frames => "frames",
            Self::Matrix => "matrix",
        }
    }
}

impl std::fmt::Display for PackKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `seed/base.json` 摘要（README §6）：供测试断言种子规模，原始 JSON 见
/// [`FixturePack::raw`]。
#[derive(Debug, Clone)]
pub struct SeedInfo {
    /// 账号共享结构版本初始值（seed=100）。
    pub rev: i64,
    /// 载入语义（默认 `fresh-db`）。
    pub load_into: String,
    /// 时间基准占位符（默认 `$now`）。
    pub now: String,
    /// 各类 ID 已分配的最大序号。
    pub id_sequences: Value,
    /// 各实体数组条数（只统计 [`SEED_ENTITY_KEYS`]）。
    pub entity_counts: BTreeMap<String, usize>,
}

impl SeedInfo {
    /// 某实体数组的条数；未出现的实体返回 0。
    #[must_use]
    pub fn entity_count(&self, key: &str) -> usize {
        self.entity_counts.get(key).copied().unwrap_or(0)
    }
}

/// 单条 fixture case 的摘要（结构与断言保留为 JSON，避免过早固化 `expect` DSL）。
#[derive(Debug, Clone)]
pub struct FixtureCase {
    /// pack 内唯一名（harness 用它定位/跳过）。
    pub name: String,
    /// 标签（`P1`/`R2`/`negative`/`sse`/`harness`…）。
    pub tags: Vec<String>,
    /// 仅 matrix pack 使用：草案 §1.5 域。
    pub domain: Option<String>,
    /// 协议未冻结断言标注（存在即记录，不失败）。
    pub pending_protocol: Option<String>,
    /// HTTP 请求（`request`）。
    pub request: Option<Value>,
    /// matrix pack 的探针请求（`probe`）。
    pub probe: Option<Value>,
    /// 期望断言对象（`expect`）。
    pub expect: Option<Value>,
    /// frames pack / SSE 用例的黄金帧数组。
    pub frames: Vec<Value>,
    /// 原始 case JSON（保留未知字段供后续 harness 使用）。
    pub raw: Value,
}

impl FixtureCase {
    /// 是否带 `pendingProtocol` 标注（只记录、不视为失败）。
    #[must_use]
    pub fn is_pending_protocol(&self) -> bool {
        self.pending_protocol.is_some()
    }

    /// `expect.status`（HTTP 用例）。
    #[must_use]
    pub fn expect_status(&self) -> Option<u16> {
        let status = self.expect.as_ref()?.get("status")?.as_u64()?;
        u16::try_from(status).ok()
    }

    /// `expect.ok` 信封成功标志。
    #[must_use]
    pub fn expect_ok(&self) -> Option<bool> {
        self.expect.as_ref()?.get("ok")?.as_bool()
    }

    /// `expect.json.code`（失败信封的机读错误码）。
    #[must_use]
    pub fn expect_code(&self) -> Option<&str> {
        self.expect.as_ref()?.get("json")?.get("code")?.as_str()
    }

    /// 黄金帧数组（无 `frames` 时为空切片）。
    #[must_use]
    pub fn frame_samples(&self) -> &[Value] {
        &self.frames
    }
}

/// 单个 fixtures JSON pack。
#[derive(Debug, Clone)]
pub struct FixturePack {
    /// 相对根目录的路径（去 `.json`，正斜杠），如 `auth/01-canonical-vectors`。
    pub rel_path: String,
    /// 磁盘绝对路径。
    pub path: PathBuf,
    /// 原始 JSON（保留 pack 级扩展字段，如 `materials`/`wire`/`closedReasons`）。
    pub raw: Value,
    /// pack 种类。
    pub kind: PackKind,
    /// pack 名（应与 [`Self::rel_path`] 相等）。
    pub pack: String,
    /// 协议 fixtures 版本（`4.x.y`，所有 pack 一致）。
    pub fixtures_version: String,
    /// 协议版本（必须为 4）。
    pub protocol: u32,
    /// 阶段（`P1` / `R2`）。
    pub phase: Option<String>,
    /// 依赖的 seed/前置 pack。
    pub given: Vec<String>,
    /// 说明。
    pub description: Option<String>,
    /// matrix pack 的权威来源说明。
    pub matrix_source: Option<String>,
    /// 用例列表（seed pack 可为空）。
    pub cases: Vec<FixtureCase>,
    /// pack 级 `pendingProtocol`（只记录，不失败；通常出现在 case 级）。
    pub pending_protocol: Vec<String>,
    /// seed pack 摘要（仅 `kind=Seed`）。
    pub seed: Option<SeedInfo>,
}

impl FixturePack {
    /// 按名查找 case。
    #[must_use]
    pub fn case(&self, name: &str) -> Option<&FixtureCase> {
        self.cases.iter().find(|case| case.name == name)
    }

    /// 是否含任意 `pendingProtocol`（pack 级或 case 级）。
    #[must_use]
    pub fn has_pending_protocol(&self) -> bool {
        !self.pending_protocol.is_empty() || self.cases.iter().any(FixtureCase::is_pending_protocol)
    }

    /// 取 pack 顶层数组字段（如 `closedReasons` / `friendSubs` / `materials` 不适用）；
    /// 字段缺失或不是数组时返回空切片。
    #[must_use]
    pub fn raw_array(&self, field: &str) -> &[Value] {
        match self.raw.get(field) {
            Some(Value::Array(items)) => items.as_slice(),
            _ => &[],
        }
    }
}

/// 已加载的全部 fixtures。
#[derive(Debug, Clone)]
pub struct Fixtures {
    root: PathBuf,
    fixtures_version: String,
    packs: Vec<FixturePack>,
}

impl Fixtures {
    /// 按 [`fixtures_dir`] 的路径策略加载。
    pub fn load() -> Result<Self, FixtureLoadError> {
        Self::load_from(fixtures_dir())
    }

    /// 从指定目录加载全部 `*.json` pack 并做结构校验（递归、按相对路径排序）。
    pub fn load_from(root: impl AsRef<Path>) -> Result<Self, FixtureLoadError> {
        let root = root.as_ref().to_path_buf();
        if !root.is_dir() {
            return Err(FixtureLoadError::MissingDir {
                path: root.display().to_string(),
            });
        }

        let mut files = Vec::new();
        collect_json_files(&root, &mut files)?;
        if files.is_empty() {
            return Err(FixtureLoadError::NoPacks {
                path: root.display().to_string(),
            });
        }
        files.sort();

        let mut packs = Vec::with_capacity(files.len());
        let mut fixtures_version: Option<String> = None;
        for path in files {
            let rel_path = relative_pack_name(&root, &path);
            let text = fs::read_to_string(&path).map_err(|source| FixtureLoadError::Io {
                path: path.display().to_string(),
                source,
            })?;
            let raw: Value =
                serde_json::from_str(&text).map_err(|source| FixtureLoadError::Json {
                    path: path.display().to_string(),
                    source,
                })?;
            let pack = parse_pack(&rel_path, path, raw)?;
            match &fixtures_version {
                None => fixtures_version = Some(pack.fixtures_version.clone()),
                Some(expected) if expected != &pack.fixtures_version => {
                    return Err(FixtureLoadError::VersionMismatch {
                        path: pack.path.display().to_string(),
                        expected: expected.clone(),
                        got: pack.fixtures_version.clone(),
                    });
                }
                Some(_) => {}
            }
            packs.push(pack);
        }

        Ok(Self {
            root,
            fixtures_version: fixtures_version.unwrap_or_default(),
            packs,
        })
    }

    /// fixtures 根目录。
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 所有 pack 一致的 `fixturesVersion`。
    #[must_use]
    pub fn fixtures_version(&self) -> &str {
        &self.fixtures_version
    }

    /// 全部 pack（按相对路径排序）。
    #[must_use]
    pub fn packs(&self) -> &[FixturePack] {
        &self.packs
    }

    /// 遍历 pack。
    pub fn iter(&self) -> std::slice::Iter<'_, FixturePack> {
        self.packs.iter()
    }

    /// 按相对路径（去 `.json`）查找 pack。
    #[must_use]
    pub fn pack(&self, rel_path: &str) -> Option<&FixturePack> {
        self.packs.iter().find(|pack| pack.rel_path == rel_path)
    }

    /// 按种类过滤 pack。
    pub fn packs_by_kind(&self, kind: PackKind) -> impl Iterator<Item = &FixturePack> + '_ {
        self.packs.iter().filter(move |pack| pack.kind == kind)
    }

    /// 遍历全部 case。
    pub fn cases(&self) -> impl Iterator<Item = &FixtureCase> + '_ {
        self.packs.iter().flat_map(|pack| pack.cases.iter())
    }

    /// 带 `pendingProtocol` 标注的 case（只记录，不失败）。
    pub fn pending_protocol_cases(&self) -> impl Iterator<Item = &FixtureCase> + '_ {
        self.cases().filter(|case| case.is_pending_protocol())
    }

    /// 全部 case 数。
    #[must_use]
    pub fn total_cases(&self) -> usize {
        self.cases().count()
    }

    /// 种子 pack（通常唯一）。
    #[must_use]
    pub fn seed(&self) -> Option<&FixturePack> {
        self.packs.iter().find(|pack| pack.kind == PackKind::Seed)
    }
}

/// fixtures 加载/校验错误。
#[derive(Debug, thiserror::Error)]
pub enum FixtureLoadError {
    /// 根目录不存在（提示环境变量覆盖方式）。
    #[error("fixtures 目录不存在：{path}（可用环境变量 POD_FIXTURES_DIR 覆盖）")]
    MissingDir {
        /// 目录路径。
        path: String,
    },
    /// 目录下没有 JSON 文件。
    #[error("fixtures 目录下没有 JSON pack：{path}")]
    NoPacks {
        /// 目录路径。
        path: String,
    },
    /// 读取文件失败。
    #[error("读取 fixtures 文件失败：{path}：{source}")]
    Io {
        /// 文件路径。
        path: String,
        /// IO 错误。
        #[source]
        source: io::Error,
    },
    /// JSON 语法非法。
    #[error("fixtures JSON 解析失败：{path}：{source}")]
    Json {
        /// 文件路径。
        path: String,
        /// serde_json 错误。
        #[source]
        source: serde_json::Error,
    },
    /// 缺少必需字段。
    #[error("pack {path} 缺少字段 {field}")]
    MissingField {
        /// 文件路径。
        path: String,
        /// 字段名/路径。
        field: String,
    },
    /// 字段类型或取值非法。
    #[error("pack {path} 字段 {field} 非法：{reason}")]
    InvalidField {
        /// 文件路径。
        path: String,
        /// 字段名/路径。
        field: String,
        /// 原因。
        reason: String,
    },
    /// 协议版本不匹配（必须为 4）。
    #[error("pack {path} protocol 不匹配：期望 {expected}，实际 {got}")]
    ProtocolMismatch {
        /// 文件路径。
        path: String,
        /// 期望协议版本。
        expected: u32,
        /// 实际协议版本。
        got: u32,
    },
    /// 各 pack 的 `fixturesVersion` 不一致。
    #[error("pack {path} 的 fixturesVersion 不一致：期望 {expected}，实际 {got}")]
    VersionMismatch {
        /// 文件路径。
        path: String,
        /// 首个 pack 的版本。
        expected: String,
        /// 本 pack 的版本。
        got: String,
    },
    /// 同一 pack 内 case 名重复。
    #[error("pack {path} 中 case 名重复：{name}")]
    DuplicateCase {
        /// 文件路径。
        path: String,
        /// 重复的 case 名。
        name: String,
    },
}

fn collect_json_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), FixtureLoadError> {
    let entries = fs::read_dir(dir).map_err(|source| FixtureLoadError::Io {
        path: dir.display().to_string(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| FixtureLoadError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        let path = entry.path();
        if path.is_dir() {
            collect_json_files(&path, out)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn relative_pack_name(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .with_extension("")
        .to_string_lossy()
        .replace('\\', "/")
}

fn parse_pack(rel_path: &str, path: PathBuf, raw: Value) -> Result<FixturePack, FixtureLoadError> {
    let Some(object) = raw.as_object() else {
        return Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: "<root>".to_owned(),
            reason: "pack 顶层必须是 JSON 对象".to_owned(),
        });
    };

    let kind_raw = require_str(object, "kind", &path)?;
    let Some(kind) = PackKind::parse(kind_raw) else {
        return Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: "kind".to_owned(),
            reason: format!("未知 pack kind：{kind_raw}"),
        });
    };
    let pack = require_str(object, "pack", &path)?;
    if pack != rel_path {
        return Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: "pack".to_owned(),
            reason: format!("必须等于相对路径（去扩展名）：{rel_path}"),
        });
    }
    let fixtures_version = require_str(object, "fixturesVersion", &path)?;
    if !fixtures_version.starts_with(FIXTURES_VERSION_PREFIX) {
        return Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: "fixturesVersion".to_owned(),
            reason: format!("必须匹配协议 4 的版本前缀 {FIXTURES_VERSION_PREFIX}"),
        });
    }
    let protocol = require_u32(object, "protocol", &path)?;
    if protocol != crate::protocol::PROTOCOL_VERSION {
        return Err(FixtureLoadError::ProtocolMismatch {
            path: path.display().to_string(),
            expected: crate::protocol::PROTOCOL_VERSION,
            got: protocol,
        });
    }

    let phase = optional_str(object, "phase", &path)?.map(str::to_owned);
    let given = optional_string_array(object, "given", &path)?.unwrap_or_default();
    let description = optional_str(object, "description", &path)?.map(str::to_owned);
    let matrix_source = optional_str(object, "matrixSource", &path)?.map(str::to_owned);
    let pending_protocol = parse_pending_list(object, &path)?;

    let raw_cases = match object.get("cases") {
        None => &[][..],
        Some(Value::Array(items)) => items.as_slice(),
        Some(_) => {
            return Err(FixtureLoadError::InvalidField {
                path: path.display().to_string(),
                field: "cases".to_owned(),
                reason: "必须是数组".to_owned(),
            });
        }
    };
    if kind != PackKind::Seed && raw_cases.is_empty() {
        return Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: "cases".to_owned(),
            reason: "非 seed pack 的 cases 不能为空".to_owned(),
        });
    }

    let mut names = BTreeSet::new();
    let mut cases = Vec::with_capacity(raw_cases.len());
    for (index, case_raw) in raw_cases.iter().enumerate() {
        let case = parse_case(&path, index, case_raw.clone())?;
        if !names.insert(case.name.clone()) {
            return Err(FixtureLoadError::DuplicateCase {
                path: path.display().to_string(),
                name: case.name,
            });
        }
        cases.push(case);
    }

    let seed = if kind == PackKind::Seed {
        Some(parse_seed(object, &path)?)
    } else {
        None
    };
    // 先转成 owned 再移动 `raw`（`pack`/`fixtures_version` 是 `raw` 的借用）。
    let pack_name = pack.to_owned();
    let version_owned = fixtures_version.to_owned();

    Ok(FixturePack {
        rel_path: rel_path.to_owned(),
        path,
        raw,
        kind,
        pack: pack_name,
        fixtures_version: version_owned,
        protocol,
        phase,
        given,
        description,
        matrix_source,
        cases,
        pending_protocol,
        seed,
    })
}

fn parse_case(path: &Path, index: usize, raw: Value) -> Result<FixtureCase, FixtureLoadError> {
    let Some(object) = raw.as_object() else {
        return Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: format!("cases[{index}]"),
            reason: "case 必须是 JSON 对象".to_owned(),
        });
    };
    let name = require_str(object, "name", path)?;
    if name.is_empty() {
        return Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: format!("cases[{index}].name"),
            reason: "case 名不能为空".to_owned(),
        });
    }
    let tags = optional_string_array(object, "tags", path)?.unwrap_or_default();
    let domain = optional_str(object, "domain", path)?.map(str::to_owned);
    let pending_protocol = optional_str(object, "pendingProtocol", path)?.map(str::to_owned);
    let frames = match object.get("frames") {
        None => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return Err(FixtureLoadError::InvalidField {
                path: path.display().to_string(),
                field: format!("cases[{index}].frames"),
                reason: "必须是数组".to_owned(),
            });
        }
    };

    let name = name.to_owned();
    let request = object.get("request").cloned();
    let probe = object.get("probe").cloned();
    let expect = object.get("expect").cloned();

    Ok(FixtureCase {
        name,
        tags,
        domain,
        pending_protocol,
        request,
        probe,
        expect,
        frames,
        raw,
    })
}

fn parse_seed(
    object: &serde_json::Map<String, Value>,
    path: &Path,
) -> Result<SeedInfo, FixtureLoadError> {
    let Some(id_sequences) = object.get("idSequences").cloned() else {
        return Err(FixtureLoadError::MissingField {
            path: path.display().to_string(),
            field: "idSequences".to_owned(),
        });
    };
    if !id_sequences.is_object() {
        return Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: "idSequences".to_owned(),
            reason: "必须是对象".to_owned(),
        });
    }
    let rev = match object.get("rev") {
        Some(Value::Number(number)) => number.as_i64().ok_or(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: "rev".to_owned(),
            reason: "必须是整数".to_owned(),
        })?,
        _ => {
            return Err(FixtureLoadError::MissingField {
                path: path.display().to_string(),
                field: "rev".to_owned(),
            });
        }
    };
    let load_into = optional_str(object, "loadInto", path)?
        .unwrap_or("fresh-db")
        .to_owned();
    let now = optional_str(object, "now", path)?
        .unwrap_or(NOW_PLACEHOLDER)
        .to_owned();

    let mut entity_counts = BTreeMap::new();
    for key in SEED_ENTITY_KEYS {
        if let Some(Value::Array(items)) = object.get(key) {
            entity_counts.insert(key.to_owned(), items.len());
        }
    }

    Ok(SeedInfo {
        rev,
        load_into,
        now,
        id_sequences,
        entity_counts,
    })
}

fn require_str<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
    path: &Path,
) -> Result<&'a str, FixtureLoadError> {
    match object.get(field) {
        Some(Value::String(text)) => Ok(text.as_str()),
        Some(_) => Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: field.to_owned(),
            reason: "必须是字符串".to_owned(),
        }),
        None => Err(FixtureLoadError::MissingField {
            path: path.display().to_string(),
            field: field.to_owned(),
        }),
    }
}

fn optional_str<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
    path: &Path,
) -> Result<Option<&'a str>, FixtureLoadError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: field.to_owned(),
            reason: "必须是字符串".to_owned(),
        }),
    }
}

fn require_u32(
    object: &serde_json::Map<String, Value>,
    field: &str,
    path: &Path,
) -> Result<u32, FixtureLoadError> {
    match object.get(field) {
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .ok_or(FixtureLoadError::InvalidField {
                path: path.display().to_string(),
                field: field.to_owned(),
                reason: "必须是 u32 整数".to_owned(),
            }),
        Some(_) => Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: field.to_owned(),
            reason: "必须是 u32 整数".to_owned(),
        }),
        None => Err(FixtureLoadError::MissingField {
            path: path.display().to_string(),
            field: field.to_owned(),
        }),
    }
}

fn optional_string_array(
    object: &serde_json::Map<String, Value>,
    field: &str,
    path: &Path,
) -> Result<Option<Vec<String>>, FixtureLoadError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(FixtureLoadError::InvalidField {
                        path: path.display().to_string(),
                        field: field.to_owned(),
                        reason: "必须是字符串数组".to_owned(),
                    });
                };
                out.push(text.to_owned());
            }
            Ok(Some(out))
        }
        Some(_) => Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: field.to_owned(),
            reason: "必须是字符串数组".to_owned(),
        }),
    }
}

fn parse_pending_list(
    object: &serde_json::Map<String, Value>,
    path: &Path,
) -> Result<Vec<String>, FixtureLoadError> {
    match object.get("pendingProtocol") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(text)) => Ok(vec![text.clone()]),
        Some(Value::Array(_)) => {
            Ok(optional_string_array(object, "pendingProtocol", path)?.unwrap_or_default())
        }
        Some(_) => Err(FixtureLoadError::InvalidField {
            path: path.display().to_string(),
            field: "pendingProtocol".to_owned(),
            reason: "必须是字符串或字符串数组".to_owned(),
        }),
    }
}
