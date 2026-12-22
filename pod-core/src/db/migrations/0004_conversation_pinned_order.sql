-- 0004_conversation_pinned_order.sql — pinned conversation list ordering (2026-12-22)
-- Local only: pinned_at already exists; no column/data change; rebuild idx_conv_order to match
-- the one canonical ORDER BY in db::conversations::list:
--   hidden_at ASC (NULL visible first)
--   -> (pinned_at IS NOT NULL) DESC
--   -> pinned_at DESC
--   -> last_message_at DESC
--   -> conversation_id ASC.
DROP INDEX idx_conv_order;
CREATE INDEX idx_conv_order ON conversations (
  hidden_at,
  (pinned_at IS NOT NULL) DESC,
  pinned_at DESC,
  last_message_at DESC,
  conversation_id ASC
);
