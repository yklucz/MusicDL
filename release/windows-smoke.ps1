[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Artifacts,
    [Parameter(Mandatory)]
    [ValidateSet('x86_64-pc-windows-msvc', 'aarch64-pc-windows-msvc')]
    [string]$Target,
    [switch]$FreshOnly,
    [switch]$BlockNetwork,
    [switch]$ReplayUpdate
)

$ErrorActionPreference = 'Stop'
$Artifacts = (Resolve-Path -LiteralPath $Artifacts).Path
$setup = Join-Path $Artifacts 'MusicDL-Setup.exe'
$stage = Join-Path ([IO.Path]::GetTempPath()) ('MusicDL clean ' + [guid]::NewGuid())
$systemPath = "$env:SystemRoot\System32;$env:SystemRoot\System32\WindowsPowerShell\v1.0"
$variables = @('Path', 'LOCALAPPDATA', 'MUSICDL_HOME', 'MUSICDL_BIN_DIR', 'MUSICDL_SKIP_PATH',
    'MUSICDL_DENO', 'MUSICDL_MANAGED_YTDLP', 'HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY', 'NO_PROXY')
$before = @{}
foreach ($key in $variables) { $before[$key] = [Environment]::GetEnvironmentVariable($key, 'Process') }

function Assert-Checksum([string]$File, [string]$Checksum) {
    $expected = (Get-Content -Raw -LiteralPath $Checksum).Trim()
    if ($expected -notmatch '^[a-f0-9]{64}$' -or $expected -ne (Get-FileHash -Algorithm SHA256 -LiteralPath $File).Hash) {
        throw "Checksum verification failed for $File."
    }
}

function Invoke-Checked([string]$Program, [string[]]$Options) {
    $output = & $Program @Options
    if ($LASTEXITCODE -ne 0) { throw "$Program $Options exited $LASTEXITCODE. $output" }
    $output
}

function Set-TestProfile([string]$Name) {
    $location = Join-Path $stage $Name
    $env:LOCALAPPDATA = Join-Path $location 'Local'
    $env:MUSICDL_BIN_DIR = Join-Path $location 'bin'
    $env:MUSICDL_HOME = Join-Path $location 'profile'
    $env:MUSICDL_SKIP_PATH = '1'
    Remove-Item Env:MUSICDL_DENO, Env:MUSICDL_MANAGED_YTDLP -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path $env:LOCALAPPDATA, $env:MUSICDL_HOME | Out-Null
    Join-Path $env:MUSICDL_BIN_DIR 'musicdl.cmd'
}

function Set-OfflineEnvironment {
    $env:Path = $systemPath
    $env:HTTP_PROXY = 'http://127.0.0.1:1'
    $env:HTTPS_PROXY = $env:HTTP_PROXY
    $env:ALL_PROXY = $env:HTTP_PROXY
    Remove-Item Env:NO_PROXY -ErrorAction SilentlyContinue
}

function Restore-NetworkEnvironment {
    foreach ($key in @('HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY', 'NO_PROXY')) {
        [Environment]::SetEnvironmentVariable($key, $before[$key], 'Process')
    }
}

function Test-OutboundTcp([Net.IPAddress]$Address) {
    $connection = [Net.Sockets.TcpClient]::new()
    try {
        $attempt = $connection.ConnectAsync($Address, 443)
        return ($attempt.Wait(3000) -and $connection.Connected)
    } catch [AggregateException] {
        return $false
    } finally {
        $connection.Dispose()
    }
}

function Invoke-FreshInstall {
    if (!$BlockNetwork) {
        Invoke-Checked $setup @('setup', '--release', '--no-system') | Write-Host
        return
    }
    if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
        throw 'Use the firewall check on a disposable GitHub-hosted runner.'
    }
    $address = [Net.Dns]::GetHostAddresses('github.com') |
        Where-Object AddressFamily -EQ InterNetwork | Select-Object -First 1
    if (!$address -or !(Test-OutboundTcp $address)) { throw 'Could not establish that outbound TCP works before the offline test.' }

    $rule = 'MusicDL offline setup ' + [guid]::NewGuid()
    $stdout = Join-Path $stage 'offline-setup.log'
    $stderr = Join-Path $stage 'offline-setup-errors.log'
    try {
        New-NetFirewallRule -Name $rule -DisplayName $rule -Direction Outbound -Action Block | Out-Null
        if (Test-OutboundTcp $address) { throw 'The firewall did not block outbound TCP.' }
        Write-Host 'Windows Firewall blocked outbound TCP before fresh setup.'
        $start = @{
            FilePath = $setup
            ArgumentList = @('setup', '--release', '--no-system')
            RedirectStandardOutput = $stdout
            RedirectStandardError = $stderr
            PassThru = $true
        }
        $process = Start-Process @start
        if (!$process.WaitForExit(90000)) {
            Stop-Process -InputObject $process -ErrorAction SilentlyContinue
            throw 'Fresh offline setup exceeded 90 seconds.'
        }
        $exitCode = $process.ExitCode
    } finally {
        Remove-NetFirewallRule -Name $rule -ErrorAction SilentlyContinue
    }
    Get-Content -LiteralPath $stdout, $stderr | Write-Host
    if ($exitCode -ne 0) { throw "Fresh offline setup exited $exitCode." }
    if (!(Test-OutboundTcp $address)) { throw 'Outbound TCP did not recover after removing the test rule.' }
}

