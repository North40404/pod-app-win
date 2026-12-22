//! 消息长列表虚拟化（U2 · `desktop/02` §3/§4；`P2-冻结清单` S1–S8）。
//!
//! 职责（P2-1）：
//! - [`HeightIndex`]（S8，见 [`height_index`]）：槽位前缀和 + 按偏移反查 + 诊断；
//! - 行身份/布局参数/行高缓存：`RowKey = (conversationId, seq)`（S4）、`LayoutParams`（S1/S5）、
//!   `LayoutEpoch` 失效（S3/S6）；
//! - 虚拟化渲染：只绘制「视口 ± 1.5 屏」内的行 + 每帧测量预算（D-10），未测量行用估算高度；
//! - 滚动锚定：贴底跟随（距底 ≤60pt）/ 离开贴底 / 「回到底部」、**顶部加载更早消息时保持视口锚点**
//!   （§4.5）；测高修正经锚点补偿，不在测量帧直接改滚动（S3/D-05）；
//! - 两种分页来源（P2-D）：
//!   - **演示模式**：消息全量在内存，列表自己按 `loaded_start` 窗口化、上滑本地前插；
//!   - **真实模式**（[`ChatListState::set_history_paging`]）：窗口由 app/worker 维护
//!     （`core.messages_before` 的 `beforeSeq` 分页），列表只渲染传入的全部消息；上滑到
//!     阈值时通过 [`ListRequests::load_earlier`] 请求宿主发命令，数据到达后按**行 key（`seq`）**
//!     检测前插并做锚点补偿（视口像素位置不跳）；
//! - 图片/文件位按固定占位高度预留（本轮不渲染，§5.3）；`on_height_changed`（S3）入口保留
//!   epoch 丢弃语义，U3 异步测量回写在 P2-2 接入。
//!
//! 与 U3 的正式契约（`RowContent`/`HitAction`/`RenderCtx` 等）按 `desktop/02` §3.5 在 P2-2
//! 落到 `ui/rich/contract.rs`；本轮先把 U2 侧需要的类型与 `measure_*` 放在本模块内，
//! 签名/语义按冻结文本，迁移时只换位置不改语义。
//!
//! 线程：仅 UI 线程使用，不要求 `Send`（S8 冻结）。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use eframe::egui::{self, Rect, Sense, Vec2};

use crate::demo::{ConversationId, Message};
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};

pub mod height_index;
pub mod measure;

pub use height_index::HeightIndex;
pub use measure::{ContentSig, content_sig, estimate_row_height, measure_row, paint_row};

/// 每帧测量预算（D-10：单条 ≤3ms、每帧合计 ≤4ms；超预算行保持估算、下一帧续测）。
const MEASURE_BUDGET: Duration = Duration::from_millis(4);
/// 绘制范围 = 视口 ± overscan 屏数（`desktop/02` §3.4 第 3 步「向两侧各扩 1.5 屏」）。
const OVERSCAN_SCREENS: f32 = 1.5;
/// 贴底阈值（§4.1「距底 ≤60pt 沿用现状」）。
const STICK_THRESHOLD_PT: f32 = 60.0;
/// 宽度桶去抖（`P2-冻结清单` §7.1：窗口拖动期间沿用旧桶，释放/去抖 120ms 后提交）。
const WIDTH_DEBOUNCE_SECONDS: f64 = 0.12;
/// 顶部加载更早消息的节流（防同一帧/连续帧重复加载）。
const LOAD_COOLDOWN_SECONDS: f64 = 0.12;
/// 普通会话首屏加载行数（§4.4 一页 50 条；这里取 3 页，短会话直接全量）。
const INITIAL_ROWS: usize = 150;
/// 性能演示会话首屏加载行数（10,000 条只载入最新 500 条，滚动到顶再按页前插）。
const PERF_INITIAL_ROWS: usize = 500;
/// 性能演示会话「上滑加载更早」每页行数（本地内存分页，不发网络）。
const PERF_PAGE_ROWS: usize = 500;
/// 真实模式（外部数据源）顶部加载阈值：距内容顶 < 1.5 屏触发一页 `beforeSeq` 请求（P2-D）。
const HISTORY_LOAD_TRIGGER_SCREENS: f32 = 1.5;
/// 历史分页（演示模式）顶部加载阈值：距内容顶 < 2 屏（§4.4）。
const DEMO_LOAD_TRIGGER_SCREENS: f32 = 2.0;
/// 每会话保留的滚动锚点记忆数（U-08 参数，P2-1 先取 8）。
const MAX_CONVERSATION_MEMORY: usize = 8;

/// 行 key（S4）：已结算行 = `(conversationId, 服务端 seq)`；乐观行 = `(conversationId, 本地序号)`。
///
/// 列表顺序由槽位顺序决定；本 key 只用于身份与查找。P2-1 的演示消息全部按 `Settled(seq)`
/// 处理（本地发送也按位置分配 seq，见 [`ChatListState::key_of`] 的注释；`Pending` 随
/// P2-B 接 core 乐观行时启用）。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct RowKey {
    /// 所属会话。
    pub conversation_id: ConversationId,
    /// 行序号。
    pub seq: RowSeq,
}

/// 行序号（S4）：已结算 = 服务端 seq（≥1）；乐观行 = U2 本地分配、从 1 递增。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum RowSeq {
    /// 已结算（= 服务端 seq；真实模式行 key 用它，前插后仍稳定）。
    Settled(u64),
    /// 乐观行（U2 本地序号：真实模式 `seq = 0` 的待结算行按绝对位置分配）。
    Pending(u32),
}

/// 布局世代（S3）：U2 单调递增，仅在「宽度桶 / 字号档 / rich_text / 字体族」变化时 bump。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct LayoutEpoch(pub u64);

/// S1 返回：内容区高度（不含行外壳 padding，D-01 由 U2 加）。
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct ContentHeight {
    /// 内容区高度（有限、≥0）。
    pub height: f32,
    /// 首行文本基线（U2 忽略；预留给 U3 阅读器/行内公式）。
    pub baseline: Option<f32>,
}

/// 行状态（S1/S2）：影响高度与交互的每行状态（折叠/选中）。
///
/// P2-1 纯文本无折叠，先按冻结签名保留入参形状；`expanded` 随 U3 在 P2-2 影响行高。
#[allow(
    dead_code,
    reason = "S1/S2 冻结入参：P2-1 纯文本无折叠态，U3 在 P2-2 消费"
)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct RowState {
    /// 折叠 / 展开（影响高度）。
    pub expanded: bool,
    /// 选中（仅视觉）。
    pub selected: bool,
}

/// 字号档（S5）：值 = round(font_scale × 8)，8 = 100%，步长 0.125；夹取 [0.5, 3.0]。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct FontScale(u16);

impl FontScale {
    /// 100%（8 / 8）。
    pub const IDENTITY: Self = Self(8);

    /// 由倍率量化（0.125 档，夹取 0.5–3.0）。
    #[must_use]
    pub fn from_ratio(ratio: f32) -> Self {
        let value = if ratio.is_finite() { ratio } else { 1.0 };
        let quantized = (value * 8.0).round().clamp(4.0, 24.0);
        Self(quantized as u16)
    }

    /// 还原为倍率。
    #[must_use]
    #[allow(
        dead_code,
        reason = "S5 冻结 API：反向换算留给 U1 设置页/诊断，本轮只做正向量化"
    )]
    pub fn as_ratio(self) -> f32 {
        f32::from(self.0) / 8.0
    }
}

impl Default for FontScale {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// DPR 档（S5）：1.0 / 1.25 / 1.5 / 2.0；最近档，平票取较小档；超范围夹取。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum DprBucket {
    /// 100%
    #[default]
    D100,
    /// 125%
    D125,
    /// 150%
    D150,
    /// 200%
    D200,
}

impl DprBucket {
    /// 由 `pixels_per_point` 取最近档（平票取较小档；`<1.0 → 1.0`、`>2.0 → 2.0`）。
    #[must_use]
    pub fn from_ppp(pixels_per_point: f32) -> Self {
        let value = if pixels_per_point.is_finite() {
            pixels_per_point.clamp(1.0, 2.0)
        } else {
            1.0
        };
        const BUCKETS: [(f32, DprBucket); 4] = [
            (1.0, DprBucket::D100),
            (1.25, DprBucket::D125),
            (1.5, DprBucket::D150),
            (2.0, DprBucket::D200),
        ];
        let mut best = DprBucket::D100;
        let mut best_error = f32::MAX;
        for (bucket_value, bucket) in BUCKETS {
            let error = (value - bucket_value).abs();
            if error < best_error - 1e-6 {
                best_error = error;
                best = bucket;
            }
        }
        best
    }
}

/// 一帧内所有行共享的布局参数（S1/S5；U2 计算、U3 只读；一帧内唯一）。
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct LayoutParams {
    /// 内容区可用宽（逻辑 px，8px 桶，夹取 [96, 4096]）。
    pub avail_width: u32,
    /// 字号档（0.125 量化）。
    pub font_scale: FontScale,
    /// DPI/DPR 档。
    pub dpr: DprBucket,
    /// 富内容总开关（排障降级为纯文本；U3 只对 agent 消息生效）。
    pub rich_text: bool,
}

impl Default for LayoutParams {
    fn default() -> Self {
        Self {
            avail_width: 0,
            font_scale: FontScale::IDENTITY,
            dpr: DprBucket::D100,
            rich_text: false,
        }
    }
}

/// S3：U2 实现、U3 在帧首 drain 阶段回调（`desktop/02` §3.5.1）。
///
/// 陈旧判定双层：U2 校验 `layout_epoch`，不一致即丢弃（不补偿、不写缓存）。
/// P2-1 U3 尚未落地，本 trait 先由 [`ChatListState`] 实现以固化入口与 epoch 语义。
#[allow(
    dead_code,
    reason = "S3 冻结入口：U3 在 P2-2 发起回调，本轮固化签名与 epoch 丢弃语义并由单测覆盖"
)]
pub trait HeightSink {
    /// 行高回写（仅 UI 线程；只更新缓存/索引，不在本帧改滚动）。
    fn on_height_changed(
        &mut self,
        key: RowKey,
        content_height: ContentHeight,
        layout_epoch: LayoutEpoch,
    );
}

/// 滚动锚点：视口顶部可见行 + 该行内部偏移（§4.5「用锚点内容 key 重新查找索引」）。
#[derive(Clone, Copy, PartialEq, Debug)]
struct Anchor {
    key: RowKey,
    offset_in_row: f32,
}

/// 已加载窗口首行的身份（P2-D：检测「前插」用的稳定参照）。
///
/// 行 key 在真实模式下 = `seq`（前插不变），足够检测；乐观行/演示行的 key 含绝对位置，
/// 前插后 key 会变，此时退化用 `messageId`/`clientMsgId` 命中（见 [`ChatListState::prepend_count`]）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowIdentity {
    key: RowKey,
    message_id: Option<String>,
    client_msg_id: Option<String>,
}

/// 列表本帧向宿主发出的请求（宿主转成 worker 命令/引用动作；演示模式仅 quote 可本地用）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListRequests {
    /// 请求加载更早一页（真实模式：宿主按 `beforeSeq` 查本地库；含「正在加载」去重）。
    pub load_earlier: bool,
    /// H5：整气泡右键「引用」选中的目标（仅主窗口、可引用消息）。
    pub quote: Option<crate::quote::QuoteTarget>,
    /// task-126：整气泡右键「复制文本」的原文（非空 text；宿主写剪贴板并提示「已复制」）。
    pub copy_text: Option<String>,
    /// H5：点击引用块请求 jump（本地命中零网络 / 窗口外只读 context）。
    pub jump_quote: Option<crate::quote::QuoteTarget>,
}

/// 每会话滚动记忆（§4.2：切走保存草稿与锚点，返回时恢复；无记录则贴底）。
#[derive(Clone, Copy, Debug, Default)]
struct ConversationMemory {
    anchor: Option<Anchor>,
    stick_bottom: bool,
    loaded_start: usize,
}

/// 诊断数据（HUD 展示；§6.2 应用内指标子集）。
#[derive(Clone, Copy, Debug, Default)]
struct ListDiagnostics {
    loaded: usize,
    total_messages: usize,
    first_visible: usize,
    last_visible: usize,
    measured: usize,
    estimated: usize,
    epoch: u64,
    offset: f32,
    max_offset: f32,
    total_height: f32,
    measured_this_frame: usize,
    stick_bottom: bool,
    missed: u32,
    frame_ms: f32,
    /// 上滑加载状态文案（真实模式区分「加载中/还有更早/已到最早」）。
    history_hint: &'static str,
}

/// 一帧内的帧诊断（闭包内外传递）。
#[derive(Clone, Copy, Debug, Default)]
struct FrameDiagnostics {
    first: usize,
    last: usize,
    measured: usize,
    load_request: bool,
}

/// 本帧滚轮方向意图（§4.1/§4.2 状态机判定用，与 `user_input` 布尔配合）。
///
/// 修复「贴底后鼠标在滚动条 gutter 处滚轮上滚无效」：只有方向足够区分
/// 「立即离开贴底」（Up）与「滚回底部重新贴底」（Down），才能不再用单帧 delta
/// 与 [`STICK_THRESHOLD_PT`] 比较（小 delta 会被强制贴底每帧吸回）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum WheelIntent {
    /// 无滚轮输入（或已到边界未消费）。
    #[default]
    Idle,
    /// 向上滚（显示更早内容；滚动偏移减小）。
    Up,
    /// 向下滚（显示更晚内容；滚动偏移增大）。
    Down,
}

