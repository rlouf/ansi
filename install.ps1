# Install the Linux release in WSL2 and expose it to Windows terminals.
[CmdletBinding()]
param(
    [string] $Distribution,
    [switch] $CheckOnly
)
$ErrorActionPreference = 'Stop'
if (!(Get-Command wsl.exe -ErrorAction SilentlyContinue)) {
    throw 'Install WSL2 with wsl --install and finish setting up a Linux user first.'
}

$selection = @()
if ($Distribution) { $selection = @('--distribution', $Distribution) }

function Invoke-LinuxScript([string] $Path, [string[]] $Environment) {
    # Windows PowerShell may append CRLF. Keep that terminator in a comment.
    $scriptText = (Get-Content -Raw -LiteralPath $Path).Replace("`r", '')
    "$scriptText`n#" | wsl.exe @selection --exec env @Environment /bin/sh -s -- --no-shell-init
    if ($LASTEXITCODE -ne 0) { throw "WSL failed running $Path (exit $LASTEXITCODE)." }
}

$info = @(Invoke-LinuxScript "$PSScriptRoot/scripts/check-wsl.sh")
$distro, $linuxHome = $info
# Both values are written literally into a Windows batch file.
if ($info.Count -ne 2 -or $distro -cnotmatch '^[A-Za-z0-9_][A-Za-z0-9_. -]*$' -or
    $linuxHome -cnotmatch '^/[A-Za-z0-9_./ -]+$') {
    throw 'Expected a WSL distribution and Linux home with simple ASCII names.'
}
Write-Host "QEMU/KVM works in $distro."
if ($CheckOnly) { return }

$version = ''
if (Test-Path -LiteralPath "$PSScriptRoot/VERSION") {
    $version = (Get-Content -Raw -LiteralPath "$PSScriptRoot/VERSION").Trim()
    if ($version -cnotmatch '^v[0-9][A-Za-z0-9._-]*$') { throw 'Invalid release tag.' }
}
# Pin the installation to the distribution that passed the probe.
$selection = @('--distribution', $distro)
Invoke-LinuxScript "$PSScriptRoot/install.sh" @("ANSI_VERSION=$version", "ANSI_INSTALL_ROOT=$linuxHome/.local")

$bin = Join-Path $env:LOCALAPPDATA 'ansi\bin'
New-Item -ItemType Directory -Force -Path $bin | Out-Null
$launcher = '@"%SystemRoot%\System32\wsl.exe" --distribution "{0}" --exec "{1}/.local/bin/ansi" %*' -f $distro, $linuxHome
Set-Content -LiteralPath (Join-Path $bin 'ansi.cmd') -Encoding Ascii -Value $launcher
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if ($bin -notin ($userPath -split ';')) {
    [Environment]::SetEnvironmentVariable('Path', ("$userPath;$bin").TrimStart(';'), 'User')
}
if ($bin -notin ($env:Path -split ';')) { $env:Path += ";$bin" }
Write-Host "Installed ansi for $distro. Run ansi --version or ansi init."
