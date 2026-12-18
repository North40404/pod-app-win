# pod-app-win P2-B1 local integration smoke (headless `--core-smoke`).
#
# Usage (any working directory; the script locates the workspace itself):
#   powershell.exe -NoProfile -ExecutionPolicy Bypass -File project-dev\pod-app-win\scripts\core-smoke.ps1
#   ... -SkipBuild     reuse the already-built pod-app-win.exe
#   ... -KeepData      keep tmp\pod-smoke\run-* for diagnosis
#
# Steps:
#   1) offline cargo env + cargo build -p pod-app-win;
#   2) go build + start pod-server.exe on a random free port with a temp -data-dir
#      (POD_SERVER_REGISTRATION_MODE=open so the run is repeatable);
#   3) poll GET /healthz until ready;
#   4) run pod-app-win.exe --core-smoke --server http://127.0.0.1:<port> --data-dir <tmp>;
#   5) exit with the smoke exit code; stop the server and delete the temp dir
#      (unless -KeepData).
#
# Constraint: localhost only, no real secrets, temp data under <workspace>/tmp/pod-smoke.

param(
    [switch]$SkipBuild,
    [switch]$KeepData
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$OutputEncoding = [System.Text.Encoding]::UTF8

$repoRoot = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
$projectDev = Join-Path $repoRoot 'project-dev'

# Offline cargo environment. Always point at the workspace cache: the machine may
# already set CARGO_HOME=C:\codework-env\cargo (toolchain dir without prefetched deps).
$env:RUSTUP_HOME = 'D:\codework\toolchains\rust\rustup'
$env:CARGO_HOME = Join-Path $repoRoot 'tmp\build-cache\cargo\home'
$env:CARGO_TARGET_DIR = Join-Path $repoRoot 'tmp\build-cache\cargo\target'
$env:CARGO_NET_OFFLINE = 'true'
$cargo = 'C:\codework-env\cargo\bin\cargo.exe'
if (-not (Test-Path $cargo)) { $cargo = (Get-Command cargo -ErrorAction Stop).Source }

# Offline Go environment (v4 server must be built from current source). Override
# system GOCACHE/GOMODCACHE/GOPATH explicitly; otherwise writes go outside workspace.
$env:GOMODCACHE = [System.IO.Path]::Combine($repoRoot, 'tmp', 'build-cache', 'go', 'pkg', 'mod')
$env:GOCACHE = [System.IO.Path]::Combine($repoRoot, 'tmp', 'build-cache', 'go', 'gocache')
$env:GOPATH = [System.IO.Path]::Combine($repoRoot, 'tmp', 'build-cache', 'go', 'gopath')
$env:GOPROXY = 'off'
$go = 'D:\codework\toolchains\go\bin\go.exe'
if (-not (Test-Path $go)) { $go = (Get-Command go -ErrorAction Stop).Source }

# 1) build the desktop app.
if (-not $SkipBuild) {
    Write-Host '[smoke] cargo build -p pod-app-win' -ForegroundColor Cyan
    Push-Location $projectDev
    try {
        & $cargo build -p pod-app-win
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    }
    finally { Pop-Location }
}
$appExe = Join-Path $env:CARGO_TARGET_DIR 'debug\pod-app-win.exe'
if (-not (Test-Path $appExe)) { throw "app exe not found: $appExe" }

# 2) temp dirs + random free port.
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$runDir = Join-Path $repoRoot "tmp\pod-smoke\run-$stamp"
$serverData = Join-Path $runDir 'server-data'
$clientData = Join-Path $runDir 'client-data'
$clientState = Join-Path $runDir 'client-state'
New-Item -ItemType Directory -Force -Path $serverData | Out-Null
New-Item -ItemType Directory -Force -Path $clientData | Out-Null
New-Item -ItemType Directory -Force -Path $clientState | Out-Null

$listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
$listener.Start()
$port = $listener.LocalEndpoint.Port
$listener.Stop()
$serverUrl = "http://127.0.0.1:$port"

$serverOut = Join-Path $runDir 'server.stdout.log'
$serverErr = Join-Path $runDir 'server.stderr.log'
$serverLog = Join-Path $runDir 'server.log'
$smokeLog = Join-Path $runDir 'core-smoke.log'
$smokeOut = Join-Path $runDir 'core-smoke.stdout.log'
$smokeErr = Join-Path $runDir 'core-smoke.stderr.log'
$serverExe = Join-Path $runDir 'pod-server.exe'

# Build the v4 server from the checked-out source (never reuse an old build).
Write-Host '[smoke] go build ./cmd/pod-server' -ForegroundColor Cyan
Push-Location (Join-Path $projectDev 'pod-server-go')
try {
    & $go build -trimpath -o $serverExe ./cmd/pod-server
    if ($LASTEXITCODE -ne 0) { throw 'go build failed' }
}
finally { Pop-Location }

$server = $null
$smokeExit = 1
try {
    # Registration mode open: first account on an empty DB is allowed anyway, but
    # explicit "open" keeps repeated runs stable on non-empty dirs.
    $env:POD_SERVER_REGISTRATION_MODE = 'open'
    $env:POD_SERVER_LOG_LEVEL = 'warn'
    Write-Host "[smoke] start server: $serverUrl (dataDir=$serverData)" -ForegroundColor Cyan
    $server = Start-Process -FilePath $serverExe `
        -ArgumentList @('-data-dir', $serverData, '-port', "$port") `
        -PassThru -NoNewWindow `
        -RedirectStandardOutput $serverOut -RedirectStandardError $serverErr

    # 3) wait for /healthz.
    $deadline = (Get-Date).AddSeconds(20)
    $ready = $false
    while ((Get-Date) -lt $deadline) {
        try {
            $response = Invoke-WebRequest -Uri "$serverUrl/healthz" -TimeoutSec 2 -UseBasicParsing
            if ($response.StatusCode -eq 200) { $ready = $true; break }
        }
        catch { Start-Sleep -Milliseconds 150 }
        if ($server.HasExited) { throw "server exited early (exit=$($server.ExitCode)), see $serverErr" }
    }
    if (-not $ready) { throw 'server /healthz not ready in time' }
    Write-Host '[smoke] server ready' -ForegroundColor Green

    # 4) headless smoke run.
    Write-Host "[smoke] run pod-app-win --core-smoke --server $serverUrl" -ForegroundColor Cyan
    # Keep app logs/platform state inside the run dir (sandbox-friendly, no LocalAppData write).
    $env:POD_STATE_DIR = $clientState
    $env:POD_LOG_STDERR = '1'
    # Do not merge native stderr into this PowerShell pipeline: with
    # $ErrorActionPreference=Stop a single log line would abort the script and kill
    # the smoke process. Redirect both streams to files, wait, then print them.
    $smokeCmd = "`"$appExe`" --core-smoke --server `"$serverUrl`" --data-dir `"$clientData`" > `"$smokeOut`" 2> `"$smokeErr`""
    & cmd.exe /c $smokeCmd
    $smokeExit = $LASTEXITCODE
    Get-Content $smokeOut -Encoding UTF8 -ErrorAction SilentlyContinue | Tee-Object -FilePath $smokeLog -Append
    Get-Content $smokeErr -Encoding UTF8 -ErrorAction SilentlyContinue | Tee-Object -FilePath $smokeLog -Append
}
finally {
    # 5) cleanup: stop server, merge logs, remove temp dir.
    if ($server -and -not $server.HasExited) {
        Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
        $server.WaitForExit(5000) | Out-Null
    }
    Get-Content $serverOut -Encoding UTF8 -ErrorAction SilentlyContinue | Out-File -FilePath $serverLog -Encoding utf8
    Get-Content $serverErr -Encoding UTF8 -ErrorAction SilentlyContinue | Out-File -FilePath $serverLog -Encoding utf8 -Append
    if ($KeepData) {
        Write-Host "[smoke] kept temp dir: $runDir" -ForegroundColor Yellow
    }
    else {
        for ($attempt = 0; $attempt -lt 5; $attempt++) {
            try { Remove-Item -Recurse -Force $runDir -ErrorAction Stop; break }
            catch { Start-Sleep -Milliseconds 300 }
        }
    }
}

if ($smokeExit -eq 0) {
    Write-Host '[smoke] PASS: headless integration, 0 failures' -ForegroundColor Green
}
else {
    Write-Host "[smoke] FAIL: exit=$smokeExit (see $smokeLog and server logs)" -ForegroundColor Red
}
exit $smokeExit
