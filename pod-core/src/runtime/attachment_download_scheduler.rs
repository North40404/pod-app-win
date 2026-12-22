//! 附件下载共享调度器（attachment-download-scheduler-design-v0.1）。
//!
//! 纯状态机：无 I/O、无时钟读取、无 Tokio、无 Core Mutex。所有状态转移都是确定的，
//! Windows worker 与 Android FFI DownloadManager 各自持一个实例，共享同一套语义/测试向量。
//!
//! v0.1 默认（用户已批准）：
//! - Interactive（图片 Decode/文本 Preview）: 1 保底位 / 1 类内上限 / waiting 16 / auto waiting 8
//! - ChatAttach（聊天附件 Download/Save）: 1 / 1 / waiting 32 / 不接受 auto
//! - DriveBulk（网盘下载，1.1）: 1 / 1 / waiting 16 / 不接受 auto
//! - 全局 3；v1 不借位、不共享队列、不抢占；类内 FIFO；跨类仅 waiting promotion。
//! - 同一下载 key 只有一个 waiting/in-flight transfer（single-flight）；同 key 可挂多个 subscription。
//! - AutoPrefetch 超过 auto 水位/总 waiting 满返回 AutoPrefetchDeferred（adapter 入 deferred 队列）；
//!   Explicit 才返回 QueueFull。

use std::collections::{HashMap, HashSet, VecDeque};

/// 下载类别（ALL 顺序 = 优先级 + 诊断固定顺序）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DownloadClass {
    /// 图片 Decode / 文本 Preview（Interactive）。
    Interactive,
    /// 聊天附件 Download / Save。
    ChatAttach,
    /// 网盘文件下载（1.1 预留；本批仅类/状态机/测试）。
    DriveBulk,
}

impl DownloadClass {
    /// 固定遍历顺序：Interactive → ChatAttach → DriveBulk（高优先在前）。
    pub const ALL: [Self; 3] = [Self::Interactive, Self::ChatAttach, Self::DriveBulk];

    /// 数组索引。
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Interactive => 0,
            Self::ChatAttach => 1,
            Self::DriveBulk => 2,
        }
    }

    /// 独立 waiting 队列 cap（只计 waiting，不含 in-flight）。
    #[must_use]
    pub const fn queue_capacity(self) -> usize {
        match self {
            Self::Interactive => 16,
            Self::ChatAttach => 32,
            Self::DriveBulk => 16,
        }
    }

    /// 类保底并发位。
    #[must_use]
    pub const fn reserved(self) -> u32 {
        1
    }

    /// 类内 in-flight 上限（v1 等于 reserved，无借位）。
    #[must_use]
    pub const fn max_in_flight(self) -> u32 {
        1
    }

    /// AutoPrefetch maybe 占用该类的 waiting 水位（仅 Interactive = 16/2 = 8）。
    #[must_use]
    pub const fn auto_waiting_cap(self) -> Option<usize> {
        match self {
            Self::Interactive => Some(8),
            Self::ChatAttach | Self::DriveBulk => None,
        }
    }
}

/// 下载传输 key（同 key = single-flight）。v1 只用 ChatAttachment；Drive 为 1.1 预留，
/// 账号命名空间必须带 account_id，避免跨账号撞。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DownloadKey {
    /// 当前聊天附件（GET /attachments/{file_id}）。
    ChatAttachment(String),
    /// 网盘文件（1.1 预留）。
    Drive {
        /// 服务端账号 id。
        account_id: String,
        /// 网盘 file id。
        file_id: String,
    },
}

impl DownloadKey {
    /// 聊天附件 key 快捷构造。
    #[must_use]
    pub fn chat(file_id: impl Into<String>) -> Self {
        Self::ChatAttachment(file_id.into())
    }

    /// 网盘 key 快捷构造（1.1 预留）。
    #[must_use]
    pub fn drive(account_id: impl Into<String>, file_id: impl Into<String>) -> Self {
        Self::Drive {
            account_id: account_id.into(),
            file_id: file_id.into(),
        }
    }
}

/// 订阅来源（决定 QueueFull 语义与 auto 水位）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeOrigin {
    /// 点击 Download/Save/Preview 或旧 API 显式调用：QueueFull 为错误。
    Explicit,
    /// 可见图片自动 ensure_loaded→Decode：best-effort，超限返回 AutoPrefetchDeferred。
    AutoPrefetch,
}

/// 一次获批的下载许可。v1 生命周期：网络 → cache commit → decode/preview → fanout → on_finished；
/// 期间占住 in-flight 名额（每类 1）。调用方拿到后才 spawn 网络 task；完成全部阶段再 on_finished。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadPermit {
    /// 逻辑 transfer id。
    pub transfer_id: u64,
    /// 许可类别。
    pub class: DownloadClass,
}

/// 订阅结果（说明本次 subscribe 的形态；宿主以 SubscribeAck.permits 决定是否 spawn）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeOutcome {
    /// 新 transfer 已排队（本次无 permit）。
    StartedWaiting,
    /// 新 transfer 立即获得许可（本次 permits 含该 transfer 的 permit）。
    StartedInFlight,
    /// 加入已排队的 transfer；promoted 表示因更高优先 class 被提权。
    /// 提权命中空位时，本次 ack.permits 也会包含该 transfer 的 permit（宿主仍只看 permits）。
    JoinedWaiting {
        /// 是否发生跨类等待提权。
        promoted: bool,
    },
    /// 加入已在途的 transfer（该 transfer 无新 permit；ack.permits 仍可能含其它授权）。
    JoinedInFlight,
}

/// subscribe 成功回执。**宿主只以 ack.permits 决定 spawn**：
/// 新 transfer 获得空位、或 waiting promotion 命中空位时，permits 可能非空（成功 wait 也如此）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeAck {
    /// 本次新增 subscription id（取消时传它）。
    pub subscription_id: u64,
    /// 该 subscription 所属 transfer id（同 key 的多个订阅共享）。
    pub transfer_id: u64,
    /// 订阅形态（诊断用）。
    pub outcome: SubscribeOutcome,
    /// 本次操作产生的全部新许可（可能为空）。
    pub permits: Vec<DownloadPermit>,
}

/// cancel_subscription 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// 未知/已终结 subscription（幂等 no-op）。
    Noop,
    /// 只移除了该 subscription；transfer 仍有其它订阅者，继续运行。
    Detached,
    /// 最后订阅者在 waiting 取消：已从队列移除，零网络/零 permit。
    CancelledQueued {
        /// 被取消的 transfer id。
        transfer_id: u64,
    },
    /// 最后订阅者在途取消：适配器应发 cancel token；permit 仍占直到 on_finished。
    CancelInFlight {
        /// 被取消的 transfer id。
        transfer_id: u64,
    },
}

