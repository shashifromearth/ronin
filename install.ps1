<#
.SYNOPSIS
Installs ronin from a GitHub release on Windows.

.DESCRIPTION
  irm https://raw.githubusercontent.com/shashifromearth/ronin/main/install.ps1 | iex
  .\install.ps1 [-Version v0.2.0] [-Dir C:\tools\ronin] [-NoPath] [-NoSetup]

Downloads the Windows build, checks its SHA-256 against the release's SHA256SUMS (and refuses
to install on a mismatch), copies ronin.exe to %LOCALAPPDATA%\Programs\ronin, and adds that
folder to your user PATH unless -NoPath. No administrator rights. In a console it then starts
`ronin setup`: one screen that finds your repository, sign-ins and keys, and proposes a config
(-NoSetup skips it). Uninstall: delete the folder and remove it from PATH (and
`ronin secrets delete ...`, your config).

Environment: RONIN_REPO (owner/name hosting the releases), RONIN_VERSION, RONIN_INSTALL_DIR,
RONIN_NO_SETUP=1, RONIN_DOWNLOAD_BASE (a mirror holding the files).
#>
param(
    [string]$Version = $(if ($env:RONIN_VERSION) { $env:RONIN_VERSION } else { 'latest' }),
    [string]$Dir = $(if ($env:RONIN_INSTALL_DIR) { $env:RONIN_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\ronin' }),
    [switch]$NoPath,
    [switch]$NoSetup
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# Windows PowerShell 5.1 may default to TLS 1.0; GitHub needs 1.2.
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Repo = if ($env:RONIN_REPO) { $env:RONIN_REPO } else { 'shashifromearth/ronin' }
$Base = $env:RONIN_DOWNLOAD_BASE

# x64 build; Windows on Arm runs it under emulation.
$Target = 'x86_64-pc-windows-msvc'
$Archive = "ronin-$Target.zip"

if ($Version -match '^[0-9]') { $Version = "v$Version" }
if ($Version -ne 'latest' -and $Version -notmatch '^v[0-9]') {
    throw "-Version: expected latest or a tag like v0.2.0, got '$Version'"
}
if (-not $Base) {
    if ($Repo -notmatch '^[^/]+/[^/]+$') { throw 'RONIN_REPO must be owner/name' }
    $Base = if ($Version -eq 'latest') { "https://github.com/$Repo/releases/latest/download" } else { "https://github.com/$Repo/releases/download/$Version" }
}

$Tmp = Join-Path ([IO.Path]::GetTempPath()) ("ronin-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $Tmp | Out-Null
try {
    Write-Host "Downloading $Archive ($Version)..."
    Invoke-WebRequest -UseBasicParsing -Uri "$Base/$Archive" -OutFile (Join-Path $Tmp $Archive)
    Invoke-WebRequest -UseBasicParsing -Uri "$Base/SHA256SUMS" -OutFile (Join-Path $Tmp 'SHA256SUMS')

    $want = $null
    foreach ($line in Get-Content (Join-Path $Tmp 'SHA256SUMS')) {
        $parts = $line.Trim() -split '\s+', 2
        if ($parts.Count -eq 2 -and $parts[1].TrimStart('*') -eq $Archive) { $want = $parts[0].ToLowerInvariant(); break }
    }
    if (-not $want) { throw "SHA256SUMS lists no $Archive" }
    $got = (Get-FileHash -Algorithm SHA256 (Join-Path $Tmp $Archive)).Hash.ToLowerInvariant()
    if ($got -ne $want) { throw "checksum mismatch for $Archive (expected $want, got $got); nothing was installed" }
    Write-Host 'Checksum OK.'

    Expand-Archive -Path (Join-Path $Tmp $Archive) -DestinationPath $Tmp -Force
    $bin = Join-Path $Tmp "ronin-$Target\ronin.exe"
    if (-not (Test-Path $bin)) { throw "$Archive holds no ronin-$Target\ronin.exe" }

    New-Item -ItemType Directory -Force -Path $Dir | Out-Null
    $dest = Join-Path $Dir 'ronin.exe'
    Copy-Item -Force $bin $dest
    $installed = & $dest --version
    if ($LASTEXITCODE -ne 0) { throw "installed $dest, but it does not run on this machine" }
    Write-Host "Installed $installed to $dest"
} finally {
    Remove-Item -Recurse -Force $Tmp -ErrorAction SilentlyContinue
}

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$onPath = @($userPath -split ';' | Where-Object { $_ -and ($_.TrimEnd('\') -ieq $Dir.TrimEnd('\')) }).Count -gt 0
if (-not $onPath) {
    if ($NoPath) {
        Write-Host ""
        Write-Host "$Dir is not on your PATH (-NoPath). Run it as $dest, or add the folder yourself."
    } else {
        $newPath = if ($userPath) { "$userPath;$Dir" } else { $Dir }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        $env:Path = "$env:Path;$Dir"
        Write-Host "Added $Dir to your user PATH (open a new terminal to pick it up)."
    }
}
Write-Host ""
$console = [Environment]::UserInteractive -and -not [Console]::IsInputRedirected -and -not [Console]::IsOutputRedirected
if ($NoSetup -or $env:RONIN_NO_SETUP -or -not $console) {
    Write-Host "Next: ronin setup      # one screen: finds your repo, sign-ins and keys, then a working config"
} else {
    Write-Host 'Starting ronin setup (one screen; Enter accepts). Skip it next time with -NoSetup.'
    & $dest setup
    if ($LASTEXITCODE -ne 0) { Write-Host 'Setup did not finish. Run it again any time: ronin setup' }
}
