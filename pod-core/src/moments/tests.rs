//! `moments` 单元测试：DTO 回环、本地校验、游标分页、内存 store 语义（1.0.0 本地动态）。

use serde_json::json;

use super::*;
use crate::protocol::types::{AttachmentKind, AttachmentRef};

const AT_MS: i64 = 1_766_580_000_000;

fn image_ref(file_id: &str) -> AttachmentRef {
    AttachmentRef {
        kind: AttachmentKind::Chat,
        id: file_id.to_owned(),
        duration_ms: None,
    }
}

fn request(text: &str) -> CreateMomentRequest {
    CreateMomentRequest {
        text: text.to_owned(),
        attachments: Vec::new(),
        agent_id: None,
        client_moment_id: None,
        visibility: None,
    }
}

fn new_moment(account_id: &str, text: &str, agent_id: Option<&str>, at_ms: i64) -> NewMoment {
    NewMoment {
        account_id: account_id.to_owned(),
        author_agent_id: agent_id.map(str::to_owned),
        text: text.to_owned(),
        attachments: Vec::new(),
        created_at: at_ms,
        updated_at: at_ms,
    }
}

#[test]
fn moment_dto_round_trips_with_protocol_camel_case() {
    let moment = Moment {
        id: "mo1".to_owned(),
        author: MomentAuthor::agent("a1", "Pod 助手", "P"),
        text: "hello moments".to_owned(),
        attachments: Vec::new(),
        created_at: AT_MS,
        visibility: MomentVisibility::Private,
    };

    let value = serde_json::to_value(&moment).expect("序列化 Moment");
    assert_eq!(value["id"], "mo1");
    assert_eq!(value["createdAt"].as_i64(), Some(AT_MS));
    assert_eq!(value["visibility"], "private");
    assert_eq!(value["author"]["kind"], "agent");
    assert_eq!(value["author"]["id"], "a1");
    assert_eq!(value["author"]["name"], "Pod 助手");
    assert_eq!(value["author"]["avatar"], "P");

    let parsed: Moment = serde_json::from_value(value).expect("反序列化 Moment");
    assert_eq!(parsed, moment);
}

#[test]
fn moment_tolerates_unknown_fields_and_unknown_visibility() {
    let raw = json!({
        "id": "mo2",
        "author": {"kind": "account", "id": "acc0000000001", "name": "我", "avatar": "我", "extra": true},
        "text": "",
        "attachments": [],
        "createdAt": 5,
        "visibility": "circles",
        "newField": 1,
    });
    let moment: Moment = serde_json::from_value(raw).expect("未知字段/未知枚举不失败");
    assert_eq!(moment.id, "mo2");
    assert_eq!(moment.author.kind, MomentAuthorKind::Account);
    assert_eq!(
        moment.visibility,
        MomentVisibility::Unknown("circles".to_owned())
    );
    assert!(!moment.visibility.is_known());
}

#[test]
fn create_request_round_trips_and_page_omits_cursor_when_absent() {
    let create = CreateMomentRequest {
        text: "发一条动态".to_owned(),
        attachments: vec![image_ref("0123456789abcdef0123456789abcdef")],
        agent_id: Some("a1".to_owned()),
        client_moment_id: Some("cm-mo-1".to_owned()),
        visibility: Some(MomentVisibility::Private),
    };
    let value = serde_json::to_value(&create).expect("序列化请求");
    assert_eq!(value["agentId"], "a1");
    assert_eq!(value["clientMomentId"], "cm-mo-1");
    assert_eq!(value["visibility"], "private");
    assert_eq!(value["attachments"][0]["kind"], "chat");
    let parsed: CreateMomentRequest = serde_json::from_value(value).expect("反序列化请求");
    assert_eq!(parsed, create);

    let page = MomentPage {
        items: Vec::new(),
        has_more: true,
        cursor: None,
    };
    let value = serde_json::to_value(&page).expect("序列化分页");
    assert_eq!(value["hasMore"], true);
    assert!(value.get("cursor").is_none(), "cursor=None 不序列化");

    let page = MomentPage {
        items: vec![Moment {
            id: "mo1".to_owned(),
            author: MomentAuthor::account("acc0000000001", "我", "我"),
            text: String::new(),
            attachments: Vec::new(),
            created_at: 1,
            visibility: MomentVisibility::Private,
        }],
        has_more: false,
        cursor: Some("1:mo1".to_owned()),
    };
    let json = serde_json::to_string(&page).expect("序列化分页");
    let parsed: MomentPage = serde_json::from_str(&json).expect("反序列化分页");
    assert_eq!(parsed, page);
}

