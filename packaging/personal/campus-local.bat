@echo off
call "%ProgramFiles%\gdut-net\campus.bat" --no-pause
if errorlevel 1 (
  pause
  exit /b 1
)
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0clash-campus-dns.ps1" on
if errorlevel 1 (
  echo Campus mode succeeded, but the DNS change failed.
  pause
  exit /b 1
)
echo Restart Clash Verge to apply any DNS changes.
pause
exit /b 0
