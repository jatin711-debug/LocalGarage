[CmdletBinding()]
param(
    [switch]$KeepData,
    [switch]$SkipBuild,
    [string]$CleanupPath
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$RepoRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$Cargo = (Get-Command cargo -ErrorAction Stop).Path
$Bun = (Get-Command bun -ErrorAction Stop).Path
$WebRoot = Join-Path $RepoRoot "web"
$RunId = [guid]::NewGuid().ToString("N").Substring(0, 10)
$TestRoot = Join-Path $RepoRoot ".localgarage-e2e-$RunId"
$PrimaryData = Join-Path $TestRoot "primary"
$FollowerData = Join-Path $TestRoot "follower"
$EncryptedData = Join-Path $TestRoot "encrypted"
$TlsData = Join-Path $TestRoot "tls"
$P2pTargetData = Join-Path $TestRoot "p2p-target"
$PrimaryBase = "http://127.0.0.1:17700"
$FollowerBase = "http://127.0.0.1:17701"
$EncryptedBase = "http://127.0.0.1:17702"
$TlsBase = "https://127.0.0.1:17703"
$P2pTargetBase = "http://127.0.0.1:17704"
$DesktopBase = "http://127.0.0.1:17705"
$Passphrase = "localgarage-e2e-passphrase"
$StartedProcesses = [System.Collections.Generic.List[object]]::new()
$Failure = $null

if ($CleanupPath) {
    $resolvedCleanup = [System.IO.Path]::GetFullPath($CleanupPath)
    $resolvedRoot = [System.IO.Path]::GetFullPath($RepoRoot)
    $leaf = Split-Path -Leaf $resolvedCleanup
    if (-not $resolvedCleanup.StartsWith($resolvedRoot, [System.StringComparison]::OrdinalIgnoreCase) -or $leaf -notmatch '^\.localgarage-e2e-[a-z0-9]+$') {
        throw "CleanupPath must be an exact .localgarage-e2e-* directory under $RepoRoot"
    }
    if (Test-Path -LiteralPath $resolvedCleanup) {
        Remove-Item -LiteralPath $resolvedCleanup -Recurse -Force
        Write-Host "Removed isolated test data: $resolvedCleanup"
    }
    exit 0
}

function Write-Step([string]$Message) {
    Write-Host "`n== $Message ==" -ForegroundColor Cyan
}

function Assert-True([bool]$Condition, [string]$Message) {
    if (-not $Condition) {
        throw "ASSERTION FAILED: $Message"
    }
    Write-Host "PASS: $Message" -ForegroundColor Green
}

function Assert-BytesEqual([byte[]]$Expected, [byte[]]$Actual, [string]$Message) {
    if ($Expected.Length -ne $Actual.Length) {
        throw "ASSERTION FAILED: $Message (length $($Expected.Length) != $($Actual.Length))"
    }
    for ($index = 0; $index -lt $Expected.Length; $index++) {
        if ($Expected[$index] -ne $Actual[$index]) {
            throw "ASSERTION FAILED: $Message (byte $index differs)"
        }
    }
    Write-Host "PASS: $Message" -ForegroundColor Green
}

function Invoke-Cargo([string[]]$CargoArgs) {
    & $script:Cargo @CargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo command failed with exit code ${LASTEXITCODE}: cargo $($CargoArgs -join ' ')"
    }
}

function Invoke-CliText([string[]]$CliArgs) {
    $lines = & $script:Cargo run --quiet -p lg-cli -- @CliArgs 2>&1
    $exitCode = $LASTEXITCODE
    $text = ($lines | ForEach-Object { $_.ToString() }) -join [Environment]::NewLine
    if ($exitCode -ne 0) {
        throw "lg command failed with exit code ${exitCode}:`n$text"
    }
    return $text
}

function Invoke-CliStdinText([string]$StdinText, [string[]]$CliArgs) {
    $lines = $StdinText | & $script:Cargo run --quiet -p lg-cli -- @CliArgs 2>&1
    $exitCode = $LASTEXITCODE
    $text = ($lines | ForEach-Object { $_.ToString() }) -join [Environment]::NewLine
    if ($exitCode -ne 0) {
        throw "lg command failed with exit code ${exitCode}:`n$text"
    }
    return $text
}

function Invoke-Bun([string[]]$BunArgs) {
    Push-Location $script:WebRoot
    try {
        & $script:Bun @BunArgs
        if ($LASTEXITCODE -ne 0) {
            throw "bun command failed with exit code ${LASTEXITCODE}: bun $($BunArgs -join ' ')"
        }
    } finally {
        Pop-Location
    }
}

# Session cookies are always Secure. Browsers trust loopback addresses and send
# them over HTTP there; .NET does not, so do what a browser would.
function Enable-LoopbackCookies($Session) {
    foreach ($cookie in $Session.Cookies.GetCookies("https://127.0.0.1/")) {
        $cookie.Secure = $false
    }
}

