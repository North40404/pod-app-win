//! `pod://` 深链解析（`desktop/01` §6.4 / §2.5）。
//!
//! 允许形态（`desktop/01` §6.4 占位，本轮按任务书冻结为两条）：
//! - `pod://chat/<conversationId>`
//! - `pod://conversation/<conversationId>`
//!
//! `<conversationId>` 必须是协议 v4 的单聊会话 id `c{n}`（`n ≥ 1`，无前导 0；群会话 `g{n}`
//! 与其它路径一律拒绝）。深链只由**首实例**解析（第二实例把完整 argv 经单实例唤醒文件转交，
//! `desktop/01` §2.5），本模块是纯函数、不做 I/O、不依赖 `pod-core`，便于单测。
//!
//! 容错约定：scheme/host 大小写不敏感（Windows 协议注册与浏览器可能改写大小写）；忽略
//! query/fragment 与末尾 `/`；非法参数**不 panic**，由调用方记日志后忽略（`desktop/01` §6.4）。

/// 深链 scheme（大小写不敏感比较）。
pub const SCHEME: &str = "pod";
/// `pod://chat/...` 的 host 段。
pub const HOST_CHAT: &str = "chat";
/// `pod://conversation/...` 的 host 段（与 `chat` 等价）。
pub const HOST_CONVERSATION: &str = "conversation";

/// 深链解析结果（只描述路由目标，不出现业务 DTO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLink {
    /// 打开单聊会话（pending route `Chat { conversationId }`，`desktop/01` §3.4/§6.5）。
    Chat {
        /// 协议会话 id（`c{n}`）。
        conversation_id: String,
    },
}

/// 深链非法原因（一律返回，不 panic；调用方记日志后忽略）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLinkError {
    /// 空串。
    Empty,
    /// 不是 `pod://` 协议。
    NotPodScheme,
    /// 未知 host（如 `pod://settings`：本轮占位未实现）。
    UnknownHost(String),
    /// 缺少会话 id（`pod://chat` / `pod://chat/`）。
    MissingConversationId,
    /// 会话 id 不是 `c{n}` 单聊 id。
    InvalidConversationId(String),
    /// 路径多余层级（`pod://chat/c1/extra`）。
    ExtraSegments,
}

impl std::fmt::Display for DeepLinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("深链为空"),
            Self::NotPodScheme => f.write_str("不是 pod:// 深链"),
            Self::UnknownHost(host) => write!(f, "未知深链路径：{host}"),
            Self::MissingConversationId => f.write_str("深链缺少会话 id"),
            Self::InvalidConversationId(id) => write!(f, "会话 id 非法（要求 c{{n}}）：{id}"),
            Self::ExtraSegments => f.write_str("深链路径多余层级"),
        }
    }
}

impl std::error::Error for DeepLinkError {}

/// 解析单个深链 URI。
///
/// ```ignore
/// assert_eq!(
///     deep_link::parse("pod://chat/c42"),
///     Ok(DeepLink::Chat { conversation_id: "c42".to_owned() })
/// );
/// ```
pub fn parse(uri: &str) -> Result<DeepLink, DeepLinkError> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return Err(DeepLinkError::Empty);
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(DeepLinkError::NotPodScheme);
    };
    if !scheme.eq_ignore_ascii_case(SCHEME) {
        return Err(DeepLinkError::NotPodScheme);
    }
    // query/fragment 不参与路由（`pod://chat/c1?from=tray#top` → `chat/c1`）。
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (host, path) = rest
        .split_once('/')
        .map_or((rest, ""), |(host, path)| (host, path));
    if !host.eq_ignore_ascii_case(HOST_CHAT) && !host.eq_ignore_ascii_case(HOST_CONVERSATION) {
        return Err(DeepLinkError::UnknownHost(host.to_owned()));
    }
    let conversation_id = path.trim_end_matches('/');
    if conversation_id.is_empty() {
        return Err(DeepLinkError::MissingConversationId);
    }
    if conversation_id.contains('/') {
        return Err(DeepLinkError::ExtraSegments);
    }
    if !is_chat_conversation_id(conversation_id) {
        return Err(DeepLinkError::InvalidConversationId(
            conversation_id.to_owned(),
        ));
    }
    Ok(DeepLink::Chat {
        conversation_id: conversation_id.to_owned(),
    })
}

