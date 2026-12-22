//! 消息附件与图片（U3 附件批次 · task-89；`desktop/03` §6/§8/§11/§12）。
//!
//! # 定位
//!
//! 附件是**消息内容的一部分**，不是独立页面：`Message.attachments`（协议 `MessageAttachment`
//! 的视图子集）由本模块负责「下载 → 磁盘缓存 → 解码 → 纹理 → 绘制/查看器/保存」。
//! 与 U2 的边界：只画 `paint_block` 给出的矩形（不画行外壳、不做滚动），图片就绪后由
//! `content_sig` 变化触发 U2 单行重测（S3 `on_height_changed` 语义，见 `ui/list/measure.rs`）。
//!
//! # 三层结构
//!
//! ```text
//! worker 线程                               UI 线程（thread_local，无锁）
//! ┌────────────────────────────┐            ┌────────────────────────────────────┐
//! │ download(bytes) → 磁盘缓存   │  WorkerEvent │ 状态机 Idle/Pending/Ready/Failed    │
//! │ PNG/JPEG → RGBA（上限校验）  │ ──────────▶ │ 纹理 LRU（file_id + 尺寸桶）         │
//! │ 保存到 Downloads\Pod        │            │ 布局/绘制/命中区域/查看器            │
//! └────────────────────────────┘            └────────────────────────────────────┘
//! ```
//!
//! - **磁盘缓存**（纯 `std::fs`，与 UI 无关）：`<dataDir>/cache/attachments/<file_id>`，
//!   原子写（`<file_id>.<pid>.<nanos>.part` → `rename`），按总字节（[`CACHE_MAX_BYTES`]）与
//!   条数（[`CACHE_MAX_FILES`]）按修改时间 LRU 清理；文件名永不参与磁盘路径（只有校验过的
//!   `^[0-9a-f]{32}$` id）；
//! - **解码**：PNG（`png`）与 JPEG（`zune-jpeg`）→ RGBA8；上限 [`MAX_IMAGE_DIMENSION`]（8192）
//!   与 [`MAX_DECODED_BYTES`]（40 MB，解码后），纹理上传前再按设备
//!   `max_texture_side` 最近邻降采样（[`downsample_to_fit`]）；解码失败只降级占位，不 panic；
//! - **UI 状态**：`Idle → Pending（已排队下载）→ Ready（纹理已上传）/ Failed（占位 + 点击重试）`；
//!   纹理 LRU 键 = `(file_id, TexBucket)`，行卸载**不**释放（进 LRU，`desktop/03` §12.2）。
//!
//! # 安全边界（`desktop/03` §11）
//!
//! 只接受附件 id（`attachmentId → core 文件层`），**不接受外链**；MIME/扩展名只用于图标与
//! 保存名，不做 magic 嗅探以外的信任；保存名经 [`sanitize_file_name`] 去路径分隔符/控制字符/
//! `..`/Windows 保留名并截断 120 字节；不自动执行、不自动用系统关联程序打开。

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::Hash;
use std::path::{Path, PathBuf};

use eframe::egui::{self, Color32, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};

use pod_core::runtime::SubscribeOrigin;

use crate::demo::AttachmentView;
use crate::theme::ThemeTokens;
use crate::ui::buttons::{self, ButtonKind, ButtonSize};

// ======================================================================
// 常量（`desktop/03` §6.1/§11.4/§12.2 初始值）
// ======================================================================

/// 单张图片解码上限宽/高（`desktop/03` §6.1/§11.4：8192×8192）。
pub const MAX_IMAGE_DIMENSION: u32 = 8192;
/// 单张图片解码后字节上限（RGBA8；`desktop/03` §11.4：40 MB）。
pub const MAX_DECODED_BYTES: usize = 40 * 1024 * 1024;
/// 磁盘缓存字节上限（超过后按修改时间 LRU 淘汰）。
pub const CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// 磁盘缓存条数上限。
pub const CACHE_MAX_FILES: usize = 256;
/// 纹理 LRU 字节上限（`desktop/03` §12.2「图片纹理 64 MB」）。
pub const TEXTURE_MAX_BYTES: usize = 64 * 1024 * 1024;
/// 纹理 LRU 条数上限（防大量小图无限增长）。
pub const TEXTURE_MAX_ENTRIES: usize = 64;
/// 保存文件名截断长度（字节；`desktop/03` §8 初始值 120 字节，保留扩展名）。
pub const NAME_MAX_BYTES: usize = 120;
/// 图片占位宽（`desktop/03` §6.1：220×160 等比占位）。
pub const IMAGE_PLACEHOLDER_WIDTH: f32 = 220.0;
/// 图片占位高。
pub const IMAGE_PLACEHOLDER_HEIGHT: f32 = 160.0;
/// 行内缩略图最大显示宽（`desktop/03` §6.1：宽 ≤ 320px 且高 ≤ 320px 的框）。
pub const IMAGE_MAX_DISPLAY_WIDTH: f32 = 320.0;
/// 查看器缩放范围（`desktop/03` §6.2：0.25x–8x）。
pub const VIEWER_ZOOM_MIN: f32 = 0.25;
/// 查看器缩放上限。
pub const VIEWER_ZOOM_MAX: f32 = 8.0;

/// 文件保存子目录名：`%USERPROFILE%\Downloads\Pod`。
pub const DOWNLOADS_SUBDIR: &str = "Pod";
/// 可预览文本附件的大小上限（2 MiB；沿用旧阅读器预算）。
pub const PREVIEW_MAX_BYTES: usize = 2 * 1024 * 1024;

/// 是否走应用内只读文本预览：`text/plain`、`text/markdown` 或
/// `.txt` / `.md` / `.markdown` 扩展名（`.txt` 也按 Markdown 富内容渲染）。
#[must_use]
pub fn is_previewable(mime: &str, name: &str) -> bool {
    let mime = mime.trim().to_ascii_lowercase();
    let base = mime.split(';').next().unwrap_or("").trim();
    if matches!(base, "text/plain" | "text/markdown") {
        return true;
    }
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    matches!(extension.as_deref(), Some("txt" | "md" | "markdown"))
}

// ======================================================================
// 错误
// ======================================================================

/// 附件层错误（下载/缓存/解码/保存；文案不含 token，最多含文件名/id）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentError {
    /// 空字节（下载返回空体）。
    Empty,
    /// 图片格式不在白名单（只支持 PNG/JPEG）。
    UnsupportedFormat,
    /// 图片尺寸超限（`desktop/03` §11.4）。
    TooLarge {
        /// 像素宽。
        width: u32,
        /// 像素高。
        height: u32,
    },
    /// 解码失败（`png`/`zune-jpeg` 的错误文本）。
    Decode(String),
    /// 文件 id 非法（非 32 位小写 hex；拒绝路径拼接）。
    InvalidFileId,
    /// 本地 I/O 失败（路径 + 错误文本）。
    Io(String),
}

impl std::fmt::Display for AttachmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("附件内容为空"),
            Self::UnsupportedFormat => f.write_str("不支持的图片格式（只支持 PNG/JPEG）"),
            Self::TooLarge { width, height } => {
                write!(f, "图片过大（{width}×{height}，上限 8192×8192 / 40 MB）")
            }
            Self::Decode(message) => write!(f, "图片解码失败：{message}"),
            Self::InvalidFileId => f.write_str("附件 id 非法（应为 32 位小写 hex）"),
            Self::Io(message) => write!(f, "附件 I/O 错误：{message}"),
        }
    }
}

impl std::error::Error for AttachmentError {}

// ======================================================================
// 解码（worker 线程；纯函数）
// ======================================================================

/// 解码后的图片（RGBA8，行优先）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImage {
    /// 像素宽。
    pub width: u32,
    /// 像素高。
    pub height: u32,
    /// RGBA 像素，长度 = `width × height × 4`。
    pub rgba: Vec<u8>,
}

impl DecodedImage {
    /// 解码字节数（纹理 LRU 计量口径）。
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.rgba.len()
    }
}

/// 支持的图片格式（按魔数判定，不看 MIME/扩展名）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    /// PNG（`89 50 4E 47`）。
    Png,
    /// JPEG（`FF D8 FF`）。
    Jpeg,
}

/// 按魔数判定图片格式；未知返回 `None`（不解析、不猜测）。
#[must_use]
pub fn detect_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(ImageFormat::Png);
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(ImageFormat::Jpeg);
    }
    None
}

/// 解码 PNG/JPEG 字节 → RGBA8。
///
/// 上限先于像素分配检查（[`MAX_IMAGE_DIMENSION`]/[`MAX_DECODED_BYTES`]）；
/// 任何失败返回 [`AttachmentError`]，不 panic（`desktop/03` §11.5）。
pub fn decode_image(bytes: &[u8]) -> Result<DecodedImage, AttachmentError> {
    if bytes.is_empty() {
        return Err(AttachmentError::Empty);
    }
    match detect_format(bytes) {
        Some(ImageFormat::Png) => decode_png(bytes),
        Some(ImageFormat::Jpeg) => decode_jpeg(bytes),
        None => Err(AttachmentError::UnsupportedFormat),
    }
}

/// 尺寸/字节上限校验（解码前；`width × height × 4 ≤ 40 MB` 且每边 ≤ 8192）。
fn validate_dimensions(width: u32, height: u32) -> Result<(), AttachmentError> {
    if width == 0 || height == 0 {
        return Err(AttachmentError::Decode("图片宽高为 0".to_owned()));
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(AttachmentError::TooLarge { width, height });
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels.saturating_mul(4) > MAX_DECODED_BYTES as u64 {
        return Err(AttachmentError::TooLarge { width, height });
    }
    Ok(())
}

/// PNG → RGBA8（`EXPAND | STRIP_16 | ALPHA` 把调色板/灰度/16 位统一到 8 位，再按通道转换）。
fn decode_png(bytes: &[u8]) -> Result<DecodedImage, AttachmentError> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    // 归一化：16 位 → 8 位、调色板/低位深展开、tRNS → alpha（与 icon.rs 同一 `png` crate）。
    decoder.set_transformations(png::Transformations::ALPHA | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|error| AttachmentError::Decode(error.to_string()))?;
    let (width, height) = {
        let info = reader.info();
        (info.width, info.height)
    };
    validate_dimensions(width, height)?;
    let buffer_size = reader
        .output_buffer_size()
        .ok_or_else(|| AttachmentError::Decode("PNG 输出缓冲过大".to_owned()))?;
    let mut buffer = vec![0_u8; buffer_size];
    let frame = reader
        .next_frame(&mut buffer)
        .map_err(|error| AttachmentError::Decode(error.to_string()))?;
    if frame.bit_depth != png::BitDepth::Eight {
        return Err(AttachmentError::UnsupportedFormat);
    }
    let channels = match frame.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => return Err(AttachmentError::UnsupportedFormat),
    };
    to_rgba(width, height, &buffer, channels)
}