function Mint-Token([string]$DataPath, [string]$Label, [switch]$Replication) {
    $args = @("token", "mint", $DataPath, $Label)
    if ($Replication) {
        $args += "--replication"
    }
    $text = Invoke-CliText $args
    $match = [regex]::Match($text, '(?m)^Token:\s+(\S+)\s*$')
    if (-not $match.Success) {
        throw "Could not parse token from lg token mint output:`n$text"
    }
    return $match.Groups[1].Value
}

function Mint-UserToken([string]$DataPath, [string]$Username, [string]$Label) {
    $text = Invoke-CliText @("user", "token", $DataPath, $Username, $Label)
    $match = [regex]::Match($text, '(?m)^Token:\s+(\S+)\s*$')
    if (-not $match.Success) {
        throw "Could not parse user token from lg user token output:`n$text"
    }
    return $match.Groups[1].Value
}

function Invoke-Api {
    param(
        [Parameter(Mandatory)][ValidateSet("Get", "Post", "Put", "Delete")][string]$Method,
        [Parameter(Mandatory)][string]$Uri,
        [string]$Token,
        [object]$Body,
        [string]$InFile,
        [string]$ContentType
    )

    $headers = @{}
    if ($Token) {
        $headers["Authorization"] = "Bearer $Token"
    }
    $params = @{
        Method      = $Method
        Uri         = $Uri
        Headers     = $headers
        ErrorAction = "Stop"
    }
    if ($null -ne $Body) {
        $params["Body"] = $Body | ConvertTo-Json -Compress
        $params["ContentType"] = if ($ContentType) { $ContentType } else { "application/json" }
    } elseif ($InFile) {
        $params["InFile"] = $InFile
        $params["ContentType"] = if ($ContentType) { $ContentType } else { "application/octet-stream" }
    }
    return Invoke-RestMethod @params
}

function Get-HttpStatus {
    param(
        [Parameter(Mandatory)][ValidateSet("Get", "Post", "Put", "Delete")][string]$Method,
        [Parameter(Mandatory)][string]$Uri,
        [string]$Token,
        [string]$InFile,
        [object]$Body,
        [string]$ContentType
    )

    $headers = @{}
    if ($Token) {
        $headers["Authorization"] = "Bearer $Token"
    }
    if ($InFile) {
        $headers["Content-Type"] = if ($ContentType) { $ContentType } else { "application/octet-stream" }
    }
    $params = @{
        Method      = $Method
        Uri         = $Uri
        Headers     = $headers
        ErrorAction = "Stop"
    }
    if ($InFile) {
        $params["InFile"] = $InFile
    } elseif ($null -ne $Body) {
        $params["Body"] = $Body | ConvertTo-Json -Compress
        $params["ContentType"] = if ($ContentType) { $ContentType } else { "application/json" }
    }
    try {
        $response = Invoke-WebRequest @params
        return [int]$response.StatusCode
    } catch {
        if ($_.Exception.Response) {
            return [int]$_.Exception.Response.StatusCode
        }
        throw
    }
}

function Start-LgDaemon {
    param(
        [Parameter(Mandatory)][string]$Name,
        [Parameter(Mandatory)][string]$DataPath,
        [Parameter(Mandatory)][int]$Port,
        [string[]]$ExtraArgs = @()
    )

    $stdoutPath = Join-Path $TestRoot "$Name.stdout.log"
    $stderrPath = Join-Path $TestRoot "$Name.stderr.log"
    $arguments = [System.Collections.Generic.List[string]]::new()
    foreach ($argument in @("run", "--quiet", "-p", "lg-cli", "--", "serve", $DataPath, "--bind", "127.0.0.1:$Port")) {
        [void]$arguments.Add($argument)
    }
    foreach ($argument in $ExtraArgs) {
        [void]$arguments.Add($argument)
    }

    $process = Start-Process `
        -FilePath $Cargo `
        -ArgumentList $arguments.ToArray() `
        -WorkingDirectory $RepoRoot `
        -RedirectStandardOutput $stdoutPath `
        -RedirectStandardError $stderrPath `
        -WindowStyle Hidden `
        -PassThru
    [void]$StartedProcesses.Add($process)
    return $process
}

function Start-DesktopServer {
    param(
        [Parameter(Mandatory)][string]$DaemonUrl,
        [Parameter(Mandatory)][int]$Port
    )

    $stdoutPath = Join-Path $TestRoot "desktop.stdout.log"
    $stderrPath = Join-Path $TestRoot "desktop.stderr.log"
    $previousDaemonUrl = $env:LG_DAEMON_URL
    $previousDesktopPort = $env:DESKTOP_PORT
    $env:LG_DAEMON_URL = $DaemonUrl
    $env:DESKTOP_PORT = [string]$Port
    try {
        $process = Start-Process `
            -FilePath $Bun `
            -ArgumentList @("run", "desktop:serve") `
            -WorkingDirectory $WebRoot `
            -RedirectStandardOutput $stdoutPath `
            -RedirectStandardError $stderrPath `
            -WindowStyle Hidden `
            -PassThru
    } finally {
        if ($null -eq $previousDaemonUrl) { Remove-Item Env:LG_DAEMON_URL -ErrorAction SilentlyContinue } else { $env:LG_DAEMON_URL = $previousDaemonUrl }
        if ($null -eq $previousDesktopPort) { Remove-Item Env:DESKTOP_PORT -ErrorAction SilentlyContinue } else { $env:DESKTOP_PORT = $previousDesktopPort }
    }
    [void]$StartedProcesses.Add($process)
    return $process
}

