# One-click rollback inside Program Files: restore the OLD gdut-net exe
# (not Dr.COM) + restart the service. Self-contained, works offline.
$ErrorActionPreference = 'Continue'
$dir = 'C:\Program Files\gdut-net'
$log = 'C:\ProgramData\gdut-net\logs\rollback-v4.log'
$gdutLog = 'C:\ProgramData\gdut-net\logs\gdut-net_rCURRENT.log'
function Log($m) { "$(Get-Date -Format 'MM-dd HH:mm:ss') $m" | Out-File $log -Append }
function ReadLogSince([long]$offset) {
  if (-not (Test-Path $gdutLog -PathType Leaf)) { return '' }
  $share = [System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete
  $fs = [System.IO.File]::Open($gdutLog, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, $share)
  try {
    $start = if ($fs.Length -lt $offset) { 0 } else { $offset }
    [void]$fs.Seek($start, [System.IO.SeekOrigin]::Begin)
    $reader = New-Object System.IO.StreamReader($fs, [System.Text.Encoding]::UTF8)
    return $reader.ReadToEnd()
  } finally {
    $fs.Dispose()
  }
}
"=== rollback to old gdut-net $(Get-Date) ===" | Out-File $log

$backup = Join-Path $PSScriptRoot 'gdut-net-bak.exe'
if (-not (Test-Path $backup -PathType Leaf)) { throw "Missing $backup" }

Log "Stopping gdut-net + killing Dr.COM (release PPP port)"
Stop-Service gdut-net -Force -ErrorAction SilentlyContinue
Stop-Process -Name gdut-net -Force -ErrorAction SilentlyContinue
Stop-Process -Name DrMain,DrClient,DrUpdate,DrTray -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 800
rasdial 'Dr.COM' /d 2>$null
rasdial 'gdut' /d 2>$null
Start-Sleep -Seconds 2

Log "Restoring gdut-net-bak.exe -> gdut-net.exe"
Copy-Item $backup (Join-Path $dir 'gdut-net.exe') -Force -ErrorAction Stop

$logOffset = if (Test-Path $gdutLog -PathType Leaf) { (Get-Item $gdutLog).Length } else { 0L }
Log "Starting service"
sc.exe start gdut-net | Out-Null
$scExit = $LASTEXITCODE
if ($scExit -ne 0 -and $scExit -ne 1056) {
  Log "ERROR: sc start failed (exit=$scExit) - last resort: C:\Drcom\DrUpdateClient\DrMain.exe"
  exit 1
}
$ok = $false
for ($i = 0; $i -lt 90; $i++) {
  Start-Sleep -Seconds 2
  $delta = ReadLogSince $logOffset
  if ($delta -match 'Dial succeeded') { $ok = $true; break }
}
if ($ok) { Log "ROLLBACK OK: old gdut-net online" } else { Log "No dial in 180s - last resort: C:\Drcom\DrUpdateClient\DrMain.exe" }
