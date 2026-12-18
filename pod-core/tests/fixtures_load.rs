//! fixtures 加载器契约测试（fixtures README §2/§6/§8）。
//!
//! 覆盖：默认路径策略、全部 pack 可加载、`fixturesVersion`/`protocol`/`pack` 一致、
//! seed 摘要、`$now` 展开、`(status, code)` 矩阵与 §1.5 常量表对拍、
//! `pendingProtocol` 只记录不失败（P1-D 删除该字段后仍须通过）。

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use pod_core::protocol::errors::CODE_STATUS;
use pod_core::protocol::fixtures::{
    DEFAULT_FIXTURES_DIR, Fixtures, PackKind, expand_now, fixtures_dir, resolve_fixtures_dir,
};
use pod_core::protocol::{PROTOCOL_VERSION, errors::status_for_code};

/// P1 最小集必须存在的 pack（fixtures README §1）。
const REQUIRED_PACKS: [&str; 9] = [
    "seed/base",
    "auth/01-canonical-vectors",
    "auth/02-register-login",
    "conversations/01-create-and-send",
    "conversations/02-page-and-read",
    "errors/01-envelope-and-matrix",
    "sse/01-frames",
    "sse/02-reconnect-since",
    "social/01-friend-request",
];

fn load() -> Fixtures {
    Fixtures::load().unwrap_or_else(|err| {
        panic!(
            "fixtures 加载失败：{err}；当前解析目录：{}",
            fixtures_dir().display()
        )
    })
}

#[test]
fn resolves_default_and_env_override() {
    // 纯函数：环境变量覆盖优先
    let custom = Path::new("D:/tmp/pod-fixtures");
    assert_eq!(
        resolve_fixtures_dir(Some(custom)),
        custom.to_path_buf(),
        "POD_FIXTURES_DIR 覆盖应生效"
    );
    // 空值视为未设置
    assert_eq!(
        resolve_fixtures_dir(Some(Path::new(""))),
        resolve_fixtures_dir(None)
    );
    // 默认路径以 crate 根为基准、指向 pod-server-go/testdata/fixtures/v4
    let default = resolve_fixtures_dir(None);
    assert!(
        default.ends_with(Path::new(DEFAULT_FIXTURES_DIR)),
        "默认 fixtures 路径不符合契约：{}",
        default.display()
    );
    // P1 工作区内该目录必须真实存在（三端共用契约数据）
    let actual = fixtures_dir();
    assert!(
        actual.is_dir(),
        "fixtures 目录不存在：{}（可用 POD_FIXTURES_DIR 覆盖）",
        actual.display()
    );
}

#[test]
fn loads_every_pack_and_validates_envelope() {
    let fixtures = load();
    let packs = fixtures.packs();
    assert!(
        packs.len() >= REQUIRED_PACKS.len(),
        "至少应加载 9 个 pack，实际 {}",
        packs.len()
    );

    for pack in packs {
        assert!(
            pack.fixtures_version.starts_with("4."),
            "{}: fixturesVersion 必须为 4.x.y，实际 {}",
            pack.rel_path,
            pack.fixtures_version
        );
        assert_eq!(
            pack.fixtures_version,
            fixtures.fixtures_version(),
            "{} 的 fixturesVersion 与其它 pack 不一致",
            pack.rel_path
        );
        assert_eq!(pack.protocol, PROTOCOL_VERSION);
        assert_eq!(pack.pack, pack.rel_path, "pack 字段必须等于相对路径");
        match pack.kind {
            PackKind::Seed => assert!(pack.seed.is_some(), "seed pack 必须含 idSequences/rev"),
            _ => assert!(
                !pack.cases.is_empty(),
                "{} 的 cases 不能为空",
                pack.rel_path
            ),
        }
    }

    for required in REQUIRED_PACKS {
        assert!(
            fixtures.pack(required).is_some(),
            "缺少必需的 pack：{required}（fixtures README §1）"
        );
    }
    assert!(fixtures.total_cases() >= 200, "P1 最小集用例数异常");
}

