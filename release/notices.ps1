param(
    [Parameter(Mandatory)][string]$Target,
    [Parameter(Mandatory)][string]$Archive,
    [string]$MediaNotices
)

$ErrorActionPreference = 'Stop'
$stage = Join-Path ([IO.Path]::GetTempPath()) ('musicdl-notices-' + [guid]::NewGuid())
New-Item -ItemType Directory -Path $stage | Out-Null
try {
    $metadata = cargo metadata --locked --format-version 1 --filter-platform $Target | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'Could not read locked dependency metadata.' }
    $packages = @{}
    foreach ($package in $metadata.packages) { $packages[$package.id] = $package }
    $nodes = @{}
    foreach ($node in $metadata.resolve.nodes) { $nodes[$node.id] = $node }
    $root = $metadata.packages | Where-Object { $_.name -eq 'musicdl' -and !$_.source }
    $pending = [Collections.Generic.Stack[string]]::new()
    $pending.Push($root.id)
    $seen = [Collections.Generic.HashSet[string]]::new()
    $manifest = while ($pending.Count) {
        $id = $pending.Pop()
        if (!$seen.Add($id)) { continue }
        foreach ($dependency in $nodes[$id].deps) {
            if ($dependency.dep_kinds | Where-Object { $_.kind -ne 'dev' }) { $pending.Push($dependency.pkg) }
        }
        $package = $packages[$id]
        if (!$package.source) { continue }
        $name = "$($package.name)-$($package.version)"
        "$name`t$($package.license)`t$($package.source)"
        $rootDirectory = Split-Path -Parent $package.manifest_path
        $files = @(Get-ChildItem -LiteralPath $rootDirectory -File | Where-Object {
            $_.Name -match '^(license|licence|copying|copyright|notice|unlicense)'
        })
        if ($package.license_file) {
            $files += Get-Item -LiteralPath (Join-Path $rootDirectory $package.license_file)
        }
        if ($files.Count) {
            $destination = Join-Path $stage $name
            New-Item -ItemType Directory -Path $destination | Out-Null
            foreach ($file in ($files | Sort-Object FullName -Unique)) {
                Copy-Item -LiteralPath $file.FullName -Destination $destination
            }
        }
    }
    $manifest | Sort-Object | Set-Content (Join-Path $stage 'DEPENDENCIES.tsv')
    Copy-Item LICENSE $stage
    if ($MediaNotices) {
        Copy-Item -LiteralPath $MediaNotices -Destination (Join-Path $stage 'Media tools') -Recurse
    }
    Compress-Archive -Path "$stage/*" -DestinationPath $Archive
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force
}