#[test]
fn validate_create_accepts_text_only_or_attachment_only() {
    validate_create(&request("纯文本动态")).expect("纯文本");
    let mut with_image = request("");
    with_image.attachments = vec![image_ref("0123456789abcdef0123456789abcdef")];
    validate_create(&with_image).expect("纯图片");
    // 纯空格正文 + 附件也合法；纯空格正文且无附件则不允许。
    let mut padded = request("   ");
    padded.attachments = vec![image_ref("0123456789abcdef0123456789abcdef")];
    validate_create(&padded).expect("空格正文 + 附件");
    assert_eq!(
        validate_create(&request("   ")),
        Err(MomentError::EmptyMoment)
    );
    assert_eq!(validate_create(&request("")), Err(MomentError::EmptyMoment));
}

#[test]
fn validate_create_enforces_text_and_attachment_limits() {
    let max_text = "字".repeat(MAX_MOMENT_TEXT_CHARS);
    validate_create(&request(&max_text)).expect("4000 码点");
    let too_long = "字".repeat(MAX_MOMENT_TEXT_CHARS + 1);
    assert_eq!(
        validate_create(&request(&too_long)),
        Err(MomentError::TextTooLong {
            actual: MAX_MOMENT_TEXT_CHARS + 1
        })
    );

    let mut max_attachments = request("");
    max_attachments.attachments = (0..MAX_MOMENT_ATTACHMENTS)
        .map(|index| image_ref(&format!("0123456789abcdef0123456789abc{index:04}")))
        .collect();
    validate_create(&max_attachments).expect("9 个附件");
    max_attachments
        .attachments
        .push(image_ref("0123456789abcdef0123456789abcffff"));
    assert_eq!(
        validate_create(&max_attachments),
        Err(MomentError::TooManyAttachments {
            actual: MAX_MOMENT_ATTACHMENTS + 1
        })
    );
}

#[test]
fn validate_create_rejects_bad_ids_and_non_private_visibility() {
    let mut bad_client_id = request("x");
    bad_client_id.client_moment_id = Some("bad id!".to_owned());
    assert!(matches!(
        validate_create(&bad_client_id),
        Err(MomentError::InvalidClientMomentId(_))
    ));
    bad_client_id.client_moment_id = Some(String::new());
    assert!(matches!(
        validate_create(&bad_client_id),
        Err(MomentError::InvalidClientMomentId(_))
    ));

    let mut bad_agent_id = request("x");
    bad_agent_id.agent_id = Some("x1".to_owned());
    assert!(matches!(
        validate_create(&bad_agent_id),
        Err(MomentError::InvalidAgentId(_))
    ));

    let mut friends = request("x");
    friends.visibility = Some(MomentVisibility::Friends);
    assert_eq!(
        validate_create(&friends),
        Err(MomentError::VisibilityNotSupported(
            MomentVisibility::Friends
        ))
    );
    let mut private = request("x");
    private.visibility = Some(MomentVisibility::Private);
    validate_create(&private).expect("private 允许");
}

#[test]
fn id_formats_follow_protocol_07() {
    assert!(validate_moment_id("mo1").is_ok());
    assert!(validate_moment_id("mo123456789012").is_ok());
    for raw in ["", "m1", "mo", "mo1x", "mo1234567890123"] {
        assert!(
            matches!(
                validate_moment_id(raw),
                Err(MomentError::InvalidMomentId(_))
            ),
            "momentId {raw:?} 应被拒绝"
        );
    }

    assert!(is_valid_agent_id("a1"));
    assert!(!is_valid_agent_id("acc0000000001"));
    assert!(!is_valid_agent_id("a"));

    assert!(is_valid_client_moment_id("cm-1_a"));
    assert!(!is_valid_client_moment_id(""));
    assert!(!is_valid_client_moment_id("cm 1"));
    assert!(!is_valid_client_moment_id(
        &"x".repeat(MAX_CLIENT_MOMENT_ID_LEN + 1)
    ));
}

#[test]
fn local_author_resolves_account_and_agent_placeholders() {
    let account = local_author("acc0000000001", None);
    assert_eq!(account.kind, MomentAuthorKind::Account);
    assert_eq!(account.id, "acc0000000001");
    assert_eq!(account.name, LOCAL_ACCOUNT_NAME);
    assert!(!account.is_agent());

    let agent = local_author("acc0000000001", Some("a1"));
    assert_eq!(agent.kind, MomentAuthorKind::Agent);
    assert_eq!(agent.id, "a1");
    assert_eq!(agent.name, LOCAL_AGENT_NAME);
    assert_eq!(agent.avatar, LOCAL_AGENT_AVATAR);
    assert!(agent.is_agent());
}

