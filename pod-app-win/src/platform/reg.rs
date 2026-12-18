//! `reg.exe` 调用封装（HKCU 注册表写入：AUMID/`pod://` 协议注册）。
//!
//! 为什么用 `reg.exe` 而不是注册表 API：crate 声明 `#![forbid(unsafe_code)]`，本机缓存也没有
//! `winreg`/`windows-registry`；`std::process::Command` +
//! `std::os::windows::process::CommandExt::creation_flags(CREATE_NO_WINDOW)` 是**安全 API**，
//! 且能避免每次写注册表闪一个控制台窗口（`desktop/06-平台集成参考` §5.3/§6.1）。
//!
//! 约束：所有参数逐项传入（`Vec<String>` / `&[String]`），不拼一整个命令行字符串，
//! 避免路径含空格/引号时的转义歧义；失败返回可读原因，由调用方降级记日志。

/// 执行 `reg.exe <args>`；非零退出码返回 stderr 摘要。
#[cfg(windows)]
pub(crate) fn run(args: &[String]) -> Result<(), String> {
    run_output(args).map(|_| ())
}

/// 执行 `reg.exe <args>` 并把 stdout 作为字符串返回（用于 `reg query` 校验）。
#[cfg(windows)]
pub(crate) fn query(args: &[&str]) -> Result<String, String> {
    let output = run_output_ref(args)?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(windows)]
fn run_output(args: &[String]) -> Result<std::process::Output, String> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_output_ref(&refs)
}

#[cfg(windows)]
fn run_output_ref(args: &[&str]) -> Result<std::process::Output, String> {
    use std::os::windows::process::CommandExt;
    /// 不创建控制台窗口（`CREATE_NO_WINDOW`）。
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = std::process::Command::new("reg.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| format!("执行 reg.exe 失败：{error}"))?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(format!(
            "reg.exe 退出码 {:?}：{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// 非 Windows：注册表写入与协议注册是 Windows 概念，显式返回不支持（调用方降级记日志）。
#[cfg(not(windows))]
pub(crate) fn run(_args: &[String]) -> Result<(), String> {
    Err("注册表操作仅 Windows 支持".to_owned())
}

/// 非 Windows：显式返回不支持。
#[cfg(not(windows))]
pub(crate) fn query(_args: &[&str]) -> Result<String, String> {
    Err("注册表操作仅 Windows 支持".to_owned())
}
