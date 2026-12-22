//! 演示数据与视图模型（P2-A 桌面外壳专用，P2-B1 起兼作 UI 视图模型）。
//!
//! 本模块**只**提供进程内内存数据：不联网、不读写真实 `dataDir`、不碰 SQLite/密钥。
//! `--demo`（旧演示模式）用它跑通外壳；默认模式下 [`crate::view`] 把 `pod-core` 本地库
//! 行投射成同一组视图类型（UI 只认这组类型，不直接持有 `db` 结构）。
//!
//! 数据通道（`core/01` §6、`P2-冻结清单.md` §6）：
//! - 快照：`Core::conversations`（本地库）；
//! - 查询：`Core::messages_page`（本地窗口分页）；
//! - 命令：`Core::send(Command::SendText/MarkRead)` / `Core::send_message` /
//!   `Core::report_read` / `Core::retry_send`；
//! - 事件：`Core::poll_events` + `Core::apply_pending_sync_events`（每帧事件泵）。

/// 会话标识。协议 v4 里是形如 `c{n}` / `g{n}` 的字符串（`protocol-v4-草案.md` §1.1）；
/// 演示阶段先用整数，接内核时替换为 `pod_core` 的 DTO 类型。
pub type ConversationId = u64;

/// 消息身份（P2-A 先纯文本气泡，`desktop/03` §2.2 的富内容分派留给 U3）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// 自己
    User,
    /// 自己的 agent（R1 单账号）
    Agent,
    /// 系统消息（居中提示）
    System,
}

/// 图片/文件位占位（P2-1：富内容未渲染，先按固定高度预留；`desktop/02` §5.3）。
///
/// 协议 `MessageAttachment` 没有 width/height（草案 §9.2），首帧按固定占位估算、加载完成后再校正；
/// U3 在 P2-2 接入真实图片/文件卡后，占位高度由 U3 `measure` 回写（S1/S3）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaPlaceholder {
    /// 图片位（按 220×165 pt 预留，§5.2 气泡内最大 220×220 + 4:3 占位）。
    Image,
    /// 文件卡位（固定高度）。
    File,
}

impl MediaPlaceholder {
    /// 固定占位高度（内容区，pt）。
    #[must_use]
    pub const fn reserved_height(self) -> f32 {
        match self {
            Self::Image => 165.0,
            Self::File => 64.0,
        }
    }

    /// 内容签名用的种类标记（`ContentSig` 只需区分种类，不含尺寸）。
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::Image => 0x10,
            Self::File => 0x11,
        }
    }

    /// 占位绘制文案。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Image => "图片占位 220×165（U3 本轮不渲染）",
            Self::File => "文件卡占位（U3 本轮不渲染）",
        }
    }
}

/// 消息投递状态（P2-B：来自 core 本地行；演示模式恒 [`Self::Synced`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DeliveryState {
    /// 乐观落库、等待服务端结算（`Command::SendText` 之后）。
    Pending,
    /// 已结算（服务端 `messageId/seq` 已回填）。
    #[default]
    Synced,
    /// 发送失败（可重试；复用同 `clientMsgId`）。
    Failed,
}

/// 附件视图种类（`desktop/03` §6/§8：图片走气泡内缩略图 + 全屏查看器，其余走文件卡片）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentKindView {
    /// `mime` 以 `image/` 开头（缩略图 + 查看器）。
    Image,
    /// 非图片附件（文件卡片 + 保存）。
    File,
}

/// 一条消息附件的 UI 视图（协议 `MessageAttachment` 的只读子集；协议无 `width/height`）。
///
/// 图片尺寸由 `crate::attachments` 在后台解码后回填（`desktop/03` §6.1：先固定占位、
/// 就绪后按实际宽高经 S3 `on_height_changed` 回写行高）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentView {
    /// 协议文件 id（32 位小写 hex；下载/缓存/纹理的键）。
    pub file_id: String,
    /// 展示种类。
    pub kind: AttachmentKindView,
    /// 显示名（仅展示与建议保存名；不参与磁盘路径）。
    pub name: String,
    /// 服务端 MIME。
    pub mime: String,
    /// 字节数（协议 `size`）。
    pub size: i64,
    /// 语音时长（毫秒；非语音为 `None`）。
    pub duration_ms: Option<i64>,
}

