-- 0001_init.sql —— pod-core 本地库 v1（P1 Batch 2）
--
-- 契约来源：docs/pod-app/rust-rewrite/core/02-本地存储与同步.md §2.3 + §3.1–§3.6
-- （DDL 即契约基线；索引名可按文档允许微调）。
--
-- 约定：
--   * SQLite ≥3.37 STRICT 表；外键统一 ON DELETE CASCADE；
--   * 全部时间列为 Unix 毫秒（INTEGER）；
--   * 表结构变更只允许新增迁移文件，已发布版本只前进不后退。

-- ---------------------------------------------------------------------------
-- §2.3 迁移记录表（镜像 PRAGMA user_version，便于排障）
-- ---------------------------------------------------------------------------
CREATE TABLE schema_migrations (
  version     INTEGER PRIMARY KEY,
  applied_at  INTEGER NOT NULL,
  app_version TEXT NOT NULL
) STRICT;

-- ---------------------------------------------------------------------------
-- §3.1 引导信息与设置
-- 键：schema_version、server_url、server_protocol、account_id、device_id、
--     account_profile_json、sync_rev、token_present（仅标记存在，不含明文）、
--     last_full_resync_at
-- ---------------------------------------------------------------------------
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
) STRICT;

CREATE TABLE settings (
  key        TEXT PRIMARY KEY,
  value      TEXT NOT NULL,          -- JSON 标量/对象
  updated_at INTEGER NOT NULL
) STRICT;

