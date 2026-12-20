@echo off
setlocal
set "PATH=%USERPROFILE%\.cargo\bin;C:\msys64\ucrt64\bin;%PATH%"
cd /d "%~dp0"

echo Building Kanso Daemon (release)...
cargo build --release --bin kanso-daemon
if errorlevel 1 (
    echo Build failed.
    exit /b 1
)

set "TARGET_DIR=%CARGO_TARGET_DIR%"
if "%TARGET_DIR%"=="" set "TARGET_DIR=%~dp0target"

echo Starting Kanso Daemon...
start "" "%TARGET_DIR%\release\kanso-daemon.exe" %*
