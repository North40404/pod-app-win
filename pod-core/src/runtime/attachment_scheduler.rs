//! 附件上传共享调度器（attachment-send-contract v0 §4/§6.2）。
//!
//! 纯状态机、无 I/O、无时钟读取：所有时间由调用方传 now_ms（确定性向量测试）。
//! 默认容量按契约 Q6 推荐默认：全局 2；ChatSend / DriveUpload 各保底 1、类内 2、
//! 等待队列 20 / 8；FIFO、空闲借位、无抢占；429 全局暂停；取消/permit 显式归还。
//!
//! 上传执行（网络/文件流/进度）由宿主适配器负责；调度/许可生命周期只在这里。

use std::collections::{HashMap, VecDeque};

/// 上传类别（第一批 UI 只产生 ChatSend；DriveUpload 类保留供下一批网盘上传）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum UploadClass {
    /// 聊天附件 POST /attachments。
    ChatSend,
    /// 网盘上传 POST /drive/files（本批仅调度器类/单测，不出 UI）。
    DriveUpload,
}

impl UploadClass {
    /// 固定遍历顺序：ChatSend 先于 DriveUpload（保底/剩余位分配）。
    pub const ALL: [Self; 2] = [Self::ChatSend, Self::DriveUpload];

    /// 数组索引。
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::ChatSend => 0,
            Self::DriveUpload => 1,
        }
    }

    /// 独立等待队列 cap（只计 waiting，不计 in-flight）。
    #[must_use]
    pub const fn queue_capacity(self) -> usize {
        match self {
            Self::ChatSend => 20,
            Self::DriveUpload => 8,
        }
    }

    /// 该类保底并发位。
    #[must_use]
    pub const fn reserved(self) -> u32 {
        1
    }

    /// 该类 in-flight 上限（空闲可借到 2；全局仍 ≤2）。
    #[must_use]
    pub const fn max_in_flight(self) -> u32 {
        2
    }
}

