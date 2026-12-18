//! SSE 常驻 runtime（P2-C：UI 线程不再同步等待网络）。
//!
//! `pod-core` 的登录/发送/结构刷新是 `async fn`，内核**不自建 runtime**（`core/01` §5：
//! 宿主职责）。桌面端现在有两类 runtime，且都不在 UI 线程上：
//!
//! - **worker 网络 runtime**（[`crate::worker`]）：multi-thread（1 worker thread）。UI 命令
//!   （登录/发送/刷新/已读上报/登出）由 `pod-worker` 线程 `block_on` 执行，带 10s 上限与取消；
//!   附件下载 task 也 `spawn` 在同一 runtime，共用同一个 reqwest Client/连接池；
//! - **[`SseRuntime`]**：常驻后台线程的 current-thread runtime，只承载 `Core` 的 SSE 监督
//!   任务（`Core::start_sync_authenticated` 挂上去后持续驱动，直到 `Core::stop_sync`/登出）。
//!   SSE 的 reqwest Client 由 `SseClient::new` 自建，不与 worker 的连接池共享。
//!
//! 两者相互独立；连接池不跨 runtime：worker 的 ApiClient 只用于 worker 网络 runtime（含同
//! runtime 的下载 task），SSE 用自己新建的 Client。P2-B1 的「UI 线程临时 runtime 同步等待」
//! 已随 P2-C 从 UI 路径移除；[`blocking`] 只保留给 `--core-smoke` headless 联调（独立进程、无 UI，阻塞无害）。

use std::future::Future;
use std::thread;

/// 在临时 current-thread runtime 上同步执行一个未来（**仅** `--core-smoke` headless 使用）。
///
/// 返回 `Err` 仅表示 runtime 构建失败（`tokio` 自身问题），业务错误在 `F::Output` 里。
pub fn blocking<F>(future: F) -> Result<F::Output, String>
where
    F: Future,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("创建 tokio runtime 失败：{error}"))?;
    Ok(runtime.block_on(future))
}

/// SSE 常驻 runtime（后台线程驱动；`Drop` 时通知线程退出并 join）。
pub struct SseRuntime {
    handle: tokio::runtime::Handle,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SseRuntime {
    /// 启动后台 runtime 并返回可挂载 SSE 监督任务的句柄。
    pub fn start() -> Result<Self, String> {
        let (ready_tx, ready_rx) =
            std::sync::mpsc::channel::<Result<tokio::runtime::Handle, String>>();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let thread = thread::Builder::new()
            .name("pod-sse".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("创建 SSE runtime 失败：{error}")));
                        return;
                    }
                };
                if ready_tx.send(Ok(runtime.handle().clone())).is_err() {
                    return;
                }
                runtime.block_on(async move {
                    let _ = shutdown_rx.await;
                });
            })
            .map_err(|error| format!("启动 SSE 线程失败：{error}"))?;
        let handle = ready_rx
            .recv()
            .map_err(|_| "SSE 线程提前退出".to_owned())??;
        Ok(Self {
            handle,
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
        })
    }

    /// 后台 runtime 句柄（传给 `Core::start_sync_authenticated`）。
    #[must_use]
    pub fn handle(&self) -> tokio::runtime::Handle {
        self.handle.clone()
    }
}

impl Drop for SseRuntime {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn blocking_runs_future_to_completion() {
        assert_eq!(blocking(async { 1 + 1 }).expect("runtime"), 2);
    }

    #[test]
    fn sse_runtime_drives_spawned_tasks() {
        let runtime = SseRuntime::start().expect("SSE runtime");
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = runtime.handle();
        handle.spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let _ = tx.send(7_u8);
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5))
                .expect("任务应被后台 runtime 驱动"),
            7
        );
    }
}