/// JPEG → RGBA8（`zune-jpeg` 默认输出 RGB/RGBA；灰度源也能按通道数转换）。
fn decode_jpeg(bytes: &[u8]) -> Result<DecodedImage, AttachmentError> {
    let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(bytes));
    decoder
        .decode_headers()
        .map_err(|error| AttachmentError::Decode(error.to_string()))?;
    let (width, height) = {
        let info = decoder
            .info()
            .ok_or_else(|| AttachmentError::Decode("JPEG 头缺少尺寸".to_owned()))?;
        (u32::from(info.width), u32::from(info.height))
    };
    validate_dimensions(width, height)?;
    let pixels = decoder
        .decode()
        .map_err(|error| AttachmentError::Decode(error.to_string()))?;
    let expected = usize::try_from(width)
        .ok()
        .and_then(|width| usize::try_from(height).ok().map(|height| width * height))
        .ok_or(AttachmentError::UnsupportedFormat)?;
    if expected == 0 || pixels.is_empty() || pixels.len() % expected != 0 {
        return Err(AttachmentError::Decode(
            "JPEG 解码输出长度与尺寸不一致".to_owned(),
        ));
    }
    let channels = pixels.len() / expected;
    to_rgba(width, height, &pixels, channels)
}

/// 1/2/3/4 通道像素 → RGBA8（单通道灰度、双通道灰度+alpha、RGB、RGBA）。
fn to_rgba(
    width: u32,
    height: u32,
    data: &[u8],
    channels: usize,
) -> Result<DecodedImage, AttachmentError> {
    if !(1..=4).contains(&channels) {
        return Err(AttachmentError::UnsupportedFormat);
    }
    let pixels = usize::try_from(width)
        .ok()
        .and_then(|width| usize::try_from(height).ok().map(|height| width * height))
        .ok_or(AttachmentError::UnsupportedFormat)?;
    let expected = pixels.saturating_mul(channels);
    if data.len() < expected {
        return Err(AttachmentError::Decode(format!(
            "像素数据不完整（期望 {expected}，实际 {}）",
            data.len()
        )));
    }
    let mut rgba = Vec::with_capacity(pixels.saturating_mul(4));
    for chunk in data[..expected].chunks_exact(channels) {
        match channels {
            1 => {
                let value = chunk[0];
                rgba.extend_from_slice(&[value, value, value, 0xFF]);
            }
            2 => rgba.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]),
            3 => rgba.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 0xFF]),
            _ => rgba.extend_from_slice(&chunk[..4]),
        }
    }
    Ok(DecodedImage {
        width,
        height,
        rgba,
    })
}

/// 最近邻降采样到 `max_side` 以内（纹理上传前按设备 `max_texture_side` 限制；
/// 等比、不放大；`desktop/03` §6.1「按显示尺寸下采样」的 1.0.0 简化实现）。
#[must_use]
pub fn downsample_to_fit(image: DecodedImage, max_side: u32) -> DecodedImage {
    let max_side = max_side.max(1);
    let longest = image.width.max(image.height);
    if longest <= max_side || image.width == 0 || image.height == 0 {
        return image;
    }
    let scale = f64::from(max_side) / f64::from(longest);
    let width = ((f64::from(image.width) * scale).round() as u32).clamp(1, max_side);
    let height = ((f64::from(image.height) * scale).round() as u32).clamp(1, max_side);
    let source_width = image.width as usize;
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for y in 0..height {
        let source_y = (u64::from(y) * u64::from(image.height) / u64::from(height)) as usize;
        for x in 0..width {
            let source_x = (u64::from(x) * u64::from(image.width) / u64::from(width)) as usize;
            let index = (source_y * source_width + source_x) * 4;
            rgba.extend_from_slice(&image.rgba[index..index + 4]);
        }
    }
    DecodedImage {
        width,
        height,
        rgba,
    }
}

// ======================================================================
// 文件名/大小/类型（纯函数）
// ======================================================================

/// Windows 保留名（不能作为文件名主干，大小写不敏感）。
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 按字符边界截断到 ≤ `max_bytes` 字节。
fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// 保存名净化（`desktop/03` §8）：去路径、控制字符与 Windows 非法字符 → `_`、去首尾空白与
/// 末尾点、拒绝 `.`/`..`、避开保留名、截断到 [`NAME_MAX_BYTES`] 并保留扩展名。
///
/// 净化后的名字只用于落盘展示与建议名；磁盘路径的 id 部分不受影响。
#[must_use]
pub fn sanitize_file_name(raw: &str) -> String {
    // 1) 去掉任何路径部分（只保留最后一段）。
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    // 2) 控制字符与 Windows 非法字符 → `_`。
    let cleaned: String = leaf
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    // 3) 去首尾空白与末尾点（Windows 会静默去掉末尾点/空格）。
    let cleaned = cleaned.trim().trim_end_matches('.').trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return "附件".to_owned();
    }
    // 4) 拆分主干/扩展名（`.gitignore` 这类点开头无扩展名，保持原样）。
    let (stem_raw, extension) = match cleaned.rfind('.') {
        Some(index) if index > 0 && index + 1 < cleaned.len() => {
            (&cleaned[..index], &cleaned[index + 1..])
        }
        _ => (cleaned, ""),
    };
    let extension = truncate_utf8(extension, 16);
    let mut stem = stem_raw.trim_end().to_owned();
    if stem.is_empty() {
        stem = "附件".to_owned();
    }
    // 5) Windows 保留名 → 前缀 `_`。
    if RESERVED_NAMES.contains(&stem.to_ascii_uppercase().as_str()) {
        stem = format!("_{stem}");
    }
    // 6) 截断到 120 字节（扩展名优先保留）。
    let extension_bytes = if extension.is_empty() {
        0
    } else {
        extension.len() + 1
    };
    let stem_budget = NAME_MAX_BYTES.saturating_sub(extension_bytes).max(1);
    let stem = truncate_utf8(&stem, stem_budget);
    if extension.is_empty() {
        stem.to_owned()
    } else {
        format!("{stem}.{extension}")
    }
}

/// 字节数 → 人类可读（`1024` 进制，1 位小数）。
#[must_use]
pub fn format_size(bytes: i64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let value = bytes.max(0) as f64;
    if value < KB {
        format!("{} B", bytes.max(0))
    } else if value < MB {
        format!("{:.1} KB", value / KB)
    } else if value < GB {
        format!("{:.1} MB", value / MB)
    } else {
        format!("{:.1} GB", value / GB)
    }
}

/// 文件类型短标签（文件卡片第二行；只看 MIME 家族，退化到扩展名，不做 magic 嗅探）。
#[must_use]
pub fn type_label(mime: &str, name: &str) -> String {
    let mime = mime.trim().to_ascii_lowercase();
    if mime == "application/pdf" {
        return "PDF".to_owned();
    }
    if mime.starts_with("image/") {
        return "图片".to_owned();
    }
    if mime.starts_with("audio/") {
        return "音频".to_owned();
    }
    if mime.starts_with("video/") {
        return "视频".to_owned();
    }
    if mime.starts_with("text/") {
        return "文本".to_owned();
    }
    if mime.contains("zip") || mime.contains("compressed") || mime.contains("tar") {
        return "压缩包".to_owned();
    }
    match name.rsplit_once('.') {
        Some((_, extension))
            if !extension.is_empty()
                && extension.len() <= 6
                && extension.chars().all(|ch| ch.is_ascii_alphanumeric()) =>
        {
            extension.to_ascii_uppercase()
        }
        _ => "文件".to_owned(),
    }
}

/// 文件卡片图标（emoji 随 `monochrome_emoji_fonts` 以单色绘制；只看 MIME/扩展名）。
#[must_use]
pub fn file_icon(mime: &str, name: &str) -> &'static str {
    let mime = mime.trim().to_ascii_lowercase();
    if mime == "application/pdf" {
        "📕"
    } else if mime.starts_with("image/") {
        "🖼"
    } else if mime.starts_with("audio/") {
        "🎵"
    } else if mime.starts_with("video/") {
        "🎬"
    } else if mime.starts_with("text/") {
        "📝"
    } else if mime.contains("zip") || mime.contains("compressed") {
        "🗜"
    } else {
        let _ = name;
        "📄"
    }
}

// ======================================================================
// 磁盘缓存（worker 线程；纯 std::fs）
// ======================================================================

/// 缓存文件路径（`<cache_dir>/<file_id>`）；非法 id 直接拒绝（不拼路径）。
pub fn cache_path(cache_dir: &Path, file_id: &str) -> Result<PathBuf, AttachmentError> {
    if !pod_core::files::is_valid_file_id(file_id) {
        return Err(AttachmentError::InvalidFileId);
    }
    Ok(cache_dir.join(file_id))
}

/// 读缓存字节；未命中/非法 id 返回 `None`（不报错：缓存未命中是常态）。
#[must_use]
pub fn read_cache(cache_dir: &Path, file_id: &str) -> Option<Vec<u8>> {
    let path = cache_path(cache_dir, file_id).ok()?;
    match std::fs::read(&path) {
        Ok(bytes) if !bytes.is_empty() => Some(bytes),
        _ => None,
    }
}

/// 原子写缓存（`<file_id>.<pid>.<nanos>.part` → `rename`）；返回落盘路径。
///
/// Windows 上 `rename` 不覆盖已存在目标：先删旧文件；失败时清理临时文件（不留半成品）。
pub fn write_cache(
    cache_dir: &Path,
    file_id: &str,
    bytes: &[u8],
) -> Result<PathBuf, AttachmentError> {
    let target = cache_path(cache_dir, file_id)?;
    std::fs::create_dir_all(cache_dir)
        .map_err(|error| AttachmentError::Io(format!("创建附件缓存目录失败：{error}")))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let tmp = cache_dir.join(format!("{file_id}.{}.{nanos}.part", std::process::id()));
    std::fs::write(&tmp, bytes)
        .map_err(|error| AttachmentError::Io(format!("写入附件缓存失败：{error}")))?;
    if target.exists() {
        std::fs::remove_file(&target)
            .map_err(|error| AttachmentError::Io(format!("替换附件缓存失败：{error}")))?;
    }
    std::fs::rename(&tmp, &target).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        AttachmentError::Io(format!("提交附件缓存失败：{error}"))
    })?;
    Ok(target)
}

/// LRU 清理统计。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EvictReport {
    /// 删除的文件数。
    pub removed_files: usize,
    /// 释放的字节数。
    pub removed_bytes: u64,
}