#[test]
fn seed_pack_is_described() {
    let fixtures = load();
    let seed_pack = fixtures.seed().expect("缺少 seed pack（seed/base.json）");
    assert_eq!(seed_pack.kind, PackKind::Seed);
    let seed = seed_pack.seed.as_ref().expect("seed pack 缺少摘要");
    assert_eq!(seed.rev, 100, "seed.rev 冻结值为 100");
    assert!(seed.id_sequences.is_object(), "idSequences 必须是对象");
    assert_eq!(seed.entity_count("accounts"), 3);
    assert_eq!(seed.entity_count("messages"), 7);
    assert_eq!(seed.entity_count("conversations"), 2);
    assert_eq!(seed.load_into, "fresh-db");
}

#[test]
fn error_matrix_matches_section_1_5_table() {
    let fixtures = load();
    let matrix = fixtures
        .pack("errors/01-envelope-and-matrix")
        .expect("缺少 errors/01-envelope-and-matrix");
    assert_eq!(matrix.kind, PackKind::Matrix);

    let mut seen: BTreeMap<String, u16> = BTreeMap::new();
    let mut checked = 0_usize;
    for case in &matrix.cases {
        let Some(code) = case.expect_code() else {
            continue;
        };
        let status = case
            .expect_status()
            .unwrap_or_else(|| panic!("{}：matrix case 缺少 status", case.name));
        let known = status_for_code(code)
            .unwrap_or_else(|| panic!("{}：错误码 {code} 不在草案 §1.5 常量表", case.name));
        assert_eq!(
            known, status,
            "{}：{code} 的 status 与 §1.5 不一致",
            case.name
        );
        if let Some(previous) = seen.insert(code.to_owned(), status) {
            assert_eq!(
                previous, status,
                "{code} 出现在多个 HTTP status（草案 §1.6 禁止）"
            );
        }
        checked += 1;
    }
    assert!(checked >= 50, "矩阵对拍行数不足：{checked}");
    assert!(!seen.is_empty());
}

#[test]
fn error_code_table_is_consistent() {
    let mut codes = BTreeSet::new();
    for &(code, status) in CODE_STATUS {
        assert!(
            (400..=599).contains(&status),
            "{code}: status {status} 不是有效 HTTP 错误码"
        );
        assert!(codes.insert(code), "错误码 {code} 在 CODE_STATUS 中重复");
    }
    assert!(codes.len() >= 100, "§1.5 错误码常量表过短");
    for code in pod_core::protocol::errors::all_codes() {
        assert!(pod_core::protocol::errors::is_known_code(code));
    }
}

#[test]
fn pending_protocol_never_blocks_loading() {
    // 加载本身不因 pendingProtocol 失败（P1-D 删除该字段前后都必须成立）。
    let fixtures = load();
    for case in fixtures.pending_protocol_cases() {
        let note = case.pending_protocol.as_ref().expect("pending 标注");
        assert!(
            !note.is_empty(),
            "{}：pendingProtocol 不应为空串",
            case.name
        );
    }
    for pack in fixtures.packs() {
        if pack.has_pending_protocol() {
            assert_ne!(
                pack.kind,
                PackKind::Seed,
                "seed pack 不应有 pendingProtocol"
            );
        }
    }
}

#[test]
fn load_from_custom_root_and_reports_missing_dir() {
    let fixtures = load();
    let reloaded = Fixtures::load_from(fixtures.root())
        .unwrap_or_else(|err| panic!("从 {} 重新加载失败：{err}", fixtures.root().display()));
    assert_eq!(reloaded.packs().len(), fixtures.packs().len());

    let missing = fixtures.root().join("__definitely_missing_fixtures__");
    let err = Fixtures::load_from(&missing).expect_err("不存在的目录必须报错");
    let text = err.to_string();
    assert!(
        text.contains("fixtures 目录不存在"),
        "错误信息应提示目录不存在：{text}"
    );
}

#[test]
fn expands_now_placeholders() {
    let base = 1_766_580_000_000_i64;
    let value = serde_json::json!({
        "a": "$now",
        "b": "$now+5000",
        "c": "$now-120000",
        "d": "x$now",
        "e": "$now+abc",
        "f": 7,
        "nested": ["$now", { "at": "$now-1" }],
    });
    let expanded = expand_now(&value, base);
    assert_eq!(expanded["a"], base);
    assert_eq!(expanded["b"], base + 5_000);
    assert_eq!(expanded["c"], base - 120_000);
    assert_eq!(expanded["d"], "x$now");
    assert_eq!(expanded["e"], "$now+abc");
    assert_eq!(expanded["f"], 7);
    assert_eq!(expanded["nested"][0], base);
    assert_eq!(expanded["nested"][1]["at"], base - 1);
}
