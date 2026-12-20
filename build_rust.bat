@echo off
setlocal
echo [T-Sync] Building release executable...
cd /d "%~dp0"
cargo build --release
if %ERRORLEVEL% NEQ 0 (
    echo Build failed!
    exit /b %ERRORLEVEL%
)
echo.
echo Build succeeded! Output: target\release\t-sync.exe
endlocal