/// 按「总字节 ≤ `max_bytes` 且条数 ≤ `max_files`」按修改时间（旧→新）淘汰缓存文件。
///
/// 只处理名字是合法 file id 的普通文件（忽略 `.part`/其它文件），失败逐个跳过不 panic。
#[must_use]
pub fn evict_cache(cache_dir: &Path, max_bytes: u64, max_files: usize) -> EvictReport {
    let mut report = EvictReport::default();
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return report;
    };
    let mut files: Vec<(u64, PathBuf, u64)> = Vec::new();
    let mut total_bytes = 0_u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !pod_core::files::is_valid_file_id(name) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        total_bytes = total_bytes.saturating_add(metadata.len());
        files.push((modified_ms, path, metadata.len()));
    }
    let mut remaining_files = files.len();
    if total_bytes <= max_bytes && remaining_files <= max_files {
        return report;
    }
    // 修改时间升序（最久未写的最先淘汰）；同毫秒按路径稳定排序，便于测试复现。
    files.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    for (_, path, size) in files {
        if total_bytes <= max_bytes && remaining_files <= max_files {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(size);
            remaining_files = remaining_files.saturating_sub(1);
            report.removed_files = report.removed_files.saturating_add(1);
            report.removed_bytes = report.removed_bytes.saturating_add(size);
        }
    }
    report
}

/// 清空附件磁盘缓存（删除整个目录；不存在视为成功）。
pub fn clear_cache(cache_dir: &Path) -> Result<(), AttachmentError> {
    match std::fs::remove_dir_all(cache_dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AttachmentError::Io(format!("清空附件缓存失败：{error}"))),
    }
}

/// 默认保存目录：`%USERPROFILE%\Downloads\Pod`（无 `USERPROFILE` 时回退系统临时目录；不创建）。
#[must_use]
pub fn downloads_dir() -> PathBuf {
    let base = std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Downloads");
    base.join(DOWNLOADS_SUBDIR)
}

/// 保存附件到 `dir/<净化文件名>`；同名已存在时追加 ` (n)`（不覆盖用户已有文件）。
pub fn save_attachment(
    dir: &Path,
    raw_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, AttachmentError> {
    if bytes.is_empty() {
        return Err(AttachmentError::Empty);
    }
    std::fs::create_dir_all(dir)
        .map_err(|error| AttachmentError::Io(format!("创建保存目录失败：{error}")))?;
    let name = sanitize_file_name(raw_name);
    let mut target = dir.join(&name);
    if target.exists() {
        let (stem, extension) = match name.rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() => {
                (stem.to_owned(), format!(".{extension}"))
            }
            _ => (name.clone(), String::new()),
        };
        let mut found = None;
        for index in 1..=999_u32 {
            let candidate = dir.join(format!("{stem} ({index}){extension}"));
            if !candidate.exists() {
                found = Some(candidate);
                break;
            }
        }
        target = found.unwrap_or_else(|| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            dir.join(format!("{stem}.{nanos}{extension}"))
        });
    }
    std::fs::write(&target, bytes)
        .map_err(|error| AttachmentError::Io(format!("写入保存文件失败：{error}")))?;
    Ok(target)
}

// ======================================================================
// 通用 LRU（纹理缓存；键 = (file_id, 尺寸桶)）
// ======================================================================

/// 纹理尺寸桶（`desktop/03` §12.2 键：文件 id + 版本 + 显示尺寸档 + DPR 档）。
///
/// 1.0.0 每个附件只生成一个解码尺寸纹理（`Row`，原始解码尺寸、绘制时按显示尺寸缩放）；
/// `View` 桶预留（查看器优先 `View`、回退 `Row`），分级解码留 P5。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TexBucket {
    /// 行内缩略图。
    Row,
    /// 查看器（1.0.0 回退 `Row`）。
    View,
}

struct LruEntry<V> {
    value: V,
    bytes: usize,
    last_used: u64,
}

struct Lru<K: Eq + Hash + Clone, V> {
    entries: HashMap<K, LruEntry<V>>,
    tick: u64,
    byte_budget: usize,
    entry_limit: usize,
    bytes: usize,
}

impl<K: Eq + Hash + Clone, V> Lru<K, V> {
    fn new(byte_budget: usize, entry_limit: usize) -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
            byte_budget,
            entry_limit: entry_limit.max(1),
            bytes: 0,
        }
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        self.tick = self.tick.saturating_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(&entry.value)
    }

    #[cfg(test)]
    fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    fn insert(&mut self, key: K, value: V, bytes: usize) {
        if bytes > self.byte_budget / 4 && !self.entries.is_empty() {
            // 单条过大不进缓存（避免一条挤掉全部；仍由调用方持有本次句柄）。
            return;
        }
        self.tick = self.tick.saturating_add(1);
        let tick = self.tick;
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            LruEntry {
                value,
                bytes,
                last_used: tick,
            },
        );
        self.evict();
    }

    fn evict(&mut self) {
        while self.entries.len() > self.entry_limit || self.bytes > self.byte_budget {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.bytes
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

// ======================================================================
// UI 状态（thread_local；仅 UI 线程）
// ======================================================================

/// 附件加载状态（图片附件；文件卡片为 `Idle`，保存不改变该状态）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoadState {
    /// 未请求（进入视口后由布局排队下载）。
    #[default]
    Idle,
    /// 已排队/下载中（UI 占位固定高度）。
    Pending,
    /// 已解码并上传纹理（按实际宽高参与布局）。
    Ready,
    /// 下载/解码失败（占位 + 点击重试）。
    Failed,
}

#[derive(Clone, Debug, Default)]
struct StateEntry {
    state: LoadState,
    width: u32,
    height: u32,
    error: Option<String>,
}

/// UI → 宿主（app）的附件动作队列；`PodApp` 每帧 drain 后转成 worker 命令或查看器状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachmentAction {
    /// 请求下载 + 解码（图片；worker 命中磁盘缓存则直接回 `Ready`）。
    Download {
        /// 协议文件 id。
        file_id: String,
        /// 调度来源：可见图片 ensure_loaded→AutoPrefetch；用户点击/重试→Explicit。
        origin: SubscribeOrigin,
    },
    /// 保存到 `Downloads\Pod`（worker 侧完成；非图片文件也走这里，未缓存则先下载）。
    Save {
        /// 协议文件 id。
        file_id: String,
        /// 显示名（净化后落盘）。
        name: String,
    },
    /// 文件卡片「下载」图标：保存到下载目录并显示进度（可取消）。
    DownloadFile {
        /// 协议文件 id。
        file_id: String,
        /// 显示名（净化后落盘）。
        name: String,
    },
    /// 点击下载进度图标中的 `||`：取消保存（不落盘）。
    CancelDownload {
        /// 协议文件 id。
        file_id: String,
    },
    /// 点击文件卡片主体：预览（`.txt/.md/.markdown` 阅读器；其他类型由宿主提示不支持）。
    Preview {
        /// 协议文件 id。
        file_id: String,
        /// 显示名。
        name: String,
        /// MIME。
        mime: String,
        /// 协议声明的大小。
        size: i64,
    },
    /// 打开全屏查看器（UI 线程状态，不需要 worker）。
    OpenViewer {
        /// 协议文件 id。
        file_id: String,
        /// 显示名。
        name: String,
    },
}

/// 全屏查看器状态（`desktop/03` §6.2：缩放 0.25x–8x、Esc/×/背景关闭）。
#[derive(Clone, Debug, PartialEq)]
pub struct ViewerState {
    /// 协议文件 id。
    pub file_id: String,
    /// 显示名（顶栏）。
    pub name: String,
    /// 缩放倍率（1.0 = 适配屏幕）。
    pub zoom: f32,
    /// 平移偏移（超过视口才有效）。
    pub pan: Vec2,
}

/// 文件卡片下载进度（仅下载图标用途；`total=None` 表示 Content-Length 未知）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadProgress {
    /// 已收字节。
    pub received: u64,
    /// 总字节（未知为 None）。
    pub total: Option<u64>,
    /// 发起本次下载的命令 request id（0 = 已点击、等待命令入队；D-06 进度回执匹配）。
    pub request_id: u64,
}

impl ViewerState {
    /// 以文件 id/显示名打开（缩放 1.0、无平移）。
    #[must_use]
    pub fn new(file_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            file_id: file_id.into(),
            name: name.into(),
            zoom: 1.0,
            pan: Vec2::ZERO,
        }
    }
}

/// 附件块中的一个条目（布局/绘制共用；measure 与 render 不各算一套）。
#[derive(Clone, Debug, PartialEq)]
pub struct ItemLayout {
    /// 协议文件 id。
    pub file_id: String,
    /// 显示名。
    pub name: String,
    /// MIME。
    pub mime: String,
    /// 字节数。
    pub size: i64,
    /// 是否图片。
    pub is_image: bool,
    /// 图片加载状态（文件恒 `Idle`）。
    pub state: LoadState,
    /// 占位/显示宽（内容区坐标）。
    pub width: f32,
    /// 占位/显示高。
    pub height: f32,
}

/// 附件块布局结果（`height` = 所有条目高 + 条目间距；空附件 = 全 0）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BlockLayout {
    /// 有序条目。
    pub items: Vec<ItemLayout>,
    /// 块宽（= 最宽条目；`max_width` 内）。
    pub width: f32,
    /// 块高（含条目间距）。
    pub height: f32,
}

impl BlockLayout {
    /// 是否为空（无附件）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// 一条附件的布局尺寸（图片按已知宽高等比缩放，未知用 220×160 占位）。
fn item_size(attachment: &AttachmentView, max_width: f32, theme: &ThemeTokens) -> (f32, f32) {
    let sizes = &theme.sizes;
    let max_width = max_width.max(1.0);
    if attachment.is_image() {
        if let Some((width, height)) = image_size(&attachment.file_id) {
            let image_width = width.max(1) as f32;
            let image_height = height.max(1) as f32;
            let display_width = image_width.min(max_width).min(IMAGE_MAX_DISPLAY_WIDTH);
            let display_height = display_width * image_height / image_width;
            return (display_width, display_height.max(1.0));
        }
        let width = IMAGE_PLACEHOLDER_WIDTH.min(max_width).max(1.0);
        let height = width * IMAGE_PLACEHOLDER_HEIGHT / IMAGE_PLACEHOLDER_WIDTH;
        return (width, height.max(1.0));
    }
    // 文件卡片：两行文字（名 + 类型·大小）+ 上下 padding，且不低於保存按钮。
    let line = sizes.line_height_small * theme.font_scale;
    let height = (line * 2.0 + sizes.space_s * 2.0)
        .max(sizes.control_button_height + sizes.space_s)
        .max(1.0);
    (max_width, height)
}

/// 计算附件块布局（纯读取；不排队下载、不发 I/O，可在 measure 与 render 重复调用）。
///
/// 图片就绪后宽度取实际解码宽（≤ `max_width` 且 ≤ 320pt），高度等比 —— 行高因此变化，
/// 由 `content_sig`（见 [`content_stamp`]）触发 U2 单行重测（S3）。
#[must_use]
pub fn block_layout(
    attachments: &[AttachmentView],
    max_width: f32,
    theme: &ThemeTokens,
) -> BlockLayout {
    if attachments.is_empty() {
        return BlockLayout::default();
    }
    let gap = theme.sizes.space_xs;
    let mut items = Vec::with_capacity(attachments.len());
    let mut block_width = 0.0_f32;
    let mut block_height = 0.0_f32;
    for (index, attachment) in attachments.iter().enumerate() {
        let state = if attachment.is_image() {
            state_of(&attachment.file_id)
        } else {
            LoadState::Idle
        };
        let (width, height) = item_size(attachment, max_width, theme);
        if index > 0 {
            block_height += gap;
        }
        block_height += height;
        block_width = block_width.max(width);
        items.push(ItemLayout {
            file_id: attachment.file_id.clone(),
            name: attachment.label().to_owned(),
            mime: attachment.mime.clone(),
            size: attachment.size,
            is_image: attachment.is_image(),
            state,
            width,
            height,
        });
    }
    BlockLayout {
        items,
        width: block_width,
        height: block_height,
    }
}

/// 内容签名补充戳（附件 id + 状态 + 就绪尺寸）：就绪后签名变化 → U2 下一帧重测该行。
#[must_use]
pub fn content_stamp(attachments: &[AttachmentView]) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let fnv = |hash: u64, bytes: &[u8]| {
        bytes.iter().fold(hash, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
        })
    };
    let mut hash = FNV_OFFSET_BASIS;
    for attachment in attachments {
        hash = fnv(hash, attachment.file_id.as_bytes());
        hash = fnv(hash, &[u8::from(attachment.is_image())]);
        let state_tag = match state_of(&attachment.file_id) {
            LoadState::Idle => 0_u8,
            LoadState::Pending => 1,
            LoadState::Ready => 2,
            LoadState::Failed => 3,
        };
        hash = fnv(hash, &[state_tag]);
        if let Some((width, height)) = image_size(&attachment.file_id) {
            hash = fnv(hash, &width.to_le_bytes());
            hash = fnv(hash, &height.to_le_bytes());
        }
    }
    hash
}