#[test]
fn store_insert_page_update_and_soft_delete_semantics() {
    let mut store = InMemoryMomentStore::new();
    assert!(store.is_empty());

    let first = store
        .moment_insert(&new_moment("acc0000000001", "第一条", None, AT_MS))
        .expect("插入第一条");
    assert_eq!(first.id, "mo1");
    assert_eq!(first.author.id, "acc0000000001");
    assert_eq!(first.visibility, MomentVisibility::Private);
    let second = store
        .moment_insert(&new_moment("acc0000000001", "第二条", None, AT_MS + 60_000))
        .expect("插入第二条");
    assert_eq!(second.id, "mo2");
    assert_eq!(store.len(), 2);

    // 倒序：最新在前。
    let page = store
        .moment_page("acc0000000001", None, 10)
        .expect("第一页");
    assert_eq!(
        page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["mo2", "mo1"]
    );
    assert!(!page.has_more);

    // 单条读取 + 账号隔离。
    assert_eq!(
        store
            .moment_get("acc0000000001", "mo1")
            .expect("读取")
            .map(|m| m.id),
        Some("mo1".to_owned())
    );
    assert!(
        store
            .moment_get("acc0000000002", "mo1")
            .expect("隔离读取")
            .is_none()
    );
    assert!(
        store
            .moment_page("acc0000000002", None, 10)
            .expect("隔离分页")
            .items
            .is_empty()
    );

    // 编辑：只改正文，作者/时间不变；不存在/他人账号 → None。
    let updated = store
        .moment_update("acc0000000001", "mo1", "第一条（已编辑）", AT_MS + 120_000)
        .expect("编辑")
        .expect("存在");
    assert_eq!(updated.id, "mo1");
    assert_eq!(updated.text, "第一条（已编辑）");
    assert!(
        store
            .moment_update("acc0000000001", "mo404", "x", AT_MS)
            .expect("不存在")
            .is_none()
    );
    assert!(
        store
            .moment_update("acc0000000002", "mo1", "x", AT_MS)
            .expect("他人账号")
            .is_none()
    );
    // 编辑后超长/空正文校验由 Core 负责；store 只校验 ≤4000。
    assert!(matches!(
        store.moment_update(
            "acc0000000001",
            "mo1",
            &"字".repeat(MAX_MOMENT_TEXT_CHARS + 1),
            AT_MS
        ),
        Err(MomentError::TextTooLong { .. })
    ));

    // 软删：幂等（重复删返回 false），列表不再返回。
    assert!(
        store
            .moment_soft_delete("acc0000000001", "mo2", AT_MS + 180_000)
            .expect("删除")
    );
    assert!(
        !store
            .moment_soft_delete("acc0000000001", "mo2", AT_MS + 180_000)
            .expect("重复删除")
    );
    assert!(
        store
            .moment_get("acc0000000001", "mo2")
            .expect("读取")
            .is_none()
    );
    let page = store
        .moment_page("acc0000000001", None, 10)
        .expect("删除后分页");
    assert_eq!(
        page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["mo1"]
    );
}

#[test]
fn store_paginates_with_cursor() {
    let mut store = InMemoryMomentStore::new();
    for index in 0..5 {
        store
            .moment_insert(&new_moment(
                "acc0000000001",
                &format!("动态 {index}"),
                None,
                AT_MS + index * 1_000,
            ))
            .expect("插入");
    }

    let page = store.moment_page("acc0000000001", None, 2).expect("第一页");
    assert_eq!(
        page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["mo5", "mo4"]
    );
    assert!(page.has_more);
    let cursor = MomentCursor::decode(page.cursor.as_deref().expect("游标")).expect("解析游标");
    let page = store
        .moment_page("acc0000000001", Some(&cursor), 2)
        .expect("第二页");
    assert_eq!(
        page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["mo3", "mo2"]
    );
    assert!(page.has_more);
    let cursor = MomentCursor::decode(page.cursor.as_deref().expect("游标")).expect("解析游标");
    let page = store
        .moment_page("acc0000000001", Some(&cursor), 2)
        .expect("第三页");
    assert_eq!(
        page.items.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["mo1"]
    );
    assert!(!page.has_more);
    assert_eq!(page.cursor, None);
}

#[test]
fn store_rejects_zero_limit_but_allows_empty_text_for_attachment_only_flow() {
    let mut store = InMemoryMomentStore::new();
    assert!(matches!(
        store.moment_page("acc0000000001", None, 0),
        Err(MomentError::InvalidCursor(_))
    ));
    // 纯图片动态的正文可为空；"至少一个非空"由 `validate_create` 在发布入口拦截。
    assert!(
        store
            .moment_insert(&new_moment("acc0000000001", "", None, AT_MS))
            .is_ok()
    );
}