/// 聊天消息列表状态（U2 唯一持有 `HeightIndex` 实例；每会话一个行窗口）。
pub struct ChatListState {
    /// 性能演示模式：10,000 条会话 + 分页前插。
    perf_demo: bool,
    /// 是否显示 U2/U3 诊断 HUD（设置→诊断；release 默认关，debug 默认开）。
    show_diagnostics: bool,
    /// 真实模式：窗口由 app/worker 维护（列表只渲染全部消息，上滑请求宿主加载更早）。
    external_paging: bool,
    /// 真实模式「本地是否还有更早一页」（宿主注入）。
    history_has_more: bool,
    /// 真实模式「正在加载更早一页」（宿主注入；true 时不再发请求）。
    history_loading: bool,
    /// 真实模式：本地已无更早、可由**用户上滑**触发显式远端 `load_older_messages`。
    history_remote_older: bool,
    /// 自上次更早分页请求以来，是否观察到真实的上滑手势（远端回源必须由此触发）。
    user_scrolled_up: bool,
    conversation: Option<ConversationId>,
    has_layout: bool,
    params: LayoutParams,
    epoch: LayoutEpoch,
    pending_width: Option<(u32, f64)>,
    row_shell_padding_y: f32,
    /// 已加载窗口在完整消息序列中的起点（前插更早消息时减小）。
    loaded_start: usize,
    /// 完整消息条数（`messages.len()`，同步后）。
    total: usize,
    /// slot → RowKey。
    keys: Vec<RowKey>,
    /// RowKey → slot。
    slot_of_key: HashMap<RowKey, u32>,
    /// 已加载窗口首行身份（检测前插；见 [`RowIdentity`]）。
    first_row: Option<RowIdentity>,
    /// S8 高度索引（slot 前缀和）。
    index: HeightIndex,
    /// 已按内容签名实测的行（key → sig；epoch 变化全清，S6）。
    measured: HashMap<RowKey, ContentSig>,
    /// 当前锚点（非贴底时有效）。
    anchor: Option<Anchor>,
    /// 是否贴底跟随（§4.1）。
    stick_bottom: bool,
    /// 下一帧一次性程序偏移（回到底部 / 前插后恢复锚点）。
    program_offset: Option<f32>,
    /// 上一帧实际滚动偏移。
    last_offset: f32,
    /// 上一帧视口高度（首帧用面板可用高度兜底）。
    last_viewport_h: f32,
    /// 非贴底期间新到消息计数（「N 条新消息」按钮）。
    missed: u32,
    /// 上次顶部加载时间（节流）。
    last_load_at: f64,
    /// 会话滚动记忆（最多 [`MAX_CONVERSATION_MEMORY`] 个）。
    memory: HashMap<ConversationId, ConversationMemory>,
    /// H5：主窗口可引用（非只读/非 transient）；transient 禁右键「引用」/禁再次 jump。
    allow_quote: bool,
    allow_quote_jump: bool,
    /// H5：短时高亮目标 seq（本地 jump / 临时引用窗口 target）。
    highlight_seq: Option<i64>,
    diagnostics: ListDiagnostics,
}

impl ChatListState {
    /// 新建列表状态；`perf_demo = true` 时启用分页前插演示（初始只加载最新一页）。
    #[must_use]
    pub fn new(perf_demo: bool) -> Self {
        Self {
            perf_demo,
            show_diagnostics: false,
            external_paging: false,
            history_has_more: false,
            history_loading: false,
            history_remote_older: false,
            user_scrolled_up: false,
            conversation: None,
            has_layout: false,
            params: LayoutParams::default(),
            epoch: LayoutEpoch(1),
            pending_width: None,
            row_shell_padding_y: 0.0,
            loaded_start: 0,
            total: 0,
            keys: Vec::new(),
            slot_of_key: HashMap::new(),
            first_row: None,
            index: HeightIndex::new(),
            measured: HashMap::new(),
            anchor: None,
            stick_bottom: true,
            program_offset: None,
            last_offset: 0.0,
            last_viewport_h: 0.0,
            missed: 0,
            last_load_at: 0.0,
            memory: HashMap::new(),
            allow_quote: false,
            allow_quote_jump: false,
            highlight_seq: None,
            diagnostics: ListDiagnostics::default(),
        }
    }

    /// 注入真实模式的历史分页状态（宿主每帧在 [`Self::show`] 前调用）。
    ///
    /// - `external = true`：消息窗口由 app/worker 维护（`core.messages_before` 分页），列表
    ///   只渲染传入的全部消息，上滑到阈值时经 [`ListRequests::load_earlier`] 请求宿主；
    /// - `has_more` / `loading` 来自 [`crate::history::HistoryPager`]（是否还有更早 / 是否在途）。
    ///
    /// 演示模式（`external = false`）忽略后两个参数，沿用内存 `loaded_start` 窗口分页。
    pub fn set_history_paging(&mut self, external: bool, has_more: bool, loading: bool) {
        self.external_paging = external;
        self.history_has_more = has_more;
        self.history_loading = loading;
    }

    /// H5：由 chat 每帧注入引用交互权限（transient/只读关；主窗口非只读开）。
    pub fn set_quote_interactions(&mut self, allow_quote: bool, allow_jump: bool) {
        self.allow_quote = allow_quote;
        self.allow_quote_jump = allow_jump;
    }

    /// H5：设置/清除当前高亮消息 seq（2s 高亮由 chat 计时清；transient 高亮 target）。
    pub fn set_highlight_seq(&mut self, seq: Option<i64>) {
        self.highlight_seq = seq;
    }

    /// H5：本地引用跳转 → 下一帧一次性程序偏移滚动到目标行（不重载、不改未读）。
    /// 返回 false 表示目标不在当前已加载窗口（调用方转远端 jump 或提示）。
    pub fn scroll_to_message(&mut self, conversation_id: ConversationId, seq: i64) -> bool {
        if seq <= 0 {
            return false;
        }
        let key = RowKey {
            conversation_id,
            seq: RowSeq::Settled(u64::try_from(seq).unwrap_or(0)),
        };
        let Some(slot) = self.slot_of_key.get(&key).copied() else {
            return false;
        };
        let Some(top) = self.index.top_of(slot) else {
            return false;
        };
        // 目标行放在视口上沿附近（留一行外壳呼吸位）；不贴底，下一帧按一次性偏移滚过去。
        self.program_offset = Some((top - self.row_shell_padding_y).max(0.0));
        self.stick_bottom = false;
        self.anchor = None;
        self.missed = 0;
        true
    }

    /// 真实模式：本地 `has_more=false` 但远端历史仍可显式回源（或失败可重试）。
    ///
    /// 远端回源**只由用户上滑触发**（观察自 `smooth_scroll_delta` 或拖动的上移手势）；
    /// 不能因为短窗口顶部在视口内就自动联网（与本地 `messages_before` 分页区分）。
    pub fn set_history_remote_older(&mut self, enabled: bool) {
        self.history_remote_older = enabled;
    }

    /// 设置→诊断：是否显示 U2/U3 性能诊断浮层（不影响滚动/新消息按钮）。
    pub fn set_show_diagnostics(&mut self, enabled: bool) {
        self.show_diagnostics = enabled;
    }