function Wait-HttpNode {
    param(
        [Parameter(Mandatory)][string]$BaseUrl,
        [Parameter(Mandatory)][System.Diagnostics.Process]$Process
    )
    for ($attempt = 0; $attempt -lt 80; $attempt++) {
        if ($Process.HasExited) {
            throw "Daemon exited before becoming healthy (PID $($Process.Id)). Check $TestRoot for logs."
        }
        try {
            return Invoke-RestMethod -Method Get -Uri "$BaseUrl/v1/health" -TimeoutSec 2 -ErrorAction Stop
        } catch {
            Start-Sleep -Milliseconds 250
        }
    }
    throw "Timed out waiting for $BaseUrl"
}

function Wait-TlsNode {
    param(
        [Parameter(Mandatory)][string]$Endpoint,
        [Parameter(Mandatory)][System.Diagnostics.Process]$Process
    )
    for ($attempt = 0; $attempt -lt 80; $attempt++) {
        if ($Process.HasExited) {
            throw "TLS daemon exited before becoming healthy (PID $($Process.Id))."
        }
        try {
            $null = Invoke-CliText @("health", $Endpoint, "--insecure")
            return
        } catch {
            Start-Sleep -Milliseconds 350
        }
    }
    throw "Timed out waiting for $Endpoint"
}

function Stop-AllDaemons {
    foreach ($process in @($StartedProcesses)) {
        if ($null -ne $process -and -not $process.HasExited) {
            & taskkill.exe /PID $process.Id /T /F *> $null
        }
    }
    Start-Sleep -Milliseconds 500
}

function Wait-ReplicatedObject([string]$BaseUrl, [string]$Token, [string]$Name) {
    for ($attempt = 0; $attempt -lt 120; $attempt++) {
        try {
            $listing = Invoke-Api -Method Get -Uri "$BaseUrl/v1/objects" -Token $Token
            if ($listing.names -contains $Name) {
                return
            }
        } catch {
            # The follower may still be opening its journal.
        }
        Start-Sleep -Milliseconds 250
    }
    throw "Follower did not replicate '$Name' in time."
}

