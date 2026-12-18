//! 附件元数据/快照类型与文件 id 校验（草案 §9；core/02 §3.5、§11）。
//!
//! 协议权威字段集是 `MessageAttachment{kind,id,name,size,mime,durationMs?}`（草案 §9.2，
//! 冻结，无 `width/height`）；本模块提供**已校验**视图 [`AttachmentSnapshot`]，避免把
//! 未校验的协议字段直接用于拼接路径或写入缓存（core/02 §15「不可信输入」）。
//!
//! 文件 id 冻结格式：`^[0-9a-f]{32}$`（16 随机字节，小写、不透明，草案 §9.1）；
//! 路径只由**校验过的** id 拼接（文件名永不参与磁盘路径）。

use crate::db::{FileRecord, FileState};
use crate::protocol::MAX_ATTACHMENTS_PER_MESSAGE;
use crate::protocol::types::{AttachmentKind, MessageAttachment};

use super::FileError;

/// 协议文件 id 的字符串长度（32 位小写 hex，草案 §9.1）。
pub const FILE_ID_LEN: usize = 32;
/// 文件名展示长度上限（服务端清洗后回显 ≤200 字符，草案 §9.1）。
pub const MAX_FILE_NAME_CHARS: usize = 200;

/// 校验文件 id 是否为冻结格式 `^[0-9a-f]{32}$`（拒绝 `..`/分隔符/绝对路径/大写）。
#[must_use]
pub fn is_valid_file_id(raw: &str) -> bool {
    raw.len() == FILE_ID_LEN
        && raw
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// 协议文件 id（已校验 newtype；构造即校验，杜绝非法 id 进入路径拼接）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(String);

impl FileId {
    /// 校验并构造；非法返回 [`FileError::InvalidFileId`]（错误信息不含用户路径）。
    pub fn parse(raw: impl Into<String>) -> Result<Self, FileError> {
        let raw = raw.into();
        if is_valid_file_id(&raw) {
            Ok(Self(raw))
        } else {
            Err(FileError::InvalidFileId)
        }
    }

    /// 底层字符串。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 缓存分桶名（前 2 字符，core/02 §2.1：`cache/files/<kind>/<aa>/<file_id>`）。
    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.0[..2]
    }
}

impl std::fmt::Display for FileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for FileId {
    type Err = FileError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

/// 消息附件快照（已校验的 [`MessageAttachment`]；写库/缓存前统一经过本类型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentSnapshot(MessageAttachment);

impl AttachmentSnapshot {
    /// 校验单条附件（id 格式、size/duration 非负、文件名不含控制字符）。
    pub fn new(attachment: MessageAttachment) -> Result<Self, FileError> {
        if !is_valid_file_id(&attachment.id) {
            return Err(FileError::InvalidFileId);
        }
        if !attachment.kind.is_known() {
            return Err(FileError::InvalidAttachment("kind 为未知取值"));
        }
        if attachment.size < 0 {
            return Err(FileError::InvalidAttachment("size 不能为负"));
        }
        if attachment.duration_ms.is_some_and(|duration| duration < 0) {
            return Err(FileError::InvalidAttachment("durationMs 不能为负"));
        }
        if attachment.name.chars().count() > MAX_FILE_NAME_CHARS {
            return Err(FileError::InvalidAttachment("文件名超过 200 字符"));
        }
        if attachment
            .name
            .chars()
            .any(|ch| ch == '\0' || ch == '\r' || ch == '\n')
        {
            return Err(FileError::InvalidAttachment("文件名含控制字符"));
        }
        Ok(Self(attachment))
    }

    /// 批量校验（单条消息附件上限 10，草案 §9.4/A4）。
    pub fn from_protocol(
        attachments: impl IntoIterator<Item = MessageAttachment>,
    ) -> Result<Vec<Self>, FileError> {
        let mut snapshots = Vec::new();
        for attachment in attachments {
            if snapshots.len() >= MAX_ATTACHMENTS_PER_MESSAGE {
                return Err(FileError::InvalidAttachment("单条消息附件超过 10 个"));
            }
            snapshots.push(Self::new(attachment)?);
        }
        Ok(snapshots)
    }

