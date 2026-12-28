[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('x86_64-pc-windows-msvc', 'aarch64-pc-windows-msvc')]
    [string]$Target,
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$Output
)

$ErrorActionPreference = 'Stop'
$version = '2026.12.06'
$denoVersion = '2.9.8'
$ffmpegTag = 'autobuild-2026-12-27-12-42'
$ffmpegVersion = 'n8.1.4-49-gaa9f7a5289'
$pins = @{
    'x86_64-pc-windows-msvc' = @{
        FfmpegArch = 'win64'
        FfmpegHash = 'aa0866a71d5569ad691dd35e5cbd1bf593ac4426309e103c37f980ecb066818c'
        Ytdlp = 'yt-dlp_win.zip'
        YtdlpExe = 'yt-dlp.exe'
        YtdlpHash = 'f5b1b60670e58b85079603c2c86e4a55ca71f50247061322ed7eec193dd65ea5'
        DenoHash = 'cba84b26e0df5ae7f74fc66b86a95b866872a86292ebd84fa1e959927edd93bf'
    }
    'aarch64-pc-windows-msvc' = @{
        FfmpegArch = 'winarm64'
        FfmpegHash = 'ad764ae5d8fe82678ce495fe7d858bb9243a82d0f6e0d5120ce0bab040a926c6'
        Ytdlp = 'yt-dlp_win_arm64.zip'
        YtdlpExe = 'yt-dlp_arm64.exe'
        YtdlpHash = 'ff524d2f4765d60ad5c34b09516bbfcd33a9870b698649c12b22af56e2fbc117'
        DenoHash = 'b413b92b735b50c198e8fe3b85af1aa50e29d5f72e229aab701d132286e14cef'
    }
}[$Target]

function Get-VerifiedFile([string]$Url, [string]$Hash, [string]$Destination) {
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 240 -Uri $Url -OutFile $Destination
    if ((Get-FileHash -LiteralPath $Destination -Algorithm SHA256).Hash -ne $Hash) {
        throw "Checksum mismatch for $Url"
    }
}

$stage = Join-Path ([IO.Path]::GetTempPath()) ('musicdl-payload-' + [guid]::NewGuid())
$mediaNotices = Join-Path $stage 'notices'
New-Item -ItemType Directory -Path $stage, $mediaNotices | Out-Null
try {
    $bin = Join-Path $Output 'tools'
    New-Item -ItemType Directory -Path $Output, $bin | Out-Null
    Copy-Item -LiteralPath $Binary -Destination (Join-Path $Output 'musicdl.exe')

    $ffmpegName = "ffmpeg-$ffmpegVersion-$($pins.FfmpegArch)-lgpl-shared-8.1"
    $ffmpegUrl = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/$ffmpegTag/$ffmpegName.zip"
    $ffmpegZip = Join-Path $stage 'ffmpeg.zip'
    Get-VerifiedFile $ffmpegUrl $pins.FfmpegHash $ffmpegZip
    Expand-Archive -LiteralPath $ffmpegZip -DestinationPath $stage
    $ffmpegRoot = Join-Path $stage $ffmpegName
    Get-ChildItem -LiteralPath (Join-Path $ffmpegRoot 'bin') -File |
        Where-Object { $_.Name -match '^(ffmpeg|ffprobe)\.exe$|^(avcodec|avdevice|avfilter|avformat|avutil|swresample|swscale)-\d+\.dll$' } |
        Copy-Item -Destination $bin
    Copy-Item -LiteralPath (Join-Path $ffmpegRoot 'LICENSE.txt') -Destination (Join-Path $mediaNotices 'FFmpeg-LICENSE.txt')
    $buildConfig = & (Join-Path $bin 'ffmpeg.exe') -buildconf 2>&1
    if ($LASTEXITCODE) { throw 'The native FFmpeg bundle could not run.' }
    $buildConfig | Set-Content -LiteralPath (Join-Path $mediaNotices 'FFmpeg-build-configuration.txt')
    & (Join-Path $bin 'ffprobe.exe') -version
    if ($LASTEXITCODE) { throw 'The native ffprobe bundle could not run.' }

    $downloaderUrl = "https://github.com/yt-dlp/yt-dlp/releases/download/$version/$($pins.Ytdlp)"
    $downloaderZip = Join-Path $stage 'yt-dlp.zip'
    Get-VerifiedFile $downloaderUrl $pins.YtdlpHash $downloaderZip
    $downloaderDir = Join-Path $stage 'yt-dlp'
    Expand-Archive -LiteralPath $downloaderZip -DestinationPath $downloaderDir
    Copy-Item -LiteralPath (Join-Path $downloaderDir $pins.YtdlpExe) -Destination (Join-Path $bin 'yt-dlp.exe')
    Copy-Item -LiteralPath (Join-Path $downloaderDir '_internal') -Destination $bin -Recurse
    Copy-Item -LiteralPath (Join-Path $downloaderDir '_internal/THIRD_PARTY_LICENSES.txt') -Destination $mediaNotices
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 60 -Uri "https://raw.githubusercontent.com/yt-dlp/yt-dlp/$version/LICENSE" `
        -OutFile (Join-Path $mediaNotices 'yt-dlp-LICENSE')

    $denoUrl = "https://github.com/denoland/deno/releases/download/v$denoVersion/deno-$Target.zip"
    $denoZip = Join-Path $stage 'deno.zip'
    Get-VerifiedFile $denoUrl $pins.DenoHash $denoZip
    $denoDir = Join-Path $stage 'deno'
    Expand-Archive -LiteralPath $denoZip -DestinationPath $denoDir
    $deno = Join-Path $bin 'deno.exe'
    Copy-Item -LiteralPath (Join-Path $denoDir 'deno.exe') -Destination $deno
    & $deno --version
    if ($LASTEXITCODE) { throw 'The native Deno bundle could not run.' }
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 60 -Uri "https://raw.githubusercontent.com/denoland/deno/v$denoVersion/LICENSE.md" `
        -OutFile (Join-Path $mediaNotices 'deno-license.md')

    @"
Windows payload for $Target

FFmpeg LGPL shared build
Binary: $ffmpegUrl
SHA-256: $($pins.FfmpegHash)
Source revision: https://github.com/FFmpeg/FFmpeg/tree/aa9f7a5289
Build recipes and dependency sources: https://github.com/FFmpeg-Builds/FFmpeg-Builds/tree/$ffmpegTag

yt-dlp unpackaged executable and bundled runtime
Binary: $downloaderUrl
SHA-256: $($pins.YtdlpHash)
Source and build recipes: https://github.com/yt-dlp/yt-dlp/tree/$version
The unpackaged build includes Python, EJS, and GPLv3+ components. See the bundled licenses.

Deno
Binary: $denoUrl
SHA-256: $($pins.DenoHash)
Source and build recipes: https://github.com/denoland/deno/tree/v$denoVersion
Pinned Deno dependencies: https://github.com/denoland/deno/blob/v$denoVersion/Cargo.lock
"@ | Set-Content -LiteralPath (Join-Path $mediaNotices 'SOURCES.txt')
    & "$PSScriptRoot/notices.ps1" $Target (Join-Path $Output 'third-party-notices.zip') -MediaNotices $mediaNotices
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force
}
