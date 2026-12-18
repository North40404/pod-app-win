//! 认证 canonical / Ed25519 向量测试（草案 §2.3；fixtures `auth/01-canonical-vectors.json`）。
//!
//! 验证点：
//!
//! 1. RFC 8032 §7.1 Test 1/2/3 的 seed ↔ pubkey 配对（base64url 43 字符 / hex）；
//! 2. `pod-v4-login` canonical 精确字节（单 LF 分隔、结尾无换行、`at` 十进制）；
//! 3. 固定签名验签通过、改一字节验签失败（`expect.verify.valid`）；
//! 4. 非法签名结构（空/非 base64url/带填充/63 字节）判为格式非法。

#![forbid(unsafe_code)]

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use serde_json::Value;

use pod_core::protocol::LOGIN_SIGNING_DOMAIN;
use pod_core::protocol::fixtures::Fixtures;

const PACK: &str = "auth/01-canonical-vectors";

fn load_pack() -> pod_core::protocol::fixtures::FixturePack {
    let fixtures = Fixtures::load().unwrap_or_else(|err| panic!("fixtures 加载失败：{err}"));
    let pack = fixtures
        .pack(PACK)
        .unwrap_or_else(|| panic!("缺少 pack：{PACK}"));
    pack.clone()
}

fn decode_b64url(text: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD
        .decode(text)
        .unwrap_or_else(|err| panic!("base64url 解码失败（{text}）：{err}"))
}

fn decode_hex(text: &str) -> Vec<u8> {
    hex::decode(text).unwrap_or_else(|err| panic!("hex 解码失败（{text}）：{err}"))
}

fn to_32(bytes: Vec<u8>, what: &str) -> [u8; 32] {
    bytes
        .try_into()
        .unwrap_or_else(|_| panic!("{what} 必须为 32 字节"))
}

fn to_64(bytes: Vec<u8>, what: &str) -> [u8; 64] {
    bytes
        .try_into()
        .unwrap_or_else(|_| panic!("{what} 必须为 64 字节"))
}

fn verifying_key(pubkey_b64: &str) -> VerifyingKey {
    let bytes = to_32(decode_b64url(pubkey_b64), "公钥");
    VerifyingKey::from_bytes(&bytes).unwrap_or_else(|err| panic!("公钥非法：{err}"))
}

fn derive_public_key(seed_hex: &str) -> [u8; 32] {
    let seed = to_32(decode_hex(seed_hex), "seed");
    SigningKey::from_bytes(&seed).verifying_key().to_bytes()
}

fn verify_signature(pubkey_b64: &str, message: &[u8], signature_b64: &str) -> bool {
    let key = verifying_key(pubkey_b64);
    let signature_bytes = to_64(decode_b64url(signature_b64), "签名");
    let signature = Signature::from_bytes(&signature_bytes);
    key.verify_strict(message, &signature).is_ok()
}

/// 签名「结构合法」判定：base64url 无填充、解码后恰为 64 字节。
fn signature_format_valid(text: &str) -> bool {
    match URL_SAFE_NO_PAD.decode(text) {
        Ok(bytes) => bytes.len() == 64,
        Err(_) => false,
    }
}

/// 冻结的登录 canonical 构造（草案 §2.3）。
fn canonical_login(account_id: &str, device_id: &str, role: &str, nonce: &str, at: i64) -> String {
    format!(
        "{domain}\n{account_id}\n{device_id}\n{role}\n{nonce}\n{at}",
        domain = LOGIN_SIGNING_DOMAIN
    )
}

fn material<'a>(materials: &'a Value, key: &str) -> &'a Value {
    materials
        .get(key)
        .unwrap_or_else(|| panic!("materials 缺少 {key}"))
}

#[test]
fn rfc8032_seed_pubkey_pairs_match_materials() {
    let pack = load_pack();
    let materials = pack.raw.get("materials").expect("缺少 materials");

    for key in ["rfc8032Test1", "rfc8032Test2", "rfc8032Test3"] {
        let entry = material(materials, key);
        let seed_hex = entry["seedHex"].as_str().expect("seedHex");
        let expected_b64 = entry["pubkeyBase64url"].as_str().expect("pubkeyBase64url");
        let expected_hex = entry["pubkeyHex"].as_str().expect("pubkeyHex");

        let derived = derive_public_key(seed_hex);
        assert_eq!(derived.len(), 32);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(derived),
            expected_b64,
            "{key}：seed→pubkey（base64url）不符合 RFC 8032 向量"
        );
        assert_eq!(URL_SAFE_NO_PAD.encode(derived).len(), 43);
        assert_eq!(hex::encode(derived), expected_hex);
    }
}

