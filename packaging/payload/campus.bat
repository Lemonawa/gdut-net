@echo off
rem Run as Administrator. Pass --no-pause when called from another script.

net session >nul 2>&1
if errorlevel 1 (
  echo NOT ADMIN: right-click and run as Administrator.
  if /i not "%~1"=="--no-pause" pause
  exit /b 1
)

sc config gdut-net start=auto >nul || goto :rollback
net start gdut-net >nul 2>&1

echo Waiting for dial success (max 180s)...
for /L %%i in (1,1,90) do (
  timeout /t 2 /nobreak >nul
  powershell -NoProfile -Command "Get-Content 'C:\ProgramData\gdut-net\logs\gdut-net_rCURRENT.log' -Tail 5 -Encoding UTF8 | Select-String 'Dial succeeded'" | findstr Dial >nul
  if not errorlevel 1 goto :dialed
)
goto :rollback

:dialed
echo DIAL OK, stability check 30s...
timeout /t 30 /nobreak >nul
powershell -NoProfile -Command "Get-Content 'C:\ProgramData\gdut-net\logs\gdut-net_rCURRENT.log' -Tail 10 -Encoding UTF8 | Select-String 'considered dropped|Probe failed'" | findstr "dropped failed" >nul
if not errorlevel 1 goto :rollback
echo CAMPUS MODE OK:
rem Home mode removed the tray autostart; write the same value the installer
rem uses (tray::register_autostart = quoted exe path + " tray").
reg add "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v gdut-net-tray /t REG_SZ /d "\"%~dp0gdut-net.exe\" tray" /f >nul || goto :rollback
rem Then bring the tray back. explorer de-elevates (this script is elevated)
rem so the tray stays a normal-user session process, not admin. No-arg start =
rem tray + daily window; an existing tray just wakes its window.
start "" explorer.exe "%~dp0gdut-net.exe"
"%~dp0gdut-net.exe" status
if /i not "%~1"=="--no-pause" pause
exit /b 0

:rollback
echo DIAL FAILED, rolling back...
net stop gdut-net >nul 2>&1
sc config gdut-net start=demand >nul
echo ROLLBACK DONE: service stopped and set to Manual.
echo If the campus wire needs the official client, use the full switch as Administrator.
if /i not "%~1"=="--no-pause" pause
exit /b 1
