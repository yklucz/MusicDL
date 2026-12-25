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

The installer supports Intel and Apple Silicon Macs, Linux on x64 and ARM64 with glibc 2.35 or newer, and Windows x64 and ARM64. Setup needs an internet connection. On Windows it uses WinGet if FFmpeg is missing.

## Use MusicDL

Run `musicdl`. Paste a YouTube, YouTube Music, or Spotify link, or enter a song title and artist. Press **Enter** to preview the result. For a playlist, choose all tracks or use **Space** to mark individual songs. With a video link that includes a playlist, MusicDL asks which one you want.

| Key | What it opens |
| --- | --- |
| **F1** | Downloads, progress, the queue, and recent activity |
| **F2** | Format, bitrate, EQ, and audio preview |
| **F3** | Your local library and player |
| **F4** | Settings tab and dependency checks |

In **Player**, browse the library beside the cover and lyrics. The bottom bar shows playback time, volume, and transport controls. Press **u** to expand or collapse **Up next**, and use **↑ / ↓** to browse the expanded queue.

In **Settings**, use the arrow keys to select a setting and **Enter** to edit it. Press **Enter** again to save or **Esc** to cancel.

To change how local tracks play one after another, open **F4 → Track transitions**.

- **Gapless** keeps one audio stream open between tracks and preserves silence in the recording.
- **Crossfade** overlaps the end of one track with the start of the next. **Crossfade duration** sets the overlap from 1 to 12 seconds and defaults to 5 seconds.
- **Smart** analyzes local audio and can shorten the fade to align steady beats at similar tempos. It uses a regular crossfade when the beat match is uncertain and joins tracks without overlap when too little audio is ready. It works offline.
- **Off** keeps ordinary playback.

Changes apply the next time you start playback or use a transport control that restarts the track.
You can also choose Smart with `musicdl config set trackTransition smart`.

Downloads go to `~/Music/MusicDL/Downloads` by default. Collections use folders named for the playlist or album. Spotify playlist folders start under `~/Music/MusicDL` with the default settings. Change the location or turn off playlist folders in **Settings**.

Spotify links use Spotify metadata to find matching audio on YouTube. MusicDL leaves the queue unchanged when it cannot verify the complete playlist. For a hand-picked track list, use `musicdl download 'SPOTIFY_PLAYLIST_URL' --spotify-track-list ./tracks.txt`. Write one `Artist - Title` per line, optionally adding ` | 3:20` for duration or ` | 3:20 | Album` for duration and album. Download only audio you have permission to save.

### Tune

Press **F2**, select **EQ preset**, and press **Enter** to choose a preset. Use the arrow keys to adjust the bands and **r** to reset them to Flat. Wider terminals show the EQ graph. New curves use 60 Hz, 150 Hz, 400 Hz, 1 kHz, 2.4 kHz, and 15 kHz. Saved five-band settings and queued downloads keep their original frequencies. To start a different layout, select **EQ layout** and press **Enter**. Switching layouts resets the current draft to Flat.

Press **o** for the original preview, **p** for the tuned preview, **a** to apply EQ to the Player, or **s** to save settings for future downloads. Press **e** to export a tuned copy of a selected track.

### Discord presence

Discord presence is optional. While you play music, the member-list status under your username uses the track artist, such as **AURORA**. The **Listening to MusicDL** profile card shows the track title, the artist, the playback timer, and cover art when available. If the track has no artist, the card omits the artist line and the member-list status uses MusicDL.

1. Create an application named **MusicDL** in the [Discord Developer Portal](https://discord.com/developers/applications).
2. Open **General Information** and copy the public **Application ID**.
3. In MusicDL, press **F4**, select **Discord Application ID**, paste the ID, and press **Enter** to save it. Leave **Discord presence** on to share tracks.
4. Open Discord Desktop, sign in, and enable activity sharing. Start a track in MusicDL’s **Player** tab.

The installer leaves the Application ID empty. MusicDL needs only the public ID for this feature. Turn **Discord presence** off under **F4** or clear the ID whenever you want to stop sharing. Tune previews stay private.

If you already use [Lanyard](https://github.com/Phineas/lanyard#rest-api), look for the Listening activity with your application ID under `data.activities`. Discord’s [activity sharing settings](https://support.discord.com/hc/en-us/articles/7931156448919-Activity-Sharing-on-Discord-FAQ) control who can see your presence there. Lanyard can expose the activity, including the application ID, for profiles it monitors.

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

MusicDL downloads the latest stable build from [GitHub Releases](https://github.com/yklucz/MusicDL/releases/latest). Your settings, downloads, library, and queue stay in place. If an older MusicDL version reports a GitHub API rate limit, run the one-command installer above to upgrade. If you previously built MusicDL from source, run the installation command above once to switch to release updates.

## Uninstall

Close any open MusicDL sessions. Run this on Windows, macOS, or Linux:

```sh
musicdl uninstall
```

MusicDL asks if you also want to delete your settings, queue, history, playlist records, and verified downloads. Confirm to delete them, or decline to remove the app and keep your data. In a noninteractive terminal, plain uninstall removes the app and keeps your data.

```sh
musicdl uninstall --purge
```

Use `--purge` when you want the uninstall to proceed only after you confirm data deletion. Declining or running it without an interactive terminal cancels the uninstall. Only unchanged audio with a matching download record is removed. Imported, edited, and untracked files, exported playlists, and system tools such as FFmpeg stay in place. On Windows, give the cleanup process a moment to finish after the command exits.
