//! 头像 data URL 的编解码、圆形裁剪几何与绘制（用户/agent 共用）。
//!
//! - 存储格式：`data:image/jpeg;base64,<base64>`，最长 65535 字节（服务端上限）；
//! - 头像图统一裁剪为 128×128 JPEG data URL；显示时裁剪为圆形（`egui::Image::corner_radius`），
//!   空/非法/非图片 data URL 统一回退文字首字；
//! - 解码用 `attachments::decode_image`（PNG/JPEG 魔数白名单，与附件同一边界）；
//! - 编码用 `image::codecs::jpeg::JpegEncoder`（jpeg feature；无 unsafe）。

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use eframe::egui::{self, Align2, ColorImage, FontId, TextureHandle, TextureOptions};

use crate::attachments::{self, DecodedImage};
use crate::theme::ThemeTokens;

/// 服务端 avatar 字段的字节上限（UTF-8 长度；data URL 全是 ASCII）。
pub const AVATAR_MAX_DATA_URL_BYTES: usize = 65_535;
/// 头像输出边长（像素）。
pub const AVATAR_PIXELS: u32 = 128;
/// 缩放下限：cover（选中源图最短边的正方形）。
pub const AVATAR_ZOOM_MIN: f32 = 1.0;
/// 缩放上限。
pub const AVATAR_ZOOM_MAX: f32 = 4.0;
/// 生成头像 JPEG 的质量阶梯（优先保证观感；超过 65535 时逐档降低）。
const JPEG_QUALITIES: [u8; 10] = [85, 80, 75, 70, 64, 58, 52, 46, 40, 34];
/// 头像 JPEG data URL 前缀。
const JPEG_PREFIX: &str = "data:image/jpeg;base64,";

/// 文字头像：名字首个非空白字符；空名回退 `?`。
#[must_use]
pub fn initial(text: &str) -> String {
    text.chars()
        .find(|ch| !ch.is_whitespace())
        .map_or_else(|| "?".to_owned(), |ch| ch.to_string())
}

/// 是否是长得像 data URL 头像的字符串（真正的解码成功在 [`decode_avatar_data_url`]）。
#[must_use]
pub fn looks_like_image_data_url(value: &str) -> bool {
    value.starts_with("data:image/") && value.len() <= AVATAR_MAX_DATA_URL_BYTES
}

/// 解析 `data:image/...;base64,...` 并解码 PNG/JPEG 头像。
///
/// 只接受 base64 的 image data URL；空串、普通 URL、非图片 data URL、坏 base64、超长值
/// 或解码失败均返回 `None`（调用方显示首字兜底）。
#[must_use]
pub fn decode_avatar_data_url(value: &str) -> Option<DecodedImage> {
    if value.len() > AVATAR_MAX_DATA_URL_BYTES {
        return None;
    }
    let (meta, payload) = value.strip_prefix("data:")?.split_once(',')?;
    let mut parts = meta.split(';');
    if !parts.next()?.starts_with("image/") {
        return None;
    }
    let is_base64 = parts.any(|part| part.eq_ignore_ascii_case("base64"));
    if !is_base64 {
        return None;
    }
    let cleaned: String = payload
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    let bytes = STANDARD
        .decode(cleaned.as_bytes())
        .or_else(|_| STANDARD_NO_PAD.decode(cleaned.as_bytes()))
        .ok()?;
    attachments::decode_image(&bytes).ok()
}

/// 获取（并缓存）头像纹理：按 data URL 内容在 egui context 的临时数据中缓存；
/// 非法/非图片返回 `None`。缓存值为 `Option<TextureHandle>`，失败也会被缓存以避免逐帧重解。
#[must_use]
pub fn cached_avatar_texture(ctx: &egui::Context, value: &str) -> Option<TextureHandle> {
    if !looks_like_image_data_url(value) {
        return None;
    }
    let id = egui::Id::NULL.with(("pod_avatar_texture", value));
    if let Some(hit) = ctx.data_mut(|data| data.get_temp::<Option<TextureHandle>>(id)) {
        return hit;
    }
    let decoded = decode_avatar_data_url(value).map(|image| {
        let pixels = ColorImage::from_rgba_unmultiplied(
            [image.width as usize, image.height as usize],
            &image.rgba,
        );
        ctx.load_texture(
            format!("pod-avatar-{:x}", id.value()),
            pixels,
            TextureOptions::LINEAR,
        )
    });
    ctx.data_mut(|data| data.insert_temp(id, decoded.clone()));
    decoded
}

