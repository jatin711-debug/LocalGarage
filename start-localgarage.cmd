@echo off
setlocal
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\bootstrap.ps1" -Start %*
if errorlevel 1 (
  echo.
  echo LocalGarage failed to start. Press any key to close.
  pause >nul
)