/// 从完整 argv（含可执行文件路径，或单实例转交的原始命令行）里取第一个合法深链。
///
/// - 只看 `argv[1..]`（`argv[0]` 是 exe 路径；Windows 协议启动为 `pod-app-win.exe "pod://chat/c1"`）；
/// - 非 `pod://` 参数忽略；`pod://` 但非法的参数记 `[platform]` 日志后忽略（`desktop/01` §6.4），
///   不阻断同一命令行里后面的合法深链。
pub fn from_argv(argv: &[String]) -> Option<DeepLink> {
    let mut found = None;
    for argument in argv.iter().skip(1) {
        if !looks_like_pod_uri(argument) {
            continue;
        }
        match parse(argument) {
            Ok(link) => {
                if found.is_none() {
                    found = Some(link);
                }
            }
            Err(error) => super::log_warn(&format!("忽略非法深链参数 {argument:?}：{error}")),
        }
    }
    found
}

/// 协议 v4 单聊会话 id 形态：`c{n}`，`n ≥ 1` 且无前导 0（与 `view::view_id` 的解析一致）。
#[must_use]
pub fn is_chat_conversation_id(value: &str) -> bool {
    let Some(digits) = value.strip_prefix('c') else {
        return false;
    };
    if digits.is_empty() || digits.starts_with('0') {
        return false;
    }
    digits
        .parse::<u64>()
        .is_ok_and(|number| number > 0 && digits.bytes().all(|byte| byte.is_ascii_digit()))
}

/// 参数是否以 `pod://` 开头（大小写不敏感；只做首轮过滤，合法性交给 [`parse`]）。
fn looks_like_pod_uri(argument: &str) -> bool {
    let trimmed = argument.trim();
    trimmed
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("pod://"))
}

// ======================================================================
// HKCU 协议注册（`desktop/01` §6.4；实现要点见 `06-平台集成参考` §6.1）
// ======================================================================
//
// 注册表写入用 `reg.exe` + `CREATE_NO_WINDOW`（安全 API，见 [`super::reg`]），
// 逐参数传入、不拼命令行字符串；幂等（`/f` 覆盖）且只在「缺失或指向旧路径」时重写。

/// HKCU 协议注册根键（无需管理员；反注册时删整棵子树）。
pub const REGISTRY_KEY: &str = r"HKCU\Software\Classes\pod";
/// `shell\open\command` 键（打开命令：`"<exe>" "%1"`）。
pub const COMMAND_KEY: &str = r"HKCU\Software\Classes\pod\shell\open\command";
/// `DefaultIcon` 键（默认图标：`"<exe>",0`）。
pub const ICON_KEY: &str = r"HKCU\Software\Classes\pod\DefaultIcon";

/// 生成 `pod://` 协议注册命令（纯函数，可单测）。
///
/// 目标键值（与 Windows「Registering an Application to a URI Scheme」一致）：
/// - `...\pod` `(Default)` = `URL:Pod`；
/// - `...\pod` `URL Protocol` = 空串（必须存在）；
/// - `...\pod\DefaultIcon` `(Default)` = `"<exe 绝对路径>",0`；
/// - `...\pod\shell\open\command` `(Default)` = `"<exe 绝对路径>" "%1"`。
pub fn registry_commands(exe: &std::path::Path) -> Vec<Vec<String>> {
    let exe = exe.to_string_lossy();
    let icon_value = format!("\"{exe}\",0");
    let command_value = format!("\"{exe}\" \"%1\"");
    let add = |key: &str, value: &str| -> Vec<String> {
        vec![
            "add".to_owned(),
            key.to_owned(),
            "/ve".to_owned(),
            "/d".to_owned(),
            value.to_owned(),
            "/f".to_owned(),
        ]
    };
    vec![
        add(REGISTRY_KEY, "URL:Pod"),
        vec![
            "add".to_owned(),
            REGISTRY_KEY.to_owned(),
            "/v".to_owned(),
            "URL Protocol".to_owned(),
            "/d".to_owned(),
            String::new(),
            "/f".to_owned(),
        ],
        add(ICON_KEY, &icon_value),
        add(COMMAND_KEY, &command_value),
    ]
}

