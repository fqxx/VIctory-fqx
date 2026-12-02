@echo off
setlocal EnableExtensions DisableDelayedExpansion
rem Starts the game through `victory.exe play`: this fork's settings, the F1 menu's
rem saved choices, and F1's "SAVE AND RESTART NOW" (it needs the launcher's line).
rem Extra options pass through, e.g.: Play-VIctory.cmd --dlss performance
rem AMD / no DLSS files: Play-VIctory.cmd --dlss off   (or --fsr quality after Get-AMD-FSR.cmd)
if not defined VICTORY_GAME_DIR set "VICTORY_GAME_DIR=%~dp0..\GTA6.Xbox.v1.0.2.1"
if not exist "%VICTORY_GAME_DIR%\game_scarlett_master.exe" (
  echo Set VICTORY_GAME_DIR to your own dump folder containing game_scarlett_master.exe. 1>&2
  pause
  exit /b 2
)
set "runner=%~dp0victory.exe"
if not exist "%runner%" set "runner=%~dp0target\release\victory.exe"
if not exist "%runner%" (
  echo Put the release's victory.exe beside this file, or run cargo build --release --locked -p victory. 1>&2
  pause
  exit /b 2
)
"%runner%" play "%VICTORY_GAME_DIR%\game_scarlett_master.exe" %*
if errorlevel 1 pause
exit /b %errorlevel%
