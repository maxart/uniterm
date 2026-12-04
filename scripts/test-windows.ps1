# Run on a Windows host after cargo build -p uniterm-cli --bins.
[CmdletBinding()]
param([string] $BinaryDir = 'target/debug', [switch] $SkipSourceBuild)
$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ('ut-test-' + [Guid]::NewGuid().ToString('N'))
$release = Join-Path $root 'release'
$bin = Join-Path $root 'installed binaries'
$name = 'test-' + [Guid]::NewGuid().ToString('N')
$running = $false
$previousRuntime = $env:XDG_RUNTIME_DIR
$previousWindowsRuntime = $env:UNITERM_WINDOWS_RUNTIME_DIR
$env:XDG_RUNTIME_DIR = Join-Path $root 'runtime'
$env:UNITERM_WINDOWS_RUNTIME_DIR = $env:XDG_RUNTIME_DIR
try {
    [IO.Directory]::CreateDirectory($release) | Out-Null
    $manifest = foreach ($exe in 'ut', 'uniterm') {
        $asset = "$exe-windows-x86_64.exe"
        $path = Join-Path $release $asset
        Copy-Item -LiteralPath (Join-Path $BinaryDir "$exe.exe") -Destination $path
        '{0}  {1}' -f (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash,$asset
    }
    $manifest | Set-Content -LiteralPath (Join-Path $release 'SHA256SUMS') -Encoding Ascii
    & "$PSScriptRoot/../install.ps1" -InstallDir $bin -SourceDirectory $release -NoPath
    & "$PSScriptRoot/../install.ps1" -InstallDir $bin -SourceDirectory $release -NoPath
    if (!$SkipSourceBuild) {
        $fromCheckout = Join-Path $root 'source install'
        & "$PSScriptRoot/../install.ps1" -InstallDir $fromCheckout -BuildFromSource -NoPath
        if ((& "$fromCheckout/ut.exe" --version) -ne (& "$bin/ut.exe" --version)) { throw 'Source and packaged executables report different versions.' }
    }
    $ut = Join-Path $bin 'ut.exe'
    $before = (Get-FileHash -LiteralPath $ut).Hash
    # A second executable locked by another process forces rollback of the first.
    $long = Join-Path $bin 'uniterm.exe'
    [IO.File]::AppendAllText($long, 'fixture for previous version')
    $previousLong = (Get-FileHash -LiteralPath $long).Hash
    $locked = [IO.File]::Open($ut, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        $refused = $false
        try { & "$PSScriptRoot/../install.ps1" -InstallDir $bin -SourceDirectory $release -NoPath }
        catch { $refused = $true }
        if (!$refused -or (Get-FileHash -LiteralPath $long).Hash -ne $previousLong) { throw 'Locked update did not roll back the first executable.' }
    } finally { $locked.Dispose() }
    Add-Content -LiteralPath (Join-Path $release 'ut-windows-x86_64.exe') -Value 'corrupted fixture'
    $rejected = $false
    try { & "$PSScriptRoot/../install.ps1" -InstallDir $bin -SourceDirectory $release -NoPath }
    catch { if ("$_" -notmatch 'Checksum mismatch') { throw }; $rejected = $true }
    if (!$rejected -or (Get-FileHash -LiteralPath $ut).Hash -ne $before) { throw 'Failed installer preservation check.' }
    # Restore the verified pair before exercising the actual downloadable programs.
    Copy-Item -LiteralPath (Join-Path $BinaryDir 'ut.exe') -Destination (Join-Path $release 'ut-windows-x86_64.exe') -Force
    & "$PSScriptRoot/../install.ps1" -InstallDir $bin -SourceDirectory $release -NoPath
    & $ut new -d $name
    if ($LASTEXITCODE -ne 0) { throw 'Detached native workspace launch failed.' }
    $running = $true
    foreach ($exe in 'ut.exe', 'uniterm.exe') {
        $cli = Join-Path $bin $exe
        $completion = (& $cli --completions bash) -join "`n"
        if ($LASTEXITCODE -ne 0 -or !$completion.Contains('complete -F _uniterm_complete_windows ut uniterm ut.exe uniterm.exe')) { throw 'Missing native Bash completion.' }
        $names = @(& $cli --completion-candidates sockets)
        if ($LASTEXITCODE -ne 0 -or $names -cnotcontains $name) { throw 'Missing native Workspace completion.' }
    }
    $catalog = & $ut machine-catalog | ConvertFrom-Json
    if (!($catalog.workspaces | Where-Object { $_.name -ceq $name -and $_.running })) { throw 'Workspace missing from native catalog.' }
    $row = $catalog.workspaces | Where-Object { $_.name -ceq $name }
    if ($row.project_list.Count -ne 1 -or !$row.project_list[0].root) { throw 'Missing native Project description.' }
    & $ut pane send 1 '$PSVersionTable.Platform; [Console]::WriteLine("OUTPUT_" + (6*7))' -w $name
    if ($LASTEXITCODE -ne 0) { throw 'Failed to send PowerShell input.' }
    & $ut pane submit 1 -w $name
    if ($LASTEXITCODE -ne 0) { throw 'Failed to submit PowerShell input.' }
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        $output = & $ut pane read 1 --json -w $name | ConvertFrom-Json
        if ($output.text.Contains('OUTPUT_42')) { break }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$output.text.Contains('OUTPUT_42')) { throw 'Native PowerShell did not produce expected output.' }
    & $ut kill $name
    if ($LASTEXITCODE -ne 0) { throw 'Server did not acknowledge stop.' }
    $running = $false
}
finally {
    if ($running) { & $ut kill $name }
    $env:XDG_RUNTIME_DIR = $previousRuntime
    $env:UNITERM_WINDOWS_RUNTIME_DIR = $previousWindowsRuntime
    # Stop is acknowledged before the detached server drops its executable image.
    # Windows denies deletion during this short interval.
    $cleanupDeadline = [DateTime]::UtcNow.AddSeconds(15)
    while (Test-Path -LiteralPath $root) {
        try { Remove-Item -LiteralPath $root -Recurse -Force }
        catch {
            if ([DateTime]::UtcNow -ge $cleanupDeadline) { throw }
            Start-Sleep -Milliseconds 100
        }
    }
}
