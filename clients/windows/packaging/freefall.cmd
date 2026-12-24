@echo off
setlocal EnableExtensions DisableDelayedExpansion
title Freefall
set "CLIENT=%~dp0bin\freefall-windows.exe"
if not exist "%CLIENT%" (
  echo Freefall cannot find its Windows client. Reinstall Freefall.
  pause
  exit /b 1
)
"%CLIENT%" --ui
exit /b %errorlevel%