try {
    Write-Host "LocalGarage end-to-end smoke test" -ForegroundColor Yellow
    Write-Host "Workspace: $RepoRoot"
    Write-Host "Test data: $TestRoot"

    [void](New-Item -ItemType Directory -Path $TestRoot -Force)

    Write-Step "Build and TUI unit checks"
    if (-not $SkipBuild) {
        Invoke-Cargo @("build", "--workspace")
        Invoke-Bun @("run", "typecheck")
        Invoke-Bun @("run", "desktop:build")
    }
    Invoke-Cargo @("test", "-p", "lg-tui")
    $tuiHelp = (& $Cargo run --quiet -p lg-tui -- --help 2>&1 | ForEach-Object { $_.ToString() }) -join "`n"
    Assert-True ($LASTEXITCODE -eq 0) "lg-tui starts and exposes CLI help"
    Assert-True ($tuiHelp -match "--insecure") "TUI exposes explicit insecure TLS switch"
    Assert-True ($tuiHelp -match "--ca-cert") "TUI exposes custom CA support"

    Write-Step "Initialize isolated nodes and mint scoped credentials"
    foreach ($dataPath in @($PrimaryData, $FollowerData, $EncryptedData, $TlsData, $P2pTargetData)) {
        $null = Invoke-CliStdinText "admin-password-123" @("init", $dataPath, "--admin-username", "admin", "--admin-password-stdin")
    }
    $null = Invoke-CliStdinText "alice-password-123" @("user", "create", $PrimaryData, "alice", "--password-stdin")
    $null = Invoke-CliStdinText "bob-password-123" @("user", "create", $PrimaryData, "bob", "--password-stdin", "--quota", "6000")
    $primaryToken = Mint-Token $PrimaryData "e2e-primary-admin"
    $primaryReplicationToken = Mint-Token $PrimaryData "e2e-primary-replication" -Replication
    $aliceToken = Mint-UserToken $PrimaryData "alice" "e2e-alice"
    $bobToken = Mint-UserToken $PrimaryData "bob" "e2e-bob"
    $followerToken = Mint-Token $FollowerData "e2e-follower-admin"
    $encryptedToken = Mint-Token $EncryptedData "e2e-encrypted-admin"
    $tlsToken = Mint-Token $TlsData "e2e-tls-admin"
    $tlsReplicationToken = Mint-Token $TlsData "e2e-tls-replication" -Replication

    [byte[]]$payloadBytes = 0..4999 | ForEach-Object { [byte]($_ % 251) }
    $payloadPath = Join-Path $TestRoot "payload.bin"
    [System.IO.File]::WriteAllBytes($payloadPath, $payloadBytes)

    Write-Step "Start secured primary and read-only follower"
    $primaryProcess = Start-LgDaemon -Name "primary" -DataPath $PrimaryData -Port 17700
    $primaryHealth = Wait-HttpNode -BaseUrl $PrimaryBase -Process $primaryProcess
    Assert-True ($primaryHealth.status -eq "ok") "primary reports healthy status"
    $desktopProcess = Start-DesktopServer -DaemonUrl $PrimaryBase -Port 17705
    $null = Wait-HttpNode -BaseUrl $DesktopBase -Process $desktopProcess
    $desktopPage = Invoke-WebRequest -Method Get -Uri "$DesktopBase/"
    Assert-True ([int]$desktopPage.StatusCode -eq 200 -and $desktopPage.Content -match "LocalGarage Desktop") "Bun desktop server serves the React application"
    Assert-True ($desktopPage.Headers["Content-Security-Policy"] -match "frame-ancestors 'none'" -and $desktopPage.Headers["X-Content-Type-Options"] -eq "nosniff") "Bun desktop server emits browser security headers"
    $desktopMethod = Invoke-WebRequest -Method Post -Uri "$DesktopBase/" -SkipHttpErrorCheck
    Assert-True ([int]$desktopMethod.StatusCode -eq 405 -and $desktopMethod.Headers["Allow"] -match "GET") "Bun desktop server rejects static mutations"
    $desktopHealth = Invoke-RestMethod -Method Get -Uri "$DesktopBase/v1/health"
    Assert-True ($desktopHealth.status -eq "ok") "Bun desktop proxy reaches the daemon API"

    Write-Step "Exercise multi-user isolation, login sessions, media filters, and embedded frontend"
    $null = Invoke-Api -Method Put -Uri "$PrimaryBase/v1/objects/shared.txt" -Token $aliceToken -InFile $payloadPath
    $null = Invoke-Api -Method Put -Uri "$PrimaryBase/v1/objects/shared.txt" -Token $bobToken -InFile $payloadPath
    $null = Invoke-Api -Method Put -Uri "$PrimaryBase/v1/objects/alice-only.txt" -Token $aliceToken -InFile $payloadPath
    $aliceListing = Invoke-Api -Method Get -Uri "$PrimaryBase/v1/objects" -Token $aliceToken
    $bobListing = Invoke-Api -Method Get -Uri "$PrimaryBase/v1/objects" -Token $bobToken
    Assert-True ($aliceListing.names -contains "shared.txt" -and $aliceListing.names -contains "alice-only.txt") "Alice sees only her scoped objects"
    Assert-True ($bobListing.names -contains "shared.txt" -and $bobListing.names -notcontains "alice-only.txt") "Bob sees only his scoped objects"
    $crossUserStatus = Get-HttpStatus -Method Get -Uri "$PrimaryBase/v1/objects/alice-only.txt" -Token $bobToken
    Assert-True ($crossUserStatus -eq 404) "cross-user object reads are rejected"
    $quotaStatus = Get-HttpStatus -Method Put -Uri "$PrimaryBase/v1/objects/too-large.txt" -Token $bobToken -InFile $payloadPath
    Assert-True ($quotaStatus -eq 413) "per-user logical quota rejects the next upload"

    $loginBody = @{ username = "alice"; password = "alice-password-123" } | ConvertTo-Json -Compress
    $null = Invoke-WebRequest -Method Post -Uri "$PrimaryBase/v1/auth/login" -Body $loginBody -ContentType "application/json" -SessionVariable aliceSession
    Enable-LoopbackCookies $aliceSession
    $me = Invoke-RestMethod -Method Get -Uri "$PrimaryBase/v1/auth/me" -WebSession $aliceSession
    Assert-True ($me.username -eq "alice" -and -not [string]::IsNullOrWhiteSpace($me.csrf_token)) "browser login returns a scoped session and CSRF token"
    Assert-True ($null -eq $me.node_capacity_bytes -and $null -eq $me.node_logical_usage_bytes) "member session does not expose node-wide storage telemetry"
    $adminMe = Invoke-Api -Method Get -Uri "$PrimaryBase/v1/auth/me" -Token $primaryToken
    Assert-True ([int64]$adminMe.node_capacity_bytes -gt 0 -and [int64]$adminMe.node_available_bytes -gt 0) "admin session reports physical device capacity"
    $adminUsers = Invoke-Api -Method Get -Uri "$PrimaryBase/v1/admin/users" -Token $primaryToken
    Assert-True (($adminUsers.username -contains "alice") -and ($adminUsers.username -contains "bob")) "admin account listing includes created users"
    $selfDisableStatus = Get-HttpStatus -Method Post -Uri "$PrimaryBase/v1/admin/users/admin" -Token $primaryToken -Body @{ enabled = $false }
    Assert-True ($selfDisableStatus -eq 409) "administrator cannot disable the current account"
    $onboarding = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/admin/users" -Token $primaryToken -Body @{ username = "onboarding"; quota_bytes = 6000 }
    Assert-True ($onboarding.must_change_password -eq $true -and -not [string]::IsNullOrWhiteSpace($onboarding.temporary_password)) "admin receives a one-time onboarding password"
    $null = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/admin/users/onboarding" -Token $primaryToken -Body @{ enabled = $true; quota_bytes = 12000 }
    $updatedUsers = Invoke-Api -Method Get -Uri "$PrimaryBase/v1/admin/users" -Token $primaryToken
    $updatedOnboarding = @($updatedUsers | Where-Object { $_.username -eq "onboarding" })[0]
    Assert-True ([int64]$updatedOnboarding.quota_bytes -eq 12000) "administrator can edit a user quota"
    $onboardingLogin = @{ username = "onboarding"; password = $onboarding.temporary_password } | ConvertTo-Json -Compress
    $onboardingAuth = Invoke-WebRequest -Method Post -Uri "$PrimaryBase/v1/auth/login" -Body $onboardingLogin -ContentType "application/json" -SessionVariable onboardingSession
    Enable-LoopbackCookies $onboardingSession
    $onboardingLoginResult = $onboardingAuth.Content | ConvertFrom-Json
    Assert-True ($onboardingLoginResult.must_change_password -eq $true) "temporary login is marked for mandatory password change"
    $onboardingMe = Invoke-RestMethod -Method Get -Uri "$PrimaryBase/v1/auth/me" -WebSession $onboardingSession
    Assert-True ($onboardingMe.must_change_password -eq $true) "temporary session exposes reset-required state"
    $blockedStatus = 0
    try {
        $null = Invoke-WebRequest -Method Get -Uri "$PrimaryBase/v1/objects" -WebSession $onboardingSession -ErrorAction Stop
    } catch {
        if ($_.Exception.Response) { $blockedStatus = [int]$_.Exception.Response.StatusCode }
    }
    Assert-True ($blockedStatus -eq 403) "temporary account cannot use protected routes before reset"
    $resetHeaders = @{ "X-CSRF-Token" = $onboardingLoginResult.csrf_token }
    $newOnboardingPassword = @{ password = "onboarding-password-123" } | ConvertTo-Json -Compress
    $null = Invoke-WebRequest -Method Post -Uri "$PrimaryBase/v1/auth/password" -Body $newOnboardingPassword -ContentType "application/json" -Headers $resetHeaders -WebSession $onboardingSession
    $onboardingMeAfterReset = Invoke-RestMethod -Method Get -Uri "$PrimaryBase/v1/auth/me" -WebSession $onboardingSession
    Assert-True (-not $onboardingMeAfterReset.must_change_password) "user can enter the library after setting a permanent password"
    Assert-True ([int64]$onboardingMeAfterReset.quota_bytes -eq 12000 -and [int64]$onboardingMeAfterReset.usage_bytes -eq 0) "user session reports allocated and used storage"
    $null = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/admin/users/alice/password" -Token $primaryToken -Body @{ password = "alice-password-reset" }
    $resetLogin = @{ username = "alice"; password = "alice-password-reset" } | ConvertTo-Json -Compress
    $resetAuth = Invoke-WebRequest -Method Post -Uri "$PrimaryBase/v1/auth/login" -Body $resetLogin -ContentType "application/json"
    Assert-True ([int]$resetAuth.StatusCode -eq 200) "administrator can reset an account password"
    $revokedAliceTokenStatus = Get-HttpStatus -Method Get -Uri "$PrimaryBase/v1/objects" -Token $aliceToken
    Assert-True ($revokedAliceTokenStatus -eq 401) "password reset revokes existing user tokens"
    $aliceLoginAfterReset = @{ username = "alice"; password = "alice-password-reset" } | ConvertTo-Json -Compress
    $aliceResetAuth = Invoke-WebRequest -Method Post -Uri "$PrimaryBase/v1/auth/login" -Body $aliceLoginAfterReset -ContentType "application/json" -SessionVariable aliceSession
    Enable-LoopbackCookies $aliceSession
    $aliceResetLoginResult = $aliceResetAuth.Content | ConvertFrom-Json
    Assert-True ($aliceResetLoginResult.must_change_password -eq $true) "a password set by an administrator must be replaced"
    $aliceChosenPassword = @{ password = "alice-password-chosen" } | ConvertTo-Json -Compress
    $null = Invoke-WebRequest -Method Post -Uri "$PrimaryBase/v1/auth/password" -Body $aliceChosenPassword -ContentType "application/json" -Headers @{ "X-CSRF-Token" = $aliceResetLoginResult.csrf_token } -WebSession $aliceSession

    $pngPath = Join-Path $TestRoot "e2e-photo.png"
    [System.IO.File]::WriteAllBytes($pngPath, [Convert]::FromBase64String("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="))
    $aliceMutationHeaders = @{ "X-CSRF-Token" = $aliceResetLoginResult.csrf_token }
    $null = Invoke-WebRequest -Method Put -Uri "$PrimaryBase/v1/objects/e2e-photo.png" -WebSession $aliceSession -Headers $aliceMutationHeaders -InFile $pngPath -ContentType "image/png"
    $photoListing = Invoke-RestMethod -Method Get -Uri "$PrimaryBase/v1/objects?kind=photo" -WebSession $aliceSession
    Assert-True ($photoListing.names -contains "e2e-photo.png") "server-side photo filtering returns media rows"
    $thumbnail = Invoke-WebRequest -Method Get -Uri "$PrimaryBase/v1/thumbnails/e2e-photo.png" -WebSession $aliceSession
    Assert-True ([int]$thumbnail.StatusCode -eq 200 -and $thumbnail.Headers["Content-Type"] -match "^image/(jpeg|webp)") "photo thumbnail endpoint returns an image"
    $app = Invoke-WebRequest -Method Get -Uri "$PrimaryBase/app"
    Assert-True ($app.Content -match "LocalGarage Library") "embedded frontend is available"
    $null = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/admin/users/bob" -Token $primaryToken -Body @{ enabled = $false }
    $disabledStatus = Get-HttpStatus -Method Get -Uri "$PrimaryBase/v1/objects" -Token $bobToken
    Assert-True ($disabledStatus -eq 401) "disabled users lose access immediately"
    $null = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/admin/users/bob" -Token $primaryToken -Body @{ enabled = $true }
    $null = Invoke-Api -Method Delete -Uri "$PrimaryBase/v1/admin/users/bob" -Token $primaryToken
    $deletedStatus = Get-HttpStatus -Method Get -Uri "$PrimaryBase/v1/objects" -Token $bobToken
    Assert-True ($deletedStatus -eq 401) "deleted accounts remain tombstoned and inaccessible"

    $followerProcess = Start-LgDaemon `
        -Name "follower" `
        -DataPath $FollowerData `
        -Port 17701 `
        -ExtraArgs @("--follow", $PrimaryBase, "--follow-token", $primaryReplicationToken)
    $null = Wait-HttpNode -BaseUrl $FollowerBase -Process $followerProcess

    Write-Step "Exercise authenticated object CRUD and verified reads"
    $putOutput = Invoke-CliText @("put", $PrimaryBase, "objects/large.bin", $payloadPath, "--token", $primaryToken)
    Assert-True ($putOutput -match "Uploaded successfully") "streaming/object upload succeeds"

    $listOutput = Invoke-CliText @("list", $PrimaryBase, "--token", $primaryToken)
    Assert-True ($listOutput -match "objects/large.bin") "object listing returns uploaded object"

    $downloadPath = Join-Path $TestRoot "downloaded.bin"
    $null = Invoke-CliText @("get", $PrimaryBase, "objects/large.bin", $downloadPath, "--token", $primaryToken)
    Assert-BytesEqual $payloadBytes ([System.IO.File]::ReadAllBytes($downloadPath)) "downloaded bytes match uploaded bytes"

    $head = Invoke-WebRequest -Method Head -Uri "$PrimaryBase/v1/objects/objects/large.bin" -Headers @{ Authorization = "Bearer $primaryToken" }
    Assert-True ([int]$head.StatusCode -eq 200) "HEAD returns object metadata"
    $contentLength = @($head.Headers["Content-Length"])[0].ToString()
    Assert-True ([string]$contentLength -eq "5000") "HEAD reports exact content length"

    $missingStatus = Get-HttpStatus -Method Get -Uri "$PrimaryBase/v1/objects/missing.bin" -Token $primaryToken
    Assert-True ($missingStatus -eq 404) "missing object returns HTTP 404"

    Write-Step "Exercise plaintext resumable upload"
    $session = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/uploads/sessions" -Token $primaryToken -Body @{ name = "sessions/plain.bin" }
    $stage = Invoke-Api -Method Put -Uri "$PrimaryBase/v1/uploads/sessions/$($session.session_id)/chunks/0" -Token $primaryToken -InFile $payloadPath
    Assert-True ([int]$stage.len -eq 5000) "resumable chunk reports exact length"
    $sessionStatus = Invoke-Api -Method Get -Uri "$PrimaryBase/v1/uploads/sessions/$($session.session_id)" -Token $primaryToken
    Assert-True ([int64]$sessionStatus.bytes -eq 5000) "resumable session tracks staged bytes"
    $commit = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/uploads/sessions/$($session.session_id)/commit" -Token $primaryToken
    Assert-True ([int64]$commit.size -eq 5000) "resumable commit returns plaintext object size"

    Write-Step "Exercise real maintenance endpoints used by the TUI"
    $packReport = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/system/pack" -Token $primaryToken -Body @{}
    Assert-True ($null -ne $packReport.blobs_packed) "pack endpoint returns structured report"
    $scrubReport = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/system/scrub" -Token $primaryToken
    Assert-True ($null -ne $scrubReport.packed_blobs_checked) "scrub reports packed blobs"
    Assert-True ($scrubReport.corrupt.Count -eq 0 -and $scrubReport.packed_corrupt.Count -eq 0) "scrub reports clean storage"
    $gcReport = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/system/gc" -Token $primaryToken -Body @{}
    Assert-True ($null -ne $gcReport.chunks_claimed) "GC endpoint returns structured report"
    $compactReport = Invoke-Api -Method Post -Uri "$PrimaryBase/v1/system/compact" -Token $primaryToken -Body @{}
    Assert-True ($null -ne $compactReport.segments_examined) "compaction endpoint returns structured report"

    $ordinaryReplicationStatus = Get-HttpStatus -Method Get -Uri "$PrimaryBase/v1/replication/records?from_lsn=0" -Token $primaryToken
    Assert-True ($ordinaryReplicationStatus -eq 401) "ordinary client token cannot access replication control plane"
    $replicationPage = Invoke-Api -Method Get -Uri "$PrimaryBase/v1/replication/records?from_lsn=0" -Token $primaryReplicationToken
    Assert-True ($null -ne $replicationPage.continuation_lsn) "replication token receives contiguous protocol response"

    Write-Step "Exercise Magic Drop creation, upload, and durable quota path"
    $dropOutput = Invoke-CliText @("drop", "create", $PrimaryBase, "--label", "E2E Drop", "--prefix", "drops/e2e", "--expires-hours", "1", "--token", $primaryToken)
    $dropMatch = [regex]::Match($dropOutput, '/drop/([^/\s]+)')
    Assert-True $dropMatch.Success "Magic Drop command returns a usable link"
    $dropId = $dropMatch.Groups[1].Value
    $dropHeaders = @{ "x-lg-file-name" = "drop.bin" }
    $dropResponse = Invoke-WebRequest -Method Post -Uri "$PrimaryBase/drop/$dropId/upload" -Headers $dropHeaders -InFile $payloadPath
    Assert-True ([int]$dropResponse.StatusCode -eq 201) "Magic Drop upload commits successfully"
    $dropListing = Invoke-Api -Method Get -Uri "$PrimaryBase/v1/objects?prefix=drops/e2e" -Token $primaryToken
    Assert-True ($dropListing.names -contains "drops/e2e/drop.bin") "Magic Drop object lands under scoped prefix"

    Write-Step "Verify follower replication and read-only enforcement"
    Wait-ReplicatedObject -BaseUrl $FollowerBase -Token $followerToken -Name "objects/large.bin"
    $followerOutput = Invoke-CliText @("list", $FollowerBase, "--token", $followerToken)
    Assert-True ($followerOutput -match "objects/large.bin") "follower exposes replicated object"
    $followerWriteStatus = Get-HttpStatus -Method Put -Uri "$FollowerBase/v1/objects/should-fail" -Token $followerToken -InFile $payloadPath
    Assert-True ($followerWriteStatus -eq 403) "follower rejects ordinary mutation with HTTP 403"

    Write-Step "Exercise encrypted resumable upload"
    $encryptedProcess = Start-LgDaemon `
        -Name "encrypted" `
        -DataPath $EncryptedData `
        -Port 17702 `
        -ExtraArgs @("--passphrase", $Passphrase)
    $null = Wait-HttpNode -BaseUrl $EncryptedBase -Process $encryptedProcess
    $encryptedSession = Invoke-Api -Method Post -Uri "$EncryptedBase/v1/uploads/sessions" -Token $encryptedToken -Body @{ name = "encrypted/session.bin" }
    $encryptedStage = Invoke-Api -Method Put -Uri "$EncryptedBase/v1/uploads/sessions/$($encryptedSession.session_id)/chunks/0" -Token $encryptedToken -InFile $payloadPath
    Assert-True ([int]$encryptedStage.len -gt 5000) "encrypted session stores ciphertext length (including authentication tag)"
    $encryptedCommit = Invoke-Api -Method Post -Uri "$EncryptedBase/v1/uploads/sessions/$($encryptedSession.session_id)/commit" -Token $encryptedToken
    Assert-True ([int64]$encryptedCommit.size -eq 5000) "encrypted session reports plaintext size after decrypting"
    $encryptedDownload = Join-Path $TestRoot "encrypted-download.bin"
    $null = Invoke-CliText @("get", $EncryptedBase, "encrypted/session.bin", $encryptedDownload, "--token", $encryptedToken)
    Assert-BytesEqual $payloadBytes ([System.IO.File]::ReadAllBytes($encryptedDownload)) "encrypted resumable round trip preserves plaintext"

    Write-Step "Exercise HTTPS validation, TLS fingerprint, and P2P ticket pinning"
    $fingerprint = Invoke-CliText @("tls", "fingerprint", $TlsData)
    Assert-True ($fingerprint -match "SHA256:") "TLS fingerprint command returns SHA-256 fingerprint"
    $ticket = Invoke-CliText @("p2p", "ticket", $TlsData, "--endpoint", $TlsBase, "--token", $tlsReplicationToken)
    $ticketMatch = [regex]::Match($ticket, 'lg-ticket://\S+')
    Assert-True $ticketMatch.Success "P2P ticket is generated only for HTTPS"
    $tlsProcess = Start-LgDaemon `
        -Name "tls" `
        -DataPath $TlsData `
        -Port 17703 `
        -ExtraArgs @("--tls")
    Wait-TlsNode -Endpoint $TlsBase -Process $tlsProcess
    $tlsHealth = Invoke-CliText @("health", $TlsBase, "--insecure")
    Assert-True ($tlsHealth -match "Node Status") "HTTPS health query succeeds with explicit insecure override"
    $tlsPut = Invoke-CliText @("put", $TlsBase, "tls/object.bin", $payloadPath, "--token", $tlsToken, "--insecure")
    Assert-True ($tlsPut -match "Uploaded successfully") "HTTPS upload succeeds"

    Write-Step "Exercise P2P sync into an independent data directory"
    $null = Invoke-CliText @("p2p", "sync", $P2pTargetData, $ticketMatch.Value)
    $p2pTargetProcess = Start-LgDaemon `
        -Name "p2p-target" `
        -DataPath $P2pTargetData `
        -Port 17704 `
        -ExtraArgs @("--allow-anonymous")
    $null = Wait-HttpNode -BaseUrl $P2pTargetBase -Process $p2pTargetProcess
    $p2pListing = Invoke-Api -Method Get -Uri "$P2pTargetBase/v1/objects"
    Assert-True ($p2pListing.names -contains "tls/object.bin") "P2P target can read synchronized object"

    Write-Step "Stop daemons and verify delete-test/index rebuild durability"
    Stop-AllDaemons
    $indexPath = Join-Path $PrimaryData "index.db"
    $stagingPath = Join-Path $PrimaryData "staging"
    if (Test-Path -LiteralPath $indexPath) {
        Remove-Item -LiteralPath $indexPath -Force
    }
    if (Test-Path -LiteralPath $stagingPath) {
        Remove-Item -LiteralPath $stagingPath -Recurse -Force
    }
    $rebuildOutput = Invoke-CliText @("rebuild-index", $PrimaryData)
    Assert-True ($rebuildOutput -match "Index rebuild complete") "index rebuild reconstructs the derived database"
    $statusOutput = Invoke-CliText @("status", $PrimaryData)
    Assert-True ($statusOutput -match "DB Integrity") "rebuilt node passes status integrity check"
    $null = Invoke-CliText @("scrub", $PrimaryData)
    $null = Invoke-CliText @("pack", $PrimaryData)
    $null = Invoke-CliText @("gc", $PrimaryData)
    $null = Invoke-CliText @("compact", $PrimaryData)
    Assert-True $true "offline maintenance commands complete after rebuild"

    Write-Host "`nEND-TO-END SMOKE TEST PASSED" -ForegroundColor Green
}
catch {
    $Failure = $_
    Write-Host "`nEND-TO-END SMOKE TEST FAILED" -ForegroundColor Red
    Write-Host $_.Exception.Message -ForegroundColor Red
    throw
}
finally {
    Stop-AllDaemons
    if ($Failure -or $KeepData) {
        Write-Host "Preserving test data and logs at $TestRoot" -ForegroundColor Yellow
    } elseif (Test-Path -LiteralPath $TestRoot) {
        Remove-Item -LiteralPath $TestRoot -Recurse -Force
        Write-Host "Removed isolated test data: $TestRoot" -ForegroundColor DarkGray
    }
}
