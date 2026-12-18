-- 0002_moments.sql —— pod-core 本地库 v2：本地动态（1.0.0「本地动态」）
--
-- 口径来源：docs/pod-app/rust-rewrite/protocol/07-moments-reserved.md §5 + 2026-12-13
-- 产品决策（P2-A2 用户补充）：
--   * 1.0.0 先做「本地动态」：**每账号一个本地动态空间**（本地单账号），只本地读写、
--     不联网；服务端同步与桥接发布工具（pod_post_moment / pod_list_moments）为
--     1.0.0 后预留；
--   * 可见性固定 private（仅本机），friends/group 与图片上传后续再做；
--   * 附件列只预留（复用 MessageAttachment[] 快照），1.0.0 恒为空数组。
--
-- 约定：SQLite STRICT 表；时间列一律 Unix 毫秒（INTEGER）；与 0001 相同的软删/索引风格。

CREATE TABLE moments (
  id               INTEGER PRIMARY KEY,          -- 本地稳定行 key（UI 引用；不随编辑变化）
  account_id       TEXT NOT NULL,                -- 账号隔离键（每账号一个动态空间）
  moment_key       TEXT NOT NULL,                -- mo{n}：展示/未来协议的稳定字符串 id
  author_agent_id  TEXT,                         -- NULL=账号本人；a{n}=自己的 agent（1.0.0 占位）
  text             TEXT NOT NULL DEFAULT '',     -- ≤4000 码点（应用层校验，protocol/07 §1）
  attachments_json TEXT NOT NULL DEFAULT '[]',   -- MessageAttachment[] 预留（1.0.0 无上传，恒空）
  created_at       INTEGER NOT NULL,             -- 宿主本地时钟（毫秒；同步后以服务端为准）
  updated_at       INTEGER NOT NULL,             -- 编辑时间（毫秒）
  deleted_at       INTEGER                       -- 软删时间；NULL=可见
) STRICT;

CREATE UNIQUE INDEX ux_moments_key ON moments(account_id, moment_key);
CREATE INDEX idx_moments_order ON moments(account_id, created_at DESC, moment_key DESC)
  WHERE deleted_at IS NULL;