struct TextureSlot {
    handle: egui::TextureHandle,
    width: u32,
    height: u32,
}

struct UiStore {
    states: HashMap<String, StateEntry>,
    textures: Lru<(String, TexBucket), TextureSlot>,
    inbox: Vec<(String, DecodedImage)>,
    actions: Vec<AttachmentAction>,
    /// 文件卡片正在下载的进度（按 file_id；`None` = 可点下载）。
    downloads: HashMap<String, DownloadProgress>,
}

impl UiStore {
    fn new() -> Self {
        Self {
            states: HashMap::new(),
            textures: Lru::new(TEXTURE_MAX_BYTES, TEXTURE_MAX_ENTRIES),
            inbox: Vec::new(),
            actions: Vec::new(),
            downloads: HashMap::new(),
        }
    }
}

thread_local! {
    /// 附件 UI 状态：仅 UI 线程使用（不跨线程、不加锁，`desktop/03` §12.2）。
    static STORE: RefCell<UiStore> = RefCell::new(UiStore::new());
}

/// 图片附件当前状态（非图片/未知返回 `Idle`）。
#[must_use]
pub fn state_of(file_id: &str) -> LoadState {
    STORE.with(|store| {
        store
            .borrow()
            .states
            .get(file_id)
            .map_or(LoadState::Idle, |entry| entry.state)
    })
}

/// 图片附件最近一次失败原因（Failed 时非空）。
#[must_use]
pub fn last_error(file_id: &str) -> Option<String> {
    STORE.with(|store| {
        store
            .borrow()
            .states
            .get(file_id)
            .and_then(|entry| entry.error.clone())
    })
}

/// 图片就绪后的解码宽高（`Ready` 才有；布局按它等比缩放）。
#[must_use]
pub fn image_size(file_id: &str) -> Option<(u32, u32)> {
    STORE.with(|store| {
        store.borrow().states.get(file_id).and_then(|entry| {
            (entry.state == LoadState::Ready && entry.width > 0 && entry.height > 0)
                .then_some((entry.width, entry.height))
        })
    })
}

/// 排队一次可见图片自动下载（幂等：Pending/Ready 不重复入队；Failed 只能由用户点击重试触发）。
pub fn request_download(file_id: &str) {
    request_download_with_origin(file_id, SubscribeOrigin::AutoPrefetch);
}

fn request_download_with_origin(file_id: &str, origin: SubscribeOrigin) {
    if !pod_core::files::is_valid_file_id(file_id) {
        return;
    }
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        let entry = store.states.entry(file_id.to_owned()).or_default();
        if matches!(entry.state, LoadState::Pending | LoadState::Ready) {
            return;
        }
        entry.state = LoadState::Pending;
        entry.error = None;
        store.actions.push(AttachmentAction::Download {
            file_id: file_id.to_owned(),
            origin,
        });
    });
}

/// 布局/绘制时确保图片进入下载队列（只对进入视口±overscan 的行调用，`desktop/02` §5.1）。
pub fn ensure_loaded(attachment: &AttachmentView) {
    if attachment.is_image() && state_of(&attachment.file_id) == LoadState::Idle {
        request_download(&attachment.file_id);
    }
}

/// 用户点击「重试」（失败占位/纹理已释放）：重新排队下载。
pub fn request_retry(file_id: &str) {
    STORE.with(|store| {
        if let Some(entry) = store.borrow_mut().states.get_mut(file_id) {
            entry.state = LoadState::Idle;
            entry.error = None;
        }
    });
    request_download_with_origin(file_id, SubscribeOrigin::Explicit);
}

/// 请求保存附件（worker 侧读缓存/下载 → `Downloads\Pod`）。
pub fn request_save(attachment: &AttachmentView) {
    STORE.with(|store| {
        store.borrow_mut().actions.push(AttachmentAction::Save {
            file_id: attachment.file_id.clone(),
            name: attachment.label().to_owned(),
        });
    });
}

/// 请求打开图片查看器（只有图片附件可打开）。
pub fn request_open_viewer(attachment: &AttachmentView) {
    STORE.with(|store| {
        store
            .borrow_mut()
            .actions
            .push(AttachmentAction::OpenViewer {
                file_id: attachment.file_id.clone(),
                name: attachment.label().to_owned(),
            });
    });
}

/// 当前文件卡片下载进度（`None` = 未在下载；正常显示下载图标）。
#[must_use]
pub fn download_progress(file_id: &str) -> Option<DownloadProgress> {
    STORE.with(|store| store.borrow().downloads.get(file_id).copied())
}

/// 请求文件卡片下载：保存到下载目录，显示进度圆环；再次点击取消。
pub fn request_file_download(attachment: &AttachmentView) {
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        if store.downloads.contains_key(&attachment.file_id) {
            return;
        }
        store.downloads.insert(
            attachment.file_id.clone(),
            DownloadProgress {
                received: 0,
                total: None,
                request_id: 0,
            },
        );
        store.actions.push(AttachmentAction::DownloadFile {
            file_id: attachment.file_id.clone(),
            name: attachment.label().to_owned(),
        });
    });
}

/// 取消文件卡片下载：立刻回到下载图标；worker 收到取消后中止请求、不落盘。
pub fn request_cancel_download(file_id: &str) {
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        if store.downloads.remove(file_id).is_some() {
            store.actions.push(AttachmentAction::CancelDownload {
                file_id: file_id.to_owned(),
            });
        }
    });
}

/// 主体点击：请求预览（是否支持、大小上限由宿主判定）。
pub fn request_preview(attachment: &AttachmentView) {
    STORE.with(|store| {
        store.borrow_mut().actions.push(AttachmentAction::Preview {
            file_id: attachment.file_id.clone(),
            name: attachment.label().to_owned(),
            mime: attachment.mime.clone(),
            size: attachment.size,
        });
    });
}

/// worker 下载进度 → UI 状态（仅更新正在下载的 file；取消后的陈旧进度忽略）。
pub fn deliver_download_progress(
    file_id: &str,
    received: u64,
    total: Option<u64>,
    request_id: u64,
) {
    STORE.with(|store| {
        if let Some(progress) = store.borrow_mut().downloads.get_mut(file_id)
            && progress.request_id == request_id
        {
            progress.received = received;
            progress.total = total;
        }
    });
}

/// 下载命令成功入队后记录其 request id；迟到的旧下载进度/结束回执不会写进或清掉新下载圆环（D-06）。
pub fn set_download_request_id(file_id: &str, request_id: u64) {
    STORE.with(|store| {
        if let Some(progress) = store.borrow_mut().downloads.get_mut(file_id) {
            progress.request_id = request_id;
        }
    });
}

/// 下载结束（成功/失败/取消）→ 仅当回执属于当前这次下载（request_id 匹配）时清除圆环，
/// 回到下载图标。旧下载的结束回执（取消后立刻重下/另存同 file_id）不得清掉新下载的进度（D-06）。
pub fn clear_download_progress(file_id: &str, request_id: u64) {
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        if store
            .downloads
            .get(file_id)
            .is_some_and(|progress| progress.request_id == request_id)
        {
            store.downloads.remove(file_id);
        }
    });
}

/// 登出/换服/清缓存：清空全部文件卡片下载进度（圆环回到下载图标）。
pub fn clear_all_download_progress() {
    STORE.with(|store| store.borrow_mut().downloads.clear());
}

/// 收下一张已解码图片（worker 事件回调；纹理上传在下一帧 [`install_textures`] 完成）。
pub fn deliver_ready(file_id: String, image: DecodedImage) {
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        let entry = store.states.entry(file_id.clone()).or_default();
        entry.state = LoadState::Pending;
        entry.error = None;
        // 尺寸先按解码尺寸记账（上传降采样后仍保留比例，布局用于等比）。
        entry.width = image.width;
        entry.height = image.height;
        store.inbox.push((file_id, image));
    });
}

/// 下载/解码失败（占位 + 点击重试）。
pub fn deliver_failed(file_id: &str, error: impl Into<String>) {
    let mut error = error.into();
    if error.chars().count() > 160 {
        error = error.chars().take(160).collect::<String>() + "…";
    }
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        let entry = store.states.entry(file_id.to_owned()).or_default();
        entry.state = LoadState::Failed;
        entry.error = Some(error);
        store.inbox.retain(|(id, _)| id != file_id);
    });
}

/// 帧首 drain：把就绪图片上传为 egui 纹理（`desktop/03` §12.3：纹理只在帧首上传）。
///
/// 上传前按设备 `max_texture_side` 降采样；纹理进 LRU（键 `(file_id, TexBucket::Row)`）。
pub fn install_textures(ctx: &egui::Context) {
    let max_side = ctx.input(|input| input.max_texture_side).max(64) as u32;
    let inbox: Vec<(String, DecodedImage)> = STORE.with(|store| {
        let mut store = store.borrow_mut();
        std::mem::take(&mut store.inbox)
    });
    for (file_id, image) in inbox {
        let image = downsample_to_fit(image, max_side);
        let width = image.width;
        let height = image.height;
        let color = egui::ColorImage::from_rgba_unmultiplied(
            [width as usize, height as usize],
            &image.rgba,
        );
        let handle = ctx.load_texture(
            format!("pod-attachment-{file_id}"),
            color,
            egui::TextureOptions::LINEAR,
        );
        let bytes = image.bytes();
        STORE.with(|store| {
            let mut store = store.borrow_mut();
            store.textures.insert(
                (file_id.clone(), TexBucket::Row),
                TextureSlot {
                    handle,
                    width,
                    height,
                },
                bytes,
            );
            if let Some(entry) = store.states.get_mut(&file_id) {
                entry.state = LoadState::Ready;
                entry.error = None;
            }
        });
    }
}

