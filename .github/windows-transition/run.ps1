# By-hand Windows install, upgrade and rollback run for #19882 (never merge).
# Old: the public v0.17.0 release and its own install.ps1, unmodified.
# New: a local 0.18.0 build, packaged the way release.yml packages it, installed
# by #19882's install.ps1. The only change to that installer is its release
# base URL, which points at a local server holding the same files.
param(
    [Parameter(Mandatory = $true)][string]$NewInstaller,
    [Parameter(Mandatory = $true)][string]$OldInstaller,
    [Parameter(Mandatory = $true)][string]$OldInstallerAsPublished,
    [Parameter(Mandatory = $true)][string]$Work
)
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$OLD = "0.17.0"; $NEW = "0.18.0"
$script:Pass = 0; $script:Fail = 0
$Shell = (Get-Process -Id $PID).Path

function Pass($label) { $script:Pass++; Write-Host "PASS $label" }
function Fail($label, $why) { $script:Fail++; Write-Host "FAIL $label :: $why" }

function Run-Installer {
    param([string]$Installer, [string]$Dir, [string]$Version, [hashtable]$Env = @{}, [string]$Exe = $Shell)
    $saved = @{}
    foreach ($k in $Env.Keys) { $saved[$k] = [Environment]::GetEnvironmentVariable($k); [Environment]::SetEnvironmentVariable($k, $Env[$k]) }
    try {
        $out = & $Exe -NoProfile -ExecutionPolicy Bypass -File $Installer -Version $Version -InstallDir $Dir -NoModifyPath 2>&1 | Out-String
        $code = $LASTEXITCODE
    } finally {
        foreach ($k in $Env.Keys) { [Environment]::SetEnvironmentVariable($k, $saved[$k]) }
    }
    return [pscustomobject]@{ Code = $code; Out = $out }
}

function Run-OldInstaller([string]$Dir) {
    # v0.17.0's installer has no -NoModifyPath; it only prints PATH advice.
    $out = & $Shell -NoProfile -ExecutionPolicy Bypass -File $OldInstaller -Version $OLD -InstallDir $Dir 2>&1 | Out-String
    return [pscustomobject]@{ Code = $LASTEXITCODE; Out = $out }
}