    /// 已校验 id。
    #[must_use]
    pub fn file_id(&self) -> FileId {
        // 构造时已校验，这里不会失败。
        FileId(self.0.id.clone())
    }

    /// 附件种类（`chat` / `drive`）。
    #[must_use]
    pub fn kind(&self) -> AttachmentKind {
        self.0.kind.clone()
    }

    /// 只读协议视图（写库快照/序列化用）。
    #[must_use]
    pub fn as_protocol(&self) -> &MessageAttachment {
        &self.0
    }

    /// 转回协议 DTO（`attachments_json` 快照写入、发送请求引用）。
    #[must_use]
    pub fn into_protocol(self) -> MessageAttachment {
        self.0
    }
}

/// 文件元数据（协议 §9.2 `AttachmentFile` 的客户端子集 + 本地换算）。
///
/// 与 `db::FileRecord` 互转：`FileRecord` 是库行（含 LRU/状态/pin），本类型只表达
/// 「文件是什么」，不携带缓存状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    /// 协议文件 id（32 位小写 hex）。
    pub file_id: FileId,
    /// `chat` / `drive`。
    pub kind: AttachmentKind,
    /// 文件名（服务端清洗后回显；仅展示，不参与磁盘路径）。
    pub name: String,
    /// MIME（服务端按扩展名白名单给出）。
    pub mime: String,
    /// 字节数。
    pub size: u64,
    /// 语音时长（毫秒，仅语音可能携带）。
    pub duration_ms: Option<i64>,
}

impl FileMeta {
    /// 由消息附件快照构造（收到消息即可登记元数据）。
    pub fn from_attachment(attachment: &MessageAttachment) -> Result<Self, FileError> {
        let snapshot = AttachmentSnapshot::new(attachment.clone())?;
        let size = u64::try_from(attachment.size)
            .map_err(|_| FileError::InvalidAttachment("size 不能为负"))?;
        Ok(Self {
            file_id: snapshot.file_id(),
            kind: snapshot.kind(),
            name: attachment.name.clone(),
            mime: attachment.mime.clone(),
            size,
            duration_ms: attachment.duration_ms,
        })
    }

    /// 由本地库文件行构造（缓存状态/路径不进入本类型）。
    pub fn from_record(record: &FileRecord) -> Result<Self, FileError> {
        let file_id = FileId::parse(record.file_id.clone())?;
        if record.size < 0 || record.bytes_done < 0 {
            return Err(FileError::InvalidAttachment("size 不能为负"));
        }
        Ok(Self {
            file_id,
            kind: record.kind.clone(),
            name: record.name.clone(),
            mime: record.mime.clone(),
            size: u64::try_from(record.size)
                .map_err(|_| FileError::InvalidAttachment("size 溢出 u64"))?,
            duration_ms: record.duration_ms,
        })
    }

    /// 转本地库行（未缓存；缓存状态/路径由下载管线写）。
    #[must_use]
    pub fn to_record(&self) -> FileRecord {
        let mut record = FileRecord::new(
            self.file_id.as_str().to_owned(),
            self.kind.clone(),
            self.name.clone(),
        );
        record.mime = self.mime.clone();
        record.size = i64::try_from(self.size).unwrap_or(i64::MAX);
        record.duration_ms = self.duration_ms;
        record.state = FileState::Missing;
        record
    }

    /// 转协议附件快照（`MessageAttachment`；不用于发送引用，发送用 `AttachmentRef`）。
    #[must_use]
    pub fn to_attachment(&self) -> MessageAttachment {
        MessageAttachment {
            kind: self.kind.clone(),
            id: self.file_id.as_str().to_owned(),
            name: self.name.clone(),
            size: i64::try_from(self.size).unwrap_or(i64::MAX),
            mime: self.mime.clone(),
            duration_ms: self.duration_ms,
        }
    }