/// 行内纹理（不命中返回 `None`：绘制降级「图片已释放 · 点击重新加载」）。
#[must_use]
pub fn texture(file_id: &str) -> Option<egui::TextureHandle> {
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        store
            .textures
            .get(&(file_id.to_owned(), TexBucket::Row))
            .map(|slot| slot.handle.clone())
    })
}

/// 查看器纹理（1.0.0 回退行内纹理；分级解码留 P5）。
#[must_use]
pub fn viewer_texture(file_id: &str) -> Option<egui::TextureHandle> {
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        if let Some(slot) = store.textures.get(&(file_id.to_owned(), TexBucket::View)) {
            return Some(slot.handle.clone());
        }
        store
            .textures
            .get(&(file_id.to_owned(), TexBucket::Row))
            .map(|slot| slot.handle.clone())
    })
}

/// 纹理尺寸（绘制等比用；`None` = 未上传/已被 LRU 淘汰）。
#[must_use]
pub fn texture_size(file_id: &str) -> Option<(u32, u32)> {
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        store
            .textures
            .get(&(file_id.to_owned(), TexBucket::Row))
            .map(|slot| (slot.width, slot.height))
    })
}

/// 取走本帧附件动作（下载/保存/打开查看器；由 `PodApp` 转成 worker 命令或查看器状态）。
#[must_use]
pub fn drain_actions() -> Vec<AttachmentAction> {
    STORE.with(|store| std::mem::take(&mut store.borrow_mut().actions))
}

/// 清空附件 UI 状态与纹理（登出/清空缓存/测试）。
pub fn reset() {
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        store.states.clear();
        store.textures.clear();
        store.inbox.clear();
        store.actions.clear();
        store.downloads.clear();
    });
}

/// 诊断统计（测试/后续诊断页；1.0.0 不占 HUD 行以免破坏 golden 形状基线）。
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttachmentStats {
    /// 已就绪图片数。
    pub ready: usize,
    /// 下载/解码中。
    pub pending: usize,
    /// 失败数。
    pub failed: usize,
    /// 纹理 LRU 条数与字节。
    pub textures: usize,
    /// 纹理字节。
    pub texture_bytes: usize,
}

/// 读附件诊断统计。
#[cfg(test)]
#[must_use]
pub fn stats() -> AttachmentStats {
    STORE.with(|store| {
        let store = store.borrow();
        let mut stats = AttachmentStats {
            textures: store.textures.len(),
            texture_bytes: store.textures.bytes(),
            ..AttachmentStats::default()
        };
        for entry in store.states.values() {
            match entry.state {
                LoadState::Ready => stats.ready = stats.ready.saturating_add(1),
                LoadState::Pending => stats.pending = stats.pending.saturating_add(1),
                LoadState::Failed => stats.failed = stats.failed.saturating_add(1),
                LoadState::Idle => {}
            }
        }
        stats
    })
}

/// 测试辅助：直接标记为已就绪指定尺寸（不经过纹理上传，验证布局/签名变化）。
#[cfg(test)]
pub fn mark_ready_for_test(file_id: &str, width: u32, height: u32) {
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        let entry = store.states.entry(file_id.to_owned()).or_default();
        entry.state = LoadState::Ready;
        entry.width = width;
        entry.height = height;
    });
}

/// 测试辅助：2×2 RGBA PNG 字节（worker 附件下载测试注入网络响应，不写真实文件）。
#[cfg(test)]
#[must_use]
pub fn tiny_png_bytes() -> Vec<u8> {
    let pixels = [
        255_u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
    ];
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("PNG 头");
        writer.write_image_data(&pixels).expect("PNG 数据");
        writer.finish().expect("PNG 收尾");
    }
    bytes
}

// ======================================================================
// 绘制（行内附件块；U3 只画 content 区内的矩形）
// ======================================================================

/// 绘制附件块（在 `origin` 起、按 [`ItemLayout`] 顺序纵向排列）。
///
/// 交互只排队动作（下载重试/保存/打开查看器），不直接调 worker/路由（D-03 语义）；
/// 命中区域通过 `ui.interact` 表达，与 U2 行外壳不冲突。
pub fn paint_block(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    block: &BlockLayout,
    origin: Pos2,
    clip: Rect,
) {
    if block.items.is_empty() {
        return;
    }
    let sizes = &theme.sizes;
    let gap = sizes.space_xs;
    let painter = ui.painter().clone().with_clip_rect(clip);
    let mut y = origin.y;
    for (index, item) in block.items.iter().enumerate() {
        if index > 0 {
            y += gap;
        }
        let rect =
            Rect::from_min_size(egui::pos2(origin.x, y), egui::vec2(item.width, item.height));
        if item.is_image {
            paint_image_item(ui, theme, item, rect, index, &painter);
        } else {
            paint_file_item(ui, theme, item, rect, index, &painter);
        }
        y += item.height;
    }
}

/// 图片条目：就绪画纹理；Pending 固定占位；Failed 占位 + 点击重试。
fn paint_image_item(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    item: &ItemLayout,
    rect: Rect,
    index: usize,
    painter: &egui::Painter,
) {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let radius = sizes.radius_s as u8;
    painter.rect_filled(rect, radius, colors.panel_alt);
    match item.state {
        LoadState::Ready => {
            if let Some(handle) = texture(&item.file_id) {
                painter.image(
                    handle.id(),
                    rect,
                    Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
                painter.rect_stroke(
                    rect,
                    radius,
                    Stroke::new(sizes.line_width, colors.line),
                    StrokeKind::Inside,
                );
                let response = ui.interact(
                    rect,
                    ui.scope_id()
                        .with(("pod-attachment-image", index, item.file_id.as_str())),
                    Sense::click(),
                );
                if response.clicked() {
                    let viewer = AttachmentView::new(
                        item.file_id.clone(),
                        item.mime.clone(),
                        item.name.clone(),
                        item.size,
                        None,
                    );
                    request_open_viewer(&viewer);
                }
                let response = response.on_hover_text("点击查看大图");
                let info = egui::WidgetInfo::labeled(
                    egui::Role::Button,
                    ui.is_enabled(),
                    format!("查看图片：{}", item.name),
                );
                response.widget_info(|| info.clone());
                return;
            }
            // 纹理已被 LRU 释放：按就绪尺寸占位，点击重新加载（行高不变）。
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "图片已释放 · 点击重新加载",
                FontId::proportional(theme.font_small()),
                colors.muted,
            );
            let response = ui.interact(
                rect,
                ui.scope_id()
                    .with(("pod-attachment-reload", index, item.file_id.as_str())),
                Sense::click(),
            );
            if response.clicked() {
                request_retry(&item.file_id);
            }
        }
        LoadState::Failed => {
            painter.rect_stroke(
                rect,
                radius,
                Stroke::new(sizes.line_width, colors.danger),
                StrokeKind::Inside,
            );
            painter.text(
                rect.center() - egui::vec2(0.0, theme.font_small() * 0.6),
                egui::Align2::CENTER_CENTER,
                "图片不可用",
                FontId::proportional(theme.font_body()),
                colors.danger,
            );
            painter.text(
                rect.center() + egui::vec2(0.0, theme.font_small() * 0.9),
                egui::Align2::CENTER_CENTER,
                "点击重试",
                FontId::proportional(theme.font_small()),
                colors.muted,
            );
            let response = ui
                .interact(
                    rect,
                    ui.scope_id()
                        .with(("pod-attachment-retry", index, item.file_id.as_str())),
                    Sense::click(),
                )
                .on_hover_text(last_error(&item.file_id).unwrap_or_else(|| "下载失败".to_owned()));
            if response.clicked() {
                request_retry(&item.file_id);
            }
        }
        LoadState::Idle | LoadState::Pending => {
            painter.rect_stroke(
                rect,
                radius,
                Stroke::new(sizes.line_width, colors.line),
                StrokeKind::Inside,
            );
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "图片加载中…",
                FontId::proportional(theme.font_small()),
                colors.muted,
            );
        }
    }
}

/// 文件条目：图标 + 文件名（单行省略）+ 类型/大小 + 「保存」按钮。
fn paint_file_item(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    item: &ItemLayout,
    rect: Rect,
    index: usize,
    painter: &egui::Painter,
) {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let radius = sizes.radius_m as u8;
    painter.rect_filled(rect, radius, colors.panel_alt);
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(sizes.line_width, colors.line),
        StrokeKind::Inside,
    );
    let pad = sizes.space_s;
    let icon_size = (rect.height() - pad * 2.0).max(16.0);
    let icon_center = egui::pos2(rect.left() + pad + icon_size * 0.5, rect.center().y);
    painter.text(
        icon_center,
        egui::Align2::CENTER_CENTER,
        file_icon(&item.mime, &item.name),
        FontId::proportional(icon_size),
        colors.accent,
    );

    // 右侧下载图标（与卡片主体是两个独立命中区域；圆环常态不显示，下载时显示蓝色进度弧）。
    let button_side = sizes.control_button_height;
    let button_rect = Rect::from_center_size(
        egui::pos2(rect.right() - pad - button_side * 0.5, rect.center().y),
        egui::vec2(button_side, button_side),
    );
    let attachment = AttachmentView::new(
        item.file_id.clone(),
        item.mime.clone(),
        item.name.clone(),
        item.size,
        None,
    );
    let progress = download_progress(&item.file_id);
    let button_response = ui
        .interact(
            button_rect,
            ui.scope_id()
                .with(("pod-attachment-download", index, item.file_id.as_str())),
            Sense::click(),
        )
        .on_hover_text(if progress.is_some() {
            "点击停止下载"
        } else {
            "下载到本机"
        });
    paint_download_control(
        painter,
        theme,
        button_rect,
        progress,
        ui.input(|input| input.time) as f32,
    );
    let download_label = match progress {
        Some(progress) => match progress.total {
            Some(total) if total > 0 => format!(
                "停止下载「{}」：{}%",
                item.name,
                progress.received.min(total) * 100 / total
            ),
            _ => format!("停止下载「{}」", item.name),
        },
        None => format!("下载「{}」", item.name),
    };
    let download_info =
        egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), download_label);
    button_response.widget_info(|| download_info.clone());
    if progress.is_some() {
        // 总大小未知时进度弧需要持续重绘。
        ui.ctx().request_repaint();
    }
    if button_response.clicked() {
        if progress.is_some() {
            request_cancel_download(&item.file_id);
        } else {
            request_file_download(&attachment);
        }
    }

    let text_left = icon_center.x + icon_size * 0.5 + sizes.space_s;
    let text_right = button_rect.left() - sizes.space_s;
    let text_width = (text_right - text_left).max(24.0);
    let name_font = FontId::proportional(theme.font_body());
    let name_galley = elide_galley(painter, &item.name, name_font, colors.text, text_width);
    painter.galley(
        egui::pos2(text_left, rect.center().y - name_galley.size().y - 1.0),
        name_galley,
        colors.text,
    );
    let meta = format!(
        "{} · {}",
        type_label(&item.mime, &item.name),
        format_size(item.size)
    );
    painter.text(
        egui::pos2(text_left, rect.center().y + 1.0),
        egui::Align2::LEFT_TOP,
        meta,
        FontId::proportional(theme.font_small()),
        colors.muted,
    );

    // 卡片主体点击 = 预览（除右侧下载图标外的全部区域）。
    let body_rect = Rect::from_min_max(
        egui::pos2(rect.left(), rect.top()),
        egui::pos2(button_rect.left() - sizes.space_xs, rect.bottom()),
    );
    let response = ui
        .interact(
            body_rect,
            ui.scope_id()
                .with(("pod-attachment-file", index, item.file_id.as_str())),
            Sense::click(),
        )
        .on_hover_text("点击预览");
    let info = egui::WidgetInfo::labeled(
        egui::Role::Button,
        ui.is_enabled(),
        format!("预览「{}」", item.name),
    );
    response.widget_info(|| info.clone());
    if response.clicked() {
        request_preview(&attachment);
    }
}