/// 画圆形头像：有效 data URL 图片优先，否则用 `fallback` 首字文字头像。
/// 调用方通常传入 `row.avatar`（首字）与 `row.avatar_image`；空/非 image 自动回退。
pub fn paint_avatar(
    ui: &mut egui::Ui,
    theme: &ThemeTokens,
    rect: egui::Rect,
    fallback: &str,
    avatar_value: &str,
) {
    let radius = rect.width().min(rect.height()) * 0.5;
    ui.painter()
        .circle_filled(rect.center(), radius, theme.colors.avatar_bg);
    if let Some(texture) = cached_avatar_texture(ui.ctx(), avatar_value) {
        let image = egui::Image::new(&texture)
            .fit_to_exact_size(rect.size())
            .corner_radius(radius.round() as u8);
        // `place` 不改布局 cursor；图片默认只 hover，不会抢整行点击。
        let _ = ui.place(rect, image);
    } else {
        let text = if fallback.trim().is_empty() {
            "?"
        } else {
            fallback
        };
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            text,
            FontId::proportional(theme.font_body()),
            theme.colors.avatar_text,
        );
    }
}

/// 缩放夹取（非有限值回 1.0）。
#[must_use]
pub fn clamp_avatar_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() {
        zoom.clamp(AVATAR_ZOOM_MIN, AVATAR_ZOOM_MAX)
    } else {
        AVATAR_ZOOM_MIN
    }
}

/// 当前 zoom 下，裁剪正方形在源图中的边长（像素；zoom=1 为最短边 / cover）。
#[must_use]
pub fn avatar_crop_side(image: &DecodedImage, zoom: f32) -> f32 {
    let shortest = image.width.min(image.height) as f32;
    shortest / clamp_avatar_zoom(zoom)
}

/// 默认裁剪中心（源图中心）与 zoom=1。
#[must_use]
pub fn initial_avatar_crop(image: &DecodedImage) -> ([f32; 2], f32) {
    (
        [image.width as f32 * 0.5, image.height as f32 * 0.5],
        AVATAR_ZOOM_MIN,
    )
}

/// 把裁剪中心夹回源图内（裁剪正方形始终完全落在源图里）；非有限中心回图心。
#[must_use]
pub fn clamp_avatar_center(image: &DecodedImage, zoom: f32, center: [f32; 2]) -> [f32; 2] {
    let side = avatar_crop_side(image, zoom);
    let half = side * 0.5;
    let width = image.width as f32;
    let height = image.height as f32;
    let safe = |value: f32, min: f32, max: f32, fallback: f32| {
        if value.is_finite() {
            value.clamp(min, max)
        } else {
            fallback
        }
    };
    [
        safe(center[0], half, width - half, width * 0.5),
        safe(center[1], half, height - half, height * 0.5),
    ]
}

/// 双线性采样源图（RGBA → f32；坐标是“像素边界”坐标，像素中心在 i+0.5）。
fn sample_bilinear(image: &DecodedImage, x: f32, y: f32) -> [f32; 4] {
    let width = image.width as i32;
    let height = image.height as i32;
    if width <= 0 || height <= 0 {
        return [0.0; 4];
    }
    let px = (x - 0.5).clamp(0.0, (width - 1) as f32);
    let py = (y - 0.5).clamp(0.0, (height - 1) as f32);
    let x0 = px.floor() as i32;
    let y0 = py.floor() as i32;
    let x1 = (x0 + 1).min(width - 1);
    let y1 = (y0 + 1).min(height - 1);
    let tx = px - x0 as f32;
    let ty = py - y0 as f32;
    let at = |ix: i32, iy: i32, channel: usize| -> f32 {
        let index = ((iy * width + ix) as usize) * 4 + channel;
        f32::from(image.rgba[index])
    };
    let mut out = [0.0_f32; 4];
    for (channel, value) in out.iter_mut().enumerate() {
        let top = at(x0, y0, channel) * (1.0 - tx) + at(x1, y0, channel) * tx;
        let bottom = at(x0, y1, channel) * (1.0 - tx) + at(x1, y1, channel) * tx;
        *value = top * (1.0 - ty) + bottom * ty;
    }
    out
}

/// 按 zoom + center 把源图裁剪为 128×128 RGBA（alpha 合成到背景色；输出不透明）。
pub fn render_avatar_crop(
    image: &DecodedImage,
    zoom: f32,
    center: [f32; 2],
    background: [u8; 3],
) -> Result<Vec<u8>, String> {
    if image.width == 0
        || image.height == 0
        || image.rgba.len() != (image.width as usize * image.height as usize * 4)
    {
        return Err("源图片无效".to_owned());
    }
    let zoom = clamp_avatar_zoom(zoom);
    let center = clamp_avatar_center(image, zoom, center);
    let side = avatar_crop_side(image, zoom);
    let size = AVATAR_PIXELS as usize;
    let mut out = vec![0_u8; size * size * 4];
    for oy in 0..size {
        for ox in 0..size {
            let sx = center[0] + ((ox as f32 + 0.5) / size as f32 - 0.5) * side;
            let sy = center[1] + ((oy as f32 + 0.5) / size as f32 - 0.5) * side;
            let pixel = sample_bilinear(image, sx, sy);
            let alpha = (pixel[3] / 255.0).clamp(0.0, 1.0);
            let offset = (oy * size + ox) * 4;
            for channel in 0..3 {
                let blended =
                    pixel[channel] * alpha + f32::from(background[channel]) * (1.0 - alpha);
                out[offset + channel] = blended.round().clamp(0.0, 255.0) as u8;
            }
            out[offset + 3] = 255;
        }
    }
    Ok(out)
}

