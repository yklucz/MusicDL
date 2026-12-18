$ErrorActionPreference = 'Stop'
$tools = $env:MUSICDL_REMOVE_TOOLS
$launcher = $env:MUSICDL_REMOVE_COMMAND
$pending = Join-Path $tools 'uninstall.pending'

function Remove-InstallationItem([string]$path) {
    $attributes = [IO.File]::GetAttributes($path)
    # Never walk a junction or symlink into a different directory.
    if ($attributes -band [IO.FileAttributes]::Directory) {
        if (!($attributes -band [IO.FileAttributes]::ReparsePoint)) {
            foreach ($child in [IO.Directory]::EnumerateFileSystemEntries($path)) {
                Remove-InstallationItem $child
            }
        }
        [IO.Directory]::Delete($path)
    } else {
        if (($attributes -band [IO.FileAttributes]::ReadOnly) -and !($attributes -band [IO.FileAttributes]::ReparsePoint)) {
            [IO.File]::SetAttributes($path, ($attributes -band (-bnot [IO.FileAttributes]::ReadOnly)))
        }
        [IO.File]::Delete($path)
    }
}

try {
    $app = Get-Process -Id ([int]$env:MUSICDL_REMOVE_PID) -ErrorAction SilentlyContinue
    if ($app -and !$app.WaitForExit(15000)) { throw 'MusicDL did not exit in time.' }
    if ((Get-FileHash -LiteralPath $launcher -Algorithm SHA256).Hash -ne $env:MUSICDL_REMOVE_COMMAND_HASH) {
        throw 'The launcher changed after uninstall started.'
    }
    # The batch launcher may still be returning from the old executable.
    for ($attempt = 0; ; $attempt++) {
        try {
            foreach ($child in [IO.Directory]::EnumerateFileSystemEntries($tools)) {
                if ($child -ne $pending) { Remove-InstallationItem $child }
            }
            [IO.File]::Delete($pending)
            [IO.Directory]::Delete($tools)
            break
        } catch {
            if ($attempt -ge 15) { throw }
            Start-Sleep -Milliseconds 250
        }
    }
    [IO.File]::Delete($launcher)
    $root = Get-Item -LiteralPath (Split-Path -Parent $tools)
    if (!(Get-ChildItem -LiteralPath $root.FullName -Force)) { $root.Delete() }
    $bin = Split-Path -Parent $launcher
    if ($env:MUSICDL_REMOVE_PATH -eq '1' -and !(Get-ChildItem -LiteralPath $bin -Force)) {
        $path = [Environment]::GetEnvironmentVariable('Path', 'User')
        $remaining = @($path -split ';' | Where-Object { $_.Trim().TrimEnd('\') -ine $bin.TrimEnd('\') })
        [Environment]::SetEnvironmentVariable('Path', ($remaining -join ';'), 'User')
    }
    Write-Output 'MusicDL was uninstalled.'
} catch {
    Remove-Item -LiteralPath $pending -ErrorAction SilentlyContinue
    Write-Error "MusicDL could not finish uninstalling. $_"
    exit 1
}