impl AttachmentView {
    /// 由协议字段构造（`mime` 以 `image/` 开头 → 图片）。
    #[must_use]
    pub fn new(
        file_id: impl Into<String>,
        mime: impl Into<String>,
        name: impl Into<String>,
        size: i64,
        duration_ms: Option<i64>,
    ) -> Self {
        let mime = mime.into();
        let kind = if mime.trim().to_ascii_lowercase().starts_with("image/") {
            AttachmentKindView::Image
        } else {
            AttachmentKindView::File
        };
        Self {
            file_id: file_id.into(),
            kind,
            name: name.into(),
            mime,
            size,
            duration_ms,
        }
    }

    /// 是否图片附件。
    #[must_use]
    pub fn is_image(&self) -> bool {
        self.kind == AttachmentKindView::Image
    }

    /// 展示名（协议 `name` 可空 → 「附件」）。
    #[must_use]
    pub fn label(&self) -> &str {
        let name = self.name.trim();
        if name.is_empty() { "附件" } else { name }
    }
}

/// 一条消息（视图模型：等价于 `core/01` §6.5 里 `MessageSnapshot` 的子集）。
#[derive(Clone, Debug)]
pub struct Message {
    pub role: Role,
    /// 发送者显示名（system 用「系统」）
    pub author: String,
    /// 时间标签（`HH:MM`；由 `at_ms` 在宿主侧格式化）
    pub at: String,
    pub text: String,
    /// 非空时在该消息前画一条时间分隔
    pub divider: Option<String>,
    /// 图片/文件位占位（演示数据；真实附件见 [`Message::attachments`]）。
    pub media: Option<MediaPlaceholder>,
    /// 消息附件（协议快照；图片缩略图 / 文件卡片 / 失败重试，task-89）。
    pub attachments: Vec<AttachmentView>,
    /// @mention 显示名（账号 v2 / S4 §5：优先发送时 `name` 快照，缺失回退 ID 的防御值）。
    ///
    /// 空 = 无 @；UI 不显示 mention 的原始 id 类型信息，只显示这里解析好的名字。
    pub mentions: Vec<String>,
    /// 服务端 `seq`（乐观行/演示行为 0）。
    pub seq: i64,
    /// 投递状态（乐观→结算/失败重试）。
    pub delivery: DeliveryState,
    /// 客户端幂等键（重试复用；演示数据为 `None`）。
    pub client_msg_id: Option<String>,
    /// 服务端消息 id（结算后回填）。
    pub message_id: Option<String>,
    /// H5 引用 pointer（原消息 messageId；无引用 None）；local 同 Transaction 写 reply_to_seq。
    pub reply_to_id: Option<String>,
    /// H5 引用目标 seq（主窗口/缓存命中/跳转用；legacy 可能 None）。
    pub reply_to_seq: Option<i64>,
    /// H5 host-only 引用块派生预览（由 quote::enrich_quotes 填充；不落库/不进协议）。
    pub quote_preview: Option<crate::quote::QuotePreview>,
}

impl Message {
    fn new(role: Role, author: &str, at: &str, text: &str) -> Self {
        Self {
            role,
            author: author.to_owned(),
            at: at.to_owned(),
            text: text.to_owned(),
            divider: None,
            media: None,
            attachments: Vec::new(),
            mentions: Vec::new(),
            seq: 0,
            delivery: DeliveryState::Synced,
            client_msg_id: None,
            message_id: None,
            reply_to_id: None,
            reply_to_seq: None,
            quote_preview: None,
        }
    }

    fn with_divider(mut self, divider: &str) -> Self {
        self.divider = Some(divider.to_owned());
        self
    }

    fn with_media(mut self, media: MediaPlaceholder) -> Self {
        self.media = Some(media);
        self
    }

    /// 本地演示发送：等价于内核返回的乐观行（pending），结算前只有本地序号。
    pub fn local(text: String) -> Self {
        Self {
            role: Role::User,
            author: "我".to_owned(),
            at: "刚刚".to_owned(),
            text,
            divider: None,
            media: None,
            attachments: Vec::new(),
            mentions: Vec::new(),
            seq: 0,
            delivery: DeliveryState::Pending,
            client_msg_id: None,
            message_id: None,
            reply_to_id: None,
            reply_to_seq: None,
            quote_preview: None,
        }
    }
}