#[test]
fn ed25519_vectors_verify_as_expected() {
    let pack = load_pack();
    let materials = pack.raw.get("materials").expect("缺少 materials");
    let test1_pubkey = material(materials, "rfc8032Test1")["pubkeyBase64url"]
        .as_str()
        .expect("pubkey")
        .to_owned();

    let mut verified = 0_usize;
    for case in &pack.cases {
        let vector = &case.raw["vector"];
        if vector["algorithm"].as_str() != Some("ed25519") {
            continue;
        }
        let expected_valid = case.raw["expect"]["verify"]["valid"]
            .as_bool()
            .unwrap_or_else(|| panic!("{}：缺少 expect.verify.valid", case.name));

        let message = match vector.get("messageHex").and_then(Value::as_str) {
            Some(message_hex) => decode_hex(message_hex),
            None => vector["messageUtf8"]
                .as_str()
                .unwrap_or_else(|| panic!("{}：缺少 message", case.name))
                .as_bytes()
                .to_vec(),
        };
        let pubkey_b64 = vector["pubkeyBase64url"]
            .as_str()
            .or_else(|| case.raw["expect"]["verify"]["pubkeyBase64url"].as_str())
            .unwrap_or(test1_pubkey.as_str());
        let signature_b64 = vector["signatureBase64url"]
            .as_str()
            .unwrap_or_else(|| panic!("{}：缺少 signatureBase64url", case.name));

        let valid = verify_signature(pubkey_b64, &message, signature_b64);
        assert_eq!(
            valid, expected_valid,
            "{}：验签结果与 expect.verify.valid 不一致",
            case.name
        );
        verified += 1;
    }
    assert!(verified >= 6, "ed25519 向量覆盖不足：{verified}");
}

#[test]
fn canonical_login_bytes_are_exact() {
    let pack = load_pack();
    let materials = pack.raw.get("materials").expect("缺少 materials");
    let login = material(materials, "canonicalLogin");

    let canonical = canonical_login(
        login["accountId"].as_str().expect("accountId"),
        login["deviceId"].as_str().expect("deviceId"),
        login["role"].as_str().unwrap_or("app"),
        login["nonce"].as_str().expect("nonce"),
        login["at"].as_i64().expect("at"),
    );

    assert_eq!(
        canonical,
        login["canonicalUtf8"].as_str().expect("canonicalUtf8")
    );
    if let Some(expected_hex) = login["canonicalHex"].as_str() {
        assert_eq!(hex::encode(canonical.as_bytes()), expected_hex);
    }
    assert_eq!(
        canonical.len(),
        login["utf8ByteLength"].as_u64().expect("utf8ByteLength") as usize
    );
    assert!(canonical.starts_with("pod-v4-login\n"));
    assert!(!canonical.ends_with('\n'), "canonical 结尾不得有换行");
    assert!(!canonical.contains('\r'), "canonical 不得包含 CR");

    // 固定签名可用 Test1 公钥验签；篡改签名必须失败（401 invalid_credentials 路径）。
    let test1_pubkey = material(materials, "rfc8032Test1")["pubkeyBase64url"]
        .as_str()
        .expect("pubkey");
    let fixed_signature = login["signatureBase64url"].as_str().expect("signature");
    assert!(verify_signature(
        test1_pubkey,
        canonical.as_bytes(),
        fixed_signature
    ));
}

#[test]
fn canonical_case_rebuilds_from_vector_fields() {
    let pack = load_pack();
    let case = pack
        .case("canonical-login-exact-bytes")
        .expect("缺少 canonical-login-exact-bytes");
    let vector = &case.raw["vector"];
    let canonical = canonical_login(
        vector["accountId"].as_str().expect("accountId"),
        vector["deviceId"].as_str().expect("deviceId"),
        vector["role"].as_str().expect("role"),
        vector["nonce"].as_str().expect("nonce"),
        vector["at"].as_i64().expect("at"),
    );
    let expected = &case.raw["expect"]["canonical"];
    assert_eq!(canonical, expected["utf8"].as_str().expect("utf8"));
    if let Some(expected_hex) = expected["hex"].as_str() {
        assert_eq!(hex::encode(canonical.as_bytes()), expected_hex);
    }
    assert_eq!(
        canonical.len(),
        expected["utf8ByteLength"].as_u64().expect("len") as usize
    );
}

#[test]
fn canonical_mutations_are_not_equal_to_spec() {
    let pack = load_pack();
    let case = pack
        .case("canonical-trailing-and-crlf-are-invalid")
        .expect("缺少 canonical-trailing-and-crlf-are-invalid");
    let spec = case.raw["vector"]["specUtf8"].as_str().expect("specUtf8");
    let candidates = case.raw["vector"]["candidates"]
        .as_array()
        .expect("candidates");
    let expected = case.raw["expect"]["candidateEqualsSpec"]
        .as_array()
        .expect("candidateEqualsSpec");
    assert_eq!(candidates.len(), expected.len());

    for (index, candidate) in candidates.iter().enumerate() {
        let expanded = candidate
            .as_str()
            .expect("candidate 必须是字符串")
            .replace("{spec}", spec);
        let equal = expanded == spec;
        assert_eq!(
            equal,
            expected[index].as_bool().expect("布尔期望"),
            "第 {index} 个候选与 canonical 的相等判定不符合冻结口径"
        );
        assert!(!equal, "四种变形都不得等于 canonical");
    }
}

#[test]
fn illegal_signature_formats_are_rejected() {
    let pack = load_pack();
    let case = pack
        .case("signature-format-illegal-is-400")
        .expect("缺少 signature-format-illegal-is-400");
    let candidates = case.raw["vector"]["signatureCandidates"]
        .as_array()
        .expect("signatureCandidates");
    let expected = case.raw["expect"]["formatValid"]
        .as_array()
        .expect("formatValid");
    assert_eq!(candidates.len(), expected.len());

    for (index, candidate) in candidates.iter().enumerate() {
        let text = candidate.as_str().expect("candidate 必须是字符串");
        assert_eq!(
            signature_format_valid(text),
            expected[index].as_bool().expect("布尔期望"),
            "第 {index} 个签名候选的格式判定错误：{text}"
        );
    }
}
