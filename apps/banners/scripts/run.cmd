@echo off
rem Port verification: start through Explorer so native HKCU writes are real, without enabling Banners startup.
setlocal
set BANNERS_TEST_NO_STARTUP=1
if not exist "%~dp0..\..\..\target\release\banners.exe" (
  echo Build Banners with cargo build --release -p banners first.
  exit /b 1
)
if not exist "%~dp0..\..\..\target\release\themes" mkdir "%~dp0..\..\..\target\release\themes"
copy /y "%~dp0..\assets\themes\*.json" "%~dp0..\..\..\target\release\themes\" >nul
start "" "%~dp0..\..\..\target\release\banners.exe"