/// subscribe 的错误结果。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DownloadSchedulerError {
    /// Explicit 新 transfer 超过该类 waiting cap（整次无副作用）。
    #[error("download queue full for {class:?}: waiting {waiting} >= {capacity}")]
    QueueFull {
        /// 所属类。
        class: DownloadClass,
        /// 当前 waiting 数（不含 in-flight）。
        waiting: usize,
        /// 该类 waiting cap。
        capacity: usize,
    },
    /// AutoPrefetch 超 auto 水位或总 waiting 满：调用方应 deferred/skip，不算错误。
    #[error(
        "auto download prefetch deferred for {class:?}: waiting={waiting}, auto_waiting={auto_waiting}/{auto_cap}"
    )]
    AutoPrefetchDeferred {
        /// 所属类。
        class: DownloadClass,
        /// 当前 waiting 数。
        waiting: usize,
        /// 当前 auto-only waiting 数。
        auto_waiting: usize,
        /// auto waiting cap。
        auto_cap: usize,
    },
    /// AutoPrefetch 仅允许 Interactive（v0.1）。
    #[error("auto download prefetch is only allowed for Interactive, got {class:?}")]
    InvalidOrigin {
        /// 被拒绝的 class。
        class: DownloadClass,
    },
}

/// 全局 in-flight 上限（v1 = 每类 1 × 3 类）。
pub const GLOBAL_MAX_IN_FLIGHT: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransferPhase {
    Waiting,
    InFlight,
    Cancelling,
}

#[derive(Debug)]
struct TransferRecord {
    key: DownloadKey,
    class: DownloadClass,
    order: u64,
    phase: TransferPhase,
    /// 首次来源是否为 AutoPrefetch（用于 auto waiting 计数）；origin 固定不升级/降级，
    /// Explicit join 不改变 auto 水位（B9）。
    auto_only: bool,
    subscribers: HashSet<u64>,
}

/// 下载纯状态机。
#[derive(Debug)]
pub struct DownloadScheduler {
    waiting: [VecDeque<u64>; 3],
    transfers: HashMap<u64, TransferRecord>,
    active_keys: HashMap<DownloadKey, u64>,
    subscriptions: HashMap<u64, u64>,
    next_transfer_id: u64,
    next_subscription_id: u64,
    next_order: u64,
}