/// 会话种类（M4 §4.2）：普通服务端会话 / 宿主本地合成的只读「Pod系统」会话。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConversationKind {
    /// 普通会话（默认模式由 core 本地库投射 / 演示模式内存数据）。
    #[default]
    Normal,
    /// 本地合成、只读的「Pod系统」会话（不写服务端 conversations/messages）。
    PodSystem,
    /// 群聊（协议 `Conversation.type == group`；成员/设置来自 Conversation.members/settings）。
    Group,
}

/// 会话摘要（视图模型；默认模式下由 `pod-core` 本地库投射，演示模式为内存数据）。
#[derive(Clone, Debug)]
pub struct Conversation {
    /// 视图 id（选择/列表用；协议 id 与高水位等元数据由宿主侧 `core_meta` 维护）。
    pub id: ConversationId,
    /// 会话标题（群名 / agent 名）
    pub title: String,
    /// 列表里的最后一条消息预览
    pub last_message: String,
    /// 未读数（`protocol-v4-草案.md` §4.6：按消息行 count，排除 system）
    pub unread: u32,
    /// 列表里的时间标签
    pub updated_at: String,
    /// 头像占位文字（1–2 字）
    pub avatar: String,
    /// 消息窗口（默认模式为 core 本地库最新一页；演示模式为内存全量）。
    pub messages: Vec<Message>,
    /// 会话种类（普通 / 本地合成「Pod系统」/ 群聊；群聊由协议 type=group 判定）。
    pub kind: ConversationKind,
    /// 群成员快照（单一真源：`Conversation.members` 的展示投影；非群为空）。
    pub members: Vec<pod_core::protocol::types::ConversationMember>,
    /// 群设置快照（单一真源：`Conversation.settings` 的展示投影；非群为 `None`）。
    pub settings: Option<pod_core::net::GroupSettings>,
    /// 最后活动时间（毫秒；= core `last_message_at`，仅展示 +「Pod系统」单行插入时比较）。
    /// **不是** host 排序权威：普通会话顺序完全来自 core `conversations` list；`0` = 无活动。
    pub sort_at_ms: i64,
    /// H4 置顶 token：`None`=未置顶；`Some(pinned_at)`=置顶（core 已按 pinned 权威排序）。
    /// Windows 只投影该值：用于 PodSystem 插入时找 unpinned 段起点；不得据此重排普通行。
    pub pinned_at: Option<i64>,
    /// H5 免打扰（=core conversations.muted；列表灰点/无红 + 聊天菜单/通知 gate 输入）。
    /// PodSystem 恒 false（不提供免打扰）；该字段由 core 快照/pref 事件更新，host 不另存真值。
    pub muted: bool,
}

impl Conversation {
    /// 追加一条本地演示消息，并同步列表摘要（`desktop/01` §7.3 第 1 条发送数据流的 UI 侧）。
    pub fn append_demo(&mut self, message: Message) {
        self.last_message = message.text.lines().next().unwrap_or_default().to_owned();
        self.updated_at = message.at.clone();
        self.messages.push(message);
    }
}

/// U3 富内容演示消息（`--demo` 会话 1 的最后一条 agent 消息）。
///
/// 覆盖 `desktop/03` §3.1 的 R1 元素：标题 / 段落 / 行内样式 / 列表（含嵌套）/ 引用 /
/// GFM 表格（含对齐）/ 围栏代码块 / 行内与块级公式 / 水平线 / 长段落。
/// 只用于演示数据；真实模式下同样走 `ui::rich` 渲染 agent 消息。
pub const RICH_DEMO_TEXT: &str = r#"## U3 富内容自检（agent 消息）