/// 文件卡片右侧的下载控件：常态只有下载箭头；下载中显示圆环轨道 + 蓝色进度弧和 `||`。
fn paint_download_control(
    painter: &egui::Painter,
    theme: &ThemeTokens,
    rect: Rect,
    progress: Option<DownloadProgress>,
    time: f32,
) {
    let colors = theme.colors;
    let sizes = theme.sizes;
    let center = rect.center();
    let stroke = Stroke::new((sizes.line_width * 1.8).max(1.7), colors.accent);
    match progress {
        None => {
            // 下载图标：下箭头 + 底线（圆环常态完全不画）。
            painter.line_segment(
                [
                    center + egui::vec2(0.0, -8.5),
                    center + egui::vec2(0.0, 2.5),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    center + egui::vec2(-5.0, -1.5),
                    center + egui::vec2(0.0, 3.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    center + egui::vec2(5.0, -1.5),
                    center + egui::vec2(0.0, 3.0),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    center + egui::vec2(-6.0, 7.5),
                    center + egui::vec2(6.0, 7.5),
                ],
                stroke,
            );
        }
        Some(progress) => {
            let radius = rect.width() * 0.5 - sizes.line_width;
            painter.circle_stroke(center, radius, Stroke::new(sizes.line_width, colors.line));
            let (start, sweep) = match progress.total {
                Some(total) if total > 0 => {
                    let fraction = (progress.received as f64 / total as f64).clamp(0.0, 1.0);
                    (
                        -std::f64::consts::FRAC_PI_2,
                        fraction * std::f64::consts::TAU,
                    )
                }
                _ => {
                    // 总大小未知：旋转的不确定进度弧（约 25% 圆周）。
                    (f64::from(time) * 1.8, std::f64::consts::FRAC_PI_2)
                }
            };
            if sweep > 0.01 {
                let steps = ((sweep / std::f64::consts::TAU * 64.0).ceil() as usize).max(4);
                let points: Vec<egui::Pos2> = (0..=steps)
                    .map(|step| {
                        let angle = start + sweep * step as f64 / steps as f64;
                        egui::pos2(
                            center.x + radius * angle.cos() as f32,
                            center.y + radius * angle.sin() as f32,
                        )
                    })
                    .collect();
                painter.add(egui::Shape::line(
                    points,
                    Stroke::new((sizes.line_width * 2.0).max(2.0), colors.accent),
                ));
            }
            // `||`：再点停止下载。
            for offset in [-3.2_f32, 3.2_f32] {
                painter.rect_filled(
                    Rect::from_center_size(center + egui::vec2(offset, 0.0), egui::vec2(2.4, 9.5)),
                    1.0,
                    colors.accent,
                );
            }
        }
    }
}

/// 单行省略：先整行排版，超宽则按字符逐个缩短并加「…」。
fn elide_galley(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let galley = painter.layout_no_wrap(text.to_owned(), font.clone(), color);
    if galley.size().x <= max_width {
        return galley;
    }
    let count = text.chars().count();
    for take in (1..count).rev() {
        let candidate = text.chars().take(take).collect::<String>() + "…";
        let attempt = painter.layout_no_wrap(candidate, font.clone(), color);
        if attempt.size().x <= max_width {
            return attempt;
        }
    }
    painter.layout_no_wrap("…".to_owned(), font, color)
}

// ======================================================================
// 全屏查看器（`desktop/03` §6.2：缩放 0.25x–8x / Esc / × / 背景关闭）
// ======================================================================

/// 绘制全屏查看器浮层（`viewer` 为 `None` 时什么都不做；关闭时置回 `None`）。
pub fn viewer_ui(ctx: &egui::Context, viewer: &mut Option<ViewerState>, theme: &ThemeTokens) {
    let Some(state) = viewer.as_mut() else {
        return;
    };
    let screen = ctx.content_rect();
    if screen.width() < 1.0 || screen.height() < 1.0 {
        return;
    }
    let mut close = false;
    let colors = theme.colors;
    let sizes = theme.sizes;
    let area = egui::Area::new(egui::Id::unique("pod_attachment_viewer"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true);
    area.show(ctx, |ui| {
        ui.set_min_size(screen.size());
        let painter = ui.painter().clone().with_clip_rect(screen);
        painter.rect_filled(screen, 0.0, colors.bg);
        painter.rect_filled(screen, 0.0, colors.overlay);
        // 背景点击（点击图片外）关闭；拖拽平移；双击 1x ↔ 2x。
        let background = ui.interact(
            screen,
            ui.scope_id().with("pod-attachment-viewer-background"),
            Sense::click_and_drag(),
        );
        // 滚轮以鼠标为中心缩放（消费滚轮，避免列表/页面同时滚动）。
        let scroll = ui.input(|input| input.smooth_scroll_delta.y);
        if background.hovered() && scroll.abs() > 0.01 {
            state.zoom =
                (state.zoom * (1.0 + scroll / 400.0)).clamp(VIEWER_ZOOM_MIN, VIEWER_ZOOM_MAX);
            ui.input_mut(|input| input.smooth_scroll_delta = Vec2::ZERO);
        }
        if background.double_clicked() {
            state.zoom = if state.zoom > 1.5 { 1.0 } else { 2.0 };
            state.pan = Vec2::ZERO;
        }
        if background.dragged() {
            state.pan += background.drag_delta();
        }

        // 顶栏：文件名 + 缩放比例 + 保存 + 关闭。
        let bar = Rect::from_min_size(screen.min, egui::vec2(screen.width(), sizes.bar_top_height));
        painter.rect_filled(bar, 0.0, colors.panel);
        let close_size = ButtonSize::Compact.height(theme);
        let close_rect = Rect::from_min_size(
            egui::pos2(
                screen.right() - sizes.space_m - close_size,
                bar.center().y - close_size * 0.5,
            ),
            egui::vec2(close_size, close_size),
        );
        let close_response = ui
            .put(
                close_rect,
                buttons::icon_only(theme, ButtonKind::Secondary, ButtonSize::Compact, "✕"),
            )
            .on_hover_text("关闭（Esc）")
            .accessible_name(format!("关闭图片查看器「{}」", state.name));
        if close_response.clicked() {
            close = true;
        }
        let save_width = ButtonSize::Compact.min_width(theme);
        let save_height = ButtonSize::Compact.height(theme);
        let save_rect = Rect::from_min_size(
            egui::pos2(
                close_rect.left() - sizes.space_s - save_width,
                bar.center().y - save_height * 0.5,
            ),
            egui::vec2(save_width, save_height),
        );
        let viewer_attachment = AttachmentView::new(
            state.file_id.clone(),
            "image/*".to_owned(),
            state.name.clone(),
            0,
            None,
        );
        let save_response = ui
            .put(
                save_rect,
                buttons::button(theme, ButtonKind::Secondary, ButtonSize::Compact, "保存"),
            )
            .on_hover_text("保存到 下载\\Pod")
            .accessible_name(format!("保存图片「{}」", state.name));
        if save_response.clicked() {
            request_save(&viewer_attachment);
        }
        let title = format!("{} · {:.0}%", state.name, state.zoom * 100.0);
        let title_galley = elide_galley(
            &painter,
            &title,
            FontId::proportional(theme.font_body()),
            colors.text,
            (save_rect.left() - screen.left() - sizes.space_m * 2.0).max(24.0),
        );
        let title_pos = egui::pos2(
            screen.left() + sizes.space_m,
            bar.center().y - title_galley.size().y * 0.5,
        );
        let title_rect = egui::Rect::from_min_size(title_pos, title_galley.size());
        painter.galley(title_pos, title_galley, colors.text);
        let title_response = ui.interact(
            title_rect,
            ui.scope_id().with("pod-viewer-title"),
            egui::Sense::hover(),
        );
        let title_info =
            egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), title.clone());
        title_response.widget_info(|| title_info.clone());

        // 图片本体：适配屏幕 × zoom，居中 + 平移。
        let Some(handle) = viewer_texture(&state.file_id) else {
            painter.text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                "图片不可用（可在会话内点击重试）",
                FontId::proportional(theme.font_body()),
                colors.muted,
            );
            return;
        };
        let Some((image_width, image_height)) = texture_size(&state.file_id) else {
            return;
        };
        if image_width == 0 || image_height == 0 {
            return;
        }
        let content = Rect::from_min_max(
            egui::pos2(screen.left(), bar.bottom()),
            egui::pos2(screen.right(), screen.bottom()),
        );
        let fit = (content.width() / image_width as f32)
            .min(content.height() / image_height as f32)
            .min(1.0);
        let scale = (fit * state.zoom).max(0.01);
        let size = Vec2::new(image_width as f32 * scale, image_height as f32 * scale);
        let center = content.center() + state.pan;
        let image_rect = Rect::from_center_size(center, size);
        painter.image(
            handle.id(),
            image_rect,
            Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        // 点击图片外（顶栏之外）关闭。
        if background.clicked() {
            let pointer = ui.input(|input| input.pointer.interact_pos());
            if pointer.is_some_and(|pos| !image_rect.contains(pos)) {
                close = true;
            }
        }
    });
    let escape = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    if close || escape {
        *viewer = None;
    }
}