    /// 渲染虚拟化消息列表（在 CentralPanel 内调用）。
    ///
    /// 返回值是本帧向宿主的请求（真实模式上滑触发 `beforeSeq` 分页；演示模式恒默认）。
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        conversation_id: ConversationId,
        messages: &[Message],
        theme: &ThemeTokens,
    ) -> ListRequests {
        let started = Instant::now();
        let now = ui.input(|input| input.time);
        let pixels_per_point = ui.ctx().pixels_per_point();
        self.row_shell_padding_y = theme.sizes.row_shell_padding_y;
        self.index
            .set_padding(theme.sizes.space_s, theme.sizes.space_s);

        // 1. 会话切换 / 消息增删同步 + 首帧布局参数。
        if !self.has_layout {
            self.params = Self::params_for_width(ui.available_width(), theme, pixels_per_point);
        }
        self.sync_conversation(conversation_id, messages, theme);
        if self.last_viewport_h <= 1.0 {
            self.last_viewport_h = ui.available_height().max(1.0);
        }

        // 2. 本帧滚动目标（来自上一帧的锚点/贴底/一次性程序偏移），滚轮先显式并入。
        //    程序滚动帧（回到底部/前插锚点补偿）由一次性偏移优先，滚轮只消费不抢跳。
        let programmatic = self.program_offset.is_some();
        // 上滑手势必须先于 `apply_wheel` 消费 `smooth_scroll_delta` 捕获；即使内容不足一屏
        // （滚轮在边界被令为 Idle），用户仍算「向上滑了」一次，可触发显式远端回源。
        let raw_scroll_up = !programmatic
            && ui.rect_contains_pointer(ui.available_rect_before_wrap())
            && ui.input(|input| input.smooth_scroll_delta.y > 0.0);
        let requested = self.requested_offset();
        let (requested, wheel_intent) = self.apply_wheel(ui, requested, programmatic);
        if raw_scroll_up {
            self.user_scrolled_up = true;
        }
        // 测量前锚点按「滚轮已并入」的本帧实际目标偏移记录，供测高修正补偿（§3.4 第 6 步）。
        let pre_anchor = self.anchor_at_offset(requested);

        let pointer_down = ui.input(|input| input.pointer.any_down());
        let user_input = wheel_intent != WheelIntent::Idle || pointer_down;

        // 3. 虚拟列表：ScrollArea 只当滚动容器/输入源，内容自管高度（§3.1 方案 B）。
        let scroll = egui::ScrollArea::vertical()
            .id_salt("pod_chat_message_list")
            .auto_shrink([false, false])
            .content_margin(0.0)
            .vertical_scroll_offset(requested);
        let mut frame = FrameDiagnostics::default();
        let mut row_interaction: Option<measure::RowInteraction> = None;
        let output = scroll.show_viewport(ui, |ui, viewport| {
            // 3.1 宽度桶（含 120ms 去抖；只有宽度/字号/rich_text/字体族变化 bump epoch，S6）。
            let inner_width = ui.available_width();
            let current = Self::params_for_width(inner_width, theme, pixels_per_point);
            self.commit_layout(current, messages, theme, now);

            // 3.2 可见 ± overscan 的测量（每帧预算 ≤4ms，D-10）。
            let (first, last) = self.visible_range(viewport);
            frame.measured = self.measure_visible(ui, messages, theme, first, last);

            // 3.3 撑满内容高度（滚动条/可滚动范围取总高，§3.3）。
            let total = self.index.total_height().max(viewport.height());
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let (content_rect, _response) =
                ui.allocate_exact_size(egui::vec2(inner_width, total), Sense::hover());

            // 3.4 绘制可见 ± overscan（测高后重算范围，保证本帧高度已生效）。
            let (first, last) = self.visible_range(viewport);
            frame.first = first;
            frame.last = last;
            row_interaction = self.paint_rows(ui, messages, theme, content_rect, first, last);

            // 3.5 上滑加载更早（只在阅读历史时触发，首页/贴底不触发）。
            frame.load_request = self.should_load_earlier(viewport, now);
        });

        // 4. 滚动状态机（§4.1）：贴底/离开贴底 + 锚点补偿（测量修正不打断贴底）。
        let inner_rect = output.inner_rect;
        let viewport_height = inner_rect.height().max(1.0);
        let new_offset = output.state.clamped_offset().y;
        let max_offset = (output.content_size.y - viewport_height).max(0.0);
        self.last_viewport_h = viewport_height;
        self.reconcile_scroll(new_offset, max_offset, pre_anchor, user_input, wheel_intent);

        // 5. 前插更早消息：演示模式本地前插；真实模式只向外发请求（数据由宿主/worker 提供，
        //    到达后下一帧按行 key 检测前插并做锚点补偿，视口像素位置保持，§4.5）。
        let mut requests = ListRequests::default();
        if frame.load_request {
            if self.external_paging {
                requests.load_earlier = true;
                self.last_load_at = now;
                // 每次更早请求后重新要求一次用户上滑（尤其远端页不能用上一 gesture 自动续页）。
                self.user_scrolled_up = false;
            } else {
                self.load_earlier(messages, theme, now);
                ui.ctx().request_repaint();
            }
        }

        // 5.1 H5：引用交互（整气泡右键「引用」/ 点击引用块 jump）回报宿主。
        if let Some(action) = row_interaction {
            match action {
                measure::RowInteraction::CopyText(text) => requests.copy_text = Some(text),
                measure::RowInteraction::Quote(target) => requests.quote = Some(target),
                measure::RowInteraction::JumpQuote(target) => requests.jump_quote = Some(target),
            }
        }

        // 6. 诊断 + 覆盖层（HUD / 回到底部）。
        let stats = self.index.stats();
        let history_hint = self.history_hint();
        self.diagnostics = ListDiagnostics {
            loaded: stats.slots,
            total_messages: self.total,
            first_visible: frame.first,
            last_visible: frame.last,
            measured: stats.measured,
            estimated: stats.estimated,
            epoch: self.epoch.0,
            offset: new_offset,
            max_offset,
            total_height: self.index.total_height(),
            measured_this_frame: frame.measured,
            stick_bottom: self.stick_bottom,
            missed: self.missed,
            frame_ms: started.elapsed().as_secs_f32() * 1000.0,
            history_hint,
        };
        self.paint_overlays(ui, inner_rect, theme);

        // 7. 收敛：本帧有测高/宽度去抖 → 下一帧重排；否则等待输入。
        if frame.measured > 0 {
            ui.ctx().request_repaint();
        }
        if self.pending_width.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(130));
        }
        requests
    }

    /// 上滑加载状态文案：真实模式区分「加载中 / 还有更早 / 已到最早」，演示模式沿用窗口提示。
    fn history_hint(&self) -> &'static str {
        if self.external_paging {
            if self.history_loading {
                "加载更早中…"
            } else if self.history_has_more || self.history_remote_older {
                "上滑加载更早"
            } else {
                "已到最早"
            }
        } else if self.loaded_start == 0 {
            "已加载全部"
        } else {
            "上滑加载更早"
        }
    }

    /// 计算一帧的布局参数（宽度 8px 桶，`P2-冻结清单` §7.1/§7.3）。
    ///
    /// `rich_text` 固定开启：U3 富内容只对 agent 消息生效（user/system 仍纯文本）；
    /// 排障降级开关留给设置页/诊断（改这里即可整体退化纯文本，S6 会 bump epoch 失效布局）。
    pub(crate) fn params_for_width(
        column_width: f32,
        theme: &ThemeTokens,
        pixels_per_point: f32,
    ) -> LayoutParams {
        LayoutParams {
            avail_width: avail_width_bucket(column_width, theme),
            font_scale: FontScale::from_ratio(theme.font_scale),
            dpr: DprBucket::from_ppp(pixels_per_point),
            rich_text: true,
        }
    }

    /// 提交布局参数：DPR 不失效布局（D-06）；宽度桶去抖（§7.1）；其余变化 bump epoch 并全量失效（S6）。
    fn commit_layout(
        &mut self,
        current: LayoutParams,
        messages: &[Message],
        theme: &ThemeTokens,
        now: f64,
    ) {
        if !self.has_layout {
            self.params = current;
            self.has_layout = true;
            self.rebuild_rows(messages, theme);
            return;
        }
        let mut next = self.params;
        let mut rebuild = false;
        if current.font_scale != self.params.font_scale
            || current.rich_text != self.params.rich_text
        {
            next.font_scale = current.font_scale;
            next.rich_text = current.rich_text;
            rebuild = true;
        }
        if current.dpr != self.params.dpr {
            // D-06：DPR 档变化只影响纹理层，不 bump epoch。
            next.dpr = current.dpr;
        }
        if current.avail_width != self.params.avail_width {
            match self.pending_width {
                Some((width, since)) if width == current.avail_width => {
                    if now - since >= WIDTH_DEBOUNCE_SECONDS {
                        next.avail_width = current.avail_width;
                        self.pending_width = None;
                        rebuild = true;
                    }
                }
                _ => self.pending_width = Some((current.avail_width, now)),
            }
        } else {
            self.pending_width = None;
        }
        if next != self.params {
            self.params = next;
            if rebuild {
                self.bump_epoch(messages, theme);
            }
        }
    }

    /// 布局参数变化 → bump epoch + 行高缓存全清 + 按新参数重建索引（S6）。
    fn bump_epoch(&mut self, messages: &[Message], theme: &ThemeTokens) {
        self.epoch = LayoutEpoch(self.epoch.0.saturating_add(1));
        self.measured.clear();
        self.rebuild_rows(messages, theme);
    }

    /// 会话切换：保存上一个会话的锚点/贴底/已加载窗口，恢复目标会话记忆（§4.2）。
    fn sync_conversation(
        &mut self,
        conversation_id: ConversationId,
        messages: &[Message],
        theme: &ThemeTokens,
    ) {
        if self.conversation != Some(conversation_id) {
            if let Some(previous) = self.conversation {
                self.memory.insert(
                    previous,
                    ConversationMemory {
                        anchor: self.anchor,
                        stick_bottom: self.stick_bottom,
                        loaded_start: self.loaded_start,
                    },
                );
                self.trim_memory();
            }
            self.conversation = Some(conversation_id);
            let memory = self.memory.get(&conversation_id).copied();
            self.reset(messages, theme, memory);
        } else if messages.len() > self.total {
            let added = messages.len() - self.total;
            // 真实模式：先检测「前插」（窗口开头多了更早消息），再按新增数量追加尾部。
            let prepended = if self.external_paging {
                self.prepend_count(messages)
            } else {
                0
            };
            if prepended > 0 {
                self.prepend_rows(messages, prepended, theme);
            }
            let appended = added.saturating_sub(prepended);
            if appended > 0 {
                self.append_rows(messages, theme);
            }
            self.total = messages.len();
            if !self.stick_bottom {
                self.missed = self
                    .missed
                    .saturating_add(u32::try_from(appended).unwrap_or(u32::MAX));
            }
        } else if messages.len() < self.total
            || (!self.keys.is_empty()
                && self.key_of_at(messages, self.loaded_start) != self.keys[0])
        {
            // 窗口变小、或同长度但首行身份变了（窗口被整体替换）→ 重建并贴底。
            self.reset(messages, theme, None);
        }
    }

    /// 重建行窗口（首帧 / 会话切换 / 宽高参数失效）。
    fn reset(
        &mut self,
        messages: &[Message],
        theme: &ThemeTokens,
        memory: Option<ConversationMemory>,
    ) {
        let len = messages.len();
        // 真实模式：app/worker 已按页维护窗口，列表渲染全部传入消息（不再自己截窗口）。
        let initial = if self.external_paging {
            len
        } else if self.perf_demo {
            PERF_INITIAL_ROWS
        } else {
            INITIAL_ROWS
        };
        let default_start = len.saturating_sub(initial);
        let start = if self.external_paging {
            0
        } else {
            memory.map_or(default_start, |saved| saved.loaded_start.min(len))
        };
        self.loaded_start = start;
        self.total = len;
        self.measured.clear();
        self.missed = 0;
        self.user_scrolled_up = false;
        self.program_offset = None;
        self.pending_width = None;
        self.last_offset = 0.0;
        self.index = HeightIndex::new();
        self.index
            .set_padding(theme.sizes.space_s, theme.sizes.space_s);
        self.keys.clear();
        self.slot_of_key.clear();
        let heights: Vec<f32> = messages[start..]
            .iter()
            .map(|message| estimate_row_height(theme, message, &self.params))
            .collect();
        self.index.push_back_heights(&heights);
        for (offset, _) in heights.iter().enumerate() {
            let key = self.key_of_at(messages, start + offset);
            self.keys.push(key);
            self.slot_of_key
                .insert(key, u32::try_from(offset).unwrap_or(u32::MAX));
        }
        self.refresh_first_row(messages);
        let restored = memory.filter(|saved| {
            saved
                .anchor
                .is_some_and(|anchor| self.slot_of_key.contains_key(&anchor.key))
        });
        self.anchor = restored.and_then(|saved| saved.anchor);
        self.stick_bottom = match restored {
            Some(saved) => saved.stick_bottom,
            None => true,
        };
        if self.stick_bottom {
            self.anchor = None;
        }
        self.has_layout = true;
    }

    /// 按新布局参数重建索引（保留锚点 key 与已加载窗口）。
    fn rebuild_rows(&mut self, messages: &[Message], theme: &ThemeTokens) {
        let anchor = self.anchor;
        let end = messages.len();
        let start = self.loaded_start.min(end);
        self.loaded_start = start;
        self.total = end;
        self.index = HeightIndex::new();
        self.index
            .set_padding(theme.sizes.space_s, theme.sizes.space_s);
        self.keys.clear();
        self.slot_of_key.clear();
        let heights: Vec<f32> = messages[start..]
            .iter()
            .map(|message| estimate_row_height(theme, message, &self.params))
            .collect();
        self.index.push_back_heights(&heights);
        for (offset, _) in heights.iter().enumerate() {
            let key = self.key_of_at(messages, start + offset);
            self.keys.push(key);
            self.slot_of_key
                .insert(key, u32::try_from(offset).unwrap_or(u32::MAX));
        }
        self.anchor = anchor.filter(|value| self.slot_of_key.contains_key(&value.key));
        self.refresh_first_row(messages);
    }

    /// 追加已到达的新消息行（贴底时下一帧跟随到底；阅读时只计未读提示）。
    fn append_rows(&mut self, messages: &[Message], theme: &ThemeTokens) {
        let start = self.loaded_start + self.keys.len();
        if start >= messages.len() {
            return;
        }
        let heights: Vec<f32> = messages[start..]
            .iter()
            .map(|message| estimate_row_height(theme, message, &self.params))
            .collect();
        let first_slot = self.index.push_back_heights(&heights);
        for (offset, _) in heights.iter().enumerate() {
            let key = self.key_of_at(messages, start + offset);
            self.keys.push(key);
            let slot = first_slot.saturating_add(u32::try_from(offset).unwrap_or(u32::MAX));
            self.slot_of_key.insert(key, slot);
        }
    }

    /// 顶部加载更早一页（**演示模式**本地内存分页；不发网络），前插后保持视口锚点（§4.5）。
    ///
    /// 真实模式的分页在 app/worker（[`Self::set_history_paging`] + [`ListRequests`]），
    /// 数据到达后走 [`Self::prepend_rows`]。
    fn load_earlier(&mut self, messages: &[Message], theme: &ThemeTokens, now: f64) {
        if self.loaded_start == 0 {
            return;
        }
        let page = if self.perf_demo {
            PERF_PAGE_ROWS
        } else {
            INITIAL_ROWS
        };
        let count = page.min(self.loaded_start);
        let new_start = self.loaded_start - count;
        if new_start == self.loaded_start {
            return;
        }
        self.insert_front_rows(messages, new_start, count, theme);
        self.loaded_start = new_start;
        self.refresh_first_row(messages);
        self.last_load_at = now;
    }

    /// 把窗口开头新增的 `count` 条**更早消息**插进行索引（真实模式前插入口）。
    ///
    /// 行 key 用 `seq`（前插后稳定），锚点按原 key 重新定位；下一帧
    /// [`Self::requested_offset`] 取一次性程序偏移，保持视口像素位置（S3 补偿）。
    fn prepend_rows(&mut self, messages: &[Message], count: usize, theme: &ThemeTokens) {
        let count = count.min(messages.len());
        if count == 0 {
            return;
        }
        self.insert_front_rows(messages, 0, count, theme);
        self.refresh_first_row(messages);
    }

    /// 前插窗口 `[start, start + count)` 区间（估算行高 + 行 key + 槽位重建 + 锚点补偿）。
    fn insert_front_rows(
        &mut self,
        messages: &[Message],
        start: usize,
        count: usize,
        theme: &ThemeTokens,
    ) {
        if count == 0 || start.saturating_add(count) > messages.len() {
            return;
        }
        let anchor = self.anchor;
        let heights: Vec<f32> = messages[start..start + count]
            .iter()
            .map(|message| estimate_row_height(theme, message, &self.params))
            .collect();
        self.index.insert_front_heights(&heights);
        let new_keys: Vec<RowKey> = (start..start + count)
            .map(|absolute| self.key_of_at(messages, absolute))
            .collect();
        self.keys.splice(0..0, new_keys);
        self.rebuild_slot_map();
        // 前插只改变上方高度：按锚点 key 重新求目标偏移，下一帧恢复原像素位置。
        if let Some(anchor) = anchor
            && let Some(offset) = self.anchor_offset(anchor)
        {
            self.program_offset = Some(offset);
        }
    }

    /// 检测窗口开头新增了多少条**更早**消息（真实模式；与 [`Self::first_row`] 比对）。
    ///
    /// 优先按行 key（真实模式 = `seq`，前插不变）在前缀里定位原首行；key 不可比时
    /// （乐观行/演示行的 key 含绝对位置）退化按 `messageId`/`clientMsgId` 定位。
    fn prepend_count(&self, messages: &[Message]) -> usize {
        let Some(first) = &self.first_row else {
            return 0;
        };
        let base = self.loaded_start;
        if messages.len() <= base {
            return 0;
        }
        for index in base..messages.len() {
            if self.key_of_at(messages, index) == first.key {
                return index - base;
            }
        }
        for (index, message) in messages.iter().enumerate().skip(base) {
            if matches_identity(message, first) {
                return index - base;
            }
        }
        0
    }

    /// 记录已加载窗口首行身份（前插检测 + 同长度窗口替换检测用）。
    fn refresh_first_row(&mut self, messages: &[Message]) {
        self.first_row = self
            .keys
            .first()
            .copied()
            .zip(messages.get(self.loaded_start))
            .map(|(key, message)| RowIdentity {
                key,
                message_id: message.message_id.clone(),
                client_msg_id: message.client_msg_id.clone(),
            });
    }

    /// 由 keys 重建 `RowKey → slot` 映射（前插/重建后 O(n)，不在滚动热路径）。
    fn rebuild_slot_map(&mut self) {
        self.slot_of_key.clear();
        for (slot, key) in self.keys.iter().enumerate() {
            self.slot_of_key
                .insert(*key, u32::try_from(slot).unwrap_or(u32::MAX));
        }
    }

    /// 顶部加载触发条件。
    ///
    /// - 演示模式（§4.4）：阅读态 + 距已加载最早一行 <2 屏 + 不在冷却期（旧行为）；
    /// - 真实模式（P2-D）：`has_more` 且无在途 + 距内容顶 <1.5 屏（不要求离开贴底：短窗口
    ///   内容不足一屏时也应继续前插补齐）。
    fn should_load_earlier(&self, viewport: Rect, now: f64) -> bool {
        let viewport_height = viewport.height().max(1.0);
        if self.external_paging {
            if self.history_loading {
                return false;
            }
            // 本地页照旧可自动补齐短窗口；远端回源（本地已耗尽）必须由真实上滑手势触发。
            let local_ready = self.history_has_more;
            let remote_ready = self.history_remote_older && self.user_scrolled_up;
            if !local_ready && !remote_ready {
                return false;
            }
            if now - self.last_load_at < LOAD_COOLDOWN_SECONDS {
                return false;
            }
            return viewport.min.y < HISTORY_LOAD_TRIGGER_SCREENS * viewport_height;
        }
        if self.loaded_start == 0 || self.stick_bottom {
            return false;
        }
        if now - self.last_load_at < LOAD_COOLDOWN_SECONDS {
            return false;
        }
        viewport.min.y < DEMO_LOAD_TRIGGER_SCREENS * viewport_height
    }

    /// 本帧滚动目标：一次性程序偏移 > 贴底 > 锚点 > 上一帧偏移。
    fn requested_offset(&mut self) -> f32 {
        if let Some(offset) = self.program_offset.take() {
            return offset.max(0.0);
        }
        if self.stick_bottom {
            let viewport_height = self.last_viewport_h.max(1.0);
            return (self.index.total_height() - viewport_height).max(0.0);
        }
        if let Some(anchor) = self.anchor
            && let Some(offset) = self.anchor_offset(anchor)
        {
            return offset.max(0.0);
        }
        self.last_offset.max(0.0)
    }

    /// 显式接管本帧滚轮：指针在列表矩形内（**含右侧滚动条 gutter**）即处理，
    /// 手动计算目标偏移并**消费** `smooth_scroll_delta.y`，避免 `ScrollArea` 二次滚动。
    ///
    /// 背景（修复「贴底后在滚动条 gutter 处滚轮上滚无效」）：egui 0.38 的 `ScrollArea`
    /// 自身会按 `rect_contains_pointer(outer_rect) && dragged_id().is_none()` 判滚轮，
    /// 但我们每帧用 `vertical_scroll_offset(requested)` 强制贴底；单帧平滑滚动量（鼠标
    /// 滚轮一档 ≈40pt 被 egui 平滑成逐帧 ≈13pt）远小于 [`STICK_THRESHOLD_PT`]，
    /// 于是「贴底判定」每帧把偏移吸回底部，滚轮看起来完全无效。
    ///
    /// 规则（§4.1/§4.2）：
    /// - 向上（`delta > 0`，内容下移 = 显示更早）：目标偏移减小；贴底时**立即**离开贴底，
    ///   不要求单帧 delta 超过阈值；
    /// - 向下（`delta < 0`）：目标偏移增大（夹取到估算底部），由
    ///   [`Self::reconcile_scroll`] 在阈值内恢复贴底；
    /// - 触摸板惯性：`smooth_scroll_delta` 逐帧衰减，逐帧按同一规则应用（行为不变）；
    /// - 已到该方向边界（顶部继续上滚 / 底部继续下滚）：不消费，交回外层滚动容器；
    /// - 程序滚动帧（回到底部 / 前插锚点补偿）：消费滚轮但让一次性程序偏移优先。
    ///
    /// 只消费纵向分量：内容区表格的横向滚动（`ScrollArea::horizontal`，D-12 无纵向嵌套滚动）
    /// 仍能拿到 `smooth_scroll_delta.x`。
    fn apply_wheel(
        &mut self,
        ui: &mut egui::Ui,
        requested: f32,
        programmatic: bool,
    ) -> (f32, WheelIntent) {
        // 指针必须在列表矩形内（悬浮滚动条不占布局宽度，gutter 也在矩形内）。
        if !ui.is_enabled() || !ui.rect_contains_pointer(ui.available_rect_before_wrap()) {
            return (requested, WheelIntent::Idle);
        }
        let delta = ui.input(|input| input.smooth_scroll_delta.y);
        if delta == 0.0 || !delta.is_finite() {
            return (requested, WheelIntent::Idle);
        }
        let max_scroll = (self.index.total_height() - self.last_viewport_h.max(1.0)).max(0.0);
        // 滚动偏移与滚轮 delta 反向：向上滚（delta>0）→ 偏移减小。
        let target = (requested - delta).clamp(0.0, max_scroll);
        if (target - requested).abs() < 0.01 {
            // 该方向已到边界：不消费（egui 会按需链给外层滚动容器）。
            return (requested, WheelIntent::Idle);
        }
        ui.input_mut(|input| input.smooth_scroll_delta.y = 0.0);
        if programmatic {
            return (requested, WheelIntent::Idle);
        }
        let intent = if delta > 0.0 {
            WheelIntent::Up
        } else {
            WheelIntent::Down
        };
        if intent == WheelIntent::Up && self.stick_bottom && target < max_scroll - 0.01 {
            // 任何幅度的上滚都立即离开贴底并记录锚点（§4.1「用户滚动」退出条件）。
            self.stick_bottom = false;
            self.anchor = self.anchor_at_offset(target);
        }
        (target, intent)
    }

    /// 滚动状态机（§4.1/§4.2）：用户主动滚动才切换贴底；测高修正不改状态，
    /// 并保留测量前锚点以保持阅读位置（§3.4 第 6 步）。
    ///
    /// 方向感知（滚轮修复）：
    /// - 贴底 + 用户上滚（含滚动条 gutter 处的小 delta）→ **立即**离开贴底；
    /// - 阅读态只在「用户向下滚/拖动到距底 ≤[`STICK_THRESHOLD_PT`]」时重新贴底；
    ///   空闲帧（测高修正 / 前插补偿）不抢回，避免「上滚一点就被吸回底部」。
    fn reconcile_scroll(
        &mut self,
        new_offset: f32,
        max_offset: f32,
        pre_anchor: Option<Anchor>,
        user_input: bool,
        wheel: WheelIntent,
    ) {
        let distance_from_bottom = (max_offset - new_offset).max(0.0);
        // 视口相对上一帧是否上移（滚动条向上拖动时也用于阻止重新贴底）。
        let moved_up = new_offset < self.last_offset - 0.01;
        if user_input && moved_up {
            self.user_scrolled_up = true;
        }
        let mut stick = self.stick_bottom;
        if stick {
            // 用户主动上滚（或拖动超过阈值）才离开贴底；程序测高修正不打断贴底。
            if user_input && (wheel == WheelIntent::Up || distance_from_bottom > STICK_THRESHOLD_PT)
            {
                stick = false;
            }
        } else if user_input && !moved_up && distance_from_bottom <= STICK_THRESHOLD_PT {
            // 滚回底部阈值内 → 重新贴底（§4.1）。
            stick = true;
        }
        self.stick_bottom = stick;
        if stick {
            self.anchor = None;
            self.missed = 0;
        } else if user_input {
            self.anchor = self
                .anchor_at_offset(new_offset)
                .or(pre_anchor)
                .or(self.anchor);
        } else {
            // 非用户滚动：保留测量前锚点，下一帧按新索引校正到原像素位置。
            self.anchor = pre_anchor
                .or_else(|| self.anchor_at_offset(new_offset))
                .or(self.anchor);
        }
        self.last_offset = new_offset;
    }

    /// 由全局偏移求锚点（行 key + 行内偏移）。
    fn anchor_at_offset(&self, offset: f32) -> Option<Anchor> {
        let hit = self.index.slot_at(offset)?;
        let key = *self.keys.get(usize::try_from(hit.slot).ok()?)?;
        Some(Anchor {
            key,
            offset_in_row: hit.offset_in_slot,
        })
    }

    /// 由锚点求目标滚动偏移（锚点行顶部 + 行内偏移）。
    fn anchor_offset(&self, anchor: Anchor) -> Option<f32> {
        let slot = *self.slot_of_key.get(&anchor.key)?;
        let top = self.index.top_of(slot)?;
        Some(top + anchor.offset_in_row)
    }

    /// 可见区间（含 ±1.5 屏 overscan）；空索引返回 `(0, 0)`，调用方需先判空。
    fn visible_range(&self, viewport: Rect) -> (usize, usize) {
        let len = self.index.len();
        if len == 0 {
            return (0, 0);
        }
        let viewport_height = viewport.height().max(1.0);
        let low = viewport.min.y - OVERSCAN_SCREENS * viewport_height;
        let high = viewport.max.y + OVERSCAN_SCREENS * viewport_height;
        let first = self.index.slot_at(low).map_or(0, |hit| hit.slot as usize);
        let last = self
            .index
            .slot_at(high)
            .map_or(len - 1, |hit| hit.slot as usize);
        (first.min(len - 1), last.min(len - 1))
    }

    /// 测量可见行（预算内）：S3 行高回写 + 内容签名记录（D-10/S3）。
    ///
    /// 每行先 `measure_row`（U3 富内容在 `ui/rich`，S1 语义），再经 [`HeightSink::on_height_changed`]
    /// 回写 `HeightIndex`（epoch 不一致由 sink 丢弃，D-05）；本帧不改滚动/锚点，由 `reconcile_scroll` 补偿。
    fn measure_visible(
        &mut self,
        ui: &egui::Ui,
        messages: &[Message],
        theme: &ThemeTokens,
        first: usize,
        last: usize,
    ) -> usize {
        let started = Instant::now();
        let mut pending: Vec<(RowKey, ContentHeight, ContentSig)> = Vec::new();
        for slot in first..=last {
            if !pending.is_empty() && started.elapsed() >= MEASURE_BUDGET {
                break;
            }
            let Some(key) = self.keys.get(slot).copied() else {
                break;
            };
            let Some(message) = messages.get(self.loaded_start + slot) else {
                break;
            };
            let signature = content_sig(message);
            if self.measured.get(&key) == Some(&signature) {
                continue;
            }
            let content = measure_row(ui.painter(), theme, message, &self.params);
            pending.push((key, content, signature));
        }
        if pending.is_empty() {
            return 0;
        }
        let epoch = self.epoch;
        let measured = pending.len();
        for (key, content, signature) in pending {
            self.on_height_changed(key, content, epoch);
            self.measured.insert(key, signature);
        }
        measured
    }

    /// 绘制可见 ± overscan 的行（富内容行需要可变 `Ui`：复制按钮/表格横滚）。
    fn paint_rows(
        &self,
        ui: &mut egui::Ui,
        messages: &[Message],
        theme: &ThemeTokens,
        content_rect: Rect,
        first: usize,
        last: usize,
    ) -> Option<measure::RowInteraction> {
        let mut interaction = None;
        for slot in first..=last {
            let Some(top) = self.index.top_of(u32::try_from(slot).unwrap_or(u32::MAX)) else {
                break;
            };
            let Some(height) = self.index.height(u32::try_from(slot).unwrap_or(u32::MAX)) else {
                break;
            };
            let Some(message) = messages.get(self.loaded_start + slot) else {
                break;
            };
            let row_rect = Rect::from_min_size(
                egui::pos2(content_rect.left(), content_rect.top() + top),
                egui::vec2(content_rect.width(), height),
            );
            let highlighted = self.highlight_seq == Some(message.seq);
            if let Some(action) = paint_row(
                ui,
                theme,
                message,
                row_rect,
                &self.params,
                self.allow_quote,
                self.allow_quote_jump,
                highlighted,
            ) {
                interaction = Some(action);
            }
        }
        interaction
    }

    /// 覆盖层：左下 HUD（虚拟化/性能指标）与「回到底部 / N 条新消息」按钮（§4.3/§8.3）。
    fn paint_overlays(&mut self, ui: &mut egui::Ui, inner_rect: Rect, theme: &ThemeTokens) {
        let sizes = theme.sizes;
        let colors = theme.colors;
        let diagnostics = self.diagnostics;
        let painter = ui.painter().clone();
        let mut button_center_y =
            inner_rect.bottom() - sizes.space_s - sizes.control_button_height / 2.0;

        if self.show_diagnostics {
            let loaded_hint = diagnostics.history_hint;
            let visible_hint = if diagnostics.last_visible >= diagnostics.first_visible {
                format!(
                    "可见 {}–{}",
                    diagnostics.first_visible.saturating_add(1),
                    diagnostics.last_visible.saturating_add(1)
                )
            } else {
                "可见 0".to_owned()
            };
            let line_one = format!(
                "U2 虚拟列表 · 已加载 {}/{}（{}）· {}",
                diagnostics.loaded, diagnostics.total_messages, loaded_hint, visible_hint,
            );
            let line_two = format!(
                "实测 {} / 估算 {} · epoch {} · 偏移 {:.0}/{:.0} · 总高 {:.0} · 本帧测 {} · {:.2} ms",
                diagnostics.measured,
                diagnostics.estimated,
                diagnostics.epoch,
                diagnostics.offset,
                diagnostics.max_offset,
                diagnostics.total_height,
                diagnostics.measured_this_frame,
                diagnostics.frame_ms
            );
            let stats = crate::ui::rich::cache_stats();
            let line_three = format!(
                "U3 富内容 · 模型 {} / 布局 {} · {:.1} KB · 命中 {}/{} · 解析 {} 次",
                stats.model_entries,
                stats.layout_entries,
                stats.bytes as f64 / 1024.0,
                stats.hits,
                stats.hits + stats.misses,
                stats.parses,
            );
            let font_id = egui::FontId::proportional(theme.font_small());
            let galley_one = painter.layout_no_wrap(line_one, font_id.clone(), colors.muted);
            let galley_two = painter.layout_no_wrap(line_two, font_id.clone(), colors.muted);
            let galley_three = painter.layout_no_wrap(line_three, font_id, colors.muted);
            let padding = egui::vec2(sizes.space_s, sizes.space_xs);
            let hud_size = egui::vec2(
                galley_one
                    .size()
                    .x
                    .max(galley_two.size().x)
                    .max(galley_three.size().x)
                    + padding.x * 2.0,
                galley_one.size().y + galley_two.size().y + galley_three.size().y + padding.y * 2.0,
            );
            let hud_rect = Rect::from_min_size(
                egui::pos2(
                    inner_rect.left() + sizes.space_s,
                    inner_rect.bottom() - sizes.space_s - hud_size.y,
                ),
                hud_size,
            );
            painter.rect_filled(hud_rect, sizes.radius_s as u8, colors.panel_alt);
            let text_origin = hud_rect.min + padding;
            painter.galley(text_origin, galley_one.clone(), colors.muted);
            painter.galley(
                text_origin + egui::vec2(0.0, galley_one.size().y),
                galley_two.clone(),
                colors.muted,
            );
            painter.galley(
                text_origin + egui::vec2(0.0, galley_one.size().y + galley_two.size().y),
                galley_three,
                colors.muted,
            );
            button_center_y = hud_rect.top() - theme.hud_button_offset_y();
        }

        // 「回到底部 / N 条新消息」：只在阅读态显示（距底 >1 屏或有新消息）。
        let distance_from_bottom = (diagnostics.max_offset - diagnostics.offset).max(0.0);
        let show_button = !diagnostics.stick_bottom
            && (diagnostics.missed > 0 || distance_from_bottom > inner_rect.height());
        if !show_button {
            return;
        }
        let label = if diagnostics.missed > 0 {
            format!("↓ {} 条新消息", diagnostics.missed)
        } else {
            "↓ 回到底部".to_owned()
        };
        let button_width = theme.hud_button_width();
        let button_rect = Rect::from_center_size(
            egui::pos2(inner_rect.center().x, button_center_y),
            egui::vec2(button_width, sizes.control_button_height),
        );
        let button = buttons::button(theme, ButtonKind::Primary, ButtonSize::Regular, label)
            .min_size(egui::vec2(button_width, sizes.control_button_height));
        if ui.put(button_rect, button).clicked() {
            self.stick_bottom = true;
            self.anchor = None;
            self.missed = 0;
            self.program_offset = Some((self.index.total_height() - inner_rect.height()).max(0.0));
            ui.ctx().request_repaint();
        }
    }

    /// 行 key（S4），按**消息**而非绝对位置取：
    ///
    /// - 演示模式：`Settled(1 基位置)`（与 P2-1 冻结行为一致，内存窗口分页）；
    /// - 真实模式：已结算行 `Settled(服务端 seq)`（上滑前插后仍稳定，锚点可恢复）；
    ///   `seq = 0` 的乐观行 `Pending(1 基绝对位置)`（结算后该行变 `Settled`，D-04 迁移）。
    ///
    /// 绝对位置在同一窗口内单调，`Pending` 与 `Settled` 分属两个变体，不会串 key。
    fn key_of_at(&self, messages: &[Message], absolute_index: usize) -> RowKey {
        let conversation_id = self.conversation.unwrap_or_default();
        let seq = if self.external_paging {
            match messages.get(absolute_index).map(|message| message.seq) {
                Some(seq) if seq > 0 => RowSeq::Settled(u64::try_from(seq).unwrap_or(1)),
                _ => RowSeq::Pending(
                    u32::try_from(absolute_index)
                        .unwrap_or(u32::MAX)
                        .saturating_add(1),
                ),
            }
        } else {
            RowSeq::Settled(absolute_index as u64 + 1)
        };
        RowKey {
            conversation_id,
            seq,
        }
    }

    fn trim_memory(&mut self) {
        while self.memory.len() > MAX_CONVERSATION_MEMORY {
            let oldest = self.memory.keys().next().copied();
            match oldest {
                Some(key) => {
                    self.memory.remove(&key);
                }
                None => break,
            }
        }
    }
}