    /// 校验实际字节数（下载完成后核对 `Content-Length`/本地长度，core/02 §11）。
    pub fn validate_size(&self, actual: u64) -> Result<(), FileError> {
        if actual != self.size {
            return Err(FileError::SizeMismatch {
                expected: self.size,
                actual,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attachment(id: &str) -> MessageAttachment {
        MessageAttachment {
            kind: AttachmentKind::Chat,
            id: id.to_owned(),
            name: "a.png".to_owned(),
            size: 10,
            mime: "image/png".to_owned(),
            duration_ms: None,
        }
    }

    #[test]
    fn file_id_format_is_frozen() {
        let valid = "0123456789abcdef0123456789abcdef";
        assert!(is_valid_file_id(valid));
        assert_eq!(FileId::parse(valid).expect("合法 id").bucket(), "01");
        for bad in [
            "",
            "0123456789ABCDEF0123456789abcdef",
            "../0123456789abcdef0123456789abc",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdeg",
        ] {
            assert!(FileId::parse(bad).is_err(), "应拒绝 {bad:?}");
            assert!(!is_valid_file_id(bad));
        }
    }

    #[test]
    fn attachment_snapshot_validates_fields_and_limits() {
        let snapshot = AttachmentSnapshot::new(attachment("0123456789abcdef0123456789abcdef"))
            .expect("合法附件");
        assert_eq!(snapshot.kind(), AttachmentKind::Chat);
        assert_eq!(snapshot.file_id().as_str().len(), 32);

        let mut bad = attachment("not-hex");
        assert!(AttachmentSnapshot::new(bad.clone()).is_err());
        bad = attachment("0123456789abcdef0123456789abcdef");
        bad.size = -1;
        assert!(AttachmentSnapshot::new(bad).is_err());
        bad = attachment("0123456789abcdef0123456789abcdef");
        bad.duration_ms = Some(-5);
        assert!(AttachmentSnapshot::new(bad).is_err());
        bad = attachment("0123456789abcdef0123456789abcdef");
        bad.name = "a\r\nb".to_owned();
        assert!(AttachmentSnapshot::new(bad).is_err());

        // 单条消息附件上限 10。
        let items = (0..11).map(|index| {
            let mut value = attachment("0123456789abcdef0123456789abcdef");
            value.name = format!("{index}.png");
            value
        });
        assert!(AttachmentSnapshot::from_protocol(items).is_err());
        let ten = (0..10).map(|_| attachment("0123456789abcdef0123456789abcdef"));
        assert_eq!(
            AttachmentSnapshot::from_protocol(ten)
                .expect("10 个合法")
                .len(),
            10
        );
    }

    #[test]
    fn file_meta_converts_to_and_from_record() {
        let meta = FileMeta::from_attachment(&attachment("0123456789abcdef0123456789abcdef"))
            .expect("元数据");
        assert_eq!(meta.size, 10);
        let record = meta.to_record();
        assert_eq!(record.state, FileState::Missing);
        assert_eq!(record.size, 10);
        assert_eq!(record.rel_path, None);
        assert_eq!(FileMeta::from_record(&record).expect("还原"), meta);
        assert_eq!(meta.to_attachment().id, meta.file_id.as_str());

        // 实际字节数核对。
        assert!(meta.validate_size(10).is_ok());
        assert!(matches!(
            meta.validate_size(9),
            Err(FileError::SizeMismatch {
                expected: 10,
                actual: 9
            })
        ));

        // 库行 file_id 非法 → 拒绝。
        let mut broken = meta.to_record();
        broken.file_id = "bad".to_owned();
        assert!(FileMeta::from_record(&broken).is_err());
    }
}
