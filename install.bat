@echo off
chcp 65001 >nul
setlocal

if not exist "%~dp0install.ps1" (
    echo [ERROR] install.ps1 not found. Keep install.bat and install.ps1 in the same folder.
    pause
    exit /b 1
)

powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0install.ps1"
set "RC=%ERRORLEVEL%"
echo.
pause
exit /b %RC%