/// 同一消息判定：`messageId` 优先，退化 `clientMsgId`（两者都缺 → 只按行 key 判定）。
fn matches_identity(message: &Message, identity: &RowIdentity) -> bool {
    match (
        message.message_id.as_deref(),
        identity.message_id.as_deref(),
    ) {
        (Some(left), Some(right)) => return left == right,
        (None, None) => {}
        _ => return false,
    }
    match (
        message.client_msg_id.as_deref(),
        identity.client_msg_id.as_deref(),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

impl HeightSink for ChatListState {
    /// S3 入口：epoch 不一致直接丢弃（不补偿、不写缓存，D-05）；一致则写回行高。
    ///
    /// P2-1 的内容签名校验由 U3 在回调前完成（U3 未落地）；真实异步测量回写的
    /// 帧首 drain 队列随 U3 在 P2-2 接入，本入口语义已冻结。
    fn on_height_changed(
        &mut self,
        key: RowKey,
        content_height: ContentHeight,
        layout_epoch: LayoutEpoch,
    ) {
        if layout_epoch != self.epoch || self.conversation != Some(key.conversation_id) {
            return;
        }
        let Some(slot) = self.slot_of_key.get(&key).copied() else {
            return;
        };
        let height = row_height_raw(content_height.height, self.row_shell_padding_y);
        let _ = self.index.set_height(slot, height);
    }
}

/// 行高 = 内容高 + 2 × `row.shell.padding_y`（D-01，U2 加）。
fn row_height_raw(content_height: f32, shell_padding_y: f32) -> f32 {
    content_height.max(0.0) + 2.0 * shell_padding_y
}

/// 可用宽桶（`P2-冻结清单` §7.1/§7.3）：
/// `raw = 列宽 − 2×row.shell.padding_x − avatar.size − row.shell.gap_x − 2×bubble.padding_x`，
/// floor 到 8px 桶后夹取 [96, 4096]。
#[must_use]
pub fn avail_width_bucket(column_width: f32, theme: &ThemeTokens) -> u32 {
    let sizes = theme.sizes;
    let raw = column_width
        - 2.0 * sizes.row_shell_padding_x
        - sizes.avatar_size
        - sizes.row_shell_gap_x
        - 2.0 * sizes.bubble_padding_x;
    let floored = if raw.is_finite() {
        (raw / 8.0).floor() * 8.0
    } else {
        0.0
    };
    let clamped = floored.clamp(96.0, 4096.0);
    clamped.round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::{DeliveryState, MediaPlaceholder, Role};

    fn theme() -> ThemeTokens {
        ThemeTokens::dark()
    }

    fn params(theme: &ThemeTokens, column_width: f32) -> LayoutParams {
        LayoutParams {
            avail_width: avail_width_bucket(column_width, theme),
            font_scale: FontScale::from_ratio(theme.font_scale),
            dpr: DprBucket::D100,
            rich_text: false,
        }
    }

    fn message(text: &str) -> Message {
        Message {
            role: Role::Agent,
            author: "Pod 助手".to_owned(),
            at: "10:00".to_owned(),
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

    fn sample_messages(count: usize) -> Vec<Message> {
        (0..count)
            .map(|index| message(&format!("第 {index} 条演示消息")))
            .collect()
    }

    /// 真实模式消息：`seq > 0` + `messageId`（行 key = `Settled(seq)`）。
    fn real_message(seq: i64) -> Message {
        let mut message = message(&format!("第 {seq} 条真实消息"));
        message.seq = seq;
        message.message_id = Some(format!("m{seq}"));
        message
    }

    fn real_window(from: i64, to: i64) -> Vec<Message> {
        (from..=to).map(real_message).collect()
    }

    /// 真实模式列表状态（外部数据源分页）：渲染全部传入消息，`loaded_start` 恒 0。
    fn external_state_with(theme: &ThemeTokens, messages: &[Message]) -> ChatListState {
        let mut state = ChatListState::new(false);
        state.params = params(theme, 600.0);
        state.row_shell_padding_y = theme.sizes.row_shell_padding_y;
        state.has_layout = true;
        state.conversation = Some(1);
        state.set_history_paging(true, true, false);
        state.reset(messages, theme, None);
        state
    }

    fn state_with(theme: &ThemeTokens, messages: &[Message], perf_demo: bool) -> ChatListState {
        let mut state = ChatListState::new(perf_demo);
        state.params = params(theme, 600.0);
        state.row_shell_padding_y = theme.sizes.row_shell_padding_y;
        state.has_layout = true;
        state.conversation = Some(1);
        state.reset(messages, theme, None);
        state
    }

    #[test]
    fn width_bucket_matches_frozen_formula() {
        let theme = theme();
        // raw = 600 - 16 - 32 - 8 - 20 = 524 → floor8 = 520。
        assert_eq!(avail_width_bucket(600.0, &theme), 520);
        // 下限/上限夹取。
        assert_eq!(avail_width_bucket(100.0, &theme), 96);
        assert_eq!(avail_width_bucket(5000.0, &theme), 4096);
        assert_eq!(avail_width_bucket(f32::NAN, &theme), 96);
    }

    #[test]
    fn params_for_width_enables_rich_agent_rendering() {
        let theme = theme();
        let params = ChatListState::params_for_width(600.0, &theme, 1.0);
        assert!(
            params.rich_text,
            "U3 富内容默认开启（user/system 由分派层保持纯文本，见 measure::layout_row）"
        );
        assert_eq!(params.avail_width, 520);
    }

    #[test]
    fn font_scale_and_dpr_quantization() {
        assert_eq!(FontScale::from_ratio(1.0), FontScale::IDENTITY);
        assert_eq!(FontScale::from_ratio(1.05), FontScale::IDENTITY);
        assert_eq!(FontScale::from_ratio(1.0625).as_ratio(), 1.125); // 8.5 档四舍五入
        assert_eq!(FontScale::from_ratio(1.125).as_ratio(), 1.125);
        assert_eq!(FontScale::from_ratio(0.1).as_ratio(), 0.5);
        assert_eq!(FontScale::from_ratio(9.0).as_ratio(), 3.0);
        assert_eq!(DprBucket::from_ppp(1.0), DprBucket::D100);
        assert_eq!(DprBucket::from_ppp(1.1), DprBucket::D100);
        assert_eq!(DprBucket::from_ppp(1.13), DprBucket::D125);
        assert_eq!(DprBucket::from_ppp(1.125), DprBucket::D100); // 平票取较小档
        assert_eq!(DprBucket::from_ppp(0.5), DprBucket::D100);
        assert_eq!(DprBucket::from_ppp(3.0), DprBucket::D200);
    }

    #[test]
    fn reset_builds_estimated_window() {
        let theme = theme();
        let messages = sample_messages(10);
        let state = state_with(&theme, &messages, false);
        assert_eq!(state.loaded_start, 0);
        assert_eq!(state.total, 10);
        assert_eq!(state.keys.len(), 10);
        assert_eq!(state.index.len(), 10);
        assert!(state.stick_bottom);
        assert_eq!(state.index.stats().estimated, 10);
        // key 是 (conversation_id, seq)，seq 为 1 基位置。
        assert_eq!(
            state.keys[0],
            RowKey {
                conversation_id: 1,
                seq: RowSeq::Settled(1)
            }
        );
        assert_eq!(state.slot_of_key.get(&state.keys[9]), Some(&9));
    }

    #[test]
    fn visible_range_clamps_to_loaded_window() {
        let theme = theme();
        let messages = sample_messages(100);
        let state = state_with(&theme, &messages, false);
        let viewport = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 200.0));
        let (first, last) = state.visible_range(viewport);
        assert_eq!(first, 0);
        assert!(last >= 5, "应覆盖 overscan，last={last}");
        // 滚到底：范围仍然夹取在 [0, len-1]。
        let bottom = state.index.total_height() - 200.0;
        let viewport = Rect::from_min_size(egui::pos2(0.0, bottom), egui::vec2(600.0, 200.0));
        let (first, last) = state.visible_range(viewport);
        assert!(last < state.keys.len());
        assert!(first > 0);
    }

    #[test]
    fn anchor_offset_survives_front_insert() {
        let theme = theme();
        let messages = sample_messages(20);
        let mut state = state_with(&theme, &messages, true);
        // 模拟已上滑加载了一页：窗口从第 10 条开始。
        state.loaded_start = 10;
        state.total = 20;
        let key_at = |index: usize| RowKey {
            conversation_id: 1,
            seq: RowSeq::Settled(index as u64 + 1),
        };
        state.keys = (10..20).map(key_at).collect();
        state.slot_of_key.clear();
        for (slot, key) in state.keys.iter().enumerate() {
            state.slot_of_key.insert(*key, slot as u32);
        }
        state.index = HeightIndex::new();
        state
            .index
            .set_padding(theme.sizes.space_s, theme.sizes.space_s);
        let heights = vec![40.0f32; 10];
        state.index.push_back_heights(&heights);
        assert!(state.index.set_height(2, 90.0));

        // 前插一页（10 条）的估算高度（逐行，取自同一估算接口）。
        let inserted: f32 = (0..10)
            .map(|index| estimate_row_height(&theme, &messages[index], &state.params))
            .sum();

        // 锚点 = 第 12 条（slot 2）内部 7pt。
        let anchor = Anchor {
            key: state.keys[2],
            offset_in_row: 7.0,
        };
        let before = state.anchor_offset(anchor).unwrap();
        state.anchor = Some(anchor);

        // 前插后：锚点 key 不变，绝对偏移 = before + 前插行高之和（视口像素位置保持）。
        state.load_earlier(&messages, &theme, 1.0);
        assert_eq!(state.loaded_start, 0);
        assert_eq!(state.keys.len(), 20);
        assert_eq!(state.index.len(), 20);
        let after = state.program_offset.expect("前插后应写入一次性程序偏移");
        approx(after, before + inserted);
        // 锚点 key 的 slot 迁移到 12。
        assert_eq!(state.slot_of_key.get(&anchor.key), Some(&12));
        let top = state.index.top_of(12).unwrap();
        approx(top, theme.sizes.space_s + inserted + 40.0 + 40.0);
        // 已测行缓存不因前插失效。
        assert!(state.measured.is_empty());
    }

    #[test]
    fn load_earlier_exhausts_at_zero() {
        let theme = theme();
        let messages = sample_messages(20);
        let mut state = state_with(&theme, &messages, true);
        state.loaded_start = 0;
        assert!(!state.should_load_earlier(
            Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 200.0)),
            10.0
        ));
        state.load_earlier(&messages, &theme, 10.0);
        assert_eq!(state.loaded_start, 0);
        assert_eq!(state.index.len(), 20);
    }

    #[test]
    fn requested_offset_sticks_to_bottom() {
        let theme = theme();
        let messages = sample_messages(100);
        let mut state = state_with(&theme, &messages, false);
        state.last_viewport_h = 200.0;
        let total = state.index.total_height();
        approx(state.requested_offset(), (total - 200.0).max(0.0));
        // 关闭贴底后改用锚点。
        state.stick_bottom = false;
        state.anchor = Some(Anchor {
            key: state.keys[3],
            offset_in_row: 5.0,
        });
        let anchor_offset = state.anchor_offset(state.anchor.unwrap()).unwrap();
        approx(state.requested_offset(), anchor_offset);
    }

    #[test]
    fn reconcile_keeps_stick_on_measurement_change() {
        let theme = theme();
        let messages = sample_messages(100);
        let mut state = state_with(&theme, &messages, false);
        state.last_offset = 100.0;
        // 贴底、用户没有输入：即便测高后距底变远也保持贴底。
        state.reconcile_scroll(100.0, 500.0, None, false, WheelIntent::Idle);
        assert!(state.stick_bottom);
        // 用户主动上滚超过阈值 → 离开贴底并记录锚点（目标偏移落在第 3 行内部 3pt）。
        let target = state.index.top_of(2).unwrap() + 3.0;
        state.reconcile_scroll(
            target,
            500.0,
            Some(Anchor {
                key: state.keys[2],
                offset_in_row: 3.0,
            }),
            true,
            WheelIntent::Up,
        );
        assert!(!state.stick_bottom);
        assert_eq!(state.anchor.map(|anchor| anchor.key), Some(state.keys[2]));
        // 阅读时新消息计数在贴底恢复后清零。
        state.missed = 3;
        state.reconcile_scroll(500.0, 500.0, None, true, WheelIntent::Down);
        assert!(state.stick_bottom);
        assert_eq!(state.missed, 0);
    }

    #[test]
    fn append_rows_updates_index_and_missed() {
        let theme = theme();
        let mut messages = sample_messages(5);
        let mut state = state_with(&theme, &messages, false);
        state.stick_bottom = false;
        messages.push(message("新消息一"));
        messages.push(message("新消息二"));
        state.sync_conversation(1, &messages, &theme);
        assert_eq!(state.total, 7);
        assert_eq!(state.keys.len(), 7);
        assert_eq!(state.index.len(), 7);
        assert_eq!(state.missed, 2);
        // 贴底时不累计未读。
        state.stick_bottom = true;
        state.missed = 0;
        messages.push(message("新消息三"));
        state.sync_conversation(1, &messages, &theme);
        assert_eq!(state.missed, 0);
    }

    #[test]
    fn conversation_switch_remembers_anchor() {
        let theme = theme();
        let messages_a = sample_messages(10);
        let messages_b = sample_messages(3);
        let mut state = state_with(&theme, &messages_a, false);
        state.stick_bottom = false;
        let anchor = Anchor {
            key: state.keys[4],
            offset_in_row: 6.0,
        };
        state.anchor = Some(anchor);
        // 切到会话 2（重建），再切回：锚点应恢复。
        let mut state2 = state;
        state2.sync_conversation(2, &messages_b, &theme);
        assert_eq!(state2.conversation, Some(2));
        assert!(state2.stick_bottom);
        state2.sync_conversation(1, &messages_a, &theme);
        assert_eq!(state2.conversation, Some(1));
        assert_eq!(state2.anchor.map(|value| value.key), Some(anchor.key));
        approx(
            state2.anchor.map(|value| value.offset_in_row).unwrap(),
            anchor.offset_in_row,
        );
    }

    #[test]
    fn height_sink_drops_stale_epoch() {
        let theme = theme();
        let messages = sample_messages(5);
        let mut state = state_with(&theme, &messages, false);
        let key = state.keys[0];
        let before = state.index.height(0).unwrap();
        let epoch = state.epoch;
        // 陈旧 epoch → 丢弃。
        state.on_height_changed(
            key,
            ContentHeight {
                height: 500.0,
                baseline: None,
            },
            LayoutEpoch(epoch.0 + 1),
        );
        approx(state.index.height(0).unwrap(), before);
        // 当前 epoch → 写回（内容高 + 2 × shell padding）。
        state.on_height_changed(
            key,
            ContentHeight {
                height: 500.0,
                baseline: None,
            },
            epoch,
        );
        approx(
            state.index.height(0).unwrap(),
            500.0 + 2.0 * theme.sizes.row_shell_padding_y,
        );
    }

    #[test]
    fn epoch_bump_clears_measured_cache() {
        let theme = theme();
        let messages = sample_messages(10);
        let mut state = state_with(&theme, &messages, false);
        let key = state.keys[0];
        state.measured.insert(key, ContentSig(7));
        let epoch = state.epoch;
        state.bump_epoch(&messages, &theme);
        assert_eq!(state.epoch.0, epoch.0 + 1);
        assert!(state.measured.is_empty());
        assert_eq!(state.index.len(), 10);
        // 锚点在 epoch 变化后仍按 key 保留。
        assert_eq!(state.keys[0], key);
    }

    /// 字号档变化（`desktop/10` §3.9.2 验收）：`LayoutEpoch` 恰 +1、实测缓存全清、
    /// 估算总高变大（按新字号重建 `HeightIndex`），锚点行 key 不变（锚点补偿基础）。
    #[test]
    fn font_scale_change_bumps_epoch_once_and_keeps_anchor_key() {
        let theme = theme();
        let messages = sample_messages(40);
        let mut state = state_with(&theme, &messages, false);
        state.last_viewport_h = 400.0;
        state.stick_bottom = false;
        let anchor = state.anchor_at_offset(300.0).expect("索引内应有锚点行");
        state.anchor = Some(anchor);
        assert_eq!(state.params.font_scale, FontScale::IDENTITY);

        let epoch_before = state.epoch.0;
        let total_before = state.index.total_height();
        let theme_large = ThemeTokens::with_font_scale(1.25);
        let large_params = params(&theme_large, 600.0);
        assert_ne!(large_params.font_scale, FontScale::IDENTITY);
        state.commit_layout(large_params, &messages, &theme_large, 10.0);

        assert_eq!(state.epoch.0, epoch_before + 1, "字号档变化恰 bump 一次");
        assert!(state.measured.is_empty(), "实测缓存必须全清（S6）");
        assert_eq!(
            state.index.len(),
            messages.len(),
            "HeightIndex 按新参数重建"
        );
        assert_eq!(state.keys.len(), messages.len());
        assert!(
            state.index.total_height() > total_before,
            "125% 档估算总高应变大：{} vs {total_before}",
            state.index.total_height()
        );
        // 锚点：key 不随字号变化（`seq` 身份稳定），仍能解出偏移（补偿可用）。
        assert_eq!(state.anchor.expect("锚点保留").key, anchor.key);
        assert!(state.anchor_offset(anchor).is_some());
        // 同参数再提交不重复 bump（去抖/幂等）。
        state.commit_layout(large_params, &messages, &theme_large, 11.0);
        assert_eq!(state.epoch.0, epoch_before + 1);
    }

    #[test]
    fn perf_demo_restores_earlier_window() {
        let theme = theme();
        let messages = sample_messages(3000);
        let mut state = ChatListState::new(true);
        state.params = params(&theme, 600.0);
        state.row_shell_padding_y = theme.sizes.row_shell_padding_y;
        state.has_layout = true;
        state.conversation = Some(1);
        state.reset(&messages, &theme, None);
        // 性能演示：初始只加载最新 500 条。
        assert_eq!(state.loaded_start, 2500);
        assert_eq!(state.index.len(), 500);
        // 恢复记忆里的更早窗口。
        let memory = ConversationMemory {
            anchor: None,
            stick_bottom: true,
            loaded_start: 1000,
        };
        state.reset(&messages, &theme, Some(memory));
        assert_eq!(state.loaded_start, 1000);
        assert_eq!(state.index.len(), 2000);
    }

    fn approx(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() <= 1e-2,
            "实际 {actual}，期望 {expected}"
        );
    }

    #[test]
    fn media_placeholder_reserved_height_in_estimate() {
        let theme = theme();
        let messages = sample_messages(3);
        let state = state_with(&theme, &messages, false);
        let mut image = message("图片");
        image.media = Some(MediaPlaceholder::Image);
        let with_media = estimate_row_height(&theme, &image, &state.params);
        let plain = estimate_row_height(&theme, &message("图片"), &state.params);
        assert!(with_media > plain + MediaPlaceholder::Image.reserved_height());
    }

    /// 顶部加载更早消息的触发条件（§4.4）：阅读态 + 距顶 <2 屏 + 非冷却。
    #[test]
    fn load_earlier_trigger_conditions() {
        let theme = theme();
        let messages = sample_messages(3000);
        let mut state = ChatListState::new(true);
        state.params = params(&theme, 600.0);
        state.row_shell_padding_y = theme.sizes.row_shell_padding_y;
        state.has_layout = true;
        state.conversation = Some(1);
        state.reset(&messages, &theme, None);
        assert!(state.loaded_start > 0, "性能演示初始只加载最新一页");
        let near_top = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 480.0));
        state.stick_bottom = false;
        state.last_load_at = 0.0;
        assert!(
            state.should_load_earlier(near_top, 10.0),
            "阅读态距顶 <2 屏应触发"
        );
        // 贴底不触发（打开会话/回到底部时不做分页）。
        state.stick_bottom = true;
        assert!(!state.should_load_earlier(near_top, 10.0));
        // 视口距顶超过 2 屏不触发。
        state.stick_bottom = false;
        let far_from_top = Rect::from_min_size(egui::pos2(0.0, 2000.0), egui::vec2(600.0, 480.0));
        assert!(!state.should_load_earlier(far_from_top, 10.0));
        // 冷却期内不重复触发。
        state.last_load_at = 9.95;
        assert!(!state.should_load_earlier(near_top, 10.0));
    }

    /// 无头帧渲染 U3 富内容（agent 消息）：表格横滚/代码复制按钮/公式回填都不 panic。
    #[test]
    fn show_rich_agent_message_headless_frames() {
        let theme = theme();
        let rich = "# 标题\n\n| 能力 | 状态 |\n|:---|---:|\n| 表格 | ✅ |\n\n```rust\nfn main() {}\n```\n\n行内公式 $E=mc^2$，块级：\n\n$$\\frac{a}{b}$$\n\n> 引用块\n\n- 列表项\n";
        let messages = vec![
            message(rich),
            Message {
                role: Role::User,
                author: "我".to_owned(),
                at: "10:01".to_owned(),
                text: "user 消息保持纯文本（**不解析**）".to_owned(),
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
            },
        ];
        let mut state = ChatListState::new(false);
        // 基线采集时诊断浮层默认常显；现在默认关闭，此测试显式开启以保持同一绘制集合。
        state.set_show_diagnostics(true);
        state.params = LayoutParams {
            rich_text: true,
            ..params(&theme, 600.0)
        };
        state.row_shell_padding_y = theme.sizes.row_shell_padding_y;
        state.has_layout = true;
        state.conversation = Some(1);
        state.reset(&messages, &theme, None);
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(600.0, 480.0),
            )),
            ..Default::default()
        };
        for _ in 0..3 {
            let output = ctx.run_ui(input(), |ui| {
                let _ = state.show(ui, 1, &messages, &theme);
            });
            output.drop_without_applying_deltas();
        }
        let stats = state.index.stats();
        assert!(stats.measured > 0, "富内容行应在帧内被同步测量");
        assert!(state.stick_bottom);
        let cache = crate::ui::rich::cache_stats();
        assert!(cache.layout_entries > 0, "富内容布局应进入 U3 缓存");
        assert!(cache.parses > 0);
    }

    /// 附件批次（task-89）：可见行内的图片附件排队下载；就绪后内容签名变化 → 下一帧重测 →
    /// `HeightIndex` 行高按实际比例回写（S3 `on_height_changed` 语义，全链路无头验证）。
    #[test]
    fn show_headless_image_attachment_remeasures_after_ready() {
        use crate::attachments;
        use crate::demo::AttachmentView;

        const IMAGE_ID: &str = "0123456789abcdef0123456789abcdef";
        attachments::reset();
        let theme = theme();
        let mut with_image = message("看大图");
        with_image.attachments = vec![AttachmentView::new(
            IMAGE_ID,
            "image/png",
            "截图.png",
            2048,
            None,
        )];
        let messages = vec![with_image];
        let mut state = ChatListState::new(false);
        state.params = params(&theme, 600.0);
        state.row_shell_padding_y = theme.sizes.row_shell_padding_y;
        state.has_layout = true;
        state.conversation = Some(1);
        state.reset(&messages, &theme, None);
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(600.0, 480.0),
            )),
            ..Default::default()
        };
        for _ in 0..2 {
            let output = ctx.run_ui(input(), |ui| {
                let _ = state.show(ui, 1, &messages, &theme);
            });
            output.drop_without_applying_deltas();
        }
        let height_pending = state.index.height(0).expect("行高应已写入索引");
        // 进入视口的图片只排队一次（后续帧状态 Pending，不重复入队）。
        let actions = attachments::drain_actions();
        assert_eq!(actions.len(), 1, "应恰好排队一次图片下载：{actions:?}");
        assert_eq!(
            attachments::state_of(IMAGE_ID),
            attachments::LoadState::Pending
        );
        // 模拟 worker 解码 + 帧首纹理上传完成（800×1200 竖图 → 显示 320×480）。
        attachments::mark_ready_for_test(IMAGE_ID, 800, 1200);
        for _ in 0..2 {
            let output = ctx.run_ui(input(), |ui| {
                let _ = state.show(ui, 1, &messages, &theme);
            });
            output.drop_without_applying_deltas();
        }
        let height_ready = state.index.height(0).expect("行高应已写入索引");
        assert!(
            height_ready > height_pending,
            "图片就绪后行高应回写变大：{height_ready} vs {height_pending}"
        );
        assert!(
            attachments::drain_actions().is_empty(),
            "就绪后不再排队下载"
        );
        attachments::reset();
    }

    /// 无头跑完整 3 帧渲染管线（ScrollArea + 测量 + 绘制 + HUD），验证首帧贴底、测高回写不 panic。
    #[test]
    fn show_runs_headless_frames() {
        let theme = theme();
        let messages = sample_messages(10_000);
        let mut state = ChatListState::new(true);
        state.params = params(&theme, 600.0);
        state.row_shell_padding_y = theme.sizes.row_shell_padding_y;
        state.has_layout = true;
        state.conversation = Some(1);
        state.reset(&messages, &theme, None);

        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(600.0, 480.0),
            )),
            ..Default::default()
        };
        let mut frame_ms = Vec::new();
        for _ in 0..3 {
            let output = ctx.run_ui(input(), |ui| {
                let _ = state.show(ui, 1, &messages, &theme);
            });
            output.drop_without_applying_deltas();
            frame_ms.push(state.diagnostics.frame_ms);
        }
        assert_eq!(state.total, 10_000);
        assert_eq!(state.diagnostics.loaded, 500, "性能演示初始只加载最新一页");
        assert!(state.stick_bottom, "打开会话默认贴底");
        assert!(
            state.diagnostics.offset > state.diagnostics.max_offset - 5.0,
            "贴底校正应收敛：offset={} max={}",
            state.diagnostics.offset,
            state.diagnostics.max_offset
        );
        let stats = state.index.stats();
        assert!(stats.measured > 0, "可见行应在帧内被同步测量");
        assert!(
            stats.measured < 200,
            "虚拟化只测可见 ±overscan（实际测了 {} / {} 行）",
            stats.measured,
            stats.slots
        );
        assert!(state.diagnostics.last_visible >= state.diagnostics.first_visible);
        // 仅供 `--nocapture` 观察（debug 构建；不设时限以防 CI 抖动）。
        println!(
            "U2 10k 无头：frame_ms={frame_ms:?} 已加载={} 实测={} 估算={}",
            state.diagnostics.loaded, stats.measured, stats.estimated
        );
    }

    // ------------------------------------------------------------------
    // P2-D：真实模式 `beforeSeq` 前插分页 + 锚点补偿
    // ------------------------------------------------------------------

    /// 真实模式：距内容顶 <1.5 屏、`has_more` 且无在途 → 请求加载更早；否则不请求。
    #[test]
    fn external_paging_trigger_and_states() {
        let theme = theme();
        let messages = real_window(100, 150);
        let mut state = external_state_with(&theme, &messages);
        assert_eq!(state.loaded_start, 0, "真实模式渲染全部已装载消息");
        assert_eq!(state.keys.len(), 51);
        assert_eq!(
            state.keys[0].seq,
            RowSeq::Settled(100),
            "行 key = 服务端 seq"
        );
        // 首帧应在底部（贴底），视口不在顶部 → 不触发。
        state.last_viewport_h = 480.0;
        let bottom_view = Rect::from_min_size(egui::pos2(0.0, 2000.0), egui::vec2(600.0, 480.0));
        assert!(!state.should_load_earlier(bottom_view, 10.0));
        // 滚到顶部（距顶 <1.5 屏）→ 触发。
        let near_top = Rect::from_min_size(egui::pos2(0.0, 100.0), egui::vec2(600.0, 480.0));
        state.last_load_at = 0.0;
        assert!(
            state.should_load_earlier(near_top, 10.0),
            "真实模式距顶 <1.5 屏应触发 beforeSeq 请求"
        );
        // 在途请求 / 无更早 / 冷却期 → 不重复请求。
        state.set_history_paging(true, true, true);
        assert!(!state.should_load_earlier(near_top, 10.0), "在途去重");
        state.set_history_paging(true, false, false);
        assert!(
            !state.should_load_earlier(near_top, 10.0),
            "已到最早不再请求"
        );
        state.set_history_paging(true, true, false);
        state.last_load_at = 9.95;
        assert!(!state.should_load_earlier(near_top, 10.0), "冷却期不重复");
        // 距顶超过 1.5 屏不触发。
        state.last_load_at = 0.0;
        let far = Rect::from_min_size(egui::pos2(0.0, 1_600.0), egui::vec2(600.0, 480.0));
        assert!(!state.should_load_earlier(far, 10.0));
        // 状态文案：加载中 / 还有更早 / 已到最早。
        state.set_history_paging(true, true, true);
        assert_eq!(state.history_hint(), "加载更早中…");
        state.set_history_paging(true, true, false);
        assert_eq!(state.history_hint(), "上滑加载更早");
        state.set_history_paging(true, false, false);
        assert_eq!(state.history_hint(), "已到最早");
    }

    /// 真实模式：更早一页到达后按行 key（seq）前插，锚点补偿使视口像素位置不跳。
    #[test]
    fn external_prepend_preserves_anchor_offset() {
        let theme = theme();
        let messages = real_window(100, 150);
        let mut state = external_state_with(&theme, &messages);
        // 模拟用户上滑到中段：锚点 = seq 110（slot 10）内部 7pt。
        let anchor = Anchor {
            key: state.keys[10],
            offset_in_row: 7.0,
        };
        let before = state.anchor_offset(anchor).expect("锚点偏移");
        state.anchor = Some(anchor);
        state.stick_bottom = false;

        // worker 返回更早一页：seq 50..=99（50 条）→ 前插。
        let mut next = real_window(50, 99);
        next.extend(messages.iter().cloned());
        let inserted: f32 = (0..50)
            .map(|index| estimate_row_height(&theme, &next[index], &state.params))
            .sum();
        state.sync_conversation(1, &next, &theme);

        assert_eq!(state.total, 101);
        assert_eq!(state.loaded_start, 0);
        assert_eq!(state.keys.len(), 101);
        assert_eq!(
            state.keys[0].seq,
            RowSeq::Settled(50),
            "前插后首行是更早的 seq=50"
        );
        assert_eq!(
            state.slot_of_key.get(&anchor.key),
            Some(&60),
            "锚点行 slot 从 10 迁到 60"
        );
        let after = state.program_offset.expect("前插后应写入一次性程序偏移");
        approx(after, before + inserted);
        // 视口像素位置 = 新绝对偏移 - 前插高度和 = 原偏移。
        approx(after - inserted, before);
        // 前插不清空实测缓存（内容未变）。
        assert!(state.measured.is_empty());
    }

    /// 真实模式：前插 + 尾部新消息同时到达时，两者都并入且「N 条新消息」只计新增尾部。
    #[test]
    fn external_prepend_and_append_are_merged() {
        let theme = theme();
        let messages = real_window(100, 150);
        let mut state = external_state_with(&theme, &messages);
        state.stick_bottom = false;
        state.missed = 0;

        let mut next = real_window(50, 99);
        next.extend(messages.iter().cloned());
        next.push(real_message(151));
        next.push(real_message(152));
        state.sync_conversation(1, &next, &theme);

        assert_eq!(state.total, 103);
        assert_eq!(state.keys.len(), 103);
        assert_eq!(state.keys[0].seq, RowSeq::Settled(50));
        assert_eq!(state.keys[102].seq, RowSeq::Settled(152));
        assert_eq!(state.missed, 2, "只把尾部新增计为「N 条新消息」");
    }

    /// 真实模式：窗口被同长度新窗口整体替换（刷新）→ 重建并贴底，不沿用旧锚点。
    #[test]
    fn external_same_length_replacement_resets() {
        let theme = theme();
        let messages = real_window(100, 150);
        let mut state = external_state_with(&theme, &messages);
        state.stick_bottom = false;
        state.anchor = Some(Anchor {
            key: state.keys[20],
            offset_in_row: 3.0,
        });
        let replaced = real_window(200, 250);
        state.sync_conversation(1, &replaced, &theme);
        assert_eq!(state.keys[0].seq, RowSeq::Settled(200));
        assert!(state.stick_bottom, "整体替换后贴底");
        assert!(state.anchor.is_none());
    }

    // ------------------------------------------------------------------
    // P2 滚动修复：贴底后滚轮上滚（内容区 / 滚动条 gutter 一致）
    // ------------------------------------------------------------------

    /// 无头列表帧驱动器：持 `egui::Context` + 列表状态，按帧喂原始输入
    /// （指针位置 / `Event::MouseWheel`），暴露帧后的偏移与贴底状态。
    ///
    /// 滚轮用 `MouseWheelUnit::Line`（winit 在 Windows 的默认单位，一档 = 40pt），
    /// 与真实鼠标一致地被 egui 平滑成逐帧 ~13pt —— 这正是「单帧 delta 小于
    /// `STICK_THRESHOLD_PT`」的复现条件。
    struct WheelHarness {
        ctx: egui::Context,
        state: ChatListState,
        messages: Vec<Message>,
        theme: ThemeTokens,
        time: f64,
    }

    impl WheelHarness {
        /// 屏幕矩形（与既有 `show_runs_headless_frames` 一致）。
        fn screen() -> Rect {
            Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(600.0, 480.0))
        }

        /// 内容区指针 x（列表左侧消息区）。
        const CONTENT_X: f32 = 300.0;
        /// 滚动条 gutter 指针 x：悬浮滚动条不占布局宽度（`floating_allocated_width = 0`），
        /// gutter 就是列表右缘内侧（`bar_width = 10` → x ∈ [590, 600]）。
        const GUTTER_X: f32 = 597.0;

        fn new(count: usize) -> Self {
            let theme = theme();
            let messages = sample_messages(count);
            let state = state_with(&theme, &messages, false);
            let mut harness = Self {
                ctx: egui::Context::default(),
                state,
                messages,
                theme,
                time: 0.0,
            };
            // 静置数帧：首帧布局 + 测高 + 收敛到贴底。
            for _ in 0..4 {
                harness.frame(Vec::new());
            }
            harness
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(Self::screen()),
                time: Some(self.time),
                predicted_dt: 1.0 / 60.0,
                events,
                ..Default::default()
            };
            let state = &mut self.state;
            let messages = &self.messages;
            let theme = &self.theme;
            let output = self.ctx.run_ui(input, |ui| {
                let _ = state.show(ui, 1, messages, theme);
            });
            output.drop_without_applying_deltas();
        }

        /// 把指针移到 `x`（列表内）并注入一档滚轮：`notches > 0` = 向上滚。
        fn wheel_at(&mut self, x: f32, notches: f32) {
            let pos = egui::pos2(x, 200.0);
            self.frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0.0, notches),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }

        /// 滚一档并再跑 `frames` 个空闲帧（让 egui 平滑滚动的余量全部落地）。
        fn wheel_and_settle(&mut self, x: f32, notches: f32, frames: usize) {
            self.wheel_at(x, notches);
            for _ in 0..frames {
                self.frame(Vec::new());
            }
        }

        fn offset(&self) -> f32 {
            self.state.diagnostics.offset
        }

        fn max_offset(&self) -> f32 {
            self.state.diagnostics.max_offset
        }

        fn stick(&self) -> bool {
            self.state.stick_bottom
        }

        fn at_bottom(&self) -> bool {
            (self.max_offset() - self.offset()).abs() <= 1.0
        }
    }

    /// ① 贴底 + 指针在右侧滚动条 gutter：一档上滚 → 偏移减小且离开贴底，之后不被吸回。
    #[test]
    fn wheel_up_over_scrollbar_gutter_leaves_bottom() {
        let mut harness = WheelHarness::new(200);
        let bottom = harness.offset();
        assert!(harness.stick(), "打开会话默认贴底");
        assert!(bottom > 1_000.0, "长列表应可滚动（bottom={bottom}）");

        harness.wheel_at(WheelHarness::GUTTER_X, 1.0);
        assert!(!harness.stick(), "gutter 处小 delta 上滚应离开贴底");
        assert!(
            harness.offset() < bottom - 1.0,
            "gutter 处上滚 offset 应减小：{} → {}",
            bottom,
            harness.offset()
        );

        // 平滑滚动余量 + 空闲帧：不应被强制贴底吸回。
        for _ in 0..8 {
            harness.frame(Vec::new());
        }
        assert!(!harness.stick(), "空闲帧不应重新吸回贴底");
        assert!(
            harness.offset() < bottom - 20.0,
            "一档 40pt 上滚应基本生效（offset={} bottom={bottom}）",
            harness.offset()
        );
    }

    /// ② 贴底 + 指针在内容区：一档上滚 → 同样立即离开贴底并上滚。
    #[test]
    fn wheel_up_over_content_leaves_bottom() {
        let mut harness = WheelHarness::new(200);
        let bottom = harness.offset();
        assert!(harness.stick());

        harness.wheel_at(WheelHarness::CONTENT_X, 1.0);
        assert!(!harness.stick(), "内容区小 delta 上滚应离开贴底");
        assert!(harness.offset() < bottom - 1.0);

        for _ in 0..8 {
            harness.frame(Vec::new());
        }
        assert!(!harness.stick());
        assert!(harness.offset() < bottom - 20.0);
    }

    /// ③ 贴底 + 向下滚：仍贴底（不离开、不抖动）。
    #[test]
    fn wheel_down_at_bottom_keeps_stick() {
        let mut harness = WheelHarness::new(200);
        assert!(harness.stick());
        let bottom = harness.offset();

        harness.wheel_and_settle(WheelHarness::GUTTER_X, -1.0, 6);
        assert!(harness.stick(), "贴底向下滚仍应贴底");
        assert!(
            harness.at_bottom(),
            "贴底向下滚不应改变偏移：{} vs {}",
            harness.offset(),
            harness.max_offset()
        );
        assert!((harness.offset() - bottom).abs() <= 1.0);
    }

    /// ④ 非底部（阅读态）上滚：偏移继续减小、保持阅读态（不被贴底逻辑打断）。
    #[test]
    fn wheel_up_while_reading_scrolls_up() {
        let mut harness = WheelHarness::new(200);
        // 先上滚 3 档进入阅读态。
        harness.wheel_and_settle(WheelHarness::CONTENT_X, 3.0, 12);
        assert!(!harness.stick(), "上滚应离开贴底");
        let reading = harness.offset();
        assert!(reading < harness.max_offset() - 100.0);

        // 继续上滚一档：偏移继续减小，仍阅读态。
        harness.wheel_and_settle(WheelHarness::GUTTER_X, 1.0, 10);
        assert!(!harness.stick(), "阅读态上滚不应重新贴底");
        assert!(
            harness.offset() < reading - 20.0,
            "阅读态上滚 offset 应继续减小：{} → {}",
            reading,
            harness.offset()
        );
    }

    /// ⑤ 拖动滚动条到底后立即滚轮上滚：应从贴底立即离开并上滚。
    #[test]
    fn wheel_up_after_dragging_scrollbar_to_bottom() {
        let mut harness = WheelHarness::new(200);
        // 先上滚进入阅读态（滚条 handle 不在底部）。
        harness.wheel_and_settle(WheelHarness::CONTENT_X, 5.0, 14);
        assert!(!harness.stick());

        // 在 gutter 按下（落在滚动条上）→ 拖到底部 → 释放：贴底恢复。
        let x = WheelHarness::GUTTER_X;
        harness.frame(vec![
            egui::Event::PointerMoved(egui::pos2(x, 120.0)),
            egui::Event::PointerButton {
                pos: egui::pos2(x, 120.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        harness.frame(vec![egui::Event::PointerMoved(egui::pos2(x, 470.0))]);
        harness.frame(vec![egui::Event::PointerButton {
            pos: egui::pos2(x, 470.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        for _ in 0..4 {
            harness.frame(Vec::new());
        }
        assert!(harness.stick(), "拖到底部应恢复贴底");
        assert!(harness.at_bottom());

        // 立即滚轮上滚：仍应离开贴底并上滚（gutter 不算死区）。
        let bottom = harness.offset();
        harness.wheel_at(x, 1.0);
        assert!(!harness.stick(), "拖到底后滚轮上滚应离开贴底");
        assert!(
            harness.offset() < bottom - 1.0,
            "拖到底后滚轮上滚 offset 应减小：{} → {}",
            bottom,
            harness.offset()
        );
    }

    /// 真实模式：乐观行（`seq = 0`）用 `Pending` key，且前插检测退化按 `clientMsgId` 命中。
    #[test]
    fn external_optimistic_row_prepend_uses_identity_fallback() {
        let theme = theme();
        let mut optimistic = message("乐观待发");
        optimistic.client_msg_id = Some("cm-1".to_owned());
        let messages = vec![optimistic, real_message(5), real_message(6)];
        let mut state = external_state_with(&theme, &messages);
        assert_eq!(state.keys[0].seq, RowSeq::Pending(1));

        let mut next = vec![real_message(3), real_message(4)];
        next.extend(messages.iter().cloned());
        state.stick_bottom = false;
        state.sync_conversation(1, &next, &theme);

        assert_eq!(state.total, 5);
        assert_eq!(state.keys.len(), 5);
        assert_eq!(state.keys[0].seq, RowSeq::Settled(3));
        assert_eq!(
            state.keys[2].seq,
            RowSeq::Pending(1),
            "已有乐观行保持原行 key（身份稳定；与 Settled 变体不会串 key）"
        );
    }

    /// task-85 主题 token 化 golden：10 条固定 corpus × 3 宽度 × 富内容开关的行高，
    /// 必须与重构前逐值一致（`desktop/10` §5.1「高度回归」验收：前后差 ≤0.01px）。
    ///
    /// 期望值是重构（token 化）前在同一无头环境实测的基线值（2026-12-13，task-84 工作区）。
    #[test]
    fn golden_row_heights_match_pre_tokenization_baseline() {
        let theme = theme();
        let mixed = "# 标题\n\n| 能力 | 状态 |\n|:---|---:|\n| 表格 | ✅ |\n\n```rust\nfn main() { println!(\"hi\"); }\nlet x = 1;\n```\n\n行内公式 $E=mc^2$，块级：\n\n$$\\frac{a}{b}$$\n\n> 引用块\n\n- 列表项\n\n一段用于演示换行的较长正文，包含中英文 mixed content 以及数字 1234567890。";
        let corpus: [(&str, &str); 10] = [
            ("plain-short", "你好"),
            (
                "plain-long",
                "这是一条很长的中文消息，用来验证换行与多行高度，包含标点、数字 123456 与中英文 mixed content，重复一遍：这是一条很长的中文消息，用来验证换行与多行高度。",
            ),
            ("plain-multiline", "第一行\n第二行\n第三行\n第四行"),
            (
                "rich-heading",
                "# 一级标题\n\n## 二级标题\n\n正文段落文字。",
            ),
            ("rich-list", "- 项目一\n- 项目二\n  - 嵌套\n- 项目三\n"),
            (
                "rich-table",
                "| 名称 | 数量 | 说明 |\n|---|---:|---|\n| 项 | 3 | 很长很长的一段说明文字 |\n| b | 4 | x |\n",
            ),
            (
                "rich-code",
                "```rust\nfn main() { println!(\"hi\"); }\nlet x = 1;\n```\n",
            ),
            (
                "rich-inline-math",
                "质能方程 $E=mc^2$ 与 $\\frac{a}{b}$ 很经典。",
            ),
            ("rich-display-math", "$$\n\\frac{a}{b} + x^2\n$$\n"),
            ("rich-mixed", mixed),
        ];
        // [宽度档][corpus 序号][rich_text false/true] 的重构前基线高度。
        // 2026-12-13：公式清晰度默认（em +1px / script 75-60% / AA）上线后，
        // 含公式的 rich 列行高按实测更新；其余列保持 token 化前基线。
        let expected: [[[f32; 2]; 10]; 3] = [
            [
                [50.0, 55.0],
                [66.0, 76.0],
                [98.0, 55.0],
                [114.0, 126.0],
                [114.0, 128.0],
                [114.0, 123.0],
                [114.0, 110.0],
                [50.0, 58.0],
                [98.0, 68.565],
                [370.0, 382.565],
            ],
            [
                [50.0, 55.0],
                [66.0, 76.0],
                [98.0, 55.0],
                [114.0, 126.0],
                [114.0, 128.0],
                [114.0, 123.0],
                [114.0, 110.0],
                [50.0, 58.0],
                [98.0, 68.565],
                [354.0, 361.565],
            ],
            [
                [50.0, 55.0],
                [66.0, 76.0],
                [98.0, 55.0],
                [114.0, 126.0],
                [114.0, 128.0],
                [114.0, 123.0],
                [114.0, 110.0],
                [50.0, 58.0],
                [98.0, 68.565],
                [354.0, 361.565],
            ],
        ];
        let ctx = egui::Context::default();
        let mut actual = Vec::new();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.painter();
            for width in [320u32, 480, 600] {
                for (name, text) in corpus {
                    for rich in [false, true] {
                        let params = LayoutParams {
                            avail_width: width,
                            font_scale: FontScale::IDENTITY,
                            dpr: DprBucket::D100,
                            rich_text: rich,
                        };
                        let content = measure_row(painter, &theme, &message(text), &params);
                        actual.push((width, name, rich, content.height));
                    }
                }
            }
        });
        output.drop_without_applying_deltas();
        for (width_index, width) in [320u32, 480, 600].into_iter().enumerate() {
            for (corpus_index, (name, _)) in corpus.iter().enumerate() {
                for (rich_index, rich) in [false, true].into_iter().enumerate() {
                    let (_, _, _, height) =
                        actual[width_index * 20 + corpus_index * 2 + rich_index];
                    let want = expected[width_index][corpus_index][rich_index];
                    assert!(
                        (height - want).abs() <= 1e-3,
                        "token 化后行高漂移：width={width} corpus={name} rich={rich} 实际 {height} 期望 {want}"
                    );
                }
            }
        }
    }

    /// 3 帧无头测量 + 形状摘要（几何级回归替代像素截图，`desktop/10` §5.4）：
    /// 总高 / 逐行高 / shape 数 / 几何 hash 必须与 token 化前逐值一致（观感零变化）。
    #[test]
    fn golden_three_headless_frames_match_pre_tokenization_baseline() {
        let theme = theme();
        let rich = "# 标题\n\n| 能力 | 状态 |\n|:---|---:|\n| 表格 | ✅ |\n\n```rust\nfn main() {}\n```\n\n行内公式 $E=mc^2$，块级：\n\n$$\\frac{a}{b}$$\n\n> 引用块\n\n- 列表项\n";
        let messages = vec![
            message(rich),
            Message {
                role: Role::User,
                author: "我".to_owned(),
                at: "10:01".to_owned(),
                text: "user 消息保持纯文本（**不解析**）".to_owned(),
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
            },
        ];
        let mut state = ChatListState::new(false);
        // 基线采集时诊断浮层默认常显；现在默认关闭，此测试显式开启以保持同一绘制集合。
        state.set_show_diagnostics(true);
        state.params = LayoutParams {
            rich_text: true,
            ..params(&theme, 600.0)
        };
        state.row_shell_padding_y = theme.sizes.row_shell_padding_y;
        state.has_layout = true;
        state.conversation = Some(1);
        state.reset(&messages, &theme, None);
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(600.0, 480.0),
            )),
            ..Default::default()
        };
        for _ in 0..3 {
            let output = ctx.run_ui(input(), |ui| {
                let _ = state.show(ui, 1, &messages, &theme);
            });
            output.drop_without_applying_deltas();
        }
        // 第四帧取形状摘要（第三帧起布局/滚动已收敛，形状集合稳定）。
        let output = ctx.run_ui(input(), |ui| {
            let _ = state.show(ui, 1, &messages, &theme);
        });
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        use std::hash::{Hash, Hasher};
        let mut shape_count = 0usize;
        for clipped in &output.shapes {
            let rect = clipped.shape.visual_bounding_rect();
            for value in [
                rect.min.x,
                rect.min.y,
                rect.max.x,
                rect.max.y,
                clipped.clip_rect.min.x,
                clipped.clip_rect.min.y,
                clipped.clip_rect.max.x,
                clipped.clip_rect.max.y,
            ] {
                value.to_bits().hash(&mut hasher);
            }
            shape_count += 1;
        }
        output.drop_without_applying_deltas();

        // —— token 化前（task-84 工作区）无头实测基线 ——
        let total = state.index.total_height();
        assert!(
            (total - 397.565).abs() <= 1e-3,
            "3 帧后总高漂移：实际 {total} 期望 397.565"
        );
        assert_eq!(state.index.len(), 2);
        let first = state.index.height(0).unwrap();
        let second = state.index.height(1).unwrap();
        assert!(
            (first - 323.565).abs() <= 1e-3,
            "富内容行高漂移：实际 {first} 期望 323.565"
        );
        assert!(
            (second - 58.0).abs() <= 1e-6,
            "纯文本行高漂移：实际 {second} 期望 58.0"
        );
        assert_eq!(shape_count, 40, "形状数量变化说明绘制集合被改动");
        // 2026-12-13：公式清晰度默认（em +1px / script 75-60% / AA）上线，公式形状数值随之更新。
        assert_eq!(
            hasher.finish(),
            0xd019_8731_b6b8_8793,
            "形状几何摘要变化说明布局/绘制数值被改动（非公式变更时应保持稳定）"
        );
    }

    #[test]
    fn diagnostics_hud_defaults_off_and_toggles() {
        let mut state = ChatListState::new(false);
        assert!(!state.show_diagnostics, "诊断浮层必须默认关闭");
        state.set_show_diagnostics(true);
        assert!(state.show_diagnostics);
        state.set_show_diagnostics(false);
        assert!(!state.show_diagnostics);
    }

    /// 远端更早历史只能在本地耗尽后由**真实上滑**触发；短窗口（已贴底、视口在顶）不能自动联网。
    #[test]
    fn remote_older_requires_user_up_scroll_and_stops_at_exhausted() {
        let theme = theme();
        let messages = real_window(100, 150);
        let mut state = external_state_with(&theme, &messages);
        state.last_viewport_h = 480.0;
        state.last_load_at = 0.0;
        let near_top = Rect::from_min_size(egui::pos2(0.0, 100.0), egui::vec2(600.0, 480.0));
        // 本地无更多，但远端未知/可重试。
        state.set_history_paging(true, false, false);
        state.set_history_remote_older(true);
        assert_eq!(state.history_hint(), "上滑加载更早");
        assert!(
            !state.should_load_earlier(near_top, 10.0),
            "未上滑不能自动远端回源"
        );
        state.user_scrolled_up = true;
        assert!(
            state.should_load_earlier(near_top, 10.0),
            "用户上滑后可触发远端"
        );
        // 在途 / 失败重试由宿主 loading 与 remote_older 分别控制。
        state.set_history_paging(true, false, true);
        state.set_history_remote_older(true);
        assert!(!state.should_load_earlier(near_top, 10.0), "远端在途去重");
        state.set_history_paging(true, false, false);
        assert!(state.should_load_earlier(near_top, 10.0), "失败保留可重试");
        // exhausted：不再请求，文案回「已到最早」。
        state.set_history_remote_older(false);
        assert!(!state.should_load_earlier(near_top, 10.0));
        assert_eq!(state.history_hint(), "已到最早");
        // 本地仍 has_more 时维持旧行为（不要求用户手势字段）。
        state.set_history_paging(true, true, false);
        state.user_scrolled_up = false;
        assert!(state.should_load_earlier(near_top, 10.0));
    }
}