function Test-InstalledTools([string]$Launcher, [string]$Version) {
    if ((Invoke-Checked $Launcher @('--version')) -ne $Version) { throw "Expected MusicDL $Version." }
    $installed = Join-Path $env:LOCALAPPDATA "MusicDL/release/.tools/musicdl/bundles/$Version"
    $tools = Join-Path $installed 'tools'
    foreach ($name in @('ffmpeg', 'ffprobe', 'yt-dlp', 'deno')) {
        if (!(Test-Path -LiteralPath (Join-Path $tools "$name.exe") -PathType Leaf)) {
            throw "The installer omitted $name."
        }
    }
    $doctor = (Invoke-Checked $Launcher @('doctor')) -join "`n"
    $arch = $Target.Split('-')[0]
    if (!$doctor.Contains("windows/$arch")) { throw "The launcher did not start native Windows $arch. $doctor" }
    foreach ($tool in @('ytdlp', 'ffmpeg', 'ffprobe', 'deno')) {
        if (!$doctor.Contains("$($tool):")) { throw "Doctor omitted $tool. $doctor" }
    }
    Write-Host $doctor
    $tools
}

New-Item -ItemType Directory -Path $stage | Out-Null
$fixture = $null
try {
    Assert-Checksum $setup "$setup.sha256"
    $version = Invoke-Checked $setup @('--version')
    if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'The installer did not report a version.' }
    $fresh = Set-TestProfile 'Fresh install'
    Set-OfflineEnvironment
    foreach ($name in @('ffmpeg', 'ffprobe', 'yt-dlp', 'deno', 'uv', 'python', 'winget', 'choco')) {
        if (Get-Command $name -CommandType Application -ErrorAction SilentlyContinue) {
            throw "$name must be absent from PATH during the offline install test."
        }
    }
    Invoke-FreshInstall
    $tools = Test-InstalledTools $fresh $version
    $pointer = Join-Path $env:LOCALAPPDATA 'MusicDL/release/.tools/musicdl/current'
    $savedPointer = [IO.File]::ReadAllBytes($pointer)
    try {
        [IO.File]::WriteAllText($pointer, "1..0.8`r`n$version`r`n")
        & $fresh --version | Out-Null
        if ($LASTEXITCODE -eq 0) { throw 'The launcher accepted an invalid release pointer.' }
    } finally {
        [IO.File]::WriteAllBytes($pointer, $savedPointer)
    }
    Invoke-Checked $setup @('setup', '--release', '--no-system') | Write-Host
    Test-InstalledTools $fresh $version | Out-Null
    $inputDir = New-Item -ItemType Directory -Path (Join-Path $stage 'Local audio')
    $wav = Join-Path $inputDir.FullName 'Offline fixture.wav'
    $converted = Join-Path $stage 'Converted audio'
    Invoke-Checked (Join-Path $tools 'ffmpeg.exe') @('-v', 'error', '-f', 'lavfi', '-i', 'anullsrc=r=48000:cl=mono', '-t', '1', $wav) | Out-Null
    Invoke-Checked $fresh @('library', 'import', $inputDir.FullName) | Out-Null
    $track = (((Invoke-Checked $fresh @('library', '--json')) -join "`n") | ConvertFrom-Json)[0]
    $conversion = ((Invoke-Checked $fresh @('library', 'convert', $track.id, '--format', 'mp3', '--output', $converted)) -join "`n") | ConvertFrom-Json
    $mp3 = $conversion.path
    $codec = Invoke-Checked (Join-Path $tools 'ffprobe.exe') @('-v', 'error', '-show_entries', 'stream=codec_name', '-of', 'default=nw=1:nk=1', $mp3)
    if ($codec -ne 'mp3') { throw "Expected the bundled tools to convert the local fixture to MP3." }
    Write-Host 'Fresh setup, repeat setup, doctor, and local MP3 conversion passed.'
    if ($FreshOnly) { return }

    Restore-NetworkEnvironment
    $legacy = Set-TestProfile 'Upgrade from published 1.0.7'
    $env:Path = "$tools;$systemPath"
    $name = "musicdl-$Target.exe"
    $old = Join-Path $stage 'published-v1.0.7.exe'
    $url = "https://github.com/yklucz/MusicDL/releases/download/v1.0.7/$name"
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -Uri "$url.sha256" -OutFile "$old.sha256"
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -Uri $url -OutFile $old
    Assert-Checksum $old "$old.sha256"
    Invoke-Checked $old @('setup', '--release', '--no-system') | Write-Host
    if ((Invoke-Checked $legacy @('--version')) -ne '1.0.7') { throw 'The published baseline was not installed.' }

    $downloads = (New-Item -ItemType Directory -Path (Join-Path $stage 'Saved downloads')).FullName
    $saved = Join-Path $downloads 'Saved fixture.mp3'
    Copy-Item -LiteralPath $mp3 -Destination $saved
    Invoke-Checked $legacy @('config', 'set', 'downloadsDir', $downloads) | Out-Null
    Invoke-Checked $legacy @('config', 'set', 'concurrency', '2') | Out-Null
    Invoke-Checked $legacy @('library', 'import', $downloads) | Out-Null
    $track = (((Invoke-Checked $legacy @('library', '--json')) -join "`n") | ConvertFrom-Json)[0]
    $playlist = ((Invoke-Checked $legacy @('playlists', 'create', 'Saved order')) -join "`n") | ConvertFrom-Json
    Invoke-Checked $legacy @('playlists', 'add', $playlist.id, $track.id) | Out-Null
    $entries = (Invoke-Checked $legacy @('playlists', 'show', $playlist.id)) -join "`n"
    $config = Join-Path $env:MUSICDL_HOME 'config.json'
    $settingsHash = (Get-FileHash -LiteralPath $config).Hash
    $audioHash = (Get-FileHash -LiteralPath $saved).Hash

    $compatibilityAsset = Join-Path $Artifacts $name
    if ((Get-Item -LiteralPath $compatibilityAsset).Length -gt 256MB) { throw 'Installer exceeds the old updater limit.' }
    $candidate = Join-Path $stage 'musicdl.exe'
    Copy-Item -LiteralPath $compatibilityAsset -Destination $candidate
    Assert-Checksum $candidate "$compatibilityAsset.sha256"
    if ((Invoke-Checked $candidate @('--version')) -ne $version) { throw 'The update reports the wrong version.' }
    if ($ReplayUpdate) {
        $env:Path = $before['Path']
        $fixtureDir = (New-Item -ItemType Directory -Path (Join-Path $stage 'Release fixture')).FullName
        $fixture = & "$PSScriptRoot/windows-update-fixture.ps1" -Directory $fixtureDir -Asset $compatibilityAsset -Version $version -Target $Target
        $installedOld = Join-Path $env:LOCALAPPDATA 'MusicDL/release/.tools/musicdl/bin/musicdl-1.0.7.exe'
        Copy-Item -LiteralPath $fixture.Client -Destination $installedOld -Force
        Set-OfflineEnvironment
        $env:NO_PROXY = '127.0.0.1'
        $updateOutput = (Invoke-Checked $legacy @('update')) -join "`n"
        if (!$updateOutput.Contains("Updated to MusicDL $version.")) { throw "Unexpected updater output. $updateOutput" }
        Write-Host $updateOutput
    } else {
        # Exercise the unchanged legacy install arguments with the candidate.
        Set-OfflineEnvironment
        Invoke-Checked $candidate @('setup', '--release', '--no-system') | Write-Host
    }
    Test-InstalledTools $legacy $version | Out-Null
    if ((Get-FileHash -LiteralPath $config).Hash -ne $settingsHash -or
        (Get-FileHash -LiteralPath $saved).Hash -ne $audioHash -or
        ((Invoke-Checked $legacy @('playlists', 'show', $playlist.id)) -join "`n") -ne $entries) {
        throw 'The upgrade changed the saved settings, download, or playlist.'
    }
    $path = if ($ReplayUpdate) { 'loopback update' } else { 'update handoff' }
    Write-Host "Published v1.0.7 to $version $path passed. Settings, download, and playlist match."
} finally {
    if ($fixture) { Remove-Job $fixture.Job -Force }
    foreach ($key in $variables) { [Environment]::SetEnvironmentVariable($key, $before[$key], 'Process') }
    Remove-Item -LiteralPath $stage -Recurse -Force
}