# What a new cmd.exe resolves with only the install dir and system32 in PATH.
function Shown([string]$Dir) {
    $env2 = "PATH=$Dir;$env:SystemRoot\system32"
    $out = & cmd.exe /d /c "set `"$env2`" && (perllsp --version & perl-dap --version)" 2>&1 | Out-String
    return (($out -split "`r?`n") | Where-Object { $_ -match '^(perllsp|perl-dap) ' }) -join "|"
}

function Expect-Running([string]$label, [string]$Dir, [string]$version) {
    $s = Shown $Dir
    if ($s -eq "perllsp $version|perl-dap $version") { Pass $label } else { Fail $label "shown: $s" }
}

# The v0.17.0 PowerShell installer copies only perllsp.exe, so an install it made
# has no perl-dap. Accept that, but never a perl-dap of another version.
function Expect-Server([string]$label, [string]$Dir, [string]$version) {
    $s = Shown $Dir
    if ($s -eq "perllsp $version|perl-dap $version" -or $s -eq "perllsp $version") { Pass "$label ($s)" } else { Fail $label "shown: $s" }
}

function Expect-Previous([string]$label, [string]$Dir, [string]$version) {
    $store = Join-Path $Dir ".perl-lsp"
    $p = Join-Path $store "previous"
    if (-not (Test-Path -LiteralPath $p)) { Fail $label "no previous pointer"; return }
    $rel = (Get-Content -LiteralPath $p -Raw).Trim()
    $s = foreach ($m in "perllsp", "perl-dap") { $x = Join-Path (Join-Path $store $rel) "$m.exe"; if (Test-Path $x) { ((& $x --version 2>&1 | Out-String).Trim() -split "`r?`n")[0] } else { "$m missing" } }
    $s = $s -join "|"
    if ($s -eq "perllsp $version|perl-dap $version" -or $s -eq "perllsp $version|perl-dap missing") { Pass "$label ($s)" } else { Fail $label "previous ($rel): $s" }
}

# LSP initialize over stdio through whatever `perllsp` resolves to.
function Start-Server([string]$Dir) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = "$env:SystemRoot\system32\cmd.exe"
    $psi.Arguments = "/d /c perllsp --stdio"
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true; $psi.RedirectStandardOutput = $true; $psi.RedirectStandardError = $true
    $psi.EnvironmentVariables["PATH"] = "$Dir;$env:SystemRoot\system32"
    $p = [System.Diagnostics.Process]::Start($psi)
    $null = $p.StandardError.ReadToEndAsync()
    return $p
}
function Send-Lsp($p, [string]$json) {
    $bytes = [Text.Encoding]::UTF8.GetBytes($json)
    $p.StandardInput.Write("Content-Length: $($bytes.Length)`r`n`r`n$json"); $p.StandardInput.Flush()
}
function Read-Lsp($p, [int]$timeoutMs = 20000) {
    $s = $p.StandardOutput
    $len = -1
    $task = $s.ReadLineAsync()
    while ($true) {
        if (-not $task.Wait($timeoutMs)) { throw "no LSP header within $timeoutMs ms" }
        $line = $task.Result
        if ($null -eq $line) { throw "server closed its output" }
        if ($line -match '^Content-Length:\s*(\d+)') { $len = [int]$Matches[1] }
        if ($line -eq "" -and $len -ge 0) { break }
        $task = $s.ReadLineAsync()
    }
    $buf = New-Object char[] $len; $got = 0
    while ($got -lt $len) { $n = $s.Read($buf, $got, $len - $got); if ($n -le 0) { throw "short body" }; $got += $n }
    return (New-Object string ($buf, 0, $got))
}
function Initialize-Server($p) {
    Send-Lsp $p '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":null,"rootUri":null,"capabilities":{}}}'
    for ($i = 0; $i -lt 20; $i++) {
        $m = Read-Lsp $p | ConvertFrom-Json
        if ($m.id -eq 1) { Send-Lsp $p '{"jsonrpc":"2.0","method":"initialized","params":{}}'; return $m.result.serverInfo.version }
    }
    throw "no initialize reply"
}
function Stop-Server($p) {
    try {
        Send-Lsp $p '{"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}'
        for ($i = 0; $i -lt 20; $i++) { $m = Read-Lsp $p | ConvertFrom-Json; if ($m.id -eq 2) { break } }
        Send-Lsp $p '{"jsonrpc":"2.0","method":"exit","params":null}'
    } catch { Write-Host "note: shutdown failed: $_" }
    if (-not $p.WaitForExit(15000)) { $p.Kill($true); return "killed" }
    return "exit=$($p.ExitCode)"
}
function Expect-Handshake([string]$label, [string]$Dir, [string]$version) {
    try {
        $p = Start-Server $Dir
        $v = Initialize-Server $p
        $st = Stop-Server $p
        if ($v -eq $version -and $st -eq "exit=0") { Pass $label } else { Fail $label "serverInfo.version=$v stop=$st" }
    } catch { Fail $label "$_" }
}
function Server-Exes { @(Get-Process -Name perllsp -ErrorAction SilentlyContinue) }

function New-User([string]$name) {
    $d = Join-Path $Work "users\$name\bin"
    if (Test-Path $d) { Remove-Item $d -Recurse -Force }
    New-Item -ItemType Directory -Path $d -Force | Out-Null
    return $d
}
function Expect-Status($label, $r, [bool]$ok) {
    if (($r.Code -eq 0) -eq $ok) { Pass $label } else { Fail $label "exit=$($r.Code) output: $($r.Out.Trim() -replace "`r?`n", ' / ')" }
}

Write-Host "=== Windows install, upgrade and rollback: $OLD and $NEW (real releases) ==="

# 0. The public v0.17.0 PowerShell installer, unmodified, against the public release.
$d = New-User v017-as-published
$out = & $Shell -NoProfile -ExecutionPolicy Bypass -File $OldInstallerAsPublished -Version $OLD -InstallDir $d 2>&1 | Out-String
Write-Host "note: v0.17.0 install.ps1 as published: exit=$LASTEXITCODE; $($out.Trim() -replace "`r?`n", ' / ')"
# Below, "the v0.17.0 installer" is that script with only `$Name = "perllsp"`,
# the archive name it was meant to use, so it installs what it was written to.

# 1. Clean install, in pwsh and in Windows PowerShell 5.1.
$d = New-User clean
$r = Run-Installer $NewInstaller $d $NEW
Expect-Status "a clean install succeeds" $r $true
Expect-Running "a clean install runs $NEW in a new shell" $d $NEW
Expect-Handshake "the clean install's server reports $NEW over LSP" $d $NEW
$d = New-User clean51
$r = Run-Installer $NewInstaller $d $NEW -Exe "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
Expect-Status "a clean install under Windows PowerShell 5.1 succeeds" $r $true
Expect-Running "the 5.1 install runs $NEW" $d $NEW

# 2. Upgrade from the public v0.17.0 install, reinstall, go back.
$d = New-User upgrader
$r = Run-OldInstaller $d
Expect-Status "the v0.17.0 installer installs the public release" $r $true
$s = Shown $d
Write-Host "note: after the v0.17.0 installer: $s; files: $((Get-ChildItem $d -Force).Name -join ',')"
$r = Run-Installer $NewInstaller $d $NEW
Expect-Status "upgrading from the v0.17.0 install succeeds" $r $true
Expect-Running "upgrading runs $NEW" $d $NEW
Expect-Previous "upgrading keeps $OLD to go back to" $d $OLD
Expect-Handshake "the upgraded server reports $NEW over LSP" $d $NEW
$r = Run-Installer $NewInstaller $d $NEW
Expect-Status "installing $NEW again succeeds" $r $true
Expect-Running "installing $NEW again changes nothing" $d $NEW
Expect-Previous "installing $NEW again still keeps $OLD" $d $OLD
$r = Run-Installer $NewInstaller $d $OLD
Expect-Status "going back with this installer succeeds" $r $true
Expect-Running "going back with this installer runs $OLD" $d $OLD
$r = Run-Installer $NewInstaller $d $NEW
Expect-Running "$NEW installs again after going back" $d $NEW
Expect-Previous "and keeps $OLD to go back to" $d $OLD

# 3. Going back with the v0.17.0 installer over the new layout.
$r = Run-OldInstaller $d
Expect-Status "the v0.17.0 installer runs over the $NEW layout" $r $true
$s = Shown $d
Write-Host "note: after going back with the v0.17.0 installer: $s; files: $((Get-ChildItem $d -Force).Name -join ',')"
if ($s -like "perllsp $OLD|*") { Pass "going back with the v0.17.0 installer runs server $OLD" } else { Fail "going back with the v0.17.0 installer runs server $OLD" "shown: $s" }
$r = Run-Installer $NewInstaller $d $NEW
Expect-Status "upgrading after the v0.17.0 installer went back succeeds" $r $true
Expect-Running "upgrading after the v0.17.0 installer went back runs $NEW" $d $NEW

# 4. Failed halfway: each injected fault, upgrading and going back.
foreach ($barrier in "before_publish", "before_commit", "before_selectors") {
    $d = New-User "fault-up-$barrier"
    $null = Run-OldInstaller $d
    $r = Run-Installer $NewInstaller $d $NEW @{ PERL_LSP_INSTALL_FAULT = $barrier }
    Expect-Status "an upgrade failing at $barrier reports failure" $r $false
    Expect-Server "an upgrade failing at $barrier leaves $OLD running" $d $OLD
    $r = Run-Installer $NewInstaller $d $NEW
    Expect-Running "after a failure at $barrier, the next upgrade runs $NEW" $d $NEW
    Expect-Previous "after a failure at $barrier, $OLD is kept to go back to" $d $OLD
    $r = Run-Installer $NewInstaller $d $OLD @{ PERL_LSP_INSTALL_FAULT = $barrier }
    Expect-Status "going back failing at $barrier reports failure" $r $false
    Expect-Running "going back failing at $barrier leaves $NEW running" $d $NEW
    $r = Run-Installer $NewInstaller $d $OLD
    Expect-Running "after a failure at $barrier, going back runs $OLD" $d $OLD
}

# 5. Installer killed at different moments while going back.
foreach ($ms in 300, 600, 900, 1200, 1500, 1800, 2400, 3000) {
    $d = New-User "kill-$ms"
    $null = Run-OldInstaller $d
    $null = Run-Installer $NewInstaller $d $NEW
    $p = Start-Process -FilePath $Shell -ArgumentList @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $NewInstaller, "-Version", $OLD, "-InstallDir", $d, "-NoModifyPath") -PassThru -WindowStyle Hidden
    Start-Sleep -Milliseconds $ms
    $finished = $p.HasExited
    if (-not $finished) { Stop-Process -Id $p.Id -Force }
    $p.WaitForExit()
    $s = Shown $d
    if ($s -eq "perllsp $OLD|perl-dap $OLD" -or $s -eq "perllsp $NEW|perl-dap $NEW") { Pass "killed going back after $ms ms (finished=$finished) leaves one whole pair: $s" } else { Fail "killed going back after $ms ms (finished=$finished) leaves one whole pair" "shown: $s" }
    $r = Run-Installer $NewInstaller $d $OLD
    Expect-Running "after the kill at $ms ms, going back again runs $OLD" $d $OLD
}

# 6. The real v0.17.0 server running during the upgrade (Windows locks running files).
function Attempts([string]$Dir) { @(Get-ChildItem -LiteralPath (Join-Path $Dir ".perl-lsp\attempts") -Force -ErrorAction SilentlyContinue | Where-Object { $_.Name -like "old-*" } | ForEach-Object Name) }
foreach ($ps in @(@{ Tag = "pwsh"; Exe = $Shell }, @{ Tag = "ps51"; Exe = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" })) {
    $t = $ps.Tag
    $d = New-User "running-old-$t"
    $null = Run-OldInstaller $d
    $srv = $null
    try {
        $srv = Start-Server $d
        $v = Initialize-Server $srv
        Write-Host "note[$t]: running server before upgrade reports $v; perllsp processes: $((Server-Exes | ForEach-Object { $_.Path }) -join ', ')"
        $r = Run-Installer $NewInstaller $d $NEW -Exe $ps.Exe
        Write-Host "note[$t]: upgrade with the v0.17.0 server running: exit=$($r.Code)"
        Write-Host $r.Out
        Expect-Status "[$t] upgrading while the v0.17.0 server runs succeeds" $r $true
        if ($r.Out -match '(?i)restart') { Pass "[$t] the upgrade tells the user to restart the editor" } else { Fail "[$t] the upgrade tells the user to restart the editor" "no restart warning" }
        $s = Shown $d
        if ($s -eq "perllsp $NEW|perl-dap $NEW") { Pass "[$t] with the old server running, a new cmd.exe gets $NEW" } else { Fail "[$t] with the old server running, a new cmd.exe gets $NEW" "shown: $s; files: $((Get-ChildItem $d -Force).Name -join ',')" }
        $a = Attempts $d
        Write-Host "note[$t]: attempts after the upgrade: $($a -join ',')"
        if ($a.Count -ge 1) { Pass "[$t] the running perllsp.exe was moved into attempts" } else { Fail "[$t] the running perllsp.exe was moved into attempts" "attempts: none" }
        Write-Host "note[$t]: perllsp processes now: $((Server-Exes | ForEach-Object { $_.Path }) -join ', ')"
        Send-Lsp $srv '{"jsonrpc":"2.0","id":7,"method":"workspace/symbol","params":{"query":"x"}}'
        $ok = $false; for ($i = 0; $i -lt 20; $i++) { $m = Read-Lsp $srv | ConvertFrom-Json; if ($m.id -eq 7) { $ok = $true; break } }
        if ($ok) { Pass "[$t] the old server still answers after the upgrade" } else { Fail "[$t] the old server still answers after the upgrade" "no reply" }
        $st = Stop-Server $srv; $srv = $null
        if ($st -eq "exit=0") { Pass "[$t] the old server stops cleanly after the upgrade" } else { Fail "[$t] the old server stops cleanly after the upgrade" $st }
        Start-Sleep -Seconds 1
        $r = Run-Installer $NewInstaller $d $NEW -Exe $ps.Exe
        Expect-Status "[$t] installing again after the old server stops succeeds" $r $true
        $a = Attempts $d
        if ($a.Count -eq 0) { Pass "[$t] the moved file is gone after the next install" } else { Fail "[$t] the moved file is gone after the next install" "attempts: $($a -join ',')" }
        Expect-Running "[$t] after the next install a new shell gets $NEW" $d $NEW
        Expect-Previous "[$t] $OLD is kept to go back to" $d $OLD
        $r = Run-Installer $NewInstaller $d $OLD -Exe $ps.Exe
        Expect-Running "[$t] going back afterwards runs $OLD" $d $OLD
    } catch { Fail "[$t] running-server upgrade scenario" "$_" } finally { if ($srv) { $srv.Kill($true) } }
}

$d = New-User running-new
$null = Run-OldInstaller $d
$null = Run-Installer $NewInstaller $d $NEW
$srv = $null
try {
    $srv = Start-Server $d
    $v = Initialize-Server $srv
    Write-Host "note: running $v through the shim; perllsp processes: $((Server-Exes | ForEach-Object { $_.Path }) -join ', ')"
    $r = Run-Installer $NewInstaller $d $OLD
    Expect-Status "going back while the $NEW server runs succeeds" $r $true
    Expect-Running "going back while the $NEW server runs gives a new shell $OLD" $d $OLD
    $r = Run-Installer $NewInstaller $d $NEW
    Expect-Status "upgrading again while the $NEW server still runs succeeds" $r $true
    Expect-Running "upgrading again while the $NEW server still runs gives $NEW" $d $NEW
    $r = Run-OldInstaller $d
    Write-Host "note: v0.17.0 installer while $NEW runs: exit=$($r.Code)"
    $r = Run-Installer $NewInstaller $d $NEW
    Expect-Status "upgrading over the v0.17.0 installer's copy while $NEW runs succeeds" $r $true
    Send-Lsp $srv '{"jsonrpc":"2.0","id":7,"method":"workspace/symbol","params":{"query":"x"}}'
    $ok = $false; for ($i = 0; $i -lt 20; $i++) { $m = Read-Lsp $srv | ConvertFrom-Json; if ($m.id -eq 7) { $ok = $true; break } }
    if ($ok) { Pass "the running server still answers after four installs" } else { Fail "the running server still answers after four installs" "no reply" }
    $st = Stop-Server $srv; $srv = $null
    if ($st -eq "exit=0") { Pass "the shim passes the server's clean exit through" } else { Fail "the shim passes the server's clean exit through" $st }
    Expect-Running "after the running server stops, a new shell gets $NEW" $d $NEW
} catch { Fail "running-server rollback scenario" "$_" } finally { if ($srv) { $srv.Kill($true) } }

# 7. Killing the shim's cmd.exe: does the server outlive it?
$d = New-User shim-kill
$null = Run-Installer $NewInstaller $d $NEW
$before = @(Server-Exes | ForEach-Object Id)
$srv = Start-Server $d
try { $null = Initialize-Server $srv } catch { }
Start-Sleep -Seconds 1
$child = @(Server-Exes | Where-Object { $before -notcontains $_.Id })
$srv.Kill()  # the cmd.exe only, as an editor that does not kill the tree would
Start-Sleep -Seconds 3
$left = @($child | Where-Object { -not $_.HasExited })
Write-Host "note: after killing only the shim's cmd.exe, $($left.Count) of $($child.Count) perllsp.exe still run: $(($left | ForEach-Object { $_.Path }) -join ', ')"
foreach ($x in $left) { Stop-Process -Id $x.Id -Force }

Write-Host "summary: PASS=$($script:Pass) FAIL=$($script:Fail)"
if ($script:Fail -ne 0) { exit 1 }
