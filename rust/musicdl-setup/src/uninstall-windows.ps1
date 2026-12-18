$ErrorActionPreference = 'Stop'
$tools = $env:MUSICDL_REMOVE_TOOLS
$launcher = $env:MUSICDL_REMOVE_COMMAND
$pending = Join-Path $tools 'uninstall.pending'

function Remove-InstallationItem($item) {
    # Never walk a junction or symlink into a different directory.
    if ($item.PSIsContainer -and !($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        Get-ChildItem -LiteralPath $item.FullName -Force | ForEach-Object { Remove-InstallationItem $_ }
    } elseif (!$item.PSIsContainer) {
        Remove-Item -LiteralPath $item.FullName -Force
        return
    }
    $item.Delete()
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
            Get-ChildItem -LiteralPath $tools -Force |
                Where-Object Name -ne 'uninstall.pending' |
                ForEach-Object { Remove-InstallationItem $_ }
            Remove-Item -LiteralPath $pending
            [IO.Directory]::Delete($tools)
            break
        } catch {
            if ($attempt -ge 15) { throw }
            Start-Sleep -Milliseconds 250
        }
    }
    Remove-Item -LiteralPath $launcher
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
