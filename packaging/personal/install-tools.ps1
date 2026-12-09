#Requires -RunAsAdministrator
# Run after installing a public release with standalone home/campus modes.
$ErrorActionPreference = 'Stop'
$product = Join-Path $env:ProgramFiles 'gdut-net'
$local = Join-Path $env:ProgramFiles 'gdut-net-local'
$task = Get-ScheduledTask -TaskName 'gdut-switch'
if ($task.State -eq 'Running') { throw 'Wait for gdut-switch to finish.' }
foreach ($mode in 'home', 'campus') {
    $script = Get-Content (Join-Path $product "$mode.bat") -Raw
    if ($script -notmatch '--no-pause' -or $script -match 'clash-campus-dns') {
        throw 'Install the public release with standalone modes first.'
    }
}

New-Item -ItemType Directory -Force $local | Out-Null
$backup = Join-Path $local 'gdut-net-bak.exe'
if (-not (Test-Path $backup -PathType Leaf)) {
    Copy-Item (Join-Path $product 'gdut-net-bak.exe') $backup
}
$inputs = 'home-local.bat', 'campus-local.bat', 'clash-campus-dns.ps1',
    'switch-v4.ps1', 'rollback.bat', 'rollback-v4.ps1', 'tun-watch.ps1',
    '一键切换.bat'
foreach ($name in $inputs) {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot $name) -Destination $local -Force
}
$setup = Join-Path $local 'gdut-net-setup.exe'
if (-not (Test-Path $setup)) { Copy-Item (Join-Path $product 'gdut-net-setup.exe') $setup }
$argument = '-NoProfile -ExecutionPolicy Bypass -File "' + (Join-Path $local 'switch-v4.ps1') + '"'
$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $argument
Set-ScheduledTask -TaskName 'gdut-switch' -Action $action | Out-Null
if ((Get-ScheduledTask -TaskName 'gdut-switch').Actions.Arguments -ne $argument) {
    throw 'Could not verify the gdut-switch action.'
}
Write-Host "Personal tools ready in $local"
