//! 系统图片文件选择框（用户资料 / 自有 agent 头像）。
//!
//! 与 `folder_picker` 相同的安全子进程方案：Windows PowerShell `OpenFileDialog`，
//! 不引 unsafe / 新窗口 crate。返回 `Ok(None)` = 用户取消，`Err` = 选择器不可用。

use std::path::{Path, PathBuf};

/// 弹出系统图片选择框；只提供 PNG/JPEG 过滤（真正的解码仍由附件解码器白名单校验）。
pub fn pick_image(initial: Option<&Path>) -> Result<Option<PathBuf>, String> {
    #[cfg(not(windows))]
    {
        let _ = initial;
        Err("当前平台未实现图片选择器".to_owned())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = concat!(
            "$ErrorActionPreference='Stop';",
            "Add-Type -AssemblyName System.Windows.Forms;",
            "$d=New-Object System.Windows.Forms.OpenFileDialog;",
            "$d.Title='选择头像图片（PNG/JPEG）';",
            "$d.Filter='图片文件 (*.png;*.jpg;*.jpeg)|*.png;*.jpg;*.jpeg|所有文件 (*.*)|*.*';",
            "$d.Multiselect=$false;",
            "$d.CheckFileExists=$true;",
            "$d.CheckPathExists=$true;",
            "if($env:POD_PICKER_INITIAL -and (Test-Path -LiteralPath $env:POD_PICKER_INITIAL -PathType Container))",
            "{ $d.InitialDirectory=$env:POD_PICKER_INITIAL };",
            "if($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK){",
            "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;",
            "[Console]::Out.Write($d.FileName)}"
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
        if let Some(initial) = initial {
            command.env("POD_PICKER_INITIAL", initial);
        }
        let output = command
            .output()
            .map_err(|error| format!("无法启动图片选择器：{error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr.trim();
            return Err(if message.is_empty() {
                format!("图片选择器退出异常（{}）", output.status)
            } else {
                message.chars().take(240).collect()
            });
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let text = text.trim_end_matches(['\r', '\n', ' ', '\t']);
        if text.is_empty() {
            return Ok(None);
        }
        Ok(Some(PathBuf::from(text)))
    }
}