impl Default for DownloadScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadScheduler {
    /// 空 scheduler；默认 v0.1 类配额（16/32/16，全局 3）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            waiting: Default::default(),
            transfers: HashMap::new(),
            active_keys: HashMap::new(),
            subscriptions: HashMap::new(),
            next_transfer_id: 1,
            next_subscription_id: 1,
            next_order: 0,
        }
    }

    /// 订阅/加入一个下载 key。返回 ack.permits：宿主只以它决定是否 spawn 网络 task。
    ///
    /// 错误原子性：QueueFull / AutoPrefetchDeferred / InvalidOrigin 均不改变任何状态。
    pub fn subscribe(
        &mut self,
        key: DownloadKey,
        class: DownloadClass,
        origin: SubscribeOrigin,
    ) -> Result<SubscribeAck, DownloadSchedulerError> {
        // Origin/class 校验必须先于 active_keys join：AutoPrefetch 只允许 Interactive（
        // 即使同 key 已有 ChatAttach/DriveBulk active transfer，也不能以 AutoPrefetch 加入）。
        if origin == SubscribeOrigin::AutoPrefetch && class != DownloadClass::Interactive {
            return Err(DownloadSchedulerError::InvalidOrigin { class });
        }

        if let Some(&transfer_id) = self.active_keys.get(&key) {
            let existing = self
                .transfers
                .get(&transfer_id)
                .expect("active key must point to a transfer");
            let phase = existing.phase;
            let current_class = existing.class;
            debug_assert!(phase != TransferPhase::Cancelling);

            let mut promoted = false;
            if phase == TransferPhase::Waiting && class.index() < current_class.index() {
                promoted = self.try_promote(transfer_id, class);
            }
            let subscription_id = self.alloc_subscription(transfer_id);
            let permits = self.dispatch();
            let outcome = match phase {
                TransferPhase::Waiting => SubscribeOutcome::JoinedWaiting { promoted },
                TransferPhase::InFlight | TransferPhase::Cancelling => {
                    SubscribeOutcome::JoinedInFlight
                }
            };
            return Ok(SubscribeAck {
                subscription_id,
                transfer_id,
                outcome,
                permits,
            });
        }

        let waiting = self.waiting_len(class);
        if origin == SubscribeOrigin::AutoPrefetch {
            let auto_waiting = self.auto_waiting_len(class);
            let auto_cap = class.auto_waiting_cap().unwrap_or(0);
            if waiting >= class.queue_capacity() || auto_waiting >= auto_cap {
                return Err(DownloadSchedulerError::AutoPrefetchDeferred {
                    class,
                    waiting,
                    auto_waiting,
                    auto_cap,
                });
            }
        } else if waiting >= class.queue_capacity() {
            return Err(DownloadSchedulerError::QueueFull {
                class,
                waiting,
                capacity: class.queue_capacity(),
            });
        }

        let transfer_id = self.next_transfer_id;
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1);
        let order = self.next_order;
        self.next_order = self.next_order.wrapping_add(1);
        let subscription_id = self.next_subscription_id;
        self.next_subscription_id = self.next_subscription_id.wrapping_add(1);

        let mut subscribers = HashSet::new();
        subscribers.insert(subscription_id);
        self.transfers.insert(
            transfer_id,
            TransferRecord {
                key: key.clone(),
                class,
                order,
                phase: TransferPhase::Waiting,
                auto_only: origin == SubscribeOrigin::AutoPrefetch,
                subscribers,
            },
        );
        self.active_keys.insert(key, transfer_id);
        self.subscriptions.insert(subscription_id, transfer_id);
        self.waiting[class.index()].push_back(transfer_id);

        let permits = self.dispatch();
        let outcome = match self.transfers.get(&transfer_id).map(|record| record.phase) {
            Some(TransferPhase::InFlight) => SubscribeOutcome::StartedInFlight,
            _ => SubscribeOutcome::StartedWaiting,
        };
        Ok(SubscribeAck {
            subscription_id,
            transfer_id,
            outcome,
            permits,
        })
    }

    /// 取消一个 subscription。只有最后一个订阅者才真正取消 transfer（queued 零网络；in-flight 等
    /// on_finished 才释放 permit）。未知/重复 id 返回 Noop。
    pub fn cancel_subscription(&mut self, subscription_id: u64) -> CancelOutcome {
        let Some(transfer_id) = self.subscriptions.remove(&subscription_id) else {
            return CancelOutcome::Noop;
        };
        let Some(record) = self.transfers.get_mut(&transfer_id) else {
            return CancelOutcome::Noop;
        };
        record.subscribers.remove(&subscription_id);
        if !record.subscribers.is_empty() {
            return CancelOutcome::Detached;
        }

        let key = record.key.clone();
        let class = record.class;
        match record.phase {
            TransferPhase::Waiting => {
                self.waiting[class.index()].retain(|id| *id != transfer_id);
                self.transfers.remove(&transfer_id);
                if self.active_keys.get(&key) == Some(&transfer_id) {
                    self.active_keys.remove(&key);
                }
                CancelOutcome::CancelledQueued { transfer_id }
            }
            TransferPhase::InFlight | TransferPhase::Cancelling => {
                if let Some(record) = self.transfers.get_mut(&transfer_id) {
                    record.phase = TransferPhase::Cancelling;
                }
                if self.active_keys.get(&key) == Some(&transfer_id) {
                    self.active_keys.remove(&key);
                }
                CancelOutcome::CancelInFlight { transfer_id }
            }
        }
    }

    /// 宿主完成 transfer 的结果收尾（成功已 commit/失败错误出口/取消 task 真正退出）后调用：
    /// 释放 in-flight slot、清订阅映射、dispatch 返回下一批许可。
    ///
    /// 未知/旧 epoch/重复 on_finished 无副作用。等待中 transfer 不可 finish。
    pub fn on_finished(&mut self, transfer_id: u64) -> Vec<DownloadPermit> {
        let Some(record) = self.transfers.get(&transfer_id) else {
            return Vec::new();
        };
        if record.phase == TransferPhase::Waiting {
            return Vec::new();
        }
        let record = self
            .transfers
            .remove(&transfer_id)
            .expect("checked transfer record");
        for subscription_id in &record.subscribers {
            self.subscriptions.remove(subscription_id);
        }
        if self.active_keys.get(&record.key) == Some(&transfer_id) {
            self.active_keys.remove(&record.key);
        }
        self.dispatch()
    }

    /// 调度循环（v0.1：先保底，再剩余位至 max；每类实际上限 1，所以没有借位 grant）。
    ///
    /// 宿主通常无需直接调用；subscribe / on_finished 已自动调用。cancel 不释放 in-flight slot，
    /// 也不再产生新 grant；如适配器自己改了状态可用它兜底。
    pub fn dispatch(&mut self) -> Vec<DownloadPermit> {
        let mut grants = Vec::new();
        if self.total_in_flight() >= GLOBAL_MAX_IN_FLIGHT {
            return grants;
        }
        loop {
            if self.total_in_flight() >= GLOBAL_MAX_IN_FLIGHT {
                break;
            }
            let mut granted = false;
            // 1) 保底欠债：Interactive → ChatAttach → DriveBulk 各一个。
            for class in DownloadClass::ALL {
                if self.total_in_flight() >= GLOBAL_MAX_IN_FLIGHT {
                    break;
                }
                if !self.waiting[class.index()].is_empty()
                    && self.in_flight_len(class) < class.reserved()
                    && let Some(permit) = self.grant_one(class)
                {
                    grants.push(permit);
                    granted = true;
                }
            }
            if self.total_in_flight() >= GLOBAL_MAX_IN_FLIGHT {
                break;
            }
            // 2) 剩余共享位（v0.1 max_in_flight == reserved，一般无 grant；为同构算法保留）。
            for class in DownloadClass::ALL {
                while self.total_in_flight() < GLOBAL_MAX_IN_FLIGHT
                    && !self.waiting[class.index()].is_empty()
                    && self.in_flight_len(class) < class.max_in_flight()
                {
                    let Some(permit) = self.grant_one(class) else {
                        break;
                    };
                    grants.push(permit);
                    granted = true;
                }
            }
            if !granted {
                break;
            }
        }
        grants
    }

    /// 清空 waiting/in-flight/订阅/active key；**ID/order 计数器不复位**（防旧回调命中新对象）。
    pub fn clear(&mut self) {
        self.waiting = Default::default();
        self.transfers.clear();
        self.active_keys.clear();
        self.subscriptions.clear();
    }

    /// 某类 waiting 数（不含 in-flight；包含 auto 与 explicit waiting）。
    #[must_use]
    pub fn waiting_len(&self, class: DownloadClass) -> usize {
        self.waiting[class.index()].len()
    }

    /// 某类 auto-only waiting 数（用于水位诊断/测试）。
    #[must_use]
    pub fn auto_waiting_len(&self, class: DownloadClass) -> usize {
        self.waiting[class.index()]
            .iter()
            .filter(|id| {
                self.transfers
                    .get(id)
                    .is_some_and(|record| record.auto_only)
            })
            .count()
    }

    /// 某类 in-flight 数（含最后一个订阅者已取消、等 on_finished 的 cancelling）。
    #[must_use]
    pub fn in_flight_len(&self, class: DownloadClass) -> u32 {
        self.transfers
            .values()
            .filter(|record| {
                record.class == class
                    && matches!(
                        record.phase,
                        TransferPhase::InFlight | TransferPhase::Cancelling
                    )
            })
            .count()
            .try_into()
            .unwrap_or(u32::MAX)
    }

    /// 全局 in-flight 数（≤3）。
    #[must_use]
    pub fn total_in_flight(&self) -> u32 {
        DownloadClass::ALL
            .into_iter()
            .map(|class| self.in_flight_len(class))
            .sum()
    }

    /// 某类 waiting transfer id（FIFO 顺序）。
    #[must_use]
    pub fn waiting_ids(&self, class: DownloadClass) -> Vec<u64> {
        self.waiting[class.index()].iter().copied().collect()
    }

    /// 某类 in-flight transfer id（含 cancelling；排序后）。
    #[must_use]
    pub fn in_flight_ids(&self, class: DownloadClass) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .transfers
            .iter()
            .filter_map(|(id, record)| {
                (record.class == class
                    && matches!(
                        record.phase,
                        TransferPhase::InFlight | TransferPhase::Cancelling
                    ))
                .then_some(*id)
            })
            .collect();
        ids.sort_unstable();
        ids
    }

    /// subscription 所属 transfer id。
    #[must_use]
    pub fn subscription_transfer(&self, subscription_id: u64) -> Option<u64> {
        self.subscriptions.get(&subscription_id).copied()
    }

    /// transfer 当前 class（含 waiting/in-flight/cancelling）。
    #[must_use]
    pub fn transfer_class(&self, transfer_id: u64) -> Option<DownloadClass> {
        self.transfers.get(&transfer_id).map(|record| record.class)
    }

    /// transfer 是否仍在 scheduler（waiting/in-flight/cancelling）。
    #[must_use]
    pub fn contains_transfer(&self, transfer_id: u64) -> bool {
        self.transfers.contains_key(&transfer_id)
    }

    /// subscription 是否有效（未被取消且 transfer 未终结）。
    #[must_use]
    pub fn contains_subscription(&self, subscription_id: u64) -> bool {
        self.subscriptions.contains_key(&subscription_id)
    }

    /// transfer 是否正在等待最后一个订阅者取消的 task 退出（等待 on_finished）。
    #[must_use]
    pub fn is_cancelling(&self, transfer_id: u64) -> bool {
        self.transfers
            .get(&transfer_id)
            .is_some_and(|record| record.phase == TransferPhase::Cancelling)
    }

    /// 当前订阅数（诊断/测试；transfer 不存在返回 None）。
    #[must_use]
    pub fn subscriber_count(&self, transfer_id: u64) -> Option<usize> {
        self.transfers
            .get(&transfer_id)
            .map(|record| record.subscribers.len())
    }

    fn alloc_subscription(&mut self, transfer_id: u64) -> u64 {
        let subscription_id = self.next_subscription_id;
        self.next_subscription_id = self.next_subscription_id.wrapping_add(1);
        self.subscriptions.insert(subscription_id, transfer_id);
        self.transfers
            .get_mut(&transfer_id)
            .expect("active transfer must exist")
            .subscribers
            .insert(subscription_id);
        subscription_id
    }

    fn try_promote(&mut self, transfer_id: u64, new_class: DownloadClass) -> bool {
        let Some(record) = self.transfers.get(&transfer_id) else {
            return false;
        };
        if record.phase != TransferPhase::Waiting {
            return false;
        }
        let old_class = record.class;
        if new_class.index() >= old_class.index() {
            return false;
        }
        if self.waiting_len(new_class) >= new_class.queue_capacity() {
            return false;
        }
        let order = record.order;
        let Some(position) = self.waiting[old_class.index()]
            .iter()
            .position(|id| *id == transfer_id)
        else {
            return false;
        };
        self.waiting[old_class.index()].remove(position);
        let insert_at = {
            let target = &self.waiting[new_class.index()];
            target
                .iter()
                .position(|id| {
                    self.transfers
                        .get(id)
                        .is_some_and(|other| other.order > order)
                })
                .unwrap_or(target.len())
        };
        self.waiting[new_class.index()].insert(insert_at, transfer_id);
        if let Some(record) = self.transfers.get_mut(&transfer_id) {
            record.class = new_class;
        }
        true
    }

    fn grant_one(&mut self, class: DownloadClass) -> Option<DownloadPermit> {
        let transfer_id = self.waiting[class.index()].pop_front()?;
        let record = self.transfers.get_mut(&transfer_id)?;
        if record.phase != TransferPhase::Waiting {
            return None;
        }
        record.phase = TransferPhase::InFlight;
        Some(DownloadPermit {
            transfer_id,
            class: record.class,
        })
    }
}

