param(
    [Parameter(Mandatory = $true)][int]$ProcessId,
    [int]$IntervalSeconds = 2
)

$process = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
if (-not $process) {
    throw "Process $ProcessId was not found. Start the desktop server and retry."
}

Write-Host "Monitoring PID $ProcessId (Ctrl+C to stop). RSS is current working set; peak is the process high-water mark."
while ($true) {
    $process = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
    if (-not $process) { break }
    $rss = [Math]::Round($process.WorkingSet64 / 1MB, 1)
    $peak = [Math]::Round($process.PeakWorkingSet64 / 1MB, 1)
    "{0}  RSS={1} MB  Peak={2} MB  {3}" -f (Get-Date -Format "HH:mm:ss"), $rss, $peak, $process.Path
    Start-Sleep -Seconds ([Math]::Max(1, $IntervalSeconds))
}
Write-Host "Process $ProcessId exited."
