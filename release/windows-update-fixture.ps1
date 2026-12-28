[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Directory,
    [Parameter(Mandatory)][string]$Asset,
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][string]$Target
)

$ErrorActionPreference = 'Stop'
$assetPath = (Resolve-Path -LiteralPath $Asset).Path
$name = Split-Path -Leaf $assetPath
$ready = Join-Path $Directory 'port'
$job = Start-Job -ArgumentList $ready, $assetPath, $name, $Version -ScriptBlock {
    param($Ready, $Asset, $Name, $Version)
    $ErrorActionPreference = 'Stop'
    $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    try {
        $port = $listener.LocalEndpoint.Port
        [System.IO.File]::WriteAllText($Ready, [string]$port)
        $resource = "/releases/download/v$Version/$Name"
        for (;;) {
            $client = $listener.AcceptTcpClient()
            try {
                $client.ReceiveTimeout = 5000
                $stream = $client.GetStream()
                $reader = [System.IO.StreamReader]::new($stream, [Text.Encoding]::ASCII)
                $request = ($reader.ReadLine() -split ' ')
                while ($reader.ReadLine()) {}
                $status = '404 Not Found'
                $location = ''
                $file = $null
                if ($request[0] -eq 'HEAD' -and $request[1] -eq '/releases/latest') {
                    $status = '302 Found'
                    $location = "Location: http://127.0.0.1:$port/releases/tag/v$Version`r`n"
                } elseif ($request[0] -eq 'GET' -and $request[1] -in @($resource, "$resource.sha256")) {
                    $status = '200 OK'
                    $path = if ($request[1] -eq $resource) { $Asset } else { "$Asset.sha256" }
                    $file = [System.IO.File]::OpenRead($path)
                }
                $length = if ($file) { $file.Length } else { 0 }
                $head = [Text.Encoding]::ASCII.GetBytes("HTTP/1.1 $status`r`n${location}Content-Length: $length`r`nConnection: close`r`n`r`n")
                try {
                    $stream.Write($head, 0, $head.Length)
                    if ($file) { $file.CopyTo($stream) }
                } finally {
                    if ($file) { $file.Dispose() }
                }
            } finally {
                $client.Dispose()
            }
        }
    } finally {
        $listener.Stop()
    }
}

try {
    $deadline = [datetime]::UtcNow.AddSeconds(15)
    while (!(Test-Path -LiteralPath $ready) -and $job.State -ne 'Failed' -and [datetime]::UtcNow -lt $deadline) {
        Start-Sleep -Milliseconds 100
    }
    if (!(Test-Path -LiteralPath $ready)) { throw 'The loopback release fixture did not start.' }
    $port = [int](Get-Content -Raw -LiteralPath $ready)
    $origin = "http://127.0.0.1:$port"
    $tag = 'v1.0.7'
    if ((git rev-list -n 1 $tag) -ne 'd100f9603c024d0f95d5ec9108b2ea46af64cf5f' -or $LASTEXITCODE) {
        throw 'The published v1.0.7 source tag is required for this test.'
    }
    $tar = Join-Path $Directory 'v1.0.7.tar'
    $source = (New-Item -ItemType Directory -Path (Join-Path $Directory 'v1.0.7')).FullName
    git archive --format=tar --output=$tar $tag
    if ($LASTEXITCODE) { throw 'Could not archive the published source.' }
    tar -xf $tar -C $source
    if ($LASTEXITCODE) { throw 'Could not extract the published source.' }

    # Only the scratch copy accepts the loopback HTTP fixture. The release
    # executable still uses the public GitHub origin and HTTPS-only requests.
    $release = Join-Path $source 'rust/musicdl-setup/src/release.rs'
    $old = Get-Content -Raw -LiteralPath $release
    $old.Replace('https://github.com/yklucz/MusicDL/releases', "$origin/releases").Replace('.https_only(true)', '.https_only(false)') |
        Set-Content -LiteralPath $release
    $common = Join-Path $source 'rust/musicdl-setup/src/common.rs'
    $old = Get-Content -Raw -LiteralPath $common
    $old.Replace('!url.starts_with("https://")', "!url.starts_with(`"$origin/`")").Replace('.https_only(true)', '.https_only(false)') |
        Set-Content -LiteralPath $common

    $build = Join-Path $Directory 'target'
    cargo build --manifest-path (Join-Path $source 'Cargo.toml') --locked --release --target-dir $build --target $Target --bin musicdl | Out-Host
    if ($LASTEXITCODE) { throw 'Could not build the v1.0.7 loopback test client.' }
    [pscustomobject]@{ Job = $job; Client = (Join-Path $build "$Target/release/musicdl.exe") }
} catch {
    Remove-Job $job -Force
    throw
}