-- ---------------------------------------------------------------------------
-- §3.2 会话与游标
-- ---------------------------------------------------------------------------
CREATE TABLE conversations (
  conversation_id  TEXT PRIMARY KEY,              -- v4：c{n} / g{n}（protocol 00 §2）
  type             TEXT NOT NULL CHECK (type IN ('dm_user','dm_agent','group')),
  title            TEXT NOT NULL DEFAULT '',
  avatar           TEXT,
  last_seq         INTEGER NOT NULL DEFAULT 0,    -- 已见服务端最大 seq（本地高水位）
  local_floor_seq  INTEGER NOT NULL DEFAULT 0,    -- 本地可提供的最小连续 seq，更早需回源
  unread_count     INTEGER NOT NULL DEFAULT 0,    -- 派生缓存，可由 messages 重算
  last_message_at  INTEGER NOT NULL DEFAULT 0,
  last_preview     TEXT,
  draft_text       TEXT NOT NULL DEFAULT '',
  muted            INTEGER NOT NULL DEFAULT 0,
  pinned_at        INTEGER,
  hidden_at        INTEGER,                       -- 退群/被移除/服务端不存在 → 软隐藏
  members_json     TEXT NOT NULL DEFAULT '[]',    -- [{kind,id,name,role}]：@ 补全与发言人显示
  settings_json    TEXT NOT NULL DEFAULT '{}',    -- groupSettings/agent 授权快照（仅展示）
  updated_at       INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_conv_order  ON conversations(hidden_at, last_message_at DESC);
CREATE INDEX idx_conv_unread ON conversations(unread_count) WHERE unread_count > 0;

CREATE TABLE cursors (
  conversation_id TEXT PRIMARY KEY REFERENCES conversations(conversation_id) ON DELETE CASCADE,
  read_seq        INTEGER NOT NULL DEFAULT 0,   -- 本设备已读游标（服务端权威值，草案 §4.6）
  reported_seq    INTEGER NOT NULL DEFAULT 0,   -- 已成功上报的 read_seq
  peer_read_seq   INTEGER NOT NULL DEFAULT 0,   -- 同账号其它设备已读最大值（R1 仅展示）
  recv_seq        INTEGER NOT NULL DEFAULT 0,   -- 本地最大连续已接收 seq（缺口判定）
  updated_at      INTEGER NOT NULL
) STRICT;

-- ---------------------------------------------------------------------------
-- §3.3 消息
-- message_id 冻结为 m{n}（草案 §4.2）：只用于引用/跨设备定位，不用于排序。
-- 排序唯一权威是 seq；乐观行 seq = 0 恒排末尾。
-- ---------------------------------------------------------------------------
CREATE TABLE messages (
  id               INTEGER PRIMARY KEY,        -- 本地稳定行 key（UI 引用；结算不变）
  conversation_id  TEXT NOT NULL REFERENCES conversations(conversation_id) ON DELETE CASCADE,
  message_id       TEXT,                       -- 服务端不可变 id：m{n}，不用于排序
  client_msg_id    TEXT,                       -- 客户端幂等键；乐观行的唯一身份
  seq              INTEGER NOT NULL DEFAULT 0, -- 0=未确认；>0=服务端会话内序号
  at_ms            INTEGER NOT NULL,           -- 服务端 at；乐观行先用本地时钟，结算覆盖
  sender_kind      TEXT NOT NULL CHECK (sender_kind IN ('account','agent','system')),
  sender_id        TEXT NOT NULL,              -- system 发送者为空串（协议 id=null）
  sender_name      TEXT,                       -- 群内快照名（sender.name 快照）
  text             TEXT NOT NULL DEFAULT '',
  attachments_json TEXT NOT NULL DEFAULT '[]', -- 有序快照 MessageAttachment[]（草案 §9.2），≤10
  mentions_json    TEXT NOT NULL DEFAULT '[]', -- MemberRef[]（account|agent），≤32（草案 §4.2）
  reply_to_id      TEXT,                       -- 引用消息 messageId（m{n}；草案 §4.2）
  state            TEXT NOT NULL CHECK (state IN ('synced','pending','failed','abandoned')),
  is_mine          INTEGER NOT NULL,           -- 1 = 本账号本人发出（自己 agent 为 0）
  created_at       INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX ux_msg_seq    ON messages(conversation_id, seq) WHERE seq > 0;
CREATE UNIQUE INDEX ux_msg_client ON messages(client_msg_id)    WHERE client_msg_id IS NOT NULL;
CREATE INDEX idx_msg_page ON messages(conversation_id, seq DESC)      WHERE seq > 0;
CREATE INDEX idx_msg_tail ON messages(conversation_id, at_ms DESC, id) WHERE seq = 0;
CREATE INDEX idx_msg_mine ON messages(conversation_id, is_mine, seq)  WHERE seq > 0;

-- ---------------------------------------------------------------------------
-- §3.4 离线发送队列（messages 是展示事实，outbox 是发送意图）
-- ---------------------------------------------------------------------------
CREATE TABLE outbox (
  id              INTEGER PRIMARY KEY,
  client_msg_id   TEXT NOT NULL UNIQUE,
  conversation_id TEXT NOT NULL REFERENCES conversations(conversation_id) ON DELETE CASCADE,
  text            TEXT NOT NULL DEFAULT '',
  attachments_json TEXT NOT NULL DEFAULT '[]',  -- 已上传完成、持有协议 id 的附件快照
  mentions_json   TEXT NOT NULL DEFAULT '[]',
  reply_to_id     TEXT,                         -- 引用消息 messageId（m{n}，可选）
  local_at        INTEGER NOT NULL,
  attempts        INTEGER NOT NULL DEFAULT 0,
  next_attempt_at INTEGER NOT NULL DEFAULT 0,
  state           TEXT NOT NULL CHECK (state IN ('queued','sending','retry','failed','done')),
  last_error_code TEXT,
  last_error_text TEXT,                         -- 给用户看的中文文案（不含正文）
  created_at      INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_outbox_due ON outbox(next_attempt_at) WHERE state IN ('queued','retry');

-- ---------------------------------------------------------------------------
-- §3.5 文件与附件
-- ---------------------------------------------------------------------------
CREATE TABLE files (
  file_id      TEXT PRIMARY KEY,             -- 协议文件 id：32 位小写 hex，chat/drive 不共享命名空间
  kind         TEXT NOT NULL CHECK (kind IN ('chat','drive')),
  name         TEXT NOT NULL,
  mime         TEXT NOT NULL DEFAULT 'application/octet-stream',
  size         INTEGER NOT NULL DEFAULT 0,
  duration_ms  INTEGER,                      -- 语音时长（MessageAttachment.durationMs）
  rel_path     TEXT,                         -- 相对缓存路径；NULL=未缓存
  state        TEXT NOT NULL CHECK (state IN ('missing','queued','downloading','cached','failed','expired')),
  bytes_done   INTEGER NOT NULL DEFAULT 0,
  sha256       TEXT,                         -- 协议未定义摘要；仅在响应头/元数据给摘要时校验
  pinned       INTEGER NOT NULL DEFAULT 0,   -- 正在显示/播放，禁止淘汰
  last_used_at INTEGER NOT NULL DEFAULT 0,
  fetched_at   INTEGER
) STRICT;

CREATE INDEX idx_files_lru ON files(last_used_at) WHERE state = 'cached';

CREATE TABLE attachments (                    -- 引用关系：消息 ↔ 文件（渲染/计数/清理用）
  id              INTEGER PRIMARY KEY,
  file_id         TEXT NOT NULL,
  message_id      INTEGER REFERENCES messages(id) ON DELETE CASCADE,
  conversation_id TEXT NOT NULL,
  name            TEXT NOT NULL,
  mime            TEXT NOT NULL,
  size            INTEGER NOT NULL DEFAULT 0,
  duration_ms     INTEGER,
  position        INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE INDEX idx_att_message ON attachments(message_id, position);
CREATE INDEX idx_att_file    ON attachments(file_id);

-- ---------------------------------------------------------------------------
-- §3.6 同步状态（单行 id = 1）
-- ---------------------------------------------------------------------------
CREATE TABLE sync_state (
  id                 INTEGER PRIMARY KEY CHECK (id = 1),
  rev                INTEGER NOT NULL DEFAULT 0,     -- 已应用的服务器全局 rev（草案 §6）
  phase              TEXT NOT NULL DEFAULT 'idle',   -- 见 core/02 §9
  since_cursor       TEXT,                           -- 上次 /stream?since=（≤100 项；草案 §5.6）
  last_hello_at      INTEGER,
  last_sync_at       INTEGER,
  last_error_code    TEXT,
  full_resync_needed INTEGER NOT NULL DEFAULT 0
) STRICT;

-- 同步状态单行先落种子，避免每次读写都要判空。
INSERT INTO sync_state (id) VALUES (1);