/// 当前注册是否已指向 `exe`（`reg query` 输出包含期望的打开命令）。
#[must_use]
pub fn is_registered_for(exe: &std::path::Path) -> bool {
    let expected = format!("\"{}\" \"%1\"", exe.to_string_lossy());
    super::reg::query(&["query", COMMAND_KEY, "/ve"]).is_ok_and(|output| output.contains(&expected))
}

/// 注册 `pod://` 协议（best-effort；已指向当前 exe 时跳过）。
///
/// 失败返回原因由调用方记日志（安装器负责注册时程序只做「校验 + 修复」，§6.1）。
pub fn ensure_registered() -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("无法解析当前 exe 路径（不注册 pod://）：{error}"))?;
    if is_registered_for(&exe) {
        super::log_info(&format!(
            "pod:// 协议已指向当前 exe（跳过注册）：{}",
            exe.display()
        ));
        return Ok(());
    }
    for args in registry_commands(&exe) {
        super::reg::run(&args)?;
    }
    super::log_info(&format!("已注册 pod:// 协议 → {}", exe.display()));
    Ok(())
}

/// 反注册 `pod://` 协议（`desktop/01` §6.4「P2 至少提供移除入口」）。
pub fn unregister() -> Result<(), String> {
    super::reg::run(&[
        "delete".to_owned(),
        REGISTRY_KEY.to_owned(),
        "/f".to_owned(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chat_and_conversation_aliases() {
        assert_eq!(
            parse("pod://chat/c42"),
            Ok(DeepLink::Chat {
                conversation_id: "c42".to_owned(),
            })
        );
        assert_eq!(
            parse("pod://conversation/c7"),
            Ok(DeepLink::Chat {
                conversation_id: "c7".to_owned(),
            })
        );
    }

    #[test]
    fn parse_tolerates_case_query_fragment_and_trailing_slash() {
        let expected = Ok(DeepLink::Chat {
            conversation_id: "c9".to_owned(),
        });
        assert_eq!(parse("POD://Chat/c9"), expected);
        assert_eq!(parse("Pod://CONVERSATION/c9"), expected);
        assert_eq!(parse("  pod://chat/c9  "), expected);
        assert_eq!(parse("pod://chat/c9?from=tray"), expected);
        assert_eq!(parse("pod://chat/c9#top"), expected);
        assert_eq!(parse("pod://chat/c9/"), expected);
    }

    #[test]
    fn rejects_invalid_links_with_explicit_reason() {
        assert_eq!(parse(""), Err(DeepLinkError::Empty));
        assert_eq!(parse("   "), Err(DeepLinkError::Empty));
        assert_eq!(
            parse("https://example.com/chat/c1"),
            Err(DeepLinkError::NotPodScheme)
        );
        assert_eq!(parse("pod:/chat/c1"), Err(DeepLinkError::NotPodScheme));
        assert_eq!(
            parse("pod://settings"),
            Err(DeepLinkError::UnknownHost("settings".to_owned()))
        );
        assert_eq!(
            parse("pod://chat"),
            Err(DeepLinkError::MissingConversationId)
        );
        assert_eq!(
            parse("pod://chat/"),
            Err(DeepLinkError::MissingConversationId)
        );
        assert_eq!(
            parse("pod://chat/c1/extra"),
            Err(DeepLinkError::ExtraSegments)
        );
        for invalid in ["c", "c0", "c01", "c-1", "c1x", "g1"] {
            assert_eq!(
                parse(&format!("pod://chat/{invalid}")),
                Err(DeepLinkError::InvalidConversationId(invalid.to_owned())),
                "{invalid} 必须被拒绝"
            );
        }
    }

    #[test]
    fn conversation_id_validation_matches_protocol_v4() {
        assert!(is_chat_conversation_id("c1"));
        assert!(is_chat_conversation_id("c9007199254740991"));
        assert!(!is_chat_conversation_id(""));
        assert!(!is_chat_conversation_id("c"));
        assert!(!is_chat_conversation_id("c0"));
        assert!(!is_chat_conversation_id("c01"));
        assert!(!is_chat_conversation_id("g1"));
        assert!(!is_chat_conversation_id(" c1"));
        assert!(!is_chat_conversation_id("c1 "));
        assert!(!is_chat_conversation_id("c999999999999999999999999"));
    }

    #[test]
    fn argv_scan_takes_first_valid_link_and_ignores_others() {
        let argv: Vec<String> = [
            r"C:\Pod\pod-app-win.exe",
            "--demo",
            "https://example.com/chat/c1",
            "pod://chat/bad",
            "pod://chat/c3",
            "pod://conversation/c4",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        assert_eq!(
            from_argv(&argv),
            Some(DeepLink::Chat {
                conversation_id: "c3".to_owned(),
            }),
            "非法深链参数被忽略，取第一个合法参数"
        );
        assert_eq!(
            from_argv(&[r"C:\Pod\pod-app-win.exe".to_owned()]),
            None,
            "无深链参数"
        );
        assert_eq!(
            from_argv(&[
                r"C:\Pod\pod-app-win.exe".to_owned(),
                "pod://chat/bad".to_owned(),
                "pod://conversation/c8".to_owned(),
            ]),
            Some(DeepLink::Chat {
                conversation_id: "c8".to_owned(),
            }),
            "坏参数后仍能解析后面的合法深链"
        );
    }

    #[test]
    fn looks_like_pod_uri_is_case_insensitive_and_boundary_safe() {
        assert!(looks_like_pod_uri("pod://chat/c1"));
        assert!(looks_like_pod_uri("  POD://chat/c1"));
        assert!(!looks_like_pod_uri("pod:/chat/c1"));
        assert!(!looks_like_pod_uri("pod"));
        assert!(!looks_like_pod_uri("中文://chat/c1"));
    }

    #[test]
    fn registry_commands_register_hkcu_protocol_with_quoted_exe() {
        // 路径含空格/中文也必须整体加引号（逐参数传递，不拼命令行字符串）。
        let exe = std::path::Path::new(r"C:\Program Files\Pod\pod-app-win.exe");
        let commands = registry_commands(exe);
        assert_eq!(commands.len(), 4, "4 条 reg add 命令");

        // 根键：(Default)=URL:Pod
        assert_eq!(commands[0][0], "add");
        assert_eq!(commands[0][1], REGISTRY_KEY);
        assert_eq!(&commands[0][2..4], &["/ve".to_owned(), "/d".to_owned()]);
        assert_eq!(commands[0][4], "URL:Pod");
        assert_eq!(commands[0][5], "/f");
        assert!(REGISTRY_KEY.starts_with(r"HKCU\Software\Classes\pod"));

        // URL Protocol 值必须存在（空串）。
        assert_eq!(
            &commands[1][2..4],
            &["/v".to_owned(), "URL Protocol".to_owned()]
        );
        assert_eq!(commands[1][4], "/d");
        assert_eq!(commands[1][5], "");

        // 默认图标："<exe>",0
        assert_eq!(commands[2][1], ICON_KEY);
        assert_eq!(
            commands[2][4],
            "\"C:\\Program Files\\Pod\\pod-app-win.exe\",0"
        );

        // 打开命令："<exe>" "%1"
        assert_eq!(commands[3][1], COMMAND_KEY);
        assert_eq!(
            commands[3][4],
            "\"C:\\Program Files\\Pod\\pod-app-win.exe\" \"%1\""
        );
    }
}
