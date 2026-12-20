@echo off
setlocal
set "PATH=%USERPROFILE%\.cargo\bin;C:\msys64\ucrt64\bin;%PATH%"
cd /d "%~dp0"

set "TARGET_DIR=%CARGO_TARGET_DIR%"
if "%TARGET_DIR%"=="" set "TARGET_DIR=%~dp0target"

set "KILL_WARN=0"
taskkill /IM kanso-daemon.exe /F >nul 2>&1
tasklist /FI "IMAGENAME eq kanso-daemon.exe" 2>nul | find /I "kanso-daemon.exe" >nul
if not errorlevel 1 (
    set "KILL_WARN=1"
    echo WARNING: kanso-daemon.exe is still running ^(it may be elevated^). Re-run restore-taskbar.bat as Administrator so the running daemon does not re-hide the taskbar. >&2
)

if exist "%TARGET_DIR%\release\kanso-daemon.exe" (
    "%TARGET_DIR%\release\kanso-daemon.exe" --restore
) else if exist "%TARGET_DIR%\debug\kanso-daemon.exe" (
    "%TARGET_DIR%\debug\kanso-daemon.exe" --restore
) else (
    cargo run --bin kanso-daemon -- --restore
)
set "RESTORE_ERR=%errorlevel%"
if not "%RESTORE_ERR%"=="0" exit /b %RESTORE_ERR%
if "%KILL_WARN%"=="1" exit /b 1
exit /b 0
