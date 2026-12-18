[CmdletBinding()]
param([switch]$NoSystem)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'Use the macOS or Linux installer on this system.' }
$arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
$target = switch ($arch) {
    'ARM64' { 'aarch64-pc-windows-msvc' }
    'AMD64' { 'x86_64-pc-windows-msvc' }
    default { throw "MusicDL needs native ARM64 or x64 Windows. Detected $arch." }
}
$url = "https://github.com/yklucz/MusicDL/releases/latest/download/musicdl-$target.exe"
$stage = Join-Path ([IO.Path]::GetTempPath()) ('musicdl-install-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $stage | Out-Null
try {
    $checksum = Join-Path $stage 'sha256'
    $binary = Join-Path $stage 'musicdl.exe'
    Write-Output "Downloading MusicDL for $target"
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -Uri "$url.sha256" -OutFile $checksum
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -Uri $url -OutFile $binary
    $expected = (Get-Content -Raw -LiteralPath $checksum).Trim()
    if ($expected -notmatch '^[a-f0-9]{64}$' -or (Get-FileHash -LiteralPath $binary -Algorithm SHA256).Hash -ne $expected) {
        throw 'MusicDL checksum verification failed. Rerun the installer to retry.'
    }
    $options = @('setup', '--release')
    if ($NoSystem) { $options += '--no-system' }
    & $binary @options
    if ($LASTEXITCODE -ne 0) { throw "MusicDL setup failed ($LASTEXITCODE). See the message above and rerun." }
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force
}

if (!$env:MUSICDL_SKIP_PATH) {
    $bin = if ($env:MUSICDL_BIN_DIR) { $env:MUSICDL_BIN_DIR } else { Join-Path $env:USERPROFILE 'AppData\Local\MusicDL\bin' }
    if (@($env:Path -split ';') -inotcontains $bin) { $env:Path = "$bin;$env:Path" }
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    foreach ($entry in $userPath -split ';') {
        if ($entry -and @($env:Path -split ';') -inotcontains $entry) { $env:Path = "$env:Path;$entry" }
    }
}