/// 默认 AutoPrefetch deferred FIFO 上限（两 adapter 共用；满则 auto 静默 skip）。
pub const AUTO_DEFERRED_CAPACITY: usize = 64;

/// deferred queue 满（AutoPrefetch 调用方必须当 skip：不 Failed、不弹错）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("auto deferred queue full (capacity {capacity})")]
pub struct AutoDeferredQueueFull {
    /// 队列容量。
    pub capacity: usize,
}

/// 一条 deferred auto 记录（key/class 由 scheduler 使用，payload 是 adapter 的 handle/metadata）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoDeferredEntry<T> {
    /// 单调 deferred id（取消/按 id 删除）。
    pub id: u64,
    /// 下载 key（single-flight key）。
    pub key: DownloadKey,
    /// 调度类（v1 Auto 仅 Interactive）。
    pub class: DownloadClass,
    /// adapter 自己的订阅 handle/metadata。
    pub payload: T,
}

/// 共享纯 AutoPrefetch deferred FIFO（core 出，FFI 与 Windows adapter 都用，避免两端两份规则）。
///
/// - 只做有界 FIFO / 按 id 删除 / 查看队头；不占 scheduler waiting、不占 permit、不读时钟。
/// - enqueue 满返回 AutoDeferredQueueFull；调用方对 AutoPrefetch 必须静默 skip。
/// - 同 key 允许多条（admit 后 scheduler single-flight 会自动 join；容量计入各自 entry）。
#[derive(Debug)]
pub struct AutoDeferredQueue<T> {
    entries: VecDeque<AutoDeferredEntry<T>>,
    next_id: u64,
    capacity: usize,
}

impl<T> Default for AutoDeferredQueue<T> {
    fn default() -> Self {
        Self::new(AUTO_DEFERRED_CAPACITY)
    }
}