/// 调度错误（对应 CoreError::Backpressure / FfiError::Backpressure 的稳定 reason）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SchedulerError {
    /// 该类 waiting + 本次批量 > cap：整批拒绝、不改已有队列。
    #[error(
        "upload queue full for {class:?}: waiting {waiting} + requested {requested} > {capacity}"
    )]
    QueueFull {
        /// 所属类。
        class: UploadClass,
        /// 当前 waiting 数（不含 in-flight）。
        waiting: usize,
        /// 本次批量想入队数量。
        requested: usize,
        /// 该类 cap。
        capacity: usize,
    },
    /// 同一 upload_id 已在等待/在途/本批重复。
    #[error("duplicate upload id in scheduler: {upload_id}")]
    DuplicateUploadId {
        /// 重复 id。
        upload_id: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WaitingJob {
    upload_id: u64,
    attempt: u32,
    order: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InFlightJob {
    class: UploadClass,
    attempt: u32,
    order: u64,
}

/// 一次获批的许可（调用方取得后启动/记录一次 attempt；任务真正退出时调用 on_finished）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadPermit {
    /// 逻辑上传 id。
    pub upload_id: u64,
    /// 许可类别。
    pub class: UploadClass,
    /// 本次 attempt（首次=1；429 重排后 +1；手动重试由入队参数决定）。
    pub attempt: u32,
}

/// 上传调度纯状态机。
#[derive(Debug, Clone)]
pub struct UploadScheduler {
    global_max: u32,
    waiting: [VecDeque<WaitingJob>; 2],
    in_flight: HashMap<u64, InFlightJob>,
    in_flight_count: [u32; 2],
    next_order: u64,
    pause_until_ms: Option<u64>,
}

impl Default for UploadScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl UploadScheduler {
    /// 契约默认：全局 2；ChatSend/DriveUpload 各保底 1、类内上限 2、队列 20/8。
    #[must_use]
    pub fn new() -> Self {
        Self {
            global_max: 2,
            waiting: [VecDeque::new(), VecDeque::new()],
            in_flight: HashMap::new(),
            in_flight_count: [0, 0],
            next_order: 0,
            pause_until_ms: None,
        }
    }

    /// 原子批量入队（同一批按传入顺序赋予 FIFO 序号），随后立即运行 dispatch。
    ///
    /// 先检查该类全部批次都不超 cap（及无重复 id）；任一失败整批不改队列。
    pub fn enqueue_batch(
        &mut self,
        jobs: &[(u64, UploadClass)],
        now_ms: u64,
    ) -> Result<Vec<UploadPermit>, SchedulerError> {
        for (index, &(upload_id, _)) in jobs.iter().enumerate() {
            if self.contains_upload_id(upload_id)
                || jobs[..index].iter().any(|&(other, _)| other == upload_id)
            {
                return Err(SchedulerError::DuplicateUploadId { upload_id });
            }
        }
        let mut requested = [0_usize; 2];
        for &(_, class) in jobs {
            requested[class.index()] += 1;
        }
        for class in UploadClass::ALL {
            let waiting = self.waiting[class.index()].len();
            let request = requested[class.index()];
            if request > 0 && waiting + request > class.queue_capacity() {
                return Err(SchedulerError::QueueFull {
                    class,
                    waiting,
                    requested: request,
                    capacity: class.queue_capacity(),
                });
            }
        }
        for &(upload_id, class) in jobs {
            let order = self.next_order;
            self.next_order = self.next_order.wrapping_add(1);
            self.waiting[class.index()].push_back(WaitingJob {
                upload_id,
                attempt: 1,
                order,
            });
        }
        Ok(self.dispatch(now_ms))
    }

    /// 手动重试：Failed 项重新排到该类 FIFO 尾部（不可插队）；attempt 由调用方给定。
    pub fn enqueue_retry_tail(
        &mut self,
        upload_id: u64,
        class: UploadClass,
        attempt: u32,
        now_ms: u64,
    ) -> Result<Vec<UploadPermit>, SchedulerError> {
        if self.contains_upload_id(upload_id) {
            return Err(SchedulerError::DuplicateUploadId { upload_id });
        }
        let waiting = self.waiting[class.index()].len();
        if waiting + 1 > class.queue_capacity() {
            return Err(SchedulerError::QueueFull {
                class,
                waiting,
                requested: 1,
                capacity: class.queue_capacity(),
            });
        }
        let order = self.next_order;
        self.next_order = self.next_order.wrapping_add(1);
        self.waiting[class.index()].push_back(WaitingJob {
            upload_id,
            attempt,
            order,
        });
        Ok(self.dispatch(now_ms))
    }

    /// 调度循环（§4.3）：先两类保底，再剩余共享位；不暂停才发放，每类只从 FIFO 头取。
    pub fn dispatch(&mut self, now_ms: u64) -> Vec<UploadPermit> {
        let mut grants = Vec::new();
        if self.is_paused(now_ms) {
            return grants;
        }
        loop {
            if self.total_in_flight() >= self.global_max {
                break;
            }
            let mut granted = false;
            // 1) 保底欠债：ChatSend → DriveUpload。
            for class in UploadClass::ALL {
                if self.total_in_flight() >= self.global_max {
                    break;
                }
                if !self.waiting[class.index()].is_empty()
                    && self.in_flight_count[class.index()] < class.reserved()
                {
                    grants.push(self.grant_one(class));
                    granted = true;
                }
            }
            if self.total_in_flight() >= self.global_max {
                break;
            }
            // 2) 剩余共享位：ChatSend → DriveUpload；类内上限 2。
            for class in UploadClass::ALL {
                if self.total_in_flight() >= self.global_max {
                    break;
                }
                if !self.waiting[class.index()].is_empty()
                    && self.in_flight_count[class.index()] < class.max_in_flight()
                {
                    grants.push(self.grant_one(class));
                    granted = true;
                }
            }
            if !granted {
                break;
            }
        }
        grants
    }

    /// 任务真正退出（完成/失败/取消/超时）后归还 permit 并继续调度。
    ///
    /// 未知 upload_id（重复归还/旧 epoch 迟到）无副作用。
    pub fn on_finished(&mut self, upload_id: u64, now_ms: u64) -> Vec<UploadPermit> {
        let Some(job) = self.in_flight.remove(&upload_id) else {
            return Vec::new();
        };
        let index = job.class.index();
        self.in_flight_count[index] = self.in_flight_count[index].saturating_sub(1);
        self.dispatch(now_ms)
    }

    /// 429 rate_limited：归还 in-flight，全局暂停到 now + retry_after，并将该 job（可选）
    /// 按原 FIFO 序号放回 waiting（attempt+1；不改变同类其他 job 的相对顺序）。
    ///
    /// 返回本次暂停后仍可能获准的许可（retry_after=0 时可能立即重排）；通常为空。
    pub fn on_rate_limited(
        &mut self,
        upload_id: u64,
        retry_after_ms: u64,
        now_ms: u64,
        retry_allowed: bool,
    ) -> Vec<UploadPermit> {
        let Some(job) = self.in_flight.remove(&upload_id) else {
            return Vec::new();
        };
        let index = job.class.index();
        self.in_flight_count[index] = self.in_flight_count[index].saturating_sub(1);
        let until = now_ms.saturating_add(retry_after_ms);
        self.pause_until_ms = Some(
            self.pause_until_ms
                .map_or(until, |previous| previous.max(until)),
        );
        if retry_allowed {
            self.insert_ordered(
                job.class,
                WaitingJob {
                    upload_id,
                    attempt: job.attempt.saturating_add(1),
                    order: job.order,
                },
            );
        }
        self.dispatch(now_ms)
    }

    /// 排队取消：从 waiting 移除，零网络、不占 permit。返回是否找到并移除。
    pub fn cancel_queued(&mut self, upload_id: u64) -> bool {
        for class in UploadClass::ALL {
            if let Some(position) = self.waiting[class.index()]
                .iter()
                .position(|job| job.upload_id == upload_id)
            {
                self.waiting[class.index()].remove(position);
                return true;
            }
        }
        false
    }

    /// 清空所有等待/在途状态与暂停（account switch / logout / epoch dispose）。
    /// 调用方同时递增自己的 epoch，旧任务的迟到 on_finished 将因找不到 id 无副作用。
    pub fn clear(&mut self) {
        self.waiting = [VecDeque::new(), VecDeque::new()];
        self.in_flight.clear();
        self.in_flight_count = [0, 0];
        self.next_order = 0;
        self.pause_until_ms = None;
    }

    /// 当前时间是否处于全局暂停。
    #[must_use]
    pub fn is_paused(&self, now_ms: u64) -> bool {
        self.pause_until_ms.is_some_and(|until| now_ms < until)
    }

    /// 暂停截止毫秒（None = 无暂停）。
    #[must_use]
    pub fn pause_until_ms(&self) -> Option<u64> {
        self.pause_until_ms
    }

    /// 某类 waiting 数。
    #[must_use]
    pub fn waiting_len(&self, class: UploadClass) -> usize {
        self.waiting[class.index()].len()
    }

    /// 某类 in-flight 数。
    #[must_use]
    pub fn in_flight_len(&self, class: UploadClass) -> u32 {
        self.in_flight_count[class.index()]
    }

    /// 全局 in-flight 数（恒 ≤2）。
    #[must_use]
    pub fn total_in_flight(&self) -> u32 {
        self.in_flight_count.iter().sum()
    }

    /// 某类 waiting 的 FIFO upload_id 次序（诊断/测试）。
    #[must_use]
    pub fn waiting_ids(&self, class: UploadClass) -> Vec<u64> {
        self.waiting[class.index()]
            .iter()
            .map(|job| job.upload_id)
            .collect()
    }

    /// 某类 in-flight 的 upload_id（诊断/测试；顺序不保证）。
    #[must_use]
    pub fn in_flight_ids(&self, class: UploadClass) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .in_flight
            .iter()
            .filter_map(|(&id, job)| (job.class == class).then_some(id))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// 判断 upload_id 是否仍被调度器承认（waiting 或在途）。
    #[must_use]
    pub fn contains_upload_id(&self, upload_id: u64) -> bool {
        self.in_flight.contains_key(&upload_id)
            || self
                .waiting
                .iter()
                .any(|queue| queue.iter().any(|job| job.upload_id == upload_id))
    }

    fn grant_one(&mut self, class: UploadClass) -> UploadPermit {
        let job = self.waiting[class.index()]
            .pop_front()
            .expect("grant_one called only for non-empty waiting queue");
        self.in_flight_count[class.index()] += 1;
        self.in_flight.insert(
            job.upload_id,
            InFlightJob {
                class,
                attempt: job.attempt,
                order: job.order,
            },
        );
        UploadPermit {
            upload_id: job.upload_id,
            class,
            attempt: job.attempt,
        }
    }

    fn insert_ordered(&mut self, class: UploadClass, job: WaitingJob) {
        let queue = &mut self.waiting[class.index()];
        let position = queue
            .iter()
            .position(|existing| existing.order > job.order)
            .unwrap_or(queue.len());
        queue.insert(position, job);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(grants: &[UploadPermit]) -> Vec<u64> {
        grants.iter().map(|permit| permit.upload_id).collect()
    }

    fn chat(id: u64) -> (u64, UploadClass) {
        (id, UploadClass::ChatSend)
    }

    fn drive(id: u64) -> (u64, UploadClass) {
        (id, UploadClass::DriveUpload)
    }

    #[test]
    fn chat_only_uses_both_slots_then_strict_fifo() {
        let mut scheduler = UploadScheduler::new();
        let grants = scheduler
            .enqueue_batch(&[chat(1), chat(2), chat(3), chat(4), chat(5)], 0)
            .expect("enqueue");
        assert_eq!(ids(&grants), vec![1, 2]);
        assert_eq!(scheduler.waiting_ids(UploadClass::ChatSend), vec![3, 4, 5]);
        assert_eq!(scheduler.total_in_flight(), 2);

        assert_eq!(ids(&scheduler.on_finished(1, 10)), vec![3]);
        assert_eq!(ids(&scheduler.on_finished(2, 20)), vec![4]);
        assert_eq!(ids(&scheduler.on_finished(3, 30)), vec![5]);
        assert!(scheduler.on_finished(4, 40).is_empty());
        assert!(scheduler.on_finished(5, 50).is_empty());
        assert_eq!(scheduler.total_in_flight(), 0);
        assert!(scheduler.waiting_ids(UploadClass::ChatSend).is_empty());
    }

    #[test]
    fn chat_and_drive_both_wait_keep_one_reserved_each_and_cap_two_global() {
        let mut scheduler = UploadScheduler::new();
        let grants = scheduler
            .enqueue_batch(
                &[chat(1), chat(2), chat(3), chat(4), drive(10), drive(11)],
                0,
            )
            .expect("enqueue");
        assert_eq!(
            ids(&grants),
            vec![1, 10],
            "both classes wait -> reserved 1+1"
        );

        let mut in_flight = 2_u32;
        let mut finished = vec![1_u64, 10_u64];
        while scheduler.waiting_len(UploadClass::ChatSend) > 0
            || scheduler.waiting_len(UploadClass::DriveUpload) > 0
        {
            let next = if in_flight > 0 {
                finished.remove(0)
            } else {
                panic!("no in-flight to finish");
            };
            let grants = scheduler.on_finished(next, 100 + next);
            assert!(scheduler.total_in_flight() <= 2);
            in_flight = scheduler.total_in_flight();
            for permit in grants {
                in_flight += 1;
                finished.push(permit.upload_id);
                finished.sort_unstable();
            }
            if scheduler.waiting_len(UploadClass::ChatSend) > 0 {
                assert!(
                    scheduler.in_flight_len(UploadClass::ChatSend) >= 1,
                    "Chat has waiting -> Chat must keep >=1 (unless just released all)"
                );
            }
            if scheduler.waiting_len(UploadClass::DriveUpload) > 0 {
                assert!(scheduler.in_flight_len(UploadClass::DriveUpload) >= 1);
            }
            if in_flight == 0 {
                break;
            }
            // Guarantee progress even if assertion logic above is changed later.
            if finished.is_empty() {
                break;
            }
        }
    }

    #[test]
    fn idle_borrowing_and_no_preemption_restore_chat_reserve_next_release() {
        let mut scheduler = UploadScheduler::new();
        assert_eq!(
            ids(&scheduler.enqueue_batch(&[drive(10), drive(11)], 0).unwrap()),
            vec![10, 11]
        );
        // Chat arrives while Drive borrowed both slots: no preemption (no permit yet).
        assert!(scheduler.enqueue_batch(&[chat(1)], 1).unwrap().is_empty());
        assert_eq!(scheduler.in_flight_len(UploadClass::DriveUpload), 2);
        assert_eq!(scheduler.in_flight_len(UploadClass::ChatSend), 0);

        // First release: Chat reserved wins, Drive remains 1; total stays 2.
        let grants = scheduler.on_finished(10, 2);
        assert_eq!(ids(&grants), vec![1]);
        assert_eq!(scheduler.in_flight_len(UploadClass::ChatSend), 1);
        assert_eq!(scheduler.in_flight_len(UploadClass::DriveUpload), 1);

        // Chat now has waiters again: next release from Drive cannot let Drive take both.
        assert!(scheduler.enqueue_batch(&[chat(2)], 3).unwrap().is_empty());
        let grants = scheduler.on_finished(11, 4);
        assert_eq!(
            ids(&grants),
            vec![2],
            "Chat leftover should take the freed slot"
        );
        assert_eq!(scheduler.in_flight_len(UploadClass::ChatSend), 2);
        assert_eq!(scheduler.in_flight_len(UploadClass::DriveUpload), 0);

        // Drive still gets a reserved slot when it has waiters and Chat is in flight.
        assert!(scheduler.enqueue_batch(&[drive(12)], 5).unwrap().is_empty());
        let grants = scheduler.on_finished(1, 6);
        assert_eq!(ids(&grants), vec![12]);
        assert_eq!(scheduler.in_flight_len(UploadClass::ChatSend), 1);
        assert_eq!(scheduler.in_flight_len(UploadClass::DriveUpload), 1);
    }

    #[test]
    fn drive_only_can_fill_both_slots_and_chat_only_can_fill_both() {
        let mut drive_scheduler = UploadScheduler::new();
        let grants = drive_scheduler
            .enqueue_batch(&[drive(1), drive(2), drive(3)], 0)
            .unwrap();
        assert_eq!(ids(&grants), vec![1, 2]);
        assert_eq!(
            drive_scheduler.waiting_ids(UploadClass::DriveUpload),
            vec![3]
        );

        let mut chat_scheduler = UploadScheduler::new();
        let grants = chat_scheduler
            .enqueue_batch(&[chat(1), chat(2), chat(3)], 0)
            .unwrap();
        assert_eq!(ids(&grants), vec![1, 2]);
        assert_eq!(chat_scheduler.waiting_ids(UploadClass::ChatSend), vec![3]);
    }

    #[test]
    fn queue_caps_are_atomic_and_independent_per_class() {
        let mut scheduler = UploadScheduler::new();
        let batch: Vec<(u64, UploadClass)> = (0..18).map(|i| chat(100 + i)).collect();
        let grants = scheduler.enqueue_batch(&batch, 0).unwrap();
        assert_eq!(grants.len(), 2);
        assert_eq!(scheduler.waiting_len(UploadClass::ChatSend), 16);

        // Atomic: waiting 16 + requested 4 = 20 would fit, but 16+5=21 must reject all 5.
        let too_many: Vec<(u64, UploadClass)> = (0..5).map(|i| chat(500 + i)).collect();
        let err = scheduler.enqueue_batch(&too_many, 1).unwrap_err();
        assert!(matches!(
            err,
            SchedulerError::QueueFull {
                class: UploadClass::ChatSend,
                waiting: 16,
                requested: 5,
                capacity: 20
            }
        ));
        assert_eq!(
            scheduler.waiting_len(UploadClass::ChatSend),
            16,
            "atomic rejection"
        );
        assert!(
            scheduler
                .waiting_ids(UploadClass::ChatSend)
                .iter()
                .all(|id| *id < 500)
        );

        // Fill exactly to 20 waiting (2 more); another single fails.
        let two: Vec<(u64, UploadClass)> = (0..4).map(|i| chat(600 + i)).collect();
        let grants = scheduler.enqueue_batch(&two, 2).unwrap();
        assert_eq!(grants.len(), 0);
        assert_eq!(scheduler.waiting_len(UploadClass::ChatSend), 20);
        assert!(matches!(
            scheduler.enqueue_batch(&[chat(999)], 3).unwrap_err(),
            SchedulerError::QueueFull {
                class: UploadClass::ChatSend,
                waiting: 20,
                requested: 1,
                capacity: 20
            }
        ));

        // Drive has its own cap 8 and is unaffected by Chat full.
        let drive_batch: Vec<(u64, UploadClass)> = (0..8).map(|i| drive(1000 + i)).collect();
        assert_eq!(scheduler.enqueue_batch(&drive_batch, 4).unwrap().len(), 0);
        assert_eq!(scheduler.waiting_len(UploadClass::DriveUpload), 8);
        assert!(matches!(
            scheduler.enqueue_batch(&[drive(2000)], 5).unwrap_err(),
            SchedulerError::QueueFull {
                class: UploadClass::DriveUpload,
                waiting: 8,
                requested: 1,
                capacity: 8
            }
        ));
        assert_eq!(scheduler.waiting_len(UploadClass::ChatSend), 20);
        assert_eq!(scheduler.total_in_flight(), 2);
    }

    #[test]
    fn cancel_queued_is_zero_permit_and_finish_never_leaks_permits() {
        let mut scheduler = UploadScheduler::new();
        assert_eq!(
            ids(&scheduler
                .enqueue_batch(&[chat(1), chat(2), chat(3)], 0)
                .unwrap()),
            vec![1, 2]
        );
        assert!(scheduler.cancel_queued(3));
        assert!(!scheduler.cancel_queued(3));
        assert!(!scheduler.cancel_queued(999));
        assert!(scheduler.waiting_ids(UploadClass::ChatSend).is_empty());
        assert_eq!(scheduler.total_in_flight(), 2);
        assert!(scheduler.on_finished(1, 10).is_empty());
        assert!(scheduler.on_finished(2, 20).is_empty());
        assert_eq!(scheduler.total_in_flight(), 0);

        // 100 cancelled/unknown returns must not poison permit counts; new uploads still start.
        for i in 0..100 {
            assert!(scheduler.on_finished(10_000 + i, 30).is_empty());
        }
        let grants = scheduler
            .enqueue_batch(&[chat(10), chat(11), chat(12)], 30)
            .unwrap();
        assert_eq!(ids(&grants), vec![10, 11]);
        assert_eq!(scheduler.total_in_flight(), 2);
        assert_eq!(ids(&scheduler.on_finished(10, 31)), vec![12]);
        assert!(scheduler.on_finished(11, 32).is_empty());
        assert!(scheduler.on_finished(12, 33).is_empty());
        assert_eq!(scheduler.total_in_flight(), 0);
    }

    #[test]
    fn rate_limit_pauses_all_classes_and_preserves_fifo_attempts() {
        let mut scheduler = UploadScheduler::new();
        let grants = scheduler
            .enqueue_batch(&[chat(1), chat(2), chat(3)], 0)
            .unwrap();
        assert_eq!(ids(&grants), vec![1, 2]);

        // 429 on chat1: pause to 1100; chat1 requeued at original FIFO position before chat3.
        let grants = scheduler.on_rate_limited(1, 1_000, 100, true);
        assert!(grants.is_empty());
        assert_eq!(scheduler.pause_until_ms(), Some(1_100));
        assert!(scheduler.is_paused(1_099));
        assert_eq!(scheduler.waiting_ids(UploadClass::ChatSend), vec![1, 3]);
        assert!(
            scheduler.dispatch(1_099).is_empty(),
            "global pause blocks both classes"
        );
        assert_eq!(scheduler.total_in_flight(), 1);

        let grants = scheduler.dispatch(1_100);
        assert_eq!(ids(&grants), vec![1]);
        assert_eq!(grants[0].attempt, 2);
        assert_eq!(scheduler.total_in_flight(), 2);

        // Second 429 extends global pause; chat2 keeps its original order ahead of chat3.
        let grants = scheduler.on_rate_limited(2, 2_000, 1_100, true);
        assert!(grants.is_empty());
        assert_eq!(scheduler.pause_until_ms(), Some(3_100));
        assert!(scheduler.dispatch(3_099).is_empty());
        assert_eq!(scheduler.waiting_ids(UploadClass::ChatSend), vec![2, 3]);
        let grants = scheduler.dispatch(3_100);
        assert_eq!(
            ids(&grants),
            vec![2],
            "chat2 keeps original FIFO order before chat3"
        );
        assert_eq!(grants[0].attempt, 2);
        assert_eq!(scheduler.waiting_ids(UploadClass::ChatSend), vec![3]);

        // Global pause also blocks DriveUpload; Expiry restores the reserved slots first.
        let mut both = UploadScheduler::new();
        assert_eq!(
            ids(&both.enqueue_batch(&[chat(1), drive(10)], 0).unwrap()),
            vec![1, 10]
        );
        assert!(both.enqueue_batch(&[drive(11)], 1).unwrap().is_empty());
        assert!(both.on_rate_limited(1, 200, 0, true).is_empty());
        assert!(
            both.dispatch(199).is_empty(),
            "Drive waiting must also respect global pause"
        );
        let grants = both.dispatch(200);
        assert_eq!(
            ids(&grants),
            vec![1],
            "Chat reserved reclaimed before Drive leftover"
        );
        assert_eq!(grants[0].attempt, 2);
        assert_eq!(both.waiting_ids(UploadClass::DriveUpload), vec![11]);
        let grants = both.on_finished(10, 201);
        assert_eq!(ids(&grants), vec![11]);
        assert_eq!(both.total_in_flight(), 2);
    }

    #[test]
    fn rate_limit_three_attempts_then_exhausted_no_requeue() {
        let mut scheduler = UploadScheduler::new();
        assert_eq!(
            ids(&scheduler.enqueue_batch(&[chat(1)], 0).unwrap()),
            vec![1]
        );
        assert!(scheduler.on_rate_limited(1, 50, 0, true).is_empty());
        assert_eq!(scheduler.waiting_len(UploadClass::ChatSend), 1);
        let grants = scheduler.dispatch(50);
        assert_eq!(ids(&grants), vec![1]);
        assert_eq!(grants[0].attempt, 2);

        assert!(scheduler.on_rate_limited(1, 50, 50, true).is_empty());
        let grants = scheduler.dispatch(100);
        assert_eq!(grants[0].attempt, 3);

        assert!(scheduler.on_rate_limited(1, 50, 100, false).is_empty());
        assert_eq!(scheduler.waiting_len(UploadClass::ChatSend), 0);
        assert!(scheduler.dispatch(150).is_empty());
        assert_eq!(scheduler.total_in_flight(), 0);
    }

    #[test]
    fn clear_dispose_old_epoch_finish_has_no_effect_and_new_jobs_start() {
        let mut scheduler = UploadScheduler::new();
        assert_eq!(
            ids(&scheduler.enqueue_batch(&[chat(1), drive(10)], 0).unwrap()),
            vec![1, 10]
        );
        assert!(scheduler.on_rate_limited(1, 1000, 0, true).is_empty());
        scheduler.clear();
        assert_eq!(scheduler.total_in_flight(), 0);
        assert_eq!(scheduler.waiting_len(UploadClass::ChatSend), 0);
        assert_eq!(scheduler.waiting_len(UploadClass::DriveUpload), 0);
        assert!(scheduler.pause_until_ms().is_none());
        assert!(
            scheduler.on_finished(1, 10).is_empty(),
            "old epoch finish ignored"
        );
        assert!(scheduler.on_finished(10, 10).is_empty());

        let grants = scheduler.enqueue_batch(&[chat(1), chat(2)], 20).unwrap();
        assert_eq!(ids(&grants), vec![1, 2]);
        assert_eq!(scheduler.total_in_flight(), 2);
    }

    #[test]
    fn manual_retry_goes_to_tail_not_front() {
        let mut scheduler = UploadScheduler::new();
        // Fill two in flight, leave two waiting; manual retry should join at tail.
        let grants = scheduler
            .enqueue_batch(&[chat(1), chat(2), chat(3), chat(4)], 0)
            .unwrap();
        assert_eq!(ids(&grants), vec![1, 2]);
        let grants = scheduler
            .enqueue_retry_tail(5, UploadClass::ChatSend, 2, 1)
            .unwrap();
        assert!(grants.is_empty());
        assert_eq!(scheduler.waiting_ids(UploadClass::ChatSend), vec![3, 4, 5]);
        let grants = scheduler.on_finished(1, 2);
        assert_eq!(ids(&grants), vec![3]);
        assert_eq!(grants[0].attempt, 1);
    }
}
