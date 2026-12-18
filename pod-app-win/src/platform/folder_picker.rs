//! 系统文件夹选择框（设置→文件与缓存→更改下载位置）。
//!
//! 用 Windows PowerShell 的 `System.Windows.Forms.FolderBrowserDialog`（安全子进程，
//! 不引入 unsafe / 新 crate）；`None` = 用户取消，`Err` = 选择器不可用/异常。

use std::path::{Path, PathBuf};

/// 弹出系统文件夹选择框；返回选中的目录（取消 → `Ok(None)`）。
pub fn pick_folder(initial: Option<&Path>) -> Result<Option<PathBuf>, String> {
    #[cfg(not(windows))]
    {
        let _ = initial;
        Err("当前平台未实现文件夹选择器".to_owned())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let script = concat!(
            "$ErrorActionPreference='Stop';",
            "Add-Type -AssemblyName System.Windows.Forms;",
            "$d=New-Object System.Windows.Forms.FolderBrowserDialog;",
            "$d.Description='选择附件下载目录';",
            "$d.ShowNewFolderButton=$true;",
            "if($env:POD_PICKER_INITIAL -and (Test-Path -LiteralPath $env:POD_PICKER_INITIAL -PathType Container))",
            "{ $d.SelectedPath=$env:POD_PICKER_INITIAL };",
            "if($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK){",
            "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;",
            "[Console]::Out.Write($d.SelectedPath)}"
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
            .map_err(|error| format!("无法启动系统文件夹选择器：{error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr.trim();
            return Err(if message.is_empty() {
                format!("系统文件夹选择器退出异常（{}）", output.status)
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
