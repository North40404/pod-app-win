//! 应用/托盘图标：编译期把 `assets/tray.png` 嵌进二进制，运行期解码为 RGBA。
//!
//! tray-icon（Windows）只接受 RGBA 像素且不提供 PNG 解码，故用 `png` crate 在安全 Rust
//! 里解码（无 `unsafe`）；同一份图标也供 `eframe` 窗口/任务栏图标使用（`desktop/01` §2.2）。

use std::io::Cursor;

/// 内嵌图标：`project-dev/pod-app-win/assets/tray.png`（64×64 RGBA）。
const TRAY_PNG: &[u8] = include_bytes!("../../assets/tray.png");

/// 解码后的位图（RGBA8888，行优先，4 字节/像素）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppIcon {
    /// 像素宽。
    pub width: u32,
    /// 像素高。
    pub height: u32,
    /// RGBA 像素，长度 = `width * height * 4`。
    pub rgba: Vec<u8>,
}

/// 图标资源错误（解码失败/格式不支持；不 panic）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconError {
    /// PNG 解码失败。
    Decode(String),
    /// 非 RGBA8（内嵌资源固定 RGBA8；其它格式需先转换）。
    UnsupportedFormat,
    /// 解码器未给出输出缓冲区大小。
    MissingBufferSize,
}

impl std::fmt::Display for IconError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IconError::Decode(message) => write!(f, "PNG 解码失败：{message}"),
            IconError::UnsupportedFormat => f.write_str("图标必须是 RGBA8 PNG"),
            IconError::MissingBufferSize => f.write_str("PNG 解码器未给出输出缓冲区大小"),
        }
    }
}

impl std::error::Error for IconError {}

/// 托盘图标 PNG 原始字节（需要写文件/打包时用）。
pub fn tray_png_bytes() -> &'static [u8] {
    TRAY_PNG
}

/// 解码内嵌图标；失败由调用方降级（托盘不可用 / 窗口使用系统默认图标）。
pub fn app_icon() -> Result<AppIcon, IconError> {
    decode_png(TRAY_PNG)
}

/// 托盘用 32×32 图标（`06-平台集成参考` §2.3）：通知区域实际尺寸随 DPI 为 16/32px，
/// 64×64 会交给系统缩放而发虚；这里把内嵌 64×64 做 2×2 盒式降采样（纯安全 Rust）。
pub fn tray_icon_32() -> Result<AppIcon, IconError> {
    let source = app_icon()?;
    if source.width % 2 != 0 || source.height % 2 != 0 {
        return Err(IconError::Decode(
            "图标宽高必须为偶数才能 2×2 降采样".to_owned(),
        ));
    }
    let width = source.width / 2;
    let height = source.height / 2;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let mut sums = [0_u32; 4];
            for dy in 0..2 {
                for dx in 0..2 {
                    let index = (((y * 2 + dy) * source.width + (x * 2 + dx)) * 4) as usize;
                    for channel in 0..4 {
                        sums[channel] += u32::from(source.rgba[index + channel]);
                    }
                }
            }
            for sum in sums {
                // 4 个像素取平均（含 alpha；预乘无关：本图标边缘透明，平均不会产生黑边）。
                rgba.push(u8::try_from(sum / 4).unwrap_or(u8::MAX));
            }
        }
    }
    Ok(AppIcon {
        width,
        height,
        rgba,
    })
}

fn decode_png(bytes: &[u8]) -> Result<AppIcon, IconError> {
    let mut reader = png::Decoder::new(Cursor::new(bytes))
        .read_info()
        .map_err(|error| IconError::Decode(error.to_string()))?;

    let (width, height) = {
        let info = reader.info();
        if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
            return Err(IconError::UnsupportedFormat);
        }
        (info.width, info.height)
    };

    let buffer_size = reader
        .output_buffer_size()
        .ok_or(IconError::MissingBufferSize)?;
    let mut buffer = vec![0_u8; buffer_size];
    let frame = reader
        .next_frame(&mut buffer)
        .map_err(|error| IconError::Decode(error.to_string()))?;

    if frame.width != width
        || frame.height != height
        || frame.color_type != png::ColorType::Rgba
        || frame.bit_depth != png::BitDepth::Eight
    {
        return Err(IconError::UnsupportedFormat);
    }

    // RGBA8 无交错：输出即 raw RGBA，按宽高截断掉解码器可能的多余尾部。
    let expected = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .map(|height| width * height * 4)
        })
        .ok_or(IconError::UnsupportedFormat)?;
    buffer.truncate(expected);
    if buffer.len() != expected {
        return Err(IconError::Decode("图标像素数据不完整".to_owned()));
    }

    Ok(AppIcon {
        width,
        height,
        rgba: buffer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_tray_png_decodes_to_rgba8() {
        let icon = app_icon().expect("内嵌 assets/tray.png 必须可解码");
        assert_eq!((icon.width, icon.height), (64, 64), "托盘图标为 64×64");
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        let pixels = icon.rgba.as_chunks::<4>().0;
        assert!(
            pixels.iter().any(|pixel| pixel[3] > 0),
            "图标必须有可见像素"
        );
        assert!(
            pixels.iter().any(|pixel| pixel[3] == 0),
            "圆角外应为透明（保留 alpha 通道）"
        );
    }

    #[test]
    fn tray_png_bytes_are_png() {
        let bytes = tray_png_bytes();
        assert_eq!(bytes, TRAY_PNG);
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G']), "PNG 魔数");
    }

    #[test]
    fn decode_rejects_invalid_png_without_panicking() {
        assert!(decode_png(b"not a png").is_err());
        assert!(decode_png(&[]).is_err());
    }

    #[test]
    fn tray_icon_32_is_box_downsampled_from_64() {
        let small = tray_icon_32().expect("32×32 托盘图标");
        assert_eq!((small.width, small.height), (32, 32));
        assert_eq!(small.rgba.len(), 32 * 32 * 4);
        let pixels = small.rgba.as_chunks::<4>().0;
        assert!(
            pixels.iter().any(|pixel| pixel[3] > 0),
            "降采样后仍有可见像素"
        );
        assert!(
            pixels.iter().any(|pixel| pixel[3] == 0),
            "降采样保留透明边（不产生黑边）"
        );
    }
}
