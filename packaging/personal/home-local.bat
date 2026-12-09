@echo off
call "%ProgramFiles%\gdut-net\home.bat" --no-pause
if errorlevel 1 (
  pause
  exit /b 1
)
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0clash-campus-dns.ps1" off
if errorlevel 1 (
  echo Home mode succeeded, but the DNS change failed.
  pause
  exit /b 1
)
echo Restart Clash Verge to apply any DNS changes.
pause
exit /b 0
