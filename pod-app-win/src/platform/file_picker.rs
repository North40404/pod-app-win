//! 聊天附件通用多选文件选择器（Windows；异步）。
//!
//! - 沿用 `image_picker`/`folder_picker` 的无 unsafe PowerShell `OpenFileDialog` 方案；
//! - **多选 + 所有文件**（FilterIndex=1）；取消 = `Ok(vec![])`，不报错；
//! - `pick_files_async` 在独立线程运行，UI 线程轮询 channel（不阻塞 egui 帧）；
//! - 只把绝对路径（FileNames）交给上传流程；size/name 在 worker 侧 `metadata` 读取。

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

/// 解析 PowerShell 以 UTF-8 输出的一行一个路径（空输出/取消 = 空）。
#[must_use]
pub fn parse_selected_paths(text: &str) -> Vec<PathBuf> {
    text.split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// 异步多选文件选择器：返回的 receiver 只收到一次结果。
///
/// `Ok(vec![])` = 用户取消；`Err(message)` = 选择器失败（可显示 Notice）。
pub fn pick_files_async(initial: Option<PathBuf>) -> Receiver<Result<Vec<PathBuf>, String>> {
    let (tx, rx) = mpsc::channel();
    let spawn = std::thread::Builder::new()
        .name("pod-file-picker".to_owned())
        .spawn(move || {
            let result = pick_files(initial.as_deref());
            let _ = tx.send(result);
        });
    if let Err(error) = spawn {
        // sender 已被 drop：返回一个立即给 Err 的现成 channel，保持调用方统一轮询。
        let (err_tx, err_rx) = mpsc::channel();
        let _ = err_tx.send(Err(format!("无法启动文件选择器线程：{error}")));
        return err_rx;
    }
    rx
}

/// 同步弹出系统多选文件对话框（只由 `pick_files_async` 的后台线程调用）。
pub fn pick_files(initial: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    #[cfg(not(windows))]
    {
        let _ = initial;
        Err("当前平台未实现聊天附件文件选择器".to_owned())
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
            "$d.Title='添加附件（可多选）';",
            "$d.Filter='所有文件 (*.*)|*.*|图片 (*.png;*.jpg;*.jpeg;*.gif;*.webp)|*.png;*.jpg;*.jpeg;*.gif;*.webp|文档 (*.pdf;*.txt;*.md;*.docx;*.xlsx;*.zip)|*.pdf;*.txt;*.md;*.docx;*.xlsx;*.zip';",
            "$d.FilterIndex=1;",
            "$d.Multiselect=$true;",
            "$d.CheckFileExists=$true;",
            "$d.CheckPathExists=$true;",
            "if($env:POD_PICKER_INITIAL -and (Test-Path -LiteralPath $env:POD_PICKER_INITIAL -PathType Container))",
            "{ $d.InitialDirectory=$env:POD_PICKER_INITIAL };",
            "if($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK){",
            "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;",
            "[Console]::Out.Write(($d.FileNames -join [Environment]::NewLine))",
            "}"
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
            .map_err(|error| format!("无法启动文件选择器：{error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr.trim();
            return Err(if message.is_empty() {
                format!("文件选择器退出异常（{}）", output.status)
            } else {
                message.chars().take(240).collect()
            });
        }
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(parse_selected_paths(&text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_selected_paths_handles_multiline_utf8_and_cancel() {
        assert!(
            parse_selected_paths("").is_empty(),
            "取消 = 空输出 = 无选择"
        );
        assert!(parse_selected_paths("\r\n  \n").is_empty());
        let parsed = parse_selected_paths("C:\\Users\\我\\报告 最终.pdf\r\nC:\\tmp\\b.png\n");
        assert_eq!(
            parsed,
            vec![
                PathBuf::from("C:\\Users\\我\\报告 最终.pdf"),
                PathBuf::from("C:\\tmp\\b.png"),
            ]
        );
        assert_eq!(parsed.len(), 2, "多选顺序原样保留");
    }
}
