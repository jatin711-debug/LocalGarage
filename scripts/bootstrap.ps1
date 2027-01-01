# LocalGarage one-command bootstrap and launcher for Windows PowerShell.
# Secrets are generated/read in memory and passed to the Rust CLI through stdin.

[CmdletBinding()]
param(
    [string]$DataDir = $(if ($env:LG_DATA_DIR) { $env:LG_DATA_DIR } else { "data" }),
    [string]$BackupRoot = $(if ($env:LG_BACKUP_ROOT) { $env:LG_BACKUP_ROOT } else { "" }),
    [string]$Bind = $(if ($env:LG_BIND_ADDR) { $env:LG_BIND_ADDR } else { "127.0.0.1:7700" }),
    [int]$WebPort = $(if ($env:LG_WEB_PORT) { [int]$env:LG_WEB_PORT } else { 3001 }),
    [string]$AdminUsername = $(if ($env:LG_ADMIN_USERNAME) { $env:LG_ADMIN_USERNAME } else { "admin" }),
    [string]$TokenLabel = $(if ($env:LG_TOKEN_LABEL) { $env:LG_TOKEN_LABEL } else { "admin-local" }),
    [ValidateSet("auto", "0", "1")][string]$Desktop = $(if ($env:LG_DESKTOP) { $env:LG_DESKTOP } else { "auto" }),
    [string]$Bin = $(if ($env:LG_BIN) { $env:LG_BIN } else { "" }),
    [switch]$Tls,
    [switch]$AllowInsecureCookies = ($env:LG_ALLOW_INSECURE_COOKIES -eq "1"),
    [switch]$SetupOnly,
    [switch]$TokenOnly,
    [switch]$StartOnly,
    [switch]$DesktopOnly,
    [switch]$Start,
    [switch]$NoDesktop
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$DataDir = [System.IO.Path]::GetFullPath($DataDir)
if ([string]::IsNullOrWhiteSpace($BackupRoot)) {
    $BackupRoot = Join-Path $DataDir "backups"
} else {
    $BackupRoot = [System.IO.Path]::GetFullPath($BackupRoot)
}
$WebDir = Join-Path $RepoRoot "web"
$LogsDir = Join-Path $DataDir "logs"

function Resolve-Binary {
    if ($Bin) {
        return [System.IO.Path]::GetFullPath($Bin)
    }
    return Join-Path $RepoRoot "target\release\lg.exe"
}

$Binary = Resolve-Binary
if (-not (Test-Path -LiteralPath $Binary)) {
    Write-Host "Release binary not found at $Binary; building it..."
    & cargo build --workspace --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
}
if (-not (Test-Path -LiteralPath $Binary)) {
    throw "Could not find executable: $Binary"
}

function New-Secret {
    $bytes = New-Object byte[] 24
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    try { $rng.GetBytes($bytes) } finally { $rng.Dispose() }
    return [Convert]::ToBase64String($bytes).TrimEnd("=").Replace("+", "-").Replace("/", "_")
}

function Get-AdminPassword {
    if ($env:LG_ADMIN_PASSWORD_FILE) {
        if (-not (Test-Path -LiteralPath $env:LG_ADMIN_PASSWORD_FILE)) {
            throw "LG_ADMIN_PASSWORD_FILE does not exist: $env:LG_ADMIN_PASSWORD_FILE"
        }
        $password = (Get-Content -LiteralPath $env:LG_ADMIN_PASSWORD_FILE -Raw).Trim()
    } else {
        $password = New-Secret
    }
    if ($password.Length -lt 12) { throw "Administrator password must be at least 12 characters" }
    return $password
}

function Mint-AdminToken {
    $lines = & $Binary user token $DataDir $AdminUsername $TokenLabel 2>&1
    if ($LASTEXITCODE -ne 0) { throw "Could not mint an administrator token" }
    $match = [regex]::Match(($lines -join [Environment]::NewLine), '(?m)^Token:\s*(\S+)\s*$')
    if (-not $match.Success) { throw "Could not parse the generated administrator token" }
    return $match.Groups[1].Value
}

$VaultExists = Test-Path -LiteralPath (Join-Path $DataDir "journal")
$Mode = "start"
if ($SetupOnly) { $Mode = "setup" }
if ($TokenOnly) { $Mode = "token" }
if ($StartOnly) { $Mode = "start-only" }
if ($DesktopOnly) { $Mode = "desktop" }
if ($Start) { $Mode = "start" }
if ($StartOnly) { $Desktop = "0" }

if ($Mode -in @("setup", "start")) {
    if (-not $VaultExists) {
        $password = Get-AdminPassword
        Write-Host "Initializing LocalGarage vault at $DataDir..."
        $password | & $Binary init $DataDir --admin-username $AdminUsername --admin-password-stdin
        if ($LASTEXITCODE -ne 0) { throw "LocalGarage initialization failed" }
        $VaultExists = $true
        Write-Host "Administrator password (save it now): $password"
        Write-Host "Administrator API token (save it now): $(Mint-AdminToken)"
    } else {
        Write-Host "Vault already initialized at $DataDir; administrator password unchanged."
        Write-Host "For another administrator API token, run this script with -TokenOnly"
    }

    Write-Host "Embedded dashboard: http://127.0.0.1:$($Bind.Split(':')[-1])/app"
}

if ($Mode -eq "token") {
    if (-not $VaultExists) { throw "Vault is not initialized: $DataDir" }
    Write-Host "Administrator API token: $(Mint-AdminToken)"
    exit 0
}

if ($Mode -eq "setup") {
    Write-Host "Setup complete. Start with: make serve DATA_DIR=$DataDir"
    exit 0
}

if ($Mode -eq "desktop") { $Desktop = "1" }
$DesktopProcess = $null
$DesktopEnabled = $false

if (-not $NoDesktop -and ($Desktop -eq "1" -or $Desktop -eq "auto")) {
    $BunCommand = Get-Command bun -ErrorAction SilentlyContinue
    $DenoCommand = Get-Command deno -ErrorAction SilentlyContinue
    if ($BunCommand) {
        if (-not (Test-Path -LiteralPath (Join-Path $WebDir "node_modules"))) {
            Push-Location $WebDir
            try { & $BunCommand.Source install --frozen-lockfile } finally { Pop-Location }
            if ($LASTEXITCODE -ne 0) { throw "bun install failed" }
        }
        Push-Location $WebDir
        try {
            & $BunCommand.Source run typecheck
            if ($LASTEXITCODE -ne 0) { throw "desktop typecheck failed" }
            & $BunCommand.Source run desktop:build
            if ($LASTEXITCODE -ne 0) { throw "desktop build failed" }
        } finally { Pop-Location }

        New-Item -ItemType Directory -Force -Path $LogsDir | Out-Null
        $oldDaemonUrl = $env:LG_DAEMON_URL
        $oldDesktopPort = $env:DESKTOP_PORT
        $env:LG_DAEMON_URL = "http://127.0.0.1:$($Bind.Split(':')[-1])"
        $env:DESKTOP_PORT = [string]$WebPort
        try {
            $DesktopProcess = Start-Process -FilePath $BunCommand.Source `
                -ArgumentList @("run", "desktop:serve") `
                -WorkingDirectory $WebDir -WindowStyle Hidden -PassThru `
                -RedirectStandardOutput (Join-Path $LogsDir "desktop.log") `
                -RedirectStandardError (Join-Path $LogsDir "desktop.error.log")
        } finally {
            if ($oldDaemonUrl) { $env:LG_DAEMON_URL = $oldDaemonUrl } else { Remove-Item Env:LG_DAEMON_URL -ErrorAction SilentlyContinue }
            if ($oldDesktopPort) { $env:DESKTOP_PORT = $oldDesktopPort } else { Remove-Item Env:DESKTOP_PORT -ErrorAction SilentlyContinue }
        }
        Start-Sleep -Milliseconds 500
        if ($DesktopProcess.HasExited) { throw "desktop server exited; see $LogsDir\desktop.error.log" }
        $DesktopEnabled = $true
        Write-Host "Desktop runtime: Bun (PID $($DesktopProcess.Id))"
        Write-Host "PC dashboard: http://127.0.0.1:$WebPort"
    } elseif ($DenoCommand) {
        if (-not (Test-Path -LiteralPath (Join-Path $WebDir "node_modules"))) {
            Push-Location $WebDir
            try { & $DenoCommand.Source install } finally { Pop-Location }
            if ($LASTEXITCODE -ne 0) { throw "deno install failed" }
        }
        Push-Location $WebDir
        try {
            & $DenoCommand.Source task typecheck
            if ($LASTEXITCODE -ne 0) { throw "Deno desktop typecheck failed" }
            & $DenoCommand.Source task desktop:build
            if ($LASTEXITCODE -ne 0) { throw "Deno desktop build failed" }
        } finally { Pop-Location }

        New-Item -ItemType Directory -Force -Path $LogsDir | Out-Null
        $oldDaemonUrl = $env:LG_DAEMON_URL
        $oldDesktopPort = $env:DESKTOP_PORT
        $env:LG_DAEMON_URL = "http://127.0.0.1:$($Bind.Split(':')[-1])"
        $env:DESKTOP_PORT = [string]$WebPort
        try {
            $allowNet = "--allow-net=127.0.0.1:$WebPort,127.0.0.1:$($Bind.Split(':')[-1])"
            $allowRead = "--allow-read=$(Join-Path $WebDir 'desktop-dist')"
            $DesktopProcess = Start-Process -FilePath $DenoCommand.Source `
                -ArgumentList @("run", "--allow-env", $allowNet, $allowRead, "desktop-server.deno.ts") `
                -WorkingDirectory $WebDir -WindowStyle Hidden -PassThru `
                -RedirectStandardOutput (Join-Path $LogsDir "desktop.log") `
                -RedirectStandardError (Join-Path $LogsDir "desktop.error.log")
        } finally {
            if ($oldDaemonUrl) { $env:LG_DAEMON_URL = $oldDaemonUrl } else { Remove-Item Env:LG_DAEMON_URL -ErrorAction SilentlyContinue }
            if ($oldDesktopPort) { $env:DESKTOP_PORT = $oldDesktopPort } else { Remove-Item Env:DESKTOP_PORT -ErrorAction SilentlyContinue }
        }
        Start-Sleep -Milliseconds 500
        if ($DesktopProcess.HasExited) { throw "desktop server exited; see $LogsDir\desktop.error.log" }
        $DesktopEnabled = $true
        Write-Host "Desktop runtime: Deno (PID $($DesktopProcess.Id))"
        Write-Host "PC dashboard: http://127.0.0.1:$WebPort"
    } elseif ($Desktop -eq "1") {
        throw "LG_DESKTOP=1 was requested but neither Bun nor Deno is installed"
    } else {
        Write-Host "Bun/Deno not found; using the embedded /app dashboard."
    }
}

if ($Mode -eq "desktop") {
    if (-not $DesktopEnabled) { throw "Desktop server was not started" }
    Wait-Process -Id $DesktopProcess.Id
    exit 0
}

if ($env:LG_PASSPHRASE_FILE) {
    if (-not (Test-Path -LiteralPath $env:LG_PASSPHRASE_FILE)) { throw "LG_PASSPHRASE_FILE does not exist" }
    $env:LG_PASSPHRASE = (Get-Content -LiteralPath $env:LG_PASSPHRASE_FILE -Raw).Trim()
}

$ServeArgs = @("serve", $DataDir, "--bind", $Bind, "--backup-root", $BackupRoot)
if ($Tls) { $ServeArgs += "--tls" }
if ($AllowInsecureCookies) { $ServeArgs += "--allow-insecure-cookies" }
if ($env:LG_KEY_FILE) { $ServeArgs += @("--key-file", $env:LG_KEY_FILE) }

try {
    Write-Host "Starting authenticated LocalGarage daemon on $Bind..."
    if ($Mode -eq "start-only" -or $Mode -eq "start") {
        & $Binary @ServeArgs
        if ($LASTEXITCODE -ne 0) { throw "LocalGarage daemon exited with code $LASTEXITCODE" }
    }
} finally {
    if ($DesktopProcess -and -not $DesktopProcess.HasExited) {
        Stop-Process -Id $DesktopProcess.Id -Force -ErrorAction SilentlyContinue
    }
}
