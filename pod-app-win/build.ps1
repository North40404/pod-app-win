# pod-app-win 构建脚本（P2-A：外壳可构建）
#
# 默认在离线环境执行 fmt/check/clippy/build 四道检查：
#   .\build.ps1            # fmt --check + check + clippy(-D warnings) + build
#   .\build.ps1 -Release   # 额外产出 release 二进制
#
# 依赖与工具链：
#   - 依赖已预取到 <workspace>\tmp\build-cache\cargo（CARGO_NET_OFFLINE=true 时不联网）；
#   - 工具链由 rust-toolchain.toml 固定（工作区统一 1.100.1）。
# 版本信息 / 图标 / 打包（产物到 dist/ + 校验和）仍在 P3 安装器阶段。

param(
    [switch]$Release,
    [switch]$SkipLint
)

$ErrorActionPreference = 'Stop'

$workspace = Split-Path -Parent $PSScriptRoot   # project-dev/
$buildCache = Join-Path (Split-Path -Parent $workspace) 'tmp\build-cache\cargo'

# 离线构建环境（可用外部已设置的同名变量覆盖）
if (-not $env:RUSTUP_HOME) { $env:RUSTUP_HOME = 'D:\codework\toolchains\rust\rustup' }
if (-not $env:CARGO_HOME) { $env:CARGO_HOME = Join-Path $buildCache 'home' }
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $buildCache 'target' }
$env:CARGO_NET_OFFLINE = 'true'

$cargo = 'C:\codework-env\cargo\bin\cargo.exe'
if (-not (Test-Path $cargo)) {
    $cargo = (Get-Command cargo -ErrorAction Stop).Source
}

Push-Location $workspace
try {
    if (-not $SkipLint) {
        Write-Host '[pod-app-win] cargo fmt --all -- --check' -ForegroundColor Cyan
        & $cargo fmt --all -- --check
        if ($LASTEXITCODE -ne 0) { throw 'cargo fmt --check 未通过' }
    }

    Write-Host '[pod-app-win] cargo check -p pod-app-win' -ForegroundColor Cyan
    & $cargo check -p pod-app-win
    if ($LASTEXITCODE -ne 0) { throw 'cargo check 未通过' }

    if (-not $SkipLint) {
        Write-Host '[pod-app-win] cargo clippy -p pod-app-win --all-targets -- -D warnings' -ForegroundColor Cyan
        & $cargo clippy -p pod-app-win --all-targets -- -D warnings
        if ($LASTEXITCODE -ne 0) { throw 'cargo clippy 未通过' }
    }

    Write-Host '[pod-app-win] cargo build -p pod-app-win' -ForegroundColor Cyan
    & $cargo build -p pod-app-win
    if ($LASTEXITCODE -ne 0) { throw 'cargo build 未通过' }

    if ($Release) {
        Write-Host '[pod-app-win] cargo build --release -p pod-app-win' -ForegroundColor Cyan
        & $cargo build --release -p pod-app-win
        if ($LASTEXITCODE -ne 0) { throw 'cargo build --release 未通过' }
        Write-Host "[pod-app-win] release 产物：$env:CARGO_TARGET_DIR\release\pod-app-win.exe" -ForegroundColor Green
    }

    Write-Host '[pod-app-win] 全部检查通过。' -ForegroundColor Green
}
finally {
    Pop-Location
}
