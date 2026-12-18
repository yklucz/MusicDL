[CmdletBinding()]
param([switch]$Check, [switch]$DryRun, [switch]$NoSystem, [Alias('h')][switch]$Help)
$ErrorActionPreference = 'Stop'
try {
    if ($Help) {
        Write-Output 'MusicDL installer: .\install.ps1 [-Check | -DryRun] [-NoSystem]'
        Write-Output 'Check and DryRun verify an existing build and media tools. NoSystem refuses system package changes.'
        exit 0
    }
    $musicdlRoot = (Resolve-Path -LiteralPath $PSScriptRoot).Path
    $musicdlArch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    $musicdlTarget = switch ($musicdlArch) {
        'ARM64' { 'aarch64-pc-windows-msvc' }
        'AMD64' { 'x86_64-pc-windows-msvc' }
        default { throw "MusicDL needs native ARM64 or x64 Windows. Detected $musicdlArch." }
    }
    $musicdlBuild = Join-Path $musicdlRoot "target\$musicdlTarget\release\musicdl.exe"
    $musicdlArgs = @('setup', '--root', $musicdlRoot)
    if ($Check) { $musicdlArgs += '--check' }
    if ($DryRun) { $musicdlArgs += '--dry-run' }
    if ($NoSystem) { $musicdlArgs += '--no-system' }
    if ($Check -or $DryRun) {
        foreach ($musicdlBinary in @($musicdlBuild, (Join-Path $musicdlRoot 'target\release\musicdl.exe'), (Join-Path $musicdlRoot '.tools\musicdl\bin\musicdl.exe'))) {
            if (Test-Path -LiteralPath $musicdlBinary -PathType Leaf) {
                & $musicdlBinary @musicdlArgs
                exit $LASTEXITCODE
            }
        }
        throw 'A native MusicDL build is missing. Run .\install.ps1 first.'
    }
    function Test-MusicDLRust {
        $musicdlRustc = Get-Command rustc -CommandType Application -ErrorAction SilentlyContinue
        if (!$musicdlRustc -or !(Get-Command cargo -CommandType Application -ErrorAction SilentlyContinue)) { return $false }
        $musicdlVersion = (& $musicdlRustc.Source -vV) -join "`n"
        if ($LASTEXITCODE -ne 0 -or $musicdlVersion -notmatch '(?m)^release: (\d+\.\d+\.\d+)') { return $false }
        return ([version]$Matches[1] -ge [version]'1.97.0') -and $musicdlVersion.Contains("host: $musicdlTarget")
    }
    $musicdlPreviousPath = $env:Path
    $musicdlPreviousCargo = $env:CARGO_HOME
    $musicdlPreviousRustup = $env:RUSTUP_HOME
    try {
        if (!(Test-MusicDLRust)) {
            $musicdlCargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
            $env:Path = "$musicdlCargoBin;$env:Path"
        }
        if (!(Test-MusicDLRust)) {
            $env:CARGO_HOME = Join-Path $musicdlRoot '.tools\cargo'
            $env:RUSTUP_HOME = Join-Path $musicdlRoot '.tools\rustup'
            $env:Path = "$(Join-Path $env:CARGO_HOME 'bin');$env:Path"
            if (!(Test-MusicDLRust)) {
                if ([Console]::IsInputRedirected) { throw 'Run setup interactively to provision Rust, or provide native Rust 1.97+.' }
                $musicdlAnswer = Read-Host 'Install the official Rust toolchain into this checkout under .tools? [y/N]'
                if ($musicdlAnswer -notmatch '^(y|yes)$') { throw 'Rust setup declined.' }
                $musicdlStage = Join-Path ([IO.Path]::GetTempPath()) ('musicdl-rustup-' + [guid]::NewGuid())
                New-Item -ItemType Directory -Path $musicdlStage | Out-Null
                try {
                    $musicdlUrl = "https://static.rust-lang.org/rustup/dist/$musicdlTarget/rustup-init.exe"
                    $musicdlFile = Join-Path $musicdlStage 'rustup-init.exe'
                    $musicdlDigest = Join-Path $musicdlStage 'sha256'
                    Invoke-WebRequest -UseBasicParsing -Uri "$musicdlUrl.sha256" -OutFile $musicdlDigest
                    Invoke-WebRequest -UseBasicParsing -Uri $musicdlUrl -OutFile $musicdlFile
                    $musicdlExpected = ((Get-Content -LiteralPath $musicdlDigest -Raw).Trim() -split '\s+')[0]
                    if ($musicdlExpected -notmatch '^[0-9a-fA-F]{64}$' -or (Get-FileHash -LiteralPath $musicdlFile -Algorithm SHA256).Hash -ne $musicdlExpected) { throw 'Rustup checksum verification failed.' }
                    & $musicdlFile -y --no-modify-path --profile minimal --default-host $musicdlTarget --default-toolchain stable
                    if ($LASTEXITCODE -ne 0 -or !(Test-MusicDLRust)) { throw 'Rustup could not install a compatible native Rust toolchain.' }
                } finally { Remove-Item -LiteralPath $musicdlStage -Recurse -Force }
            }
        }
        Write-Output "Building MusicDL for $musicdlTarget"
        & cargo build --locked --release --manifest-path (Join-Path $musicdlRoot 'Cargo.toml') -p musicdl --target $musicdlTarget --target-dir (Join-Path $musicdlRoot 'target')
        if ($LASTEXITCODE -ne 0) { throw 'Build failed. Check the output and the native MSVC C++ build tools and Windows SDK.' }
        & $musicdlBuild @musicdlArgs
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } finally {
        $env:Path = $musicdlPreviousPath
        $env:CARGO_HOME = $musicdlPreviousCargo
        $env:RUSTUP_HOME = $musicdlPreviousRustup
    }
    if (!$env:MUSICDL_SKIP_PATH) {
        $musicdlBin = if ($env:MUSICDL_BIN_DIR) { $env:MUSICDL_BIN_DIR } else { Join-Path $env:USERPROFILE 'AppData\Local\MusicDL\bin' }
        if (@($env:Path -split ';') -inotcontains $musicdlBin) { $env:Path = "$musicdlBin;$env:Path" }
    }
    exit 0
} catch {
    Write-Error -ErrorAction Continue "MusicDL setup failed: $_"
    exit 1
}
