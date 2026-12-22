-- 0005_message_reply_seq.sql — 历史消息引用本地 seq（2026-12-22）
-- 不存引文快照；只补协议已经有的 replyTo.seq 的本地持久化。
ALTER TABLE messages ADD COLUMN reply_to_seq INTEGER;
ALTER TABLE outbox ADD COLUMN reply_to_seq INTEGER;

-- H-2：回填相关子查询的支撑索引（message_id 全局唯一语义；非唯一索引以容忍旧脏数据）。
-- message_id 前导可同时服务既有 find_by_message_id(message_id=?) 查询。
CREATE INDEX idx_msg_message_id_conv
  ON messages(message_id, conversation_id, seq)
  WHERE message_id IS NOT NULL;

-- best-effort 回填：只在本会话本地仍有同一 messageId 目标时；缺失目标保持 NULL。
-- H-2：用索引等值匹配 + 确定性 ORDER BY seq DESC（若旧数据有重复 message_id，取最高 seq）。
UPDATE messages SET reply_to_seq = (
  SELECT target.seq FROM messages AS target
  WHERE target.message_id = messages.reply_to_id
    AND target.conversation_id = messages.conversation_id
    AND target.seq > 0
  ORDER BY target.seq DESC
  LIMIT 1
) WHERE reply_to_id IS NOT NULL AND reply_to_seq IS NULL;

UPDATE outbox SET reply_to_seq = (
  SELECT target.seq FROM messages AS target
  WHERE target.message_id = outbox.reply_to_id
    AND target.conversation_id = outbox.conversation_id
    AND target.seq > 0
  ORDER BY target.seq DESC
  LIMIT 1
) WHERE reply_to_id IS NOT NULL AND reply_to_seq IS NULL;
