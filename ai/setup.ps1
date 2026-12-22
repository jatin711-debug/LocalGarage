# Installs everything the LocalGarage model server needs, then checks that it
# works. Nothing is installed system-wide: tools and packages stay in this
# folder, models in the Hugging Face cache. Safe to run again at any time.
#
#   powershell -ExecutionPolicy Bypass -File ai\setup.ps1 [-Cuda | -Cpu] [-Serve]
#
#   -Cuda    Install the NVIDIA GPU packages (default when a GPU is found)
#   -Cpu     Install the smaller CPU packages
#   -Serve   Start the model server when setup is done

[CmdletBinding()]
param([switch]$Cuda, [switch]$Cpu, [switch]$Serve)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$Here = $PSScriptRoot
$UvVersion = "0.13.5"
$UvSha256 = "a38b8d1902b7cfbc76b423ba1bb456f623f42064cdc72628b6075b89afd1019a"

function Invoke-Checked([string]$What, [string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$What failed (exit code $LASTEXITCODE)" }
}

if ($Cuda -and $Cpu) { throw "Choose either -Cuda or -Cpu" }
if (-not [Environment]::Is64BitOperatingSystem -or $env:PROCESSOR_ARCHITECTURE -eq "ARM64") {
    throw "Unsupported system: 64-bit x86 Windows is required"
}
if ($Cuda) {
    $Device = "cuda"
} elseif (-not $Cpu -and (Get-Command nvidia-smi -ErrorAction SilentlyContinue)) {
    & nvidia-smi | Out-Null
    $Device = if ($LASTEXITCODE -eq 0) { "cuda" } else { "cpu" }
} else {
    $Device = "cpu"
}

Write-Host "1/4 Getting uv $UvVersion"
$Tools = Join-Path $Here ".tools"
$Uv = Join-Path $Tools "uv-$UvVersion.exe"
if (-not (Test-Path -LiteralPath $Uv)) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $Temp = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
    New-Item -ItemType Directory -Path $Temp | Out-Null
    try {
        $Zip = Join-Path $Temp "uv.zip"
        $Url = "https://github.com/astral-sh/uv/releases/download/$UvVersion/uv-x86_64-pc-windows-msvc.zip"
        for ($Try = 1; ; $Try++) {
            try {
                Invoke-WebRequest -Uri $Url -OutFile $Zip -UseBasicParsing
                break
            } catch {
                if ($Try -ge 5) { throw }
                Write-Host "  download failed, trying again: $($_.Exception.Message)"
                Start-Sleep -Seconds (2 * $Try)
            }
        }
        if ((Get-FileHash -LiteralPath $Zip -Algorithm SHA256).Hash -ne $UvSha256) {
            throw "uv download does not match its checksum"
        }
        Expand-Archive -LiteralPath $Zip -DestinationPath $Temp
        New-Item -ItemType Directory -Force -Path $Tools | Out-Null
        Move-Item -LiteralPath (Join-Path $Temp "uv.exe") -Destination $Uv
    } finally {
        Remove-Item -LiteralPath $Temp -Recurse -Force
    }
}

Write-Host "2/4 Installing Python packages ($Device; several GB the first time with a GPU)"
Remove-Item Env:VIRTUAL_ENV, Env:UV_PROJECT_ENVIRONMENT -ErrorAction SilentlyContinue
$env:PYTHONUTF8 = "1"
Invoke-Checked "Package install" $Uv @("sync", "--project", $Here, "--locked", "--extra", $Device)
$Python = Join-Path $Here ".venv\Scripts\python.exe"
$Server = Join-Path $Here "server.py"

Write-Host "3/4 Downloading and verifying models (about 1.6 GB the first time)"
Invoke-Checked "Model download" $Python @((Join-Path $Here "models.py"))

Write-Host "4/4 Testing the models"
Invoke-Checked "Model test" $Python @($Server, "--check")
if ($Device -eq "cuda") {
    & $Python -c "import sys, torch; sys.exit(not torch.cuda.is_available())"
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "The GPU cannot be used, so models run on the CPU. Update the NVIDIA driver."
    }
}

Write-Host @"

Setup is complete. Start the model server with:
  & "$Python" "$Server"

Then connect LocalGarage by adding these to 'lg serve':
  --embedder-url http://127.0.0.1:8081/v1/embeddings --embedder-model google/embeddinggemma-2 ``
  --embedder-dim 256 --faces-url http://127.0.0.1:8081/v1/faces
"@

if ($Serve) {
    Write-Host ""
    & $Python $Server
    exit $LASTEXITCODE
}
