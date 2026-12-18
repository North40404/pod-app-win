//! 本地动态：列表快照 / 新建 / 编辑 / 软删（只读本地 SQLite，不联网）。
//!
//! 只含 `impl Worker` 方法块；`Worker` 结构、公开命令/事件与共享状态仍在 `worker.rs`。

use super::*;

impl Worker {
    // ------------------------------------------------------------------
    // 本地动态（只读本地 SQLite，不联网）
    // ------------------------------------------------------------------

    /// 查动态一页并推快照（`append=true` 追加更早一页）。
    pub(super) fn broadcast_moments(&self, cursor: Option<&str>, append: bool) {
        let Some(core) = self.core.as_ref() else {
            // D-DESK-02：每个被跟踪的 LoadMoreMoments 请求都必须有终态回包，
            // 否则 UI 的 moments_load_request 会永久占位（之后加载更早全部 no-op）。
            self.emit(WorkerEvent::MomentsError(format!(
                "{}失败：本地内核不可用",
                if append {
                    "加载更早动态"
                } else {
                    "读取本地动态"
                }
            )));
            return;
        };
        match core.list_moments(cursor, MOMENT_PAGE_LIMIT) {
            Ok(page) => self.emit(WorkerEvent::Moments {
                items: page.items,
                has_more: page.has_more,
                cursor: page.cursor,
                append,
            }),
            Err(error) => self.emit(WorkerEvent::MomentsError(format!(
                "{}失败：{error}",
                if append {
                    "加载更早动态"
                } else {
                    "读取本地动态"
                }
            ))),
        }
    }

    /// 发布本地动态（作者 = 本机账号；失败只提示，不改草稿）。
    pub(super) fn handle_create_moment(
        &mut self,
        text: String,
        client_moment_id: String,
        at_ms: i64,
    ) {
        let request = CreateMomentRequest {
            text,
            attachments: Vec::new(),
            agent_id: None,
            client_moment_id: Some(client_moment_id),
            visibility: None,
        };
        let created = match self
            .core
            .as_mut()
            .map(|core| core.create_moment(request, at_ms))
        {
            Some(Ok(moment)) => Ok(moment.id),
            Some(Err(error)) => Err(format!("发布失败：{error}")),
            None => Err("本地内核不可用：无法发布动态".to_owned()),
        };
        match created {
            Ok(_id) => {
                self.broadcast_moments(None, false);
                self.emit(WorkerEvent::Notice("已发布动态（重启后仍保留）".to_owned()));
            }
            Err(text) => self.emit(WorkerEvent::Notice(text)),
        }
    }

    /// 保存动态内联编辑（局部更新正文）。
    pub(super) fn handle_update_moment(&mut self, moment_id: &str, text: &str, at_ms: i64) {
        let result = match self
            .core
            .as_mut()
            .map(|core| core.update_moment(moment_id, text, at_ms))
        {
            Some(Ok(Some(_))) => Ok("动态已更新"),
            Some(Ok(None)) => Ok("动态不存在或已删除，已刷新列表"),
            Some(Err(error)) => Err(format!("编辑失败：{error}")),
            None => Err("本地内核不可用：无法保存编辑".to_owned()),
        };
        match result {
            Ok(notice) => {
                self.broadcast_moments(None, false);
                self.emit(WorkerEvent::Notice(notice.to_owned()));
            }
            Err(text) => self.emit(WorkerEvent::Notice(text)),
        }
    }

    /// 二次确认后软删本地动态。
    pub(super) fn handle_delete_moment(&mut self, moment_id: &str, at_ms: i64) {
        let result = match self
            .core
            .as_mut()
            .map(|core| core.delete_moment(moment_id, at_ms))
        {
            Some(Ok(true)) => Ok("已删除动态".to_owned()),
            Some(Ok(false)) => Ok("动态不存在或已删除，已刷新列表".to_owned()),
            Some(Err(error)) => Err(format!("删除失败：{error}")),
            None => Err("本地内核不可用：无法删除".to_owned()),
        };
        match result {
            Ok(notice) => {
                self.broadcast_moments(None, false);
                self.emit(WorkerEvent::Notice(notice));
            }
            Err(text) => self.emit(WorkerEvent::Notice(text)),
        }
    }
}