/// 把 128×128 RGBA 编码成 JPEG data URL；超过 65535 字节时逐档降低 JPEG 质量。
pub fn avatar_data_url_from_rgba(rgba: &[u8]) -> Result<String, String> {
    let size = AVATAR_PIXELS as usize;
    if rgba.len() != size * size * 4 {
        return Err("头像 RGBA 尺寸必须为 128×128".to_owned());
    }
    let mut rgb = Vec::with_capacity(size * size * 3);
    for chunk in rgba.as_chunks::<4>().0 {
        rgb.extend_from_slice(&chunk[..3]);
    }
    let mut last_len = 0_usize;
    for quality in JPEG_QUALITIES {
        let mut jpeg = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality);
        encoder
            .encode(
                &rgb,
                AVATAR_PIXELS,
                AVATAR_PIXELS,
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|error| format!("头像 JPEG 编码失败：{error}"))?;
        let url = format!("{JPEG_PREFIX}{}", STANDARD.encode(&jpeg));
        last_len = url.len();
        if url.len() <= AVATAR_MAX_DATA_URL_BYTES {
            return Ok(url);
        }
    }
    Err(format!(
        "头像编码后仍有 {last_len} 字节，超过 65535 字节上限；请换一张更简单的图片"
    ))
}

/// 完整头像编码链路：源图 + zoom/center → 128×128 JPEG data URL（≤65535 字节）。
pub fn avatar_data_url_from_crop(
    image: &DecodedImage,
    zoom: f32,
    center: [f32; 2],
    background: [u8; 3],
) -> Result<String, String> {
    let rgba = render_avatar_crop(image, zoom, center, background)?;
    avatar_data_url_from_rgba(&rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_image(width: u32, height: u32) -> DecodedImage {
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    (x * 37 % 256) as u8,
                    (y * 53 % 256) as u8,
                    ((x + y) * 17 % 256) as u8,
                    255,
                ]);
            }
        }
        DecodedImage {
            width,
            height,
            rgba,
        }
    }

    #[test]
    fn avatar_roundtrip_is_128_jpeg_under_limit_and_decodable() {
        let source = sample_image(300, 180);
        let (center, zoom) = initial_avatar_crop(&source);
        let url = avatar_data_url_from_crop(&source, zoom, center, [30, 34, 42]).expect("编码");
        assert!(url.starts_with("data:image/jpeg;base64,"));
        assert!(url.len() <= AVATAR_MAX_DATA_URL_BYTES, "{}", url.len());
        let decoded = decode_avatar_data_url(&url).expect("解码回图");
        assert_eq!(
            (decoded.width, decoded.height),
            (AVATAR_PIXELS, AVATAR_PIXELS)
        );
        assert_eq!(decoded.rgba.len(), 128 * 128 * 4);
    }

    #[test]
    fn non_image_or_broken_data_url_is_rejected_for_text_fallback() {
        assert!(decode_avatar_data_url("").is_none());
        assert!(decode_avatar_data_url("🤖").is_none());
        assert!(decode_avatar_data_url("data:text/plain;base64,AAAA").is_none());
        assert!(decode_avatar_data_url("data:image/png;base64,AAAA").is_none());
        assert!(!looks_like_image_data_url("https://example.invalid/a.png"));
        assert_eq!(initial("  小明 "), "小");
        assert_eq!(initial(""), "?");
    }

    #[test]
    fn crop_geometry_clamps_center_and_supports_zoom() {
        let image = sample_image(300, 200);
        assert_eq!(avatar_crop_side(&image, 1.0), 200.0);
        assert_eq!(avatar_crop_side(&image, 2.0), 100.0);
        assert_eq!(clamp_avatar_zoom(f32::NAN), 1.0);
        assert_eq!(clamp_avatar_zoom(99.0), AVATAR_ZOOM_MAX);
        // zoom=2 时正方形边长 100；中心不可出 [50,250]×[50,150]。
        assert_eq!(
            clamp_avatar_center(&image, 2.0, [-100.0, 999.0]),
            [50.0, 150.0]
        );
        assert_eq!(clamp_avatar_center(&image, 1.0, [1.0, 1.0]), [100.0, 100.0]);
        // 放大改变裁剪区域 → 渲染结果确实不同。
        let a = render_avatar_crop(&image, 1.0, [150.0, 100.0], [0, 0, 0]).unwrap();
        let b = render_avatar_crop(&image, 2.0, [150.0, 100.0], [0, 0, 0]).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn transparent_source_is_composited_on_background() {
        let image = DecodedImage {
            width: 1,
            height: 1,
            rgba: vec![0, 0, 0, 0],
        };
        let rgba = render_avatar_crop(&image, 1.0, [0.5, 0.5], [10, 20, 30]).unwrap();
        assert_eq!(&rgba[..4], &[10, 20, 30, 255]);
    }
}
