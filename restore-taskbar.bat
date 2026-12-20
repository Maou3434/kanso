@echo off
setlocal
set "PATH=%USERPROFILE%\.cargo\bin;C:\msys64\ucrt64\bin;%PATH%"
cd /d "%~dp0"

set "TARGET_DIR=%CARGO_TARGET_DIR%"
if "%TARGET_DIR%"=="" set "TARGET_DIR=%~dp0target"

taskkill /IM kanso-daemon.exe /F >nul 2>&1
if exist "%TARGET_DIR%\release\kanso-daemon.exe" (
    "%TARGET_DIR%\release\kanso-daemon.exe" --restore
) else if exist "%TARGET_DIR%\debug\kanso-daemon.exe" (
    "%TARGET_DIR%\debug\kanso-daemon.exe" --restore
) else (
    cargo run --bin kanso-daemon -- --restore
)
