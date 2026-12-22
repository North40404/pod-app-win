-- 0003_sync_window.sql — sync window/warm-start persistent state (2026-12-19)
-- Local only: schema v3. Existing conversations from older builds have no window_state row,
-- which the runtime treats as legacy (old gap/backfill behavior).

-- Persisted max-observed seq for SSE since (restore must not use recv_seq as a guess).
ALTER TABLE cursors ADD COLUMN synced_seq INTEGER NOT NULL DEFAULT 0;
UPDATE cursors SET synced_seq = recv_seq;

CREATE TABLE window_state (
  conversation_id TEXT PRIMARY KEY REFERENCES conversations(conversation_id) ON DELETE CASCADE,
  state INTEGER NOT NULL DEFAULT 0,             -- 0=uninitialized/legacy, 1=warm_pending, 2=windowed, 3=cleared
  target_seq INTEGER NOT NULL DEFAULT 0,        -- hint only: current U is re-read at commit
  generation INTEGER NOT NULL DEFAULT 0,        -- bumped on begin/clear/full reset; stale replies rejected
  server_retained_from_seq INTEGER NOT NULL DEFAULT 0, -- remote fact from page.retainedFromSeq (0=unknown)
  remote_has_more INTEGER NOT NULL DEFAULT -1,  -- -1 unknown, 0 exhausted, 1 server has older
  updated_at INTEGER NOT NULL
) STRICT;
CREATE INDEX idx_window_state_state ON window_state(state);
-- 升级旧库：已有本地消息/水位的会话按旧的 windowed 状态继续走新窗口策略（无数据迁移）。
INSERT INTO window_state (conversation_id, state, target_seq, generation, server_retained_from_seq, remote_has_more, updated_at)
SELECT conversation_id, 2, 0, 0, 0, -1, 0 FROM conversations;
