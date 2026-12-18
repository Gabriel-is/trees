# Relaunch instance 2 for each probe (a python snippet given the port as {port}); report if it dies.
param([string[]]$Probes)
$exe = 'F:\dev\trees-hunt-b-target\release\trees.exe'
foreach ($probe in $Probes) {
    $env:TREES_CONFIG_DIR = 'F:\dev\scratch\hunt-b-cfg2'; $env:TREES_DOWNLOADS_DIR = 'F:\dev\scratch\hunt-b-dl2'; $env:TREES_MUTE = '1'; $env:RUST_BACKTRACE = '1'
    $err = "F:\dev\scratch\tmp\trees2-err.txt"
    $p = Start-Process $exe -ArgumentList 'F:\dev\scratch\hunt-b-files' -PassThru -RedirectStandardError $err -RedirectStandardOutput 'F:\dev\scratch\tmp\trees2-out.txt'
    & F:\dev\scratch\main\move-to-top.ps1 -ProcessId $p.Id -Width 1100 -Height 800 | Out-Null
    $port = $null
    for ($i = 0; $i -lt 40 -and -not $port; $i++) {
        Start-Sleep -Milliseconds 500
        $port = (Get-NetTCPConnection -State Listen -OwningProcess $p.Id -ErrorAction SilentlyContinue | Where-Object { $_.LocalAddress -eq '192.168.0.210' }).LocalPort
    }
    $code = "import socket,time,sys`nH='192.168.0.210';P=$port;K='HUNTBKEY23'`ndef c():`n    return socket.create_connection((H,P),timeout=5)`n" + $probe
    $r = $code | python -I - 2>&1
    Start-Sleep 3
    $p.Refresh()
    $dead = $p.HasExited
    "{0,-60} -> {1}  {2}" -f $probe.Substring(0, [Math]::Min(60, $probe.Length)), $(if ($dead) { 'CRASHED {0:X}' -f $p.ExitCode } else { 'alive' }), ($r | Out-String).Trim()
    if ($dead) { Get-Content $err | Select-Object -Last 15; break }
    Stop-Process -Id $p.Id
    Start-Sleep 1
}
