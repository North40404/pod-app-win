//! 聊天输入区粘贴：检测剪贴板文件列表/图片位图（异步 PowerShell STA；不阻塞 UI）。
//!
//! - 只读取剪贴板，不修改；普通文本粘贴完全由 egui `TextEdit` 处理（本模块返回 `None`）；
//! - 文件列表取自 `Clipboard.GetFileDropList()`（资源管理器复制的路径，保持原顺序）；
//! - 位图：`Clipboard.GetImage()` → 限制 16MP，转 PNG 写入 `%TEMP%\Pod\clipboard`，
//!   文件 ≤10MB；文件名「粘贴图片-YYYYMMDD-HHmmss-<8hex>.png」；
//! - 失败/超限给出枚举/可读文案，由 app 转为 Notice；超限不残留 png。

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};

/// 一次剪贴板探测结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardAttachment {
    /// 无附件（普通文本/空剪贴板/其他格式）；TextEdit 原行为不受影响。
    None,
    /// 资源管理器复制/复制的多个文件路径。
    Files(Vec<PathBuf>),
    /// 剪贴板位图已保存为临时 PNG。
    Image(PathBuf),
    /// 位图超过 10MB 或 16MP 上限。
    ImageTooLarge,
}

/// 异步探测剪贴板：后台线程运行一次 PowerShell STA；receiver 只收到一次结果。
pub fn probe_async(target_dir: PathBuf) -> Receiver<Result<ClipboardAttachment, String>> {
    let (tx, rx) = mpsc::channel();
    let spawn = std::thread::Builder::new()
        .name("pod-clipboard-paste".to_owned())
        .spawn(move || {
            let result = probe(&target_dir);
            let _ = tx.send(result);
        });
    if let Err(error) = spawn {
        let (err_tx, err_rx) = mpsc::channel();
        let _ = err_tx.send(Err(format!("无法启动剪贴板探测：{error}")));
        return err_rx;
    }
    rx
}

/// 解析 PowerShell 单行协议输出（纯函数，便于无头测试）。
#[must_use]
pub fn parse_probe_output(text: &str) -> ClipboardAttachment {
    let mut lines = text.lines();
    match lines.next().map(str::trim) {
        Some("FILES") => {
            let files: Vec<PathBuf> = lines
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(PathBuf::from)
                .collect();
            if files.is_empty() {
                ClipboardAttachment::None
            } else {
                ClipboardAttachment::Files(files)
            }
        }
        Some("IMAGE") => lines
            .next()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map_or(ClipboardAttachment::None, |path| {
                ClipboardAttachment::Image(PathBuf::from(path))
            }),
        Some("IMAGE_TOO_LARGE") => ClipboardAttachment::ImageTooLarge,
        _ => ClipboardAttachment::None,
    }
}

/// 同步探测（只由 `probe_async` 后台线程调用）。
pub fn probe(target_dir: &std::path::Path) -> Result<ClipboardAttachment, String> {
    #[cfg(not(windows))]
    {
        let _ = target_dir;
        Err("当前平台未实现剪贴板附件粘贴".to_owned())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = concat!(
            "$ErrorActionPreference='Stop';",
            "Add-Type -AssemblyName System.Windows.Forms;",
            "Add-Type -AssemblyName System.Drawing;",
            "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;",
            "$files=[System.Windows.Forms.Clipboard]::GetFileDropList();",
            "if($files -and $files.Count -gt 0){",
            "[Console]::Out.WriteLine('FILES');",
            "foreach($f in $files){ [Console]::Out.WriteLine($f) }",
            "exit 0",
            "}",
            "$img=[System.Windows.Forms.Clipboard]::GetImage();",
            "if($img -ne $null){",
            "if(($img.Width * $img.Height) -gt 16777216){ $img.Dispose(); [Console]::Out.Write('IMAGE_TOO_LARGE'); exit 0 }",
            "$dir=$env:POD_CLIPBOARD_DIR;",
            "if(-not (Test-Path -LiteralPath $dir)){ New-Item -ItemType Directory -Path $dir -Force | Out-Null }",
            "$name='粘贴图片-' + (Get-Date -Format 'yyyyMMdd-HHmmss') + '-' + [guid]::NewGuid().ToString('N').Substring(0,8) + '.png';",
            "$target=Join-Path $dir $name;",
            "$img.Save($target,[System.Drawing.Imaging.ImageFormat]::Png);",
            "$img.Dispose();",
            "if((Get-Item -LiteralPath $target).Length -gt 10485760){ Remove-Item -LiteralPath $target -Force; [Console]::Out.Write('IMAGE_TOO_LARGE'); exit 0 }",
            "[Console]::Out.WriteLine('IMAGE');",
            "[Console]::Out.Write($target)",
            "exit 0",
            "}",
            "[Console]::Out.Write('NONE')"
        );
        let mut command = Command::new("powershell.exe");
        command
            .arg("-NoProfile")
            .arg("-STA")
            .arg("-WindowStyle")
            .arg("Hidden")
            .arg("-Command")
            .arg(script)
            .creation_flags(CREATE_NO_WINDOW);
        command.env("POD_CLIPBOARD_DIR", target_dir);
        let output = command
            .output()
            .map_err(|error| format!("无法启动剪贴板探测：{error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr.trim();
            return Err(if message.is_empty() {
                format!("剪贴板探测退出异常（{}）", output.status)
            } else {
                message.chars().take(240).collect()
            });
        }
        Ok(parse_probe_output(&String::from_utf8_lossy(&output.stdout)))
    }
}

/// 临时粘贴图片目录（`%TEMP%\Pod\clipboard`；测试/清理可覆盖）。
#[must_use]
pub fn paste_dir() -> PathBuf {
    std::env::temp_dir().join("Pod").join("clipboard")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_probe_output_handles_files_image_large_and_none() {
        let files = parse_probe_output("FILES\r\nC:\\tmp\\a b.txt\r\nC:\\tmp\\照片.png\r\n");
        assert_eq!(
            files,
            ClipboardAttachment::Files(vec![
                PathBuf::from("C:\\tmp\\a b.txt"),
                PathBuf::from("C:\\tmp\\照片.png"),
            ]),
            "文件列表保持顺序与 UTF-8"
        );
        assert_eq!(parse_probe_output("NONE"), ClipboardAttachment::None);
        assert_eq!(parse_probe_output(""), ClipboardAttachment::None);
        assert_eq!(
            parse_probe_output("IMAGE_TOO_LARGE"),
            ClipboardAttachment::ImageTooLarge
        );
        assert_eq!(
            parse_probe_output("IMAGE\r\nC:\\tmp\\p.png"),
            ClipboardAttachment::Image(PathBuf::from("C:\\tmp\\p.png"))
        );
        assert!(matches!(
            parse_probe_output("FILES\n"),
            ClipboardAttachment::None
        ));
    }
}