impl<T> AutoDeferredQueue<T> {
    /// 指定容量（0 表示不接受任何 deferred；建议默认 64）。
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            next_id: 1,
            capacity,
        }
    }

    /// 队列容量。
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 当前长度。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 入队；满返回 Err（不改变状态）。
    pub fn enqueue(
        &mut self,
        key: DownloadKey,
        class: DownloadClass,
        payload: T,
    ) -> Result<u64, AutoDeferredQueueFull> {
        if self.entries.len() >= self.capacity {
            return Err(AutoDeferredQueueFull {
                capacity: self.capacity,
            });
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.entries.push_back(AutoDeferredEntry {
            id,
            key,
            class,
            payload,
        });
        Ok(id)
    }

    /// 队头（FIFO retry 只看它）。
    #[must_use]
    pub fn peek_front(&self) -> Option<&AutoDeferredEntry<T>> {
        self.entries.front()
    }

    /// 弹出队头。
    pub fn pop_front(&mut self) -> Option<AutoDeferredEntry<T>> {
        self.entries.pop_front()
    }

    /// 按 deferred id 删除（cancel / leave-visible）；返回被删 payload。
    pub fn remove(&mut self, id: u64) -> Option<T> {
        let position = self.entries.iter().position(|entry| entry.id == id)?;
        self.entries.remove(position).map(|entry| entry.payload)
    }

    /// 删除同 key 的第一条（adapter 可选：同 key 显式/取消时清理）。
    pub fn remove_key(&mut self, key: &DownloadKey) -> Option<T> {
        let position = self.entries.iter().position(|entry| &entry.key == key)?;
        self.entries.remove(position).map(|entry| entry.payload)
    }

    /// 是否已有同 key deferred（可用于 adapter 去重/诊断）。
    #[must_use]
    pub fn contains_key(&self, key: &DownloadKey) -> bool {
        self.entries.iter().any(|entry| &entry.key == key)
    }

    /// FIFO 迭代（诊断；不修改）。
    pub fn iter(&self) -> impl Iterator<Item = &AutoDeferredEntry<T>> {
        self.entries.iter()
    }

    /// 清空（epoch dispose；不复位 id 计数）。
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(id: &str) -> DownloadKey {
        DownloadKey::chat(id)
    }

    fn drive(id: &str) -> DownloadKey {
        DownloadKey::drive("acc0000000001", id)
    }

    fn permits(grants: &[DownloadPermit]) -> Vec<u64> {
        grants.iter().map(|permit| permit.transfer_id).collect()
    }

    fn explicit(
        scheduler: &mut DownloadScheduler,
        key: DownloadKey,
        class: DownloadClass,
    ) -> SubscribeAck {
        scheduler
            .subscribe(key, class, SubscribeOrigin::Explicit)
            .expect("explicit subscribe")
    }

    fn auto(scheduler: &mut DownloadScheduler, key: DownloadKey) -> SubscribeAck {
        scheduler
            .subscribe(
                key,
                DownloadClass::Interactive,
                SubscribeOrigin::AutoPrefetch,
            )
            .expect("auto subscribe")
    }

    #[test]
    fn interactive_only_fills_single_slot_then_fifo() {
        let mut scheduler = DownloadScheduler::new();
        let first = explicit(&mut scheduler, chat("i1"), DownloadClass::Interactive);
        assert_eq!(permits(&first.permits), vec![first.transfer_id]);
        let second = explicit(&mut scheduler, chat("i2"), DownloadClass::Interactive);
        assert!(second.permits.is_empty());
        let third = explicit(&mut scheduler, chat("i3"), DownloadClass::Interactive);
        assert!(third.permits.is_empty());
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 1);
        assert_eq!(
            scheduler.waiting_ids(DownloadClass::Interactive),
            vec![second.transfer_id, third.transfer_id]
        );
        let next = scheduler.on_finished(first.transfer_id);
        assert_eq!(permits(&next), vec![second.transfer_id]);
        let next = scheduler.on_finished(second.transfer_id);
        assert_eq!(permits(&next), vec![third.transfer_id]);
        scheduler.on_finished(third.transfer_id);
        assert_eq!(scheduler.total_in_flight(), 0);
    }

    #[test]
    fn classes_have_fixed_slots_and_never_borrow_idle_slots() {
        let mut scheduler = DownloadScheduler::new();
        let i = explicit(&mut scheduler, chat("i"), DownloadClass::Interactive);
        let c = explicit(&mut scheduler, chat("c"), DownloadClass::ChatAttach);
        let d = explicit(&mut scheduler, drive("d"), DownloadClass::DriveBulk);
        assert_eq!(permits(&i.permits).len(), 1);
        assert_eq!(permits(&c.permits).len(), 1);
        assert_eq!(permits(&d.permits).len(), 1);
        assert_eq!(scheduler.total_in_flight(), 3);

        // ChatAttach waiting cannot use the Interactive/DriveBulk idle slots when we cancel theirs.
        let c2 = explicit(&mut scheduler, chat("c2"), DownloadClass::ChatAttach);
        assert!(c2.permits.is_empty());
        scheduler.on_finished(i.transfer_id);
        scheduler.on_finished(d.transfer_id);
        assert_eq!(
            scheduler.total_in_flight(),
            1,
            "ChatAttach max_in_flight=1, no borrow"
        );
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 1);
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 0);
        assert_eq!(scheduler.in_flight_len(DownloadClass::DriveBulk), 0);
    }

    #[test]
    fn waiting_caps_are_16_32_16_and_queuefull_is_atomic() {
        let mut scheduler = DownloadScheduler::new();
        explicit(&mut scheduler, chat("i0"), DownloadClass::Interactive);
        for n in 1..=16usize {
            let ack = explicit(
                &mut scheduler,
                chat(&format!("i{n}")),
                DownloadClass::Interactive,
            );
            assert!(ack.permits.is_empty());
        }
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 16);
        let before = scheduler.waiting_ids(DownloadClass::Interactive);
        let err = scheduler
            .subscribe(
                chat("i17"),
                DownloadClass::Interactive,
                SubscribeOrigin::Explicit,
            )
            .expect_err("17th explicit must fail");
        assert_eq!(
            err,
            DownloadSchedulerError::QueueFull {
                class: DownloadClass::Interactive,
                waiting: 16,
                capacity: 16,
            }
        );
        assert_eq!(scheduler.waiting_ids(DownloadClass::Interactive), before);
        assert_eq!(scheduler.total_in_flight(), 1);

        let mut chat_scheduler = DownloadScheduler::new();
        explicit(&mut chat_scheduler, chat("c0"), DownloadClass::ChatAttach);
        for n in 1..32usize {
            explicit(
                &mut chat_scheduler,
                chat(&format!("c{n}")),
                DownloadClass::ChatAttach,
            );
        }
        assert_eq!(chat_scheduler.waiting_len(DownloadClass::ChatAttach), 31); // c0 is in flight
        explicit(&mut chat_scheduler, chat("c32"), DownloadClass::ChatAttach);
        assert_eq!(chat_scheduler.waiting_len(DownloadClass::ChatAttach), 32);
        assert!(matches!(
            chat_scheduler.subscribe(
                chat("c33"),
                DownloadClass::ChatAttach,
                SubscribeOrigin::Explicit
            ),
            Err(DownloadSchedulerError::QueueFull {
                class: DownloadClass::ChatAttach,
                ..
            })
        ));

        let mut drive_scheduler = DownloadScheduler::new();
        explicit(&mut drive_scheduler, drive("d0"), DownloadClass::DriveBulk);
        for n in 1..16usize {
            explicit(
                &mut drive_scheduler,
                drive(&format!("d{n}")),
                DownloadClass::DriveBulk,
            );
        }
        assert_eq!(drive_scheduler.waiting_len(DownloadClass::DriveBulk), 15);
        explicit(&mut drive_scheduler, drive("d16"), DownloadClass::DriveBulk);
        assert_eq!(drive_scheduler.waiting_len(DownloadClass::DriveBulk), 16);
        assert!(matches!(
            drive_scheduler.subscribe(
                drive("d17"),
                DownloadClass::DriveBulk,
                SubscribeOrigin::Explicit
            ),
            Err(DownloadSchedulerError::QueueFull {
                class: DownloadClass::DriveBulk,
                ..
            })
        ));
    }

    #[test]
    fn same_key_subscriptions_share_one_transfer_and_one_permit() {
        let mut scheduler = DownloadScheduler::new();
        let a = explicit(&mut scheduler, chat("same"), DownloadClass::ChatAttach);
        assert_eq!(permits(&a.permits), vec![a.transfer_id]);
        let b = explicit(&mut scheduler, chat("same"), DownloadClass::ChatAttach);
        assert_eq!(b.transfer_id, a.transfer_id);
        assert!(b.permits.is_empty());
        assert_eq!(scheduler.subscriber_count(a.transfer_id), Some(2));
        assert!(b.subscription_id != a.subscription_id);
        assert_eq!(scheduler.total_in_flight(), 1);
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 0);
        let next = scheduler.on_finished(a.transfer_id);
        assert!(next.is_empty());
        assert!(!scheduler.contains_transfer(a.transfer_id));
        assert!(!scheduler.contains_subscription(a.subscription_id));
    }

    #[test]
    fn waiting_promotion_reorders_by_original_order_and_is_promote_only() {
        let mut scheduler = DownloadScheduler::new();
        let busy = explicit(&mut scheduler, chat("busy"), DownloadClass::ChatAttach);
        let low1 = explicit(&mut scheduler, chat("low1"), DownloadClass::ChatAttach);
        let low2 = explicit(&mut scheduler, chat("low2"), DownloadClass::ChatAttach);
        assert!(low1.permits.is_empty() && low2.permits.is_empty());
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 2);

        let promoted = explicit(&mut scheduler, chat("low1"), DownloadClass::Interactive);
        assert_eq!(promoted.transfer_id, low1.transfer_id);
        assert_eq!(
            promoted.outcome,
            SubscribeOutcome::JoinedWaiting { promoted: true }
        );
        assert_eq!(permits(&promoted.permits), vec![low1.transfer_id]);
        assert_eq!(
            scheduler.transfer_class(low1.transfer_id),
            Some(DownloadClass::Interactive)
        );
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 1);
        assert_eq!(
            scheduler.waiting_ids(DownloadClass::ChatAttach),
            vec![low2.transfer_id]
        );

        // Cancel the original ChatAttach subscriber: class stays Interactive (no downgrade).
        let ack = explicit(&mut scheduler, chat("low1"), DownloadClass::ChatAttach);
        assert_eq!(ack.transfer_id, low1.transfer_id);
        assert_eq!(
            scheduler.transfer_class(low1.transfer_id),
            Some(DownloadClass::Interactive)
        );
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 1);

        let _ = busy;
    }

    #[test]
    fn in_flight_join_does_not_promote_or_preempt() {
        let mut scheduler = DownloadScheduler::new();
        let drive_job = explicit(&mut scheduler, drive("d"), DownloadClass::DriveBulk);
        let joined = explicit(&mut scheduler, drive("d"), DownloadClass::Interactive);
        assert_eq!(joined.transfer_id, drive_job.transfer_id);
        assert_eq!(joined.outcome, SubscribeOutcome::JoinedInFlight);
        assert!(joined.permits.is_empty());
        assert_eq!(
            scheduler.transfer_class(drive_job.transfer_id),
            Some(DownloadClass::DriveBulk)
        );
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 0);
        assert_eq!(scheduler.in_flight_len(DownloadClass::DriveBulk), 1);
    }

    #[test]
    fn promotion_blocked_when_target_queue_full_and_no_side_effect() {
        let mut scheduler = DownloadScheduler::new();
        // Fill Interactive waiting to cap 16: one in-flight + 15 waiting.
        let mut interactive = Vec::new();
        for n in 0..16 {
            interactive.push(explicit(
                &mut scheduler,
                chat(&format!("i{n}")),
                DownloadClass::Interactive,
            ));
        }
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 15);
        let _ = explicit(&mut scheduler, chat("c0"), DownloadClass::ChatAttach);
        let low = explicit(&mut scheduler, chat("c-wait"), DownloadClass::ChatAttach);
        assert!(low.permits.is_empty());
        // Add one more interactive wait (cap 16) then try promotion of low -> target full.
        let _ = explicit(&mut scheduler, chat("i16"), DownloadClass::Interactive);
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 16);
        let ack = explicit(&mut scheduler, chat("c-wait"), DownloadClass::Interactive);
        assert_eq!(
            ack.outcome,
            SubscribeOutcome::JoinedWaiting { promoted: false }
        );
        assert!(ack.permits.is_empty());
        assert_eq!(
            scheduler.transfer_class(low.transfer_id),
            Some(DownloadClass::ChatAttach)
        );
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 16);
        let _ = interactive;
        let _ = scheduler;
    }

    #[test]
    fn last_subscriber_cancel_waiting_is_zero_permit_and_other_subscribers_keep_transfer() {
        let mut scheduler = DownloadScheduler::new();
        let busy = explicit(&mut scheduler, chat("busy"), DownloadClass::ChatAttach);
        let waiting = explicit(&mut scheduler, chat("waiting"), DownloadClass::ChatAttach);
        let second = explicit(&mut scheduler, chat("waiting"), DownloadClass::ChatAttach);

        assert_eq!(
            scheduler.cancel_subscription(second.subscription_id),
            CancelOutcome::Detached
        );
        assert!(scheduler.contains_transfer(waiting.transfer_id));
        assert_eq!(
            scheduler.cancel_subscription(waiting.subscription_id),
            CancelOutcome::CancelledQueued {
                transfer_id: waiting.transfer_id
            }
        );
        assert!(!scheduler.contains_transfer(waiting.transfer_id));
        assert!(scheduler.waiting_ids(DownloadClass::ChatAttach).is_empty());
        assert_eq!(
            scheduler.cancel_subscription(waiting.subscription_id),
            CancelOutcome::Noop
        );
        scheduler.on_finished(busy.transfer_id);
    }

    #[test]
    fn last_subscriber_cancel_in_flight_holds_slot_until_finish() {
        let mut scheduler = DownloadScheduler::new();
        let a = explicit(&mut scheduler, chat("a"), DownloadClass::ChatAttach);
        let b = explicit(&mut scheduler, chat("b"), DownloadClass::ChatAttach);
        assert_eq!(
            scheduler.cancel_subscription(a.subscription_id),
            CancelOutcome::CancelInFlight {
                transfer_id: a.transfer_id
            }
        );
        assert!(scheduler.is_cancelling(a.transfer_id));
        assert_eq!(scheduler.in_flight_len(DownloadClass::ChatAttach), 1);
        assert!(
            scheduler
                .waiting_ids(DownloadClass::ChatAttach)
                .contains(&b.transfer_id)
        );
        // Same key can start a new transfer while old cancelling still holds the slot.
        let a2 = explicit(&mut scheduler, chat("a"), DownloadClass::ChatAttach);
        assert_ne!(a2.transfer_id, a.transfer_id);
        assert!(a2.permits.is_empty());
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 2);
        let grants = scheduler.on_finished(a.transfer_id);
        assert_eq!(permits(&grants), vec![b.transfer_id]);
        assert_eq!(scheduler.in_flight_len(DownloadClass::ChatAttach), 1);
        assert!(scheduler.contains_transfer(a2.transfer_id));
        scheduler.on_finished(b.transfer_id);
        scheduler.on_finished(a2.transfer_id);
    }

    #[test]
    fn cancel_and_finish_unknown_ids_are_noop_and_unknown_finish_no_dispatch() {
        let mut scheduler = DownloadScheduler::new();
        assert_eq!(scheduler.cancel_subscription(999), CancelOutcome::Noop);
        assert!(scheduler.on_finished(999).is_empty());
        let a = explicit(&mut scheduler, chat("a"), DownloadClass::ChatAttach);
        assert!(scheduler.on_finished(a.transfer_id).is_empty());
        assert!(scheduler.on_finished(a.transfer_id).is_empty()); // duplicate
    }

    #[test]
    fn clear_drops_everything_but_does_not_reuse_ids() {
        let mut scheduler = DownloadScheduler::new();
        let a = explicit(&mut scheduler, chat("a"), DownloadClass::ChatAttach);
        let b = explicit(&mut scheduler, chat("b"), DownloadClass::ChatAttach);
        assert_eq!(
            permits(&scheduler.on_finished(a.transfer_id)),
            vec![b.transfer_id]
        );
        scheduler.clear();
        assert_eq!(scheduler.total_in_flight(), 0);
        assert_eq!(scheduler.waiting_len(DownloadClass::ChatAttach), 0);
        assert!(!scheduler.contains_transfer(b.transfer_id));
        assert!(!scheduler.contains_subscription(b.subscription_id));
        assert!(scheduler.on_finished(b.transfer_id).is_empty());
        assert_eq!(
            scheduler.cancel_subscription(a.subscription_id),
            CancelOutcome::Noop
        );
        let c = explicit(&mut scheduler, chat("a"), DownloadClass::ChatAttach);
        assert!(c.transfer_id > b.transfer_id);
        assert!(c.subscription_id > b.subscription_id);
    }

    #[test]
    fn auto_waterline_is_eight_waiting_and_does_not_count_inflight() {
        let mut scheduler = DownloadScheduler::new();
        let first = auto(&mut scheduler, chat("a0"));
        assert_eq!(permits(&first.permits), vec![first.transfer_id]);
        for n in 1..=8usize {
            let ack = auto(&mut scheduler, chat(&format!("a{n}")));
            assert!(ack.permits.is_empty());
        }
        assert_eq!(scheduler.auto_waiting_len(DownloadClass::Interactive), 8);
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 8);
        let err = scheduler
            .subscribe(
                chat("a9"),
                DownloadClass::Interactive,
                SubscribeOrigin::AutoPrefetch,
            )
            .expect_err("9th auto waiting must be deferred");
        assert!(matches!(
            err,
            DownloadSchedulerError::AutoPrefetchDeferred {
                class: DownloadClass::Interactive,
                auto_waiting: 8,
                auto_cap: 8,
                ..
            }
        ));
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 8);
        // A normal explicit request can still enter the remaining waiting slots.
        let excerpt = explicit(&mut scheduler, chat("explicit"), DownloadClass::Interactive);
        assert!(excerpt.permits.is_empty());
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 9);
    }

    #[test]
    fn auto_is_rejected_for_chat_and_drive_and_explicit_is_not_limited_by_auto_waterline() {
        let mut scheduler = DownloadScheduler::new();
        assert_eq!(
            scheduler.subscribe(
                chat("c"),
                DownloadClass::ChatAttach,
                SubscribeOrigin::AutoPrefetch
            ),
            Err(DownloadSchedulerError::InvalidOrigin {
                class: DownloadClass::ChatAttach
            })
        );
        assert_eq!(
            scheduler.subscribe(
                drive("d"),
                DownloadClass::DriveBulk,
                SubscribeOrigin::AutoPrefetch
            ),
            Err(DownloadSchedulerError::InvalidOrigin {
                class: DownloadClass::DriveBulk
            })
        );
        for n in 0..9usize {
            auto(&mut scheduler, chat(&format!("a{n}")));
        }
        assert_eq!(scheduler.auto_waiting_len(DownloadClass::Interactive), 8);
        for n in 0..8usize {
            let ack = explicit(
                &mut scheduler,
                chat(&format!("e{n}")),
                DownloadClass::Interactive,
            );
            assert!(
                ack.permits.is_empty() || n == 0,
                "explicit fill remaining slots"
            );
        }
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 16);
        // Auto is deferred at total waiting full too.
        let err = auto_err(&mut scheduler, chat("later"));
        assert!(matches!(
            err,
            DownloadSchedulerError::AutoPrefetchDeferred { .. }
        ));
        // Explicit is QueueFull at total waiting full.
        assert!(matches!(
            scheduler.subscribe(
                chat("e-more"),
                DownloadClass::Interactive,
                SubscribeOrigin::Explicit
            ),
            Err(DownloadSchedulerError::QueueFull {
                class: DownloadClass::Interactive,
                capacity: 16,
                ..
            })
        ));
    }

    fn auto_err(scheduler: &mut DownloadScheduler, key: DownloadKey) -> DownloadSchedulerError {
        scheduler
            .subscribe(
                key,
                DownloadClass::Interactive,
                SubscribeOrigin::AutoPrefetch,
            )
            .expect_err("expected auto deferred")
    }

    #[test]
    fn explicit_join_keeps_auto_origin_and_does_not_leak_waterline_after_exit() {
        let mut scheduler = DownloadScheduler::new();
        // First auto gets in-flight, fill auto waiting to 8 (transfers a1..a8).
        let _inflight = auto(&mut scheduler, chat("a0"));
        for n in 1..=8usize {
            auto(&mut scheduler, chat(&format!("a{n}")));
        }
        assert_eq!(scheduler.auto_waiting_len(DownloadClass::Interactive), 8);
        // Explicit click joins the auto-origin waiting transfer: it is NOT an origin upgrade;
        // the auto waiting count must stay 8 (waterline cannot leak).
        let target = explicit(&mut scheduler, chat("a1"), DownloadClass::Interactive);
        assert_eq!(
            target.outcome,
            SubscribeOutcome::JoinedWaiting { promoted: false }
        );
        assert!(target.permits.is_empty());
        assert_eq!(scheduler.auto_waiting_len(DownloadClass::Interactive), 8);
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 8);
        assert!(matches!(
            auto_err(&mut scheduler, chat("a9")),
            DownloadSchedulerError::AutoPrefetchDeferred { .. }
        ));
        // Explicit subscriber leaves; transfer is still auto-origin, auto count unaffected.
        assert_eq!(
            scheduler.cancel_subscription(target.subscription_id),
            CancelOutcome::Detached
        );
        assert!(scheduler.contains_transfer(target.transfer_id));
        assert_eq!(scheduler.auto_waiting_len(DownloadClass::Interactive), 8);
        assert!(matches!(
            auto_err(&mut scheduler, chat("a9")),
            DownloadSchedulerError::AutoPrefetchDeferred { .. }
        ));
    }

    #[test]
    fn auto_origin_validation_precedes_active_key_join() {
        let mut scheduler = DownloadScheduler::new();
        let chat_ack = explicit(
            &mut scheduler,
            chat("active-chat"),
            DownloadClass::ChatAttach,
        );
        assert_eq!(permits(&chat_ack.permits), vec![chat_ack.transfer_id]);
        let before_sub = scheduler.subscriber_count(chat_ack.transfer_id);
        // Same active key but AutoPrefetch+ChatAttach must be InvalidOrigin, never join.
        let err = scheduler
            .subscribe(
                chat("active-chat"),
                DownloadClass::ChatAttach,
                SubscribeOrigin::AutoPrefetch,
            )
            .expect_err("Auto+ChatAttach must be invalid even for active key");
        assert_eq!(
            err,
            DownloadSchedulerError::InvalidOrigin {
                class: DownloadClass::ChatAttach
            }
        );
        assert_eq!(scheduler.subscriber_count(chat_ack.transfer_id), before_sub);
        let drive_ack = explicit(
            &mut scheduler,
            drive("active-drive"),
            DownloadClass::DriveBulk,
        );
        assert!(matches!(
            scheduler.subscribe(
                drive("active-drive"),
                DownloadClass::DriveBulk,
                SubscribeOrigin::AutoPrefetch,
            ),
            Err(DownloadSchedulerError::InvalidOrigin {
                class: DownloadClass::DriveBulk
            })
        ));
        assert_eq!(scheduler.subscriber_count(drive_ack.transfer_id), Some(1));
    }

    #[test]
    fn ten_image_message_scenario_with_one_inflight_eight_auto_waiting_and_one_deferred() {
        let mut scheduler = DownloadScheduler::new();
        let mut ids = Vec::new();
        for n in 0..9usize {
            let ack = auto(&mut scheduler, chat(&format!("img{n}")));
            ids.push(ack.transfer_id);
        }
        assert_eq!(scheduler.in_flight_len(DownloadClass::Interactive), 1);
        assert_eq!(scheduler.auto_waiting_len(DownloadClass::Interactive), 8);
        let err = auto_err(&mut scheduler, chat("img9"));
        assert!(matches!(
            err,
            DownloadSchedulerError::AutoPrefetchDeferred { .. }
        ));
        // Explicit clicked preview still gets a waiting slot.
        let explicit_click = explicit(
            &mut scheduler,
            chat("click-preview"),
            DownloadClass::Interactive,
        );
        assert!(explicit_click.permits.is_empty());
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 9);

        // Complete in-flight; next auto/FIFO gets slot, deferred one can then be admitted later.
        let grants = scheduler.on_finished(ids[0]);
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].transfer_id, ids[1]);
        // Now auto-deferred can be retried by adapter after this finish.
        let retry = auto(&mut scheduler, chat("img9"));
        assert!(
            retry.permits.is_empty(),
            "auto waiting has room (7 after grant)"
        );
        assert_eq!(scheduler.waiting_len(DownloadClass::Interactive), 9);
    }

    #[test]
    fn auto_deferred_queue_capacity_fifo_and_remove() {
        let mut queue = AutoDeferredQueue::<u32>::new(2);
        let a = queue
            .enqueue(chat("a"), DownloadClass::Interactive, 10)
            .expect("enqueue a");
        let b = queue
            .enqueue(chat("b"), DownloadClass::Interactive, 20)
            .expect("enqueue b");
        assert_eq!(queue.len(), 2);
        assert!(queue.contains_key(&chat("a")));
        assert!(matches!(
            queue.enqueue(chat("c"), DownloadClass::Interactive, 30),
            Err(AutoDeferredQueueFull { capacity: 2 })
        ));
        assert_eq!(queue.peek_front().expect("front").payload, 10);
        assert_eq!(queue.remove(a), Some(10));
        assert_eq!(queue.len(), 1);
        let c = queue
            .enqueue(chat("c"), DownloadClass::Interactive, 30)
            .expect("enqueue c after remove");
        assert_ne!(c, a, "deferred ids are not reused after remove");
        assert_eq!(queue.pop_front().expect("b").id, b);
        let c_entry = queue.pop_front().expect("c");
        assert_eq!((c_entry.id, c_entry.payload), (c, 30));
        assert!(queue.is_empty());
        queue.clear();
    }
}
