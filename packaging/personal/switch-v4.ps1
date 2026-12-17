# Runs elevated via gdut-switch from the personal tools directory.
$ErrorActionPreference = 'Continue'
$setup = Join-Path $PSScriptRoot 'gdut-net-setup.exe'
$fallback = Join-Path $PSScriptRoot 'gdut-net-previous.exe'
$fallbackConfig = Join-Path $PSScriptRoot 'config-previous.toml'
if (-not (Test-Path $setup -PathType Leaf)) { throw "Missing $setup" }
$install = 'C:\Program Files\gdut-net'
$cfgPath = 'C:\ProgramData\gdut-net\config.toml'
$log     = 'C:\ProgramData\gdut-net\logs\switch-v4.log'
$gdutLog = 'C:\ProgramData\gdut-net\logs\gdut-net_rCURRENT.log'
function Log($m) { "$(Get-Date -Format 'MM-dd HH:mm:ss') $m" | Out-File $log -Append }
function RestorePreviousBuild() {
  Log ">>> Rollback: restoring the previous gdut-net build"
  Stop-Service gdut-net -Force -ErrorAction SilentlyContinue
  Stop-Process -Name gdut-net -Force -ErrorAction SilentlyContinue
  Start-Sleep -Seconds 2
  Copy-Item $fallback "$install\gdut-net.exe" -Force -ErrorAction Stop
  if (Test-Path $fallbackConfig -PathType Leaf) {
    Copy-Item $fallbackConfig $cfgPath -Force -ErrorAction Stop
  }
  sc.exe start gdut-net | Out-Null
  $scExit = $LASTEXITCODE
  $started = $false
  if ($scExit -eq 0 -or $scExit -eq 1056) {
    for ($w = 0; $w -lt 16; $w++) {
      $svc = Get-Service gdut-net -ErrorAction SilentlyContinue
      if ($svc -and $svc.Status -eq 'Running') { $started = $true; break }
      Start-Sleep -Seconds 1
    }
  }
  if ($started) {
    Log "Rollback done: service started with the previous build"
  } else {
    Log "ERROR: rollback failed to start previous build (sc exit=$scExit)"
  }
}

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

"=== migrate+switch $(Get-Date) ===" | Out-File $log

Copy-Item "$install\gdut-net.exe" $fallback -Force -ErrorAction Stop
if (Test-Path $cfgPath -PathType Leaf) {
  Copy-Item $cfgPath $fallbackConfig -Force -ErrorAction Stop
}
$logOffset = if (Test-Path $gdutLog -PathType Leaf) { (Get-Item $gdutLog).Length } else { 0L }

Log "A. Silent install into $install (keep existing password)"
# GUI-subsystem exe: plain cmd redirect loses output; PowerShell pipeline capture is
# the field-verified pattern (see wireless-test.bat in the desktop kit).
$setupOut = & $setup --silent --keep-password 2>&1 | Out-String
$setupCode = $LASTEXITCODE
Log "setup output: $($setupOut.Trim())"
Log "setup exit=$setupCode"
if ($setupCode -ne 0) {
  Log "install failed"
  $svc = Get-Service gdut-net -ErrorAction SilentlyContinue
  if ($svc -and $svc.Status -eq 'Running') {
    Log "Setup rollback already restored running service"
  } else {
    RestorePreviousBuild
  }
  exit 1
}

Log "C. Wait for dial success (max 180s)"
$ok = $false
for ($i = 0; $i -lt 180; $i++) {
  Start-Sleep -Seconds 1
  $delta = ReadLogSince $logOffset
  if ($delta -match 'Dial succeeded') { $ok = $true; break }
}
if (-not $ok) { Log "no dial in 180s"; Get-Content $gdutLog -Tail 5 -Encoding UTF8 | Out-File $log -Append; RestorePreviousBuild; exit 1 }
$stableOffset = if (Test-Path $gdutLog -PathType Leaf) { (Get-Item $gdutLog).Length } else { 0L }
Log "Dial succeeded"

Log "C. Stability check 75s"
for ($i = 0; $i -lt 25; $i++) {
  Start-Sleep -Seconds 3
  $delta = ReadLogSince $stableOffset
  if ($delta -match 'considered dropped|Probe failed') { Log "unstable"; RestorePreviousBuild; exit 1 }
}
$http = curl.exe -s -m 8 -o NUL -w '%{http_code}' http://www.gstatic.com/generate_204 2>&1
Log "SUCCESS: migrated to $install, service stable (http=$http)"
exit 0
