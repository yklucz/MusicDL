# MusicDL

Download music from a terminal, organize it into folders, and play it back in MusicDL.

## Install

Run one command. MusicDL downloads the stable build for your computer and sets up its media tools. If FFmpeg is missing, the installer asks before using a system package manager.

**macOS or Linux**

```sh
musicdl_install="$(curl -fsSL https://github.com/yklucz/MusicDL/releases/latest/download/install-release.sh)" && bash -c "$musicdl_install"
```

Open a new terminal when installation finishes.

**Windows PowerShell**

```powershell
& ([scriptblock]::Create((Invoke-RestMethod 'https://github.com/yklucz/MusicDL/releases/latest/download/install-release.ps1')))
```

The installer supports Intel and Apple Silicon Macs, Linux on x64 and ARM64 with glibc 2.35 or newer, and Windows x64 and ARM64. Windows ARM64 needs native FFmpeg and ffprobe on PATH. Setup needs an internet connection.

## Use MusicDL

Run `musicdl`. Paste a YouTube, YouTube Music, or Spotify link, or enter a song title and artist. Press **Enter** to preview the result. For a playlist, choose all tracks or use **Space** to mark individual songs. With a video link that includes a playlist, MusicDL asks which one you want.

| Key | What it opens |
| --- | --- |
| **F1** | Downloads, progress, the queue, and recent activity |
| **F2** | Format, bitrate, EQ, and audio preview |
| **F3** | Your local library and player |
| **F4** | Settings and dependency checks |

Downloads go to `~/Music/MusicDL/Downloads` by default. Collections use folders named for the playlist or album. Spotify playlist folders start under `~/Music/MusicDL` with the default settings. Change the location or turn off playlist folders in **Settings**.

Spotify links use Spotify metadata to find matching audio on YouTube. MusicDL leaves the queue unchanged when it cannot verify the complete playlist. For a hand-picked track list, use `musicdl download 'SPOTIFY_PLAYLIST_URL' --spotify-track-list ./tracks.txt`. Write one `Artist - Title` per line, optionally adding ` | 3:20` for duration or ` | 3:20 | Album` for duration and album. Download only audio you have permission to save.

### Terminal shortcuts

```sh
musicdl download 'URL'       # Quote URLs with & or ?
musicdl search 'artist song'
musicdl queue                # See pending and active work
musicdl queue run            # Resume downloads in the terminal
musicdl history
musicdl doctor               # Check FFmpeg, yt-dlp, and other media tools
musicdl --help
```

## Update

When the dashboard shows a newer version, close MusicDL and run:

```sh
musicdl update
```

MusicDL downloads the latest stable build from [GitHub Releases](https://github.com/yklucz/MusicDL/releases/latest). Your settings, downloads, library, and queue stay in place. If you previously built MusicDL from source, run the installation command above once to switch to release updates.

To uninstall, close MusicDL and remove its command from `~/.local/bin` or `%USERPROFILE%\AppData\Local\MusicDL\bin`. The installed app and isolated tools are in `~/.local/share/musicdl` on macOS and Linux, or `%LOCALAPPDATA%\MusicDL\release` on Windows. You can remove that install directory separately. Keep your MusicDL settings and music folders to retain your data.