// ======================================================================
// 测试
// ======================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const ID_A: &str = "0123456789abcdef0123456789abcdef";
    const ID_B: &str = "fedcba9876543210fedcba9876543210";

    fn theme() -> ThemeTokens {
        ThemeTokens::dark()
    }

    fn image_attachment(file_id: &str) -> AttachmentView {
        AttachmentView::new(file_id, "image/png", "截图.png", 1024, None)
    }

    fn file_attachment(file_id: &str) -> AttachmentView {
        AttachmentView::new(file_id, "application/pdf", "报告.pdf", 1_830_000, None)
    }

    /// 唯一临时目录（不污染系统临时目录；测试结束删除）。
    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        std::env::temp_dir().join(format!(
            "pod-app-win-attachments-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    /// 用 `png` 编码器构造小图字节（测试用；不依赖外部资源）。
    fn encode_png(width: u32, height: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("PNG 头");
            writer.write_image_data(data).expect("PNG 数据");
            writer.finish().expect("PNG 收尾");
        }
        bytes
    }

    /// 8×8 基线 JPEG 测试夹具（`assets/test-tiny.jpg`，System.Drawing 生成的纯色图，634 字节）：
    /// JPEG 编码器不在依赖范围内（`zune-jpeg` 只解码），故用最小真实文件而不是手拼字节。
    const TINY_JPEG: &[u8] = include_bytes!("../assets/test-tiny.jpg");

    // ---------------------------------------------------------------- 解码

    #[test]
    fn decode_png_rgba_preserves_pixels() {
        // 2×2：红/绿/蓝/半透明白。
        let pixels = [
            255, 0, 0, 255, // #FF0000FF
            0, 255, 0, 255, // #00FF00FF
            0, 0, 255, 255, // #0000FFFF
            255, 255, 255, 128, // #FFFFFFFF（半透明）
        ];
        let bytes = encode_png(2, 2, png::ColorType::Rgba, &pixels);
        let image = decode_image(&bytes).expect("PNG 解码");
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.rgba.len(), 16);
        assert_eq!(&image.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&image.rgba[4..8], &[0, 255, 0, 255]);
        assert_eq!(&image.rgba[12..16], &[255, 255, 255, 128]);
    }

    #[test]
    fn decode_png_rgb_expands_to_rgba() {
        let bytes = encode_png(1, 1, png::ColorType::Rgb, &[10, 20, 30]);
        let image = decode_image(&bytes).expect("RGB PNG 解码");
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.rgba, vec![10, 20, 30, 255]);
    }

    #[test]
    fn decode_png_grayscale_expands_to_rgba() {
        let bytes = encode_png(1, 1, png::ColorType::Grayscale, &[128]);
        let image = decode_image(&bytes).expect("灰度 PNG 解码");
        assert_eq!(image.rgba, vec![128, 128, 128, 255]);
    }

    #[test]
    fn decode_jpeg_produces_rgba() {
        let image = decode_image(TINY_JPEG).expect("JPEG 解码");
        assert_eq!((image.width, image.height), (8, 8));
        assert_eq!(image.rgba.len(), 8 * 8 * 4);
        assert_eq!(image.bytes(), 8 * 8 * 4);
        // 纯色蓝底：RGB 三通道已展开为 RGBA（alpha 全 255）。
        let pixels = image.rgba.as_chunks::<4>().0;
        assert!(pixels.iter().all(|pixel| pixel[3] == 255));
        assert!(
            pixels.iter().any(|pixel| pixel[2] > pixel[0]),
            "蓝色分量应显著高于红色"
        );
    }

    #[test]
    fn decode_rejects_garbage_empty_and_unknown_format() {
        assert!(matches!(decode_image(b""), Err(AttachmentError::Empty)));
        assert!(matches!(
            decode_image(b"not an image"),
            Err(AttachmentError::UnsupportedFormat)
        ));
        // GIF 魔数不在白名单。
        assert!(matches!(
            decode_image(b"GIF89a...."),
            Err(AttachmentError::UnsupportedFormat)
        ));
        // 截断 PNG（有魔数无数据）→ Decode 错误而不是 panic。
        let mut truncated = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        truncated.extend_from_slice(&[0, 0, 0]);
        assert!(matches!(
            decode_image(&truncated),
            Err(AttachmentError::Decode(_))
        ));
    }

    #[test]
    fn dimension_limits_reject_oversized_before_decode() {
        // 8192×1200×4 ≈ 39.3 MB ≤ 40 MB 且每边 ≤ 8192。
        assert!(validate_dimensions(8192, 1200).is_ok());
        assert!(matches!(
            validate_dimensions(8193, 1),
            Err(AttachmentError::TooLarge { .. })
        ));
        // 边长合法但像素数超 40 MB（4000×4000×4 = 64 MB）。
        assert!(matches!(
            validate_dimensions(4000, 4000),
            Err(AttachmentError::TooLarge { .. })
        ));
        assert!(matches!(
            validate_dimensions(0, 10),
            Err(AttachmentError::Decode(_))
        ));
    }

    #[test]
    fn downsample_reduces_to_max_side_preserving_aspect() {
        let source = DecodedImage {
            width: 4,
            height: 2,
            rgba: vec![
                1, 1, 1, 255, 2, 2, 2, 255, 3, 3, 3, 255, 4, 4, 4, 255, // row0
                5, 5, 5, 255, 6, 6, 6, 255, 7, 7, 7, 255, 8, 8, 8, 255, // row1
            ],
        };
        let small = downsample_to_fit(source, 2);
        assert_eq!((small.width, small.height), (2, 1));
        // 最近邻取样：x=0→0、x=1→2；y=0→0。
        assert_eq!(&small.rgba[0..4], &[1, 1, 1, 255]);
        assert_eq!(&small.rgba[4..8], &[3, 3, 3, 255]);
    }

    // ---------------------------------------------------------------- 文件名/大小/类型

    #[test]
    fn sanitize_file_name_strips_paths_and_illegal_chars() {
        assert_eq!(sanitize_file_name("报告 2026.pdf"), "报告 2026.pdf");
        assert_eq!(sanitize_file_name("../..\\evil/文件.txt"), "文件.txt");
        assert_eq!(sanitize_file_name("a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(sanitize_file_name("a\u{0}b.txt"), "a_b.txt");
        assert_eq!(sanitize_file_name(""), "附件");
        assert_eq!(sanitize_file_name("."), "附件");
        assert_eq!(sanitize_file_name(".."), "附件");
        assert_eq!(sanitize_file_name("trailing.  "), "trailing");
        // Windows 保留名 → 前缀 `_`（扩展名保留）。
        assert_eq!(sanitize_file_name("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_file_name("nul"), "_nul");
    }

    #[test]
    fn sanitize_file_name_truncates_120_bytes_preserving_extension() {
        let long = format!("{}.md", "长".repeat(200));
        let cleaned = sanitize_file_name(&long);
        assert!(
            cleaned.len() <= NAME_MAX_BYTES,
            "长度 {} 超限",
            cleaned.len()
        );
        assert!(cleaned.ends_with(".md"), "扩展名应保留：{cleaned}");
        assert!(cleaned.starts_with('长'));
        // 长扩展名也会被截断到 ≤16 字节。
        let weird = format!("x.{}", "e".repeat(40));
        let cleaned = sanitize_file_name(&weird);
        assert!(cleaned.len() <= NAME_MAX_BYTES);
    }

    #[test]
    fn format_size_uses_binary_units() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(-5), "0 B");
        assert_eq!(format_size(2048), "2.0 KB");
        assert_eq!(format_size(1_830_000), "1.7 MB");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn type_labels_and_icons_cover_families() {
        assert_eq!(type_label("application/pdf", "a.pdf"), "PDF");
        assert_eq!(type_label("image/png", "a.png"), "图片");
        assert_eq!(type_label("audio/ogg", "a.ogg"), "音频");
        assert_eq!(type_label("video/mp4", "a.mp4"), "视频");
        assert_eq!(type_label("text/markdown", "a.md"), "文本");
        assert_eq!(type_label("application/zip", "a.zip"), "压缩包");
        assert_eq!(type_label("", "report.DOCX"), "DOCX");
        assert_eq!(type_label("application/octet-stream", "noext"), "文件");
        assert_eq!(file_icon("application/pdf", "a.pdf"), "📕");
        assert_eq!(file_icon("application/octet-stream", "a.bin"), "📄");
    }

    // ---------------------------------------------------------------- 磁盘缓存

    #[test]
    fn disk_cache_write_read_hit_is_atomic() {
        let root = unique_dir("cache-hit");
        assert!(!root.exists());
        assert!(read_cache(&root, ID_A).is_none());
        let path = write_cache(&root, ID_A, b"payload").expect("写缓存");
        assert_eq!(path, root.join(ID_A));
        assert_eq!(read_cache(&root, ID_A).as_deref(), Some(&b"payload"[..]));
        // 覆盖写 + 不残留 `.part` 临时文件。
        write_cache(&root, ID_A, b"payload2").expect("重写缓存");
        assert_eq!(read_cache(&root, ID_A).as_deref(), Some(&b"payload2"[..]));
        let parts = std::fs::read_dir(&root)
            .expect("读目录")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
            .count();
        assert_eq!(parts, 0, "不应残留 .part 临时文件");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_cache_rejects_invalid_file_id() {
        let root = unique_dir("cache-invalid");
        assert!(matches!(
            cache_path(&root, "../etc/passwd"),
            Err(AttachmentError::InvalidFileId)
        ));
        assert!(write_cache(&root, "not-hex", b"x").is_err());
        assert!(read_cache(&root, "../evil").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn evict_cache_by_count_and_bytes_removes_oldest() {
        let root = unique_dir("cache-evict");
        for (index, id) in [ID_A, ID_B, "00112233445566778899aabbccddeeff"]
            .into_iter()
            .enumerate()
        {
            write_cache(&root, id, &[index as u8; 4]).expect("写缓存");
            // 错开修改时间（同毫秒时按路径排序，仍可断言数量）。
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
        let report = evict_cache(&root, u64::MAX, 2);
        assert_eq!(report.removed_files, 1, "条数上限 2 应淘汰 1 个");
        assert_eq!(report.removed_bytes, 4);
        let remaining = std::fs::read_dir(&root).expect("读目录").count();
        assert_eq!(remaining, 2);

        let report = evict_cache(&root, 4, usize::MAX);
        assert_eq!(report.removed_files, 1, "字节上限 4 应再淘汰 1 个");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_cache_removes_directory_idempotently() {
        let root = unique_dir("cache-clear");
        write_cache(&root, ID_A, b"abc").expect("写缓存");
        assert!(root.exists());
        clear_cache(&root).expect("清空");
        assert!(!root.exists());
        clear_cache(&root).expect("再次清空（不存在也成功）");
    }

    #[test]
    fn save_attachment_sanitizes_names_and_dedupes() {
        let dir = unique_dir("save");
        let first = save_attachment(&dir, "../图片:1.png", b"png").expect("保存");
        assert_eq!(first, dir.join("图片_1.png"));
        assert_eq!(std::fs::read(&first).expect("读回"), b"png");
        let second = save_attachment(&dir, "../图片:1.png", b"png2").expect("重名保存");
        assert_eq!(second, dir.join("图片_1 (1).png"));
        assert_eq!(std::fs::read(&second).expect("读回"), b"png2");
        assert!(matches!(
            save_attachment(&dir, "empty.bin", b""),
            Err(AttachmentError::Empty)
        ));
        // 默认保存目录形态：`<base>\Downloads\Pod`（只验证路径，不写盘）。
        let default = downloads_dir();
        assert!(default.ends_with(Path::new("Downloads").join(DOWNLOADS_SUBDIR)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------------------------------------------------------------- LRU

    #[test]
    fn lru_evicts_by_bytes_and_entry_limit() {
        // 条数上限：4 条 4 字节（预算充足）→ 第 5 条淘汰最久未用的 a。
        let mut lru: Lru<&'static str, u64> = Lru::new(40, 4);
        for (index, key) in ["a", "b", "c", "d"].into_iter().enumerate() {
            lru.insert(key, index as u64, 4);
        }
        assert_eq!(lru.len(), 4);
        assert_eq!(lru.bytes(), 16);
        lru.insert("e", 5, 4);
        assert_eq!(lru.len(), 4, "条数上限 4 应淘汰 1 个");
        assert!(!lru.contains(&"a"), "最早条目应被淘汰");
        assert!(lru.contains(&"e"));
        // 命中刷新 LRU 时间：刚命中的 b 不应被下一次淘汰。
        let _ = lru.get(&"b");
        lru.insert("f", 6, 4);
        assert!(lru.contains(&"b"), "刚命中的条目不应被淘汰");
        // 字节上限：预算 20、每条 4 字节 → 第 6 条触发淘汰（保留 5 条）。
        let mut bytes_lru: Lru<&'static str, u64> = Lru::new(20, 10);
        for (index, key) in ["a", "b", "c", "d", "e"].into_iter().enumerate() {
            bytes_lru.insert(key, index as u64, 4);
        }
        assert_eq!(bytes_lru.bytes(), 20);
        bytes_lru.insert("f", 6, 4);
        assert!(bytes_lru.bytes() <= 20, "字节上限应生效");
        assert_eq!(bytes_lru.len(), 5);
        assert!(!bytes_lru.contains(&"a"), "超字节上限淘汰最久未用");
        // 单条过大不进缓存（不挤掉全部已有条目）。
        let mut tiny: Lru<&'static str, u64> = Lru::new(100, 4);
        tiny.insert("x", 1, 1);
        tiny.insert("big", 2, 100);
        assert!(tiny.contains(&"x"));
        assert!(!tiny.contains(&"big"));
    }

    // ---------------------------------------------------------------- 布局/签名

    #[test]
    fn block_layout_placeholders_then_ready_dimensions() {
        reset();
        let theme = theme();
        let attachments = vec![image_attachment(ID_A), file_attachment(ID_B)];
        let pending = block_layout(&attachments, 600.0, &theme);
        assert_eq!(pending.items.len(), 2);
        let image = &pending.items[0];
        assert_eq!(image.state, LoadState::Idle);
        approx(image.width, IMAGE_PLACEHOLDER_WIDTH);
        approx(
            image.height,
            IMAGE_PLACEHOLDER_WIDTH * IMAGE_PLACEHOLDER_HEIGHT / IMAGE_PLACEHOLDER_WIDTH,
        );
        let file = &pending.items[1];
        assert!(!file.is_image);
        approx(file.width, 600.0);
        assert!(file.height > 0.0);
        approx(
            pending.height,
            image.height + file.height + theme.sizes.space_xs,
        );
        approx(pending.width, 600.0);

        // 就绪后：按实际宽高等比（宽 1000 图 → 显示 320，高 160）。
        let stamp_before = content_stamp(&attachments);
        mark_ready_for_test(ID_A, 1000, 500);
        let ready = block_layout(&attachments, 600.0, &theme);
        approx(ready.items[0].width, IMAGE_MAX_DISPLAY_WIDTH);
        approx(ready.items[0].height, IMAGE_MAX_DISPLAY_WIDTH * 0.5);
        assert_eq!(ready.items[0].state, LoadState::Ready);
        assert_ne!(
            content_stamp(&attachments),
            stamp_before,
            "就绪后签名必须变化"
        );
        // 空附件 → 空块（无附件消息布局不变）。
        assert!(block_layout(&[], 600.0, &theme).is_empty());
        assert_eq!(block_layout(&[], 600.0, &theme).height, 0.0);
        reset();
    }

    #[test]
    fn block_layout_clamps_image_to_available_width() {
        reset();
        let theme = theme();
        let attachments = vec![image_attachment(ID_A)];
        mark_ready_for_test(ID_A, 4000, 2000);
        let layout = block_layout(&attachments, 200.0, &theme);
        approx(layout.items[0].width, 200.0);
        approx(layout.items[0].height, 100.0);
        reset();
    }

    #[test]
    fn requests_are_queued_once_and_failures_stop_retrying() {
        reset();
        let image = image_attachment(ID_A);
        ensure_loaded(&image);
        assert_eq!(state_of(ID_A), LoadState::Pending);
        let actions = drain_actions();
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0],
            AttachmentAction::Download {
                file_id: ID_A.to_owned(),
                origin: SubscribeOrigin::AutoPrefetch,
            }
        );
        // 已在 Pending：不重复入队。
        ensure_loaded(&image);
        assert!(drain_actions().is_empty());

        deliver_failed(ID_A, "网络超时");
        assert_eq!(state_of(ID_A), LoadState::Failed);
        assert_eq!(last_error(ID_A).as_deref(), Some("网络超时"));
        // 失败后不自动重试（避免死循环），只有用户点击重试才再排队。
        ensure_loaded(&image);
        assert!(drain_actions().is_empty());
        request_retry(ID_A);
        assert_eq!(state_of(ID_A), LoadState::Pending);
        assert_eq!(drain_actions().len(), 1);
        reset();
    }

    #[test]
    fn texture_upload_marks_ready_and_content_stamp_changes() {
        reset();
        let file_id = ID_A.to_owned();
        let attachment = image_attachment(&file_id);
        let before = content_stamp(std::slice::from_ref(&attachment));
        let image = DecodedImage {
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        };
        deliver_ready(file_id.clone(), image);
        assert_eq!(state_of(&file_id), LoadState::Pending, "上传前仍是 Pending");

        let ctx = egui::Context::default();
        // 先跑一帧建立 viewport/input（纹理上传读 `max_texture_side`）。
        let output = ctx.run_ui(egui::RawInput::default(), |_ui| {});
        output.drop_without_applying_deltas();
        install_textures(&ctx);
        // `load_texture` 产生的纹理增量必须由下一帧消费（测试里直接丢弃，避免 drop panic）。
        let output = ctx.run_ui(egui::RawInput::default(), |_ui| {});
        output.drop_without_applying_deltas();
        assert_eq!(state_of(&file_id), LoadState::Ready);
        assert_eq!(image_size(&file_id), Some((2, 2)));
        assert!(texture(&file_id).is_some());
        assert!(viewer_texture(&file_id).is_some());
        assert_eq!(texture_size(&file_id), Some((2, 2)));
        assert!(stats().ready >= 1);
        let after = content_stamp(std::slice::from_ref(&attachment));
        assert_ne!(before, after, "就绪后内容签名变化 → U2 重测行高");
        reset();
        assert!(texture(&file_id).is_none());
        assert_eq!(state_of(&file_id), LoadState::Idle);
    }

    #[test]
    fn paint_block_draws_all_states_headless() {
        reset();
        let theme = theme();
        // 三种图片状态 + 文件卡片。
        let attachments = vec![
            image_attachment(ID_A),
            image_attachment(ID_B),
            file_attachment("00112233445566778899aabbccddeeff"),
        ];
        mark_ready_for_test(ID_A, 40, 20);
        deliver_failed(ID_B, "404");
        let block = block_layout(&attachments, 480.0, &theme);
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            paint_block(
                ui,
                &theme,
                &block,
                egui::pos2(8.0, 8.0),
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(480.0, 320.0)),
            );
        });
        output.drop_without_applying_deltas();
        // 绘制会排队「保存」/「重试」以外的动作：文件卡片无点击、图片失败仅绘制 → 无动作。
        assert!(drain_actions().is_empty());
        reset();
    }

    #[test]
    fn viewer_ui_closes_on_escape_and_draws_when_open() {
        reset();
        let theme = theme();
        let file_id = ID_A.to_owned();
        mark_ready_for_test(&file_id, 40, 20);
        let ctx = egui::Context::default();
        let mut viewer = Some(ViewerState::new(file_id.clone(), "截图.png"));
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            viewer_ui(ui.ctx(), &mut viewer, &theme);
        });
        output.drop_without_applying_deltas();
        assert!(viewer.is_some(), "无输入时查看器保持打开");
        // Esc 关闭。
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let output = ctx.run_ui(input, |ui| {
            viewer_ui(ui.ctx(), &mut viewer, &theme);
        });
        output.drop_without_applying_deltas();
        assert!(viewer.is_none(), "Esc 应关闭查看器");
        reset();
    }

    #[test]
    fn previewable_text_types_cover_txt_md_markdown_and_text_mimes() {
        assert!(is_previewable("text/plain", "notes.bin"));
        assert!(is_previewable("text/markdown", "README"));
        assert!(is_previewable("text/plain; charset=utf-8", "notes.TXT"));
        assert!(is_previewable("application/octet-stream", "design.md"));
        assert!(is_previewable(
            "application/octet-stream",
            "design.MARKDOWN"
        ));
        assert!(!is_previewable("application/pdf", "report.pdf"));
        assert!(!is_previewable("application/json", "data.json"));
        assert!(!is_previewable("image/png", "截图.png"));
        assert_eq!(PREVIEW_MAX_BYTES, 2 * 1024 * 1024);
    }

    #[test]
    fn stale_download_clear_receipt_does_not_drop_newer_download_progress() {
        clear_all_download_progress();
        STORE.with(|store| {
            store.borrow_mut().downloads.insert(
                ID_A.to_owned(),
                DownloadProgress {
                    received: 0,
                    total: None,
                    request_id: 22,
                },
            );
        });
        // 旧下载（request_id=11）的取消/失败/保存结束回执：不得删掉新下载（22）的进度。
        clear_download_progress(ID_A, 11);
        assert_eq!(
            download_progress(ID_A).map(|progress| progress.request_id),
            Some(22),
            "旧 request_id 的结束回执不得清掉新下载的进度"
        );
        // 匹配 request_id 的进度/结束回执仍正常生效。
        deliver_download_progress(ID_A, 5, Some(10), 22);
        assert_eq!(
            download_progress(ID_A).map(|progress| (progress.received, progress.total)),
            Some((5, Some(10)))
        );
        clear_download_progress(ID_A, 22);
        assert!(
            download_progress(ID_A).is_none(),
            "匹配的结束回执应清掉进度"
        );
        clear_all_download_progress();
    }

    fn approx(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() <= 1e-3,
            "实际 {actual}，期望 {expected}"
        );
    }
}
