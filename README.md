# MusicDL

Download, organize, and play music from your terminal.

## Install

Run the command for your OS. It picks the latest stable build for your computer and sets up the required tools.

**macOS and Linux**

```sh
musicdl_install="$(curl -fsSL https://github.com/yklucz/MusicDL/releases/latest/download/install-release.sh)" && bash -c "$musicdl_install"
```

**Windows PowerShell**

```powershell
& ([scriptblock]::Create((Invoke-RestMethod 'https://github.com/yklucz/MusicDL/releases/latest/download/install-release.ps1')))
```

Supports Intel and Apple Silicon Macs, Linux x64 and ARM64 with glibc 2.35 or newer, and Windows x64 and ARM64. If FFmpeg is missing, setup asks before using a system package manager.

## Use

Open a new terminal and run `musicdl`. Paste a link, press **Enter** to preview it, and confirm the download. Download only audio you have permission to save.

Use **F3** to open the local Player and **F4** to change settings. Downloads default to `~/Music/MusicDL/Downloads`.

## Update or uninstall

Close MusicDL before running either command.

```sh
musicdl update
musicdl uninstall
```

Updates preserve your settings and downloads. Uninstall asks whether to delete your data.
