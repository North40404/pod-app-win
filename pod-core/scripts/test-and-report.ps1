# test-and-report.ps1 — 运行 pod-core 测试并写入 project-dev 报告
# 用法（PowerShell）：
#   powershell -NoProfile -ExecutionPolicy Bypass -File .\test-and-report.ps1 -Version v0.1.0-p1-batch1
param(
  [string]$Version = 'v0.1.0-p1-batch1'
)
$ErrorActionPreference = 'Stop'
$PT = 'D:\DeepSeek\DSH_Workspace\work_workspace\project-dev'
$CACHE = 'D:\DeepSeek\DSH_Workspace\work_workspace\tmp\build-cache'

$env:RUSTUP_HOME = 'D:\codework\toolchains\rust\rustup'
$env:CARGO_HOME = Join-Path $CACHE 'cargo\home'
$env:CARGO_TARGET_DIR = Join-Path $CACHE 'cargo\target'
$env:CARGO_NET_OFFLINE = 'true'
$env:PATH = "C:\codework-env\cargo\bin;D:\codework\toolchains\go\bin;" + $env:PATH

$OUT = Join-Path $PT "pod-core\builds\$Version"
New-Item -ItemType Directory -Force -Path $OUT | Out-Null
$report = Join-Path $OUT 'test-output.txt'

Push-Location $PT
try {
  "== cargo fmt --all -- --check ==" | Out-File $report -Encoding utf8
  & 'C:\codework-env\cargo\bin\cargo.exe' fmt --all -- --check 2>&1 | Out-File $report -Append -Encoding utf8
  "fmt exit=$LASTEXITCODE" | Out-File $report -Append -Encoding utf8

  "== cargo test -p pod-core ==" | Out-File $report -Append -Encoding utf8
  & 'C:\codework-env\cargo\bin\cargo.exe' test -p pod-core 2>&1 | Out-File $report -Append -Encoding utf8
  $testExit = $LASTEXITCODE
  "test exit=$testExit" | Out-File $report -Append -Encoding utf8

  if (Test-Path $report) {
    $bytes = (Get-Item $report).Length
    "report: $report ($bytes B)"
    Select-String -Path $report -Pattern 'test result:' | ForEach-Object { $_.Line.Trim() }
  }
  exit $testExit
} finally {
  Pop-Location
}