这是一条用于自测 **Markdown 子集** 的演示消息：支持 *斜体*、~~删除线~~、`行内代码`、
[链接只展示不自动打开](https://example.com/pod)，以及行内公式 $E=mc^2$ 与块级公式：

$$
\int_0^1 x^2 \, dx = \frac{1}{3}
$$

### 列表与引用

- 无序列表第一项
- 第二项包含嵌套：
  1. 有序子项一
  2. 有序子项二
- 第三项

> 引用块：左侧竖线 + 缩进，仍可包含 `行内代码` 与 **强调**。
> 第二行引用文本。

### 表格（GFM，含对齐）

| 能力 | 状态 | 说明 |
|:---|---:|:---:|
| Markdown 子集 | ✅ | 标题/列表/引用/分隔线 |
| 表格 | ✅ | 列宽压缩 + 超宽横向滚动 |
| 公式 | ✅ | pod-math 矢量绘制（失败回退源码） |
| 代码高亮 | ❌ | 1.0.0 只做等宽占位（P5） |

### 代码块（等宽 + 语言标签 + 复制）

```rust
fn measure(width: u32) -> f32 {
    let columns = 3;
    // 保留空格与换行，超宽行在气泡内横向滚动
    (width as f32 / columns as f32).max(1.0)
}
```

---

### 长段落

U3 的富内容管线是「解析 → 块模型 → 自绘布局」三层：`pulldown-cmark` 只负责把 Markdown
解析成纯数据块模型，布局层按可用宽度与字号档生成 galley、表格列宽与公式盒并进 LRU 缓存，
渲染层只回放缓存、不重新排版；因此窗口缩放与滚动时只重排可见行，长消息不会拖慢 UI 帧。
HTML、图片语法与外链一律按安全边界降级：HTML 当纯文本、`![图片]()` 只保留 alt、链接只展示
样式与文本且必须由用户显式确认后才会交给系统浏览器打开。"#;

/// 5 个演示会话（任务范围 3–5 个，含未读数/时间/最后消息）。
pub fn conversations() -> Vec<Conversation> {
    vec![
        Conversation {
            id: 1,
            title: "Pod 助手".to_owned(),
            last_message: "U3 富内容演示：标题 / 列表 / 表格 / 代码 / 公式".to_owned(),
            unread: 2,
            updated_at: "16:05".to_owned(),
            avatar: "P".to_owned(),
            kind: ConversationKind::Normal,
            members: Vec::new(),
            settings: None,
            sort_at_ms: 0,
            pinned_at: None,
            muted: false,
            messages: vec![
                Message::new(
                    Role::System,
                    "系统",
                    "09:41",
                    "已建立与 Pod 服务器的会话（演示数据，未接内核）。",
                )
                .with_divider("今天"),
                Message::new(
                    Role::Agent,
                    "Pod 助手",
                    "09:42",
                    "早上好！P2 桌面外壳要开工了，需要我先列验收清单吗？",
                ),
                Message::new(Role::User, "我", "09:43", "好，先列第一版外壳范围。"),
                Message::new(
                    Role::Agent,
                    "Pod 助手",
                    "09:43",
                    "1) 左侧一级导航（会话/联系人/网盘/设置）\n\
                     2) 会话列表 + 聊天详情两段式\n\
                     3) 登录/服务器配置页\n\
                     4) 演示数据与构建绿线；虚拟化与富内容留给 U2/U3。",
                )
                .with_divider("下午"),
                Message::new(
                    Role::User,
                    "我",
                    "15:58",
                    "按这个范围做，先保证 check/build/clippy/fmt 全绿。",
                ),
                Message::new(
                    Role::Agent,
                    "Pod 助手",
                    "16:02",
                    "收到。demo 数据 / 构建绿线 / TODO 清单已就绪。",
                ),
                Message::new(Role::Agent, "Pod 助手", "16:05", RICH_DEMO_TEXT),
            ],
        },
        Conversation {
            id: 2,
            title: "写作 · 阿墨".to_owned(),
            last_message: "第二段改得更口语了一些，你看看节奏。".to_owned(),
            unread: 0,
            updated_at: "昨天".to_owned(),
            avatar: "墨".to_owned(),
            kind: ConversationKind::Normal,
            members: Vec::new(),
            settings: None,
            sort_at_ms: 0,
            pinned_at: None,
            muted: false,
            messages: vec![
                Message::new(Role::User, "我", "21:10", "帮我把开场那段改得更口语一点。")
                    .with_divider("昨天"),
                Message::new(
                    Role::Agent,
                    "写作 · 阿墨",
                    "21:14",
                    "第二段改得更口语了一些，你看看节奏。",
                ),
            ],
        },
        Conversation {
            id: 3,
            title: "项目群（P2 桌面端）".to_owned(),
            last_message: "今晚 20:00 前把外壳 demo 跑起来。".to_owned(),
            unread: 5,
            updated_at: "昨天".to_owned(),
            avatar: "群".to_owned(),
            kind: ConversationKind::Normal,
            members: Vec::new(),
            settings: None,
            sort_at_ms: 0,
            pinned_at: None,
            muted: false,
            messages: vec![
                Message::new(
                    Role::System,
                    "系统",
                    "18:02",
                    "你加入了群聊「项目群（P2 桌面端）」。",
                )
                .with_divider("昨天"),
                Message::new(
                    Role::Agent,
                    "排期 Agent",
                    "19:31",
                    "冻结清单 S1–S8 已全部会签。",
                ),
                Message::new(Role::User, "我", "19:40", "外壳今晚出第一版。"),
                Message::new(
                    Role::Agent,
                    "排期 Agent",
                    "19:41",
                    "今晚 20:00 前把外壳 demo 跑起来。",
                ),
            ],
        },
        Conversation {
            id: 4,
            title: "笔记本 Agent".to_owned(),
            last_message: "已整理成三条待办，放在你会话里。".to_owned(),
            unread: 0,
            updated_at: "周三".to_owned(),
            avatar: "本".to_owned(),
            kind: ConversationKind::Normal,
            members: Vec::new(),
            settings: None,
            sort_at_ms: 0,
            pinned_at: None,
            muted: false,
            messages: vec![
                Message::new(Role::User, "我", "10:02", "把今天的会议要点整理一下。")
                    .with_divider("周三"),
                Message::new(
                    Role::Agent,
                    "笔记本 Agent",
                    "10:09",
                    "已整理成三条待办，放在你会话里。",
                ),
            ],
        },
        Conversation {
            id: 5,
            title: "Pod 系统".to_owned(),
            last_message: "新设备登录提醒：本机（Windows）".to_owned(),
            unread: 1,
            updated_at: "12-10".to_owned(),
            avatar: "系".to_owned(),
            kind: ConversationKind::Normal,
            members: Vec::new(),
            settings: None,
            sort_at_ms: 0,
            pinned_at: None,
            muted: false,
            messages: vec![
                Message::new(
                    Role::System,
                    "系统",
                    "08:00",
                    "本机为新设备：登录后需完成设备密钥注册（D5，接内核后实现）。",
                )
                .with_divider("12-10"),
                Message::new(
                    Role::Agent,
                    "Pod 系统",
                    "08:00",
                    "新设备登录提醒：本机（Windows）。",
                ),
            ],
        },
    ]
}

// ----------------------------------------------------------------------
// 性能演示（P2-1 U2）：同一会话 10,000 条消息，用于本地自测虚拟化/锚点/贴底。
// 由 `--perf-demo` 或环境变量 `POD_PERF_DEMO=1` 开启（默认关闭）；不联网、不落盘。
// ----------------------------------------------------------------------

/// 性能演示会话的消息条数（`desktop/02` §6.2 压测 N=10,000）。
pub const PERF_DEMO_MESSAGES: usize = 10_000;

/// 5 个演示会话 + 性能演示会话（替换 `id=1` 的会话为 10,000 条，其余保持原样）。
#[must_use]
pub fn conversations_with_perf_demo() -> Vec<Conversation> {
    let mut all = conversations();
    if let Some(first) = all.first_mut() {
        *first = perf_demo_conversation();
    }
    all
}

fn perf_demo_conversation() -> Conversation {
    let messages = perf_demo_messages(PERF_DEMO_MESSAGES);
    let last_message = messages.last().map_or_else(String::new, |message| {
        message.text.lines().next().unwrap_or_default().to_owned()
    });
    Conversation {
        id: 1,
        title: "性能演示 · 10,000 条".to_owned(),
        last_message,
        unread: 0,
        updated_at: "刚刚".to_owned(),
        avatar: "性".to_owned(),
        kind: ConversationKind::Normal,
        members: Vec::new(),
        settings: None,
        sort_at_ms: 0,
        pinned_at: None,
        muted: false,
        messages,
    }
}

/// 生成 10,000 条确定性演示消息（混合短/中/长文本、system 分隔、图片占位、文件占位）。
///
/// 生成规则（不引入 rand 依赖，LCG 伪随机，重启后完全一致）：
/// - 每 250 条一条居中 system 分隔（前 500 条前插入「今天」分隔线，每 1000 条一条批次分隔）；
/// - 其余按伪随机奇偶分配「我 / Pod 助手」，文本在短/中/三行长消息间轮换；
/// - 每 37 条一张图片占位、每 61 条一个文件卡占位（本轮不渲染，固定高度预留）。
fn perf_demo_messages(count: usize) -> Vec<Message> {
    let mut messages = Vec::with_capacity(count);
    let mut seed: u32 = 0x9E37_79B9;
    for index in 0..count {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let at = format!("{:02}:{:02}", 8 + (index / 3600) % 10, (index / 60) % 60);
        if index == 0 {
            messages.push(
                Message::new(
                    Role::System,
                    "系统",
                    &at,
                    "性能演示：10,000 条本地消息（虚拟化 + 锚点/贴底/上滑加载自测，不联网）",
                )
                .with_divider("今天"),
            );
            continue;
        }
        if index % 250 == 0 {
            let mut marker = Message::new(
                Role::System,
                "系统",
                &at,
                &format!("— 虚拟列表分页标记：第 {index} / {count} 条 —"),
            );
            if index % 1000 == 0 {
                marker = marker.with_divider(&format!("第 {} 批", index / 1000 + 1));
            }
            messages.push(marker);
            continue;
        }
        let role = if seed & 1 == 0 {
            Role::User
        } else {
            Role::Agent
        };
        let author = if role == Role::User {
            "我"
        } else {
            "Pod 助手"
        };
        let text = match seed % 4 {
            0 => format!("第 {index} 条：收到，我继续推进。"),
            1 => format!(
                "第 {index} 条：这是一条中等长度的演示消息，用来验证混合行高下的滚动、锚点保持与测高补偿，正文会按可用宽度自动换行。"
            ),
            2 => format!(
                "第 {index} 条长消息：\n① 第一行用于验证多行排版；\n② 第二行用于验证行高缓存；\n③ 第三行用于验证前插后锚点不漂移。"
            ),
            _ => format!("第 {index} 条：好。"),
        };
        let media = if index % 37 == 0 {
            Some(MediaPlaceholder::Image)
        } else if index % 61 == 0 {
            Some(MediaPlaceholder::File)
        } else {
            None
        };
        let mut message = Message::new(role, author, &at, &text);
        if let Some(media) = media {
            message = message.with_media(media);
        }
        messages.push(message);
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rich_demo_message_covers_u3_elements() {
        let model = crate::ui::rich::parse::parse_markdown(RICH_DEMO_TEXT);
        assert!(!model.truncated);
        let has = |predicate: fn(&crate::ui::rich::parse::Block) -> bool| {
            model.blocks.iter().any(predicate)
        };
        assert!(has(|block| matches!(
            block,
            crate::ui::rich::parse::Block::Heading { .. }
        )));
        assert!(has(|block| matches!(
            block,
            crate::ui::rich::parse::Block::Table { .. }
        )));
        assert!(has(|block| matches!(
            block,
            crate::ui::rich::parse::Block::Code { .. }
        )));
        assert!(has(|block| matches!(
            block,
            crate::ui::rich::parse::Block::Math { display: true, .. }
        )));
        assert!(has(|block| matches!(
            block,
            crate::ui::rich::parse::Block::List { .. }
        )));
        assert!(has(|block| matches!(
            block,
            crate::ui::rich::parse::Block::Quote(_)
        )));
        // 演示会话 1 的最后一条就是富内容消息。
        let demo = conversations();
        assert_eq!(
            demo[0].messages.last().map(|m| m.text.as_str()),
            Some(RICH_DEMO_TEXT)
        );
    }

    #[test]
    fn perf_demo_builds_ten_thousand_messages() {
        let all = conversations_with_perf_demo();
        assert_eq!(all.len(), 5);
        assert_eq!(all[0].id, 1);
        assert_eq!(all[0].messages.len(), PERF_DEMO_MESSAGES);
        assert!(
            all[0]
                .messages
                .iter()
                .any(|message| { message.media == Some(MediaPlaceholder::Image) })
        );
        assert!(
            all[0]
                .messages
                .iter()
                .any(|message| { message.media == Some(MediaPlaceholder::File) })
        );
        // 确定性：两次生成的首尾内容一致（重启后演示数据相同）。
        let again = conversations_with_perf_demo();
        assert_eq!(all[0].messages[1].text, again[0].messages[1].text);
        assert_eq!(
            all[0].messages.last().map(|message| message.text.clone()),
            again[0].messages.last().map(|message| message.text.clone())
        );
    }
}
