# Install the two verified Windows executables in a per-user directory.
[CmdletBinding()]
param(
    [string] $Version = 'latest',
    [string] $InstallDir = (Join-Path $env:LOCALAPPDATA 'Uniterm\bin'),
    [string] $SourceDirectory,
    [switch] $BuildFromSource,
    [switch] $NoPath
)
$ErrorActionPreference = 'Stop'

if ($env:OS -ne 'Windows_NT') { throw 'Run install.ps1 in Windows PowerShell or PowerShell on Windows.' }
$architecture = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
if ($architecture -ne 'AMD64') { throw "Native Windows release requires x64 Windows (detected $architecture)." }
if ($Version -ne 'latest' -and $Version -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+$') {
    throw 'Version must be latest or a release tag such as v1.2.31.'
}
$base = if ($Version -eq 'latest') {
    'https://github.com/maxart/uniterm/releases/latest/download'
} else {
    "https://github.com/maxart/uniterm/releases/download/$Version"
}
function Get-Asset([string] $Name, [string] $Path) {
    if ($SourceDirectory) { Copy-Item -LiteralPath (Join-Path $SourceDirectory $Name) -Destination $Path }
    else { Invoke-WebRequest -UseBasicParsing -Uri "$base/$Name" -OutFile $Path }
}

$built = @{}
if ($BuildFromSource) {
    if ($SourceDirectory -or $Version -ne 'latest') { throw '-BuildFromSource takes its version from this checkout; omit -SourceDirectory and -Version.' }
    $cargoManifest = Join-Path $PSScriptRoot 'Cargo.toml'
    if (!(Test-Path -LiteralPath (Join-Path $PSScriptRoot 'crates/uniterm-cli/Cargo.toml'))) {
        throw '-BuildFromSource requires install.ps1 from a Uniterm source checkout and the native Windows Rust toolchain.'
    }
    # Cargo's artifact stream also works with a custom target directory.
    & cargo build --manifest-path $cargoManifest --locked --release -p uniterm-cli --bins --message-format=json-render-diagnostics | ForEach-Object {
        $artifact = ConvertFrom-Json -InputObject $_
        if ($artifact.reason -eq 'compiler-artifact' -and $artifact.executable -and
            $artifact.target.kind -contains 'bin' -and $artifact.target.name -in @('uniterm','ut')) {
            $built[$artifact.target.name] = $artifact.executable
        }
    }
    if ($LASTEXITCODE -ne 0 -or $built.Count -ne 2) { throw 'The native Windows build did not produce both executables.' }
}

$InstallDir = [IO.Path]::GetFullPath($InstallDir)
[IO.Directory]::CreateDirectory($InstallDir) | Out-Null
$stage = Join-Path $InstallDir ('.install-' + [Guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($stage) | Out-Null
$replaced = @()
$keepStage = $false
$lock = $null
try {
    # DeleteOnClose also clears the lock after process termination. Separate
    # installers must never interleave verification, replacement, or rollback.
    $lock = [IO.FileStream]::new((Join-Path $InstallDir '.install.lock'), [IO.FileMode]::OpenOrCreate,
        [IO.FileAccess]::ReadWrite, [IO.FileShare]::None, 4096, [IO.FileOptions]::DeleteOnClose)
    if (!$BuildFromSource) {
        $manifest = Join-Path $stage 'SHA256SUMS'
        Get-Asset 'SHA256SUMS' $manifest
    }
    foreach ($name in 'uniterm', 'ut') {
        $file = Join-Path $stage "$name.exe"
        if ($BuildFromSource) {
            $expected = (Get-FileHash -Algorithm SHA256 -LiteralPath $built[$name]).Hash
            Copy-Item -LiteralPath $built[$name] -Destination $file
        } else {
            $asset = "$name-windows-x86_64.exe"
            $pattern = '^([a-fA-F0-9]{64})\s+\*?' + [Regex]::Escape($asset) + '$'
            $matching = @(Get-Content -LiteralPath $manifest | Select-String -Pattern $pattern)
            if ($matching.Count -ne 1) { throw "Expected one SHA256SUMS entry for $asset." }
            $expected = $matching[0].Matches[0].Groups[1].Value
            Get-Asset $asset $file
        }
        if ((Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash -ne $expected) {
            throw "Checksum mismatch for $name."
        }
    }
    foreach ($name in 'uniterm', 'ut') {
        $file = Join-Path $stage "$name.exe"
        $reported = & $file --version
        if ($LASTEXITCODE -ne 0 -or "$reported" -notmatch '^uniterm [^\s]+$') { throw "$name failed its version check." }
        if ($Version -ne 'latest' -and "$reported" -ne ('uniterm ' + $Version.Substring(1))) { throw "$name reports a different release." }
        if ($name -eq 'uniterm') { $pairVersion = "$reported" }
        elseif ($pairVersion -ne "$reported") { throw 'The two executables report different versions.' }
    }
    foreach ($name in 'uniterm', 'ut') {
        $destination = Join-Path $InstallDir "$name.exe"
        $file = Join-Path $stage "$name.exe"
        if ([IO.File]::Exists($destination)) {
            [IO.File]::Replace($file, $destination, (Join-Path $stage "$name.previous.exe"))
        } else {
            [IO.File]::Move($file, $destination)
        }
        $replaced += $name
    }
}
catch {
    $installError = $_
    try {
        foreach ($name in $replaced) {
            $destination = Join-Path $InstallDir "$name.exe"
            $backup = Join-Path $stage "$name.previous.exe"
            if ([IO.File]::Exists($backup)) { [IO.File]::Replace($backup, $destination, (Join-Path $stage "$name.rejected.exe")) }
            else { [IO.File]::Delete($destination) }
        }
    } catch {
        $keepStage = $true
        throw "Installation failed ($installError). Rollback failed ($_). Recovery files are in $stage."
    }
    throw $installError
}
finally {
    if ($lock) { $lock.Dispose() }
    if (!$keepStage) { Remove-Item -Recurse -Force -LiteralPath $stage }
}

if (!$NoPath) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($userPath -split ';') -notcontains $InstallDir) {
        $newPath = (@($InstallDir) + @($userPath -split ';' | Where-Object { $_ })) -join ';'
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
    }
    if (($env:Path -split ';') -notcontains $InstallDir) { $env:Path = "$InstallDir;$env:Path" }
}
Write-Output "Installed $pairVersion in $InstallDir."
