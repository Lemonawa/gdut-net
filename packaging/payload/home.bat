@echo off
rem Run as Administrator. Pass --no-pause when called from another script.

net session >nul 2>&1
if errorlevel 1 (
  echo NOT ADMIN: right-click and run as Administrator.
  if /i not "%~1"=="--no-pause" pause
  exit /b 1
)

net stop gdut-net >nul 2>&1
sc config gdut-net start=demand >nul || goto :rollback
taskkill /F /IM gdut-net.exe >nul 2>&1
rem Keep the tray from coming back at next logon (campus mode re-adds it).
reg delete "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v gdut-net-tray /f >nul 2>&1

reg query "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v gdut-net-tray >nul 2>&1 && goto :rollback
sc query gdut-net | findstr /C:"STOPPED" >nul
if errorlevel 1 goto :rollback
echo HOME MODE OK: service stopped and set to Manual.
echo Tray stopped and autostart removed (campus mode restores both).
echo At home your normal network works, gdut-net stays quiet.
if /i not "%~1"=="--no-pause" pause
exit /b 0

:rollback
echo HOME SWITCH FAILED, rolling back to campus state...
reg add "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v gdut-net-tray /t REG_SZ /d "\"%~dp0gdut-net.exe\" tray" /f >nul
sc config gdut-net start=auto >nul
net start gdut-net >nul 2>&1
echo ROLLBACK DONE: service restored to Automatic and started.
if /i not "%~1"=="--no-pause" pause
exit /b 1
