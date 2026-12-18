# MusicDL

A keyboard-driven music downloader and independent music library manager written in Rust. Paste a song or collection URL, or search by title and artist, in the same input.

MusicDL uses the official yt-dlp subprocess, FFmpeg/ffprobe, an async persistent queue, and SQLite. Download only content you are authorized to save. Providers' access restrictions apply.

## Install

### Install from source

Download or clone [this repository](https://github.com/yklucz/MusicDL), open its folder in a terminal, then run one installer command:

macOS or Linux:

```sh
bash ./install.sh
```

Native Windows PowerShell:

```powershell
.\install.ps1
```

The installers build MusicDL for the detected OS and CPU with **Rust 1.97 or newer** and the Cargo lockfile. If needed, they offer to install official Rustup into the checkout. They check **FFmpeg and ffprobe** and provision **uv**, **Python 3.13**, **yt-dlp 2026.12.06**, and **Deno 2.9.8 or newer** as needed. Python runs the official download tools in an isolated environment. Deno runs yt-dlp's official YouTube challenge solver. The installers register the native command, configure your user PATH, and run doctor with a temporary profile. Existing application settings, downloads and library state are retained.

After setup, open a new terminal and run:

```sh
musicdl
```

On zsh, the installer adds this alias to its managed shell profile block. Open a new shell to load it, or run it once in the current shell.

```zsh
alias musicdl='noglob musicdl'
```

The alias lets you paste a URL containing `?`. Quote a URL containing `&` or escape each `&` as `\&` because zsh treats it as a control operator.

The Windows wrapper refreshes the current PowerShell session. Keep the checkout in place so the launcher can find the native binary and tools under `.tools/`. The installer refuses to replace an unrelated launcher. `MUSICDL_BIN_DIR` selects a custom command directory. The default is `~/.local/bin` on macOS and Linux or `%LOCALAPPDATA%\MusicDL\bin` on Windows.

System package commands are displayed and require confirmation. On macOS, missing FFmpeg is installed through Homebrew; if needed, the installer offers the official Homebrew bootstrap separately for approval. Windows x64 uses winget's FFmpeg package. Supported Linux package managers are offered with explicit consent. The installer never changes PowerShell execution policy or security settings. If your policy blocks a downloaded script, review it and follow your organization's policy; setup reports the limitation.

Prerequisites and limits:

- Internet access and a writable checkout and home directory. The Bash bootstrap uses curl, awk and a SHA-256 verifier when Rust is missing. Windows uses native PowerShell.
- Apple Silicon and Intel macOS require Apple Command Line Tools. FFmpeg availability depends on the OS and Homebrew version. [Homebrew requirements](https://docs.brew.sh/Installation).
- Linux supports glibc x64 and ARM64. Source builds need a native C compiler and linker for bundled SQLite, plus `pkg-config` and the ALSA development package for playback (`libasound2-dev` on Ubuntu and Debian or `alsa-lib-devel` on Fedora).
- Windows x64 and ARM64 require the native MSVC C++ build tools and Windows SDK. Windows ARM64 needs native FFmpeg and ffprobe on PATH because automatic winget setup targets x64. Tool packages must be available for the native architecture.
- Project-local Rust and media tool setup uses your own account. System package changes require confirmation and may prompt for privileges.

Read-only dependency verification and a setup mode that refuses system changes:

```sh
bash ./install.sh --check
bash ./install.sh --no-system
```

```powershell
.\install.ps1 -Check
.\install.ps1 -NoSystem
```

`--dry-run` / `-DryRun` performs the same read-only checks; missing prerequisites produce a failure, not an installation success. `--no-system` still permits isolated project downloads. If installation fails, read the reported command, correct the missing prerequisite and rerun: setup is idempotent. No partial attempt is reported as successful. `musicdl doctor` shows tool versions, CLI options and required audio encoders. Custom executable settings remain supported.

If compilation fails, check the native linker prerequisites above. If doctor reports a missing encoder, install an FFmpeg build that includes it or set the executable paths in MusicDL's settings. `MUSICDL_SKIP_PATH=1` leaves your shell or Windows user PATH untouched.

### Updating and uninstalling

Close MusicDL before updating so an older queue worker cannot run newer jobs. Unfinished jobs remain persistent. Use a normal fast-forward update, then rerun the installer:

```sh
git pull --ff-only
bash ./install.sh
```

On Windows, use `.\install.ps1` after pulling. Local changes that prevent a fast-forward should be reviewed before updating. Rerunning retains settings and existing music; pinned tools and the application build are refreshed.

To uninstall, close MusicDL, remove only its managed launcher from the installation summary, remove the `MusicDL PATH` block from your shell profile (or its bin entry from Windows User PATH), and optionally remove the checkout and its isolated `.tools` directory. Keep application data and `~/Music/MusicDL` if you want to retain downloads, playlists, queue and history. Shared system packages such as FFmpeg/Homebrew are not automatically removed.

## One input, safe selection

| Input                                    | Behavior                                                                           |
| ---------------------------------------- | ---------------------------------------------------------------------------------- |
| YouTube video                            | Resolve provider metadata and download one track.                                  |
| YouTube playlist                         | Preview title, creator, count and contents; choose all, checked tracks, or cancel. |
| Video with `v` and `list` context        | Ask **this song only** (default), entire playlist, checked songs, or cancel.       |
| YouTube Music song with playlist context | Same explicit choice.                                                              |
| YouTube Music album/playlist             | Preview the resolved collection and choose tracks.                                 |
| Spotify track                            | Read public metadata in Rust, then download one YouTube match.                    |
| Spotify album/playlist                   | Preview and select tracks before enqueueing individual Spotify track URLs.         |
| Other HTTP(S) URL                        | Let yt-dlp metadata determine whether it is a track or collection.                 |
| Song title and artist                    | Search YouTube; select the results to download.                                    |

MusicDL reads Spotify catalog metadata in Rust and uses yt-dlp to search YouTube only after a track is approved. It compares the title, artist and duration, skips unlikely matches, and writes Spotify’s release tags and artwork when available. YouTube supplies the audio. If a track has no reliable match, the queue reports it instead of downloading the first result.

Set `MUSICDL_LYRICS=1` to look up exact-release plain lyrics from [LRCLIB](https://lrclib.net/docs) after downloading an approved Spotify track. This optional lookup sends the song, artist, album and duration to LRCLIB. Missing lyrics leave the track playable with its other tags.

Paste several URLs separated by spaces or newlines. Mixed pasted prose and URLs is rejected. Queued items are always individual tracks, and every yt-dlp download explicitly uses `--no-playlist` with isolated configuration. Unavailable entries are excluded and counted. Collections too large for the bounded metadata output produce a clear error rather than silently selecting a partial set.

Spotify metadata loading shows elapsed time and an animated activity indicator while the provider is silent. Playlist page counts appear as pages arrive. **Esc cancels metadata retrieval**. The metadata operation times out after four minutes and reports sanitized recent provider activity. Audio enters the queue after collection selection and any batch confirmation finish.

MusicDL reads publicly accessible Spotify tracks, albums and playlists. For a paged playlist it checks the playlist revision, entry count and offsets before offering the selection. The preview keeps every source position and counts unavailable entries. The queue keeps the first occurrence of a repeated recording and writes the approved jobs in one transaction. Missing optional metadata is left unset. Use `--edit-metadata` to correct display tags before downloading.

Spotify playlist URLs use the public playlist page for its entry count and the public embed when the page previews only part of the list. MusicDL checks the playlist identity and overlapping rows, then reads the remaining track details from public track pages in source order. This uses no Spotify credentials. For a truncated or inconsistent list, MusicDL reports how many entries it could verify and leaves the queue unchanged. [Spotify Embeds](https://developer.spotify.com/business/documentation/embeds/tutorials/creating-an-embed).

For a public playlist with a truncated preview, supply a UTF-8 file with one public Spotify track link per line in the order shown by Spotify. Include every position, including repeated tracks. MusicDL checks the live count, compares the positions Spotify exposes in its public preview, then resolves each track link. Use a current, complete list from the Spotify client because the file supplies the order beyond the preview. Missing links, mismatched preview rows, and unverified track metadata stop the request before it can add jobs. Spotify entries explicitly marked unavailable keep their source positions in the count.

For an explicit selection, supply UTF-8 text with one track per line. Blank lines and lines beginning with `#` are ignored. Use either text rows or Spotify track links in a file.

```text
# Tracks I selected
Example Artist - First Song
Example Artist - Second Song | 3:42
Example Artist - Third Song | 3:20 | Album Name
```

Use `Artist - Title |  | Album Name` to supply an album when the duration is unknown. Surround the field separators with spaces. Pipes inside the album name are preserved. An album field must contain a name. Rows without an album leave the album tag unset.

The text format uses the file name for the collection title and reads no Spotify metadata. The playlist URL keeps the selection associated with its source folder. A malformed row reports its line number before any jobs are added. MusicDL reports how many entries lack a duration and matches those entries by title and artist. The file's row count represents the supplied selection and may be smaller than the online playlist.

```sh
musicdl resolve 'SPOTIFY_PLAYLIST_URL' --spotify-track-list ./tracks.txt
musicdl download 'SPOTIFY_PLAYLIST_URL' --spotify-track-list ./tracks.txt --playlist
```

Direct CLI examples (quote URLs containing `&`):

```sh
musicdl 'https://www.youtube.com/watch?v=VIDEO_ID'
musicdl download 'https://music.youtube.com/watch?v=VIDEO_ID&list=PLAYLIST_ID'
musicdl download 'https://www.youtube.com/watch?v=VIDEO_ID&list=PLAYLIST_ID' --single
musicdl download 'https://www.youtube.com/playlist?list=PLAYLIST_ID' --playlist --yes
musicdl download 'PLAYLIST_URL' --playlist --local-playlist 'Road trip'
musicdl download 'SPOTIFY_PLAYLIST_URL' --yes --out ~/Music/Imports
musicdl download 'URL_1' 'URL_2' --queue-only
musicdl resolve 'URL'       # Metadata only
musicdl search 'artist song title'
musicdl search 'artist song title' --download
```

`--single` and `--playlist` are mutually exclusive explicit overrides. A mixed video-plus-playlist link in a noninteractive shell **always requires one of them**; `--yes` alone does not decide its scope. `--single` rejects collection-only URLs. Noninteractive collections require `--playlist` or `--yes`. Batches of **20 or more** selected tracks require confirmation; `--yes` explicitly approves that count. Collection requests skip duplicates already in that destination and copy compatible audio from other folders. Standalone requests retain global duplicate skipping. Existing filenames cause a visible failure and are never replaced.

## Terminal controls

| Workspace | Controls |
| --- | --- |
| **F1 Downloads** | Paste a URL or query and press Enter. Tab moves between the input, active jobs, queue and recent activity. Use Up/Down to select, `c` to cancel, `r` to retry in the queue and Enter for details. |
| **F2 Tune** | Press Enter on Track to choose audio. Tab or Up/Down selects a field. Left/Right adjusts it. Use `s` to save for downloads, `o` for the original preview, `p` for the tuned preview, `a` for Player EQ, `e` to export and `x` to cancel export. |
| **F3 Player** | Enter plays a selected track or opens a selected playlist. Use `/` to search, `i` to import, `d` for track details and `t` to tune the selected track. Tab reaches playlists and playback controls. Use `m` to manage playlists. |
| **F4 Settings** | Open settings and dependency checks. |
| **Prompts** | Up/Down selects, Space toggles a track, `a` toggles all, Enter confirms and Esc cancels. |

Shift+Tab moves focus backward within the workspace. Ctrl+C exits MusicDL.

Downloads keeps the input, selections, transfer status, queue and recent history together. The graph shows the last 60 seconds of combined download speed, with gaps where yt-dlp has no recent measurement. Active jobs show progress, speed and ETA as the provider reports them. Spotify jobs show when MusicDL is matching a track. Downloads continue while you use Tune or Player. Exiting stops child processes and leaves unfinished jobs recoverable on relaunch. Keep MusicDL open to run downloads.

```sh
musicdl queue
musicdl queue run
musicdl queue cancel JOB_ID
musicdl queue retry JOB_ID
musicdl history
```

One queue worker owns a state directory at a time. Other CLI invocations can inspect or add to its queue and request cancellation. SQLite persists attempts and exponential retry delays. Original source files and intermediate output live in private per-job staging directories; successful jobs remove them. A content hash plus codec/duration journal recovers the interval between exclusive file publication and database completion. Completed audio is never removed by queue cancellation or cleanup.

`musicdl history` displays human-readable dates in UTC.

## Automatic playlist and album folders

Collection folders are enabled by default. Spotify, YouTube and YouTube Music playlists and albums use their provider title, including when only a subset of songs is selected:

```text
Downloads/
├── NEWWAVE/
│   ├── Track A - Artist.mp3
│   └── Track B - Artist.mp3
├── Chill Music/
│   └── Track C - Artist.opus
└── Standalone Song - Artist.mp3
```

Choosing **this song only** for a video with playlist context keeps the standalone destination. Selecting one or several tracks through the playlist chooser keeps the collection folder. Collection folders take precedence over the Artist/Album structure; standalone downloads retain the configured structure and filename template.

Folder names preserve Unicode and remove unsafe filename characters. Each provider collection has a stored identity and folder reservation. The first available title is used; unrelated same-name collections, case-equivalent names and existing unowned directories receive an identity suffix such as `Chill Music [a1b2c3d4]`. The same collection keeps its reserved folder if its online title later changes. Queued jobs retain their original folder across restarts and settings changes. Older queued jobs retain their original standalone behavior.

New Spotify playlist folders go under `~/Music/MusicDL` by default. MusicDL uses a custom `downloadsDir` when configured and reuses existing collection reservations. `--out <directory>` sets a root for that submission. Spotify playlist folders contain `musicdl-manifest.json` with completed files, match confidence, and skipped tracks. Reruns check completed entries against their audio file hashes when the library index has no matching entry. MusicDL runs up to three Spotify jobs at once within the configured queue limit.

Tracks requested in several collections appear in each requested folder. Compatible indexed audio is copied without re-encoding, preserving its embedded tags and artwork and leaving the original intact. Simultaneous requests for the same recording wait for the first download and reuse its completed audio. MusicDL preserves existing audio and adds a bitrate suffix when a requested output collides with an existing filename. Optional `--local-playlist` exports an M3U8 inside each collection folder using relative references to its copies; no playlist file is overwritten.

For flat downloads, use Settings → Playlist folders, or:

```sh
musicdl config set playlistFolders false
musicdl config set playlistFolders true   # Enable folders for future collection requests
```

Disabling collection folders restores global duplicate skipping and the existing `structure` behavior. It does not move existing files or change destinations already stored in the queue.

## Audio and metadata

- **MP3** defaults to **320 kb/s** with ID3v2.3, Unicode tags and embedded cover art. Choose Auto in Tune for the original LAME VBR `-q:a 2` behavior. Compatible MP3 streams can be copied when the requested settings permit it.
- **M4A** copies AAC/ALAC when possible; other codecs use AAC at 256 kb/s.
- **Opus** copies Opus when possible; other codecs use Opus VBR at 160 kb/s. Cover art uses the standard picture metadata block.
- **FLAC** prefers lossless formats and probes the downloaded audio. Lossy sources are rejected. Converting lossy audio to FLAC does not restore quality; Spotify/YouTube matching is not offered as lossless.
- **Original** preserves the audio codec, remuxing AAC/Opus/Vorbis to compatible audio containers. A container that FFmpeg cannot safely remux/tag fails visibly.

The highest available audio source is requested. No source bitrate guarantee is made: free provider availability governs what the tools can obtain. Source codec and bitrate appear when metadata supplies them; `library inspect` probes the actual file. Title, artist, album, album artist, release date, track/disc number, genre and ISRC are applied when reliable provider values exist. Artwork retrieval failure does not discard otherwise valid audio; the queue displays the warning. Artwork is normalized to a bounded JPEG for compatibility. Metadata is not inferred from unreliable genre guesses.

Default filename: **`Song Title - Artist.mp3`**. Allowed template fields: `{title}`, `{artist}`, `{album}`, `{track}`, `{id}`. Directory separators and traversal are rejected; field values preserve Unicode while removing unsafe filename and terminal characters.

### Tune and export

Tune applies a five-band equalizer and an output format and bitrate to a separate copy of an indexed track. Choose Flat, Bass Boost, Vocals or Treble as a starting point and adjust each band from −12 dB to +12 dB. Use `o` and `p` to compare up to 20 seconds of the original and tuned audio. Tune shows the measured source and exported bitrates when available. A higher target bitrate cannot recover detail lost in the source. FLAC export requires lossless input.

Press `s` in Tune to save the format, bitrate and EQ in MusicDL’s configuration. New jobs keep those settings through restarts and retries. The initial download profile is MP3 at 320 kb/s with Flat EQ. `--format` overrides the saved format for one submission.

Press `e` to choose a destination. The default is `~/Music/MusicDL/Exports`. MusicDL keeps the original and picks an available filename for the copy. Tuned exports retain their provenance when you move or re-import them, so the download queue can distinguish them from source recordings. Press `a` to use the EQ in Player for this session. Export format and bitrate apply to the copy.

### Play local music

Open **Player** with F3. Browse indexed tracks or open a local playlist to play it in order. The Now Playing view shows the title, artist, embedded artwork, playback position and what is next. Ghostty can render cover images, and other terminals have a character-based cover and a music note for tracks without art.

Use Space to play or pause, `[` and `]` for the previous and next track, Left/Right to seek five seconds, `-` and `+` for volume, and `s` to stop. Playback continues in Downloads and Tune. Starting a Tune preview pauses your track at its current position. Return to Player and press Space to resume it.

Player checks for a local `.lrc` file, then looks up lyrics by title, artist, album and duration through LRCLIB. It caches synced lyrics as `<audio filename>.lrc` and plain lyrics as `<audio filename>.lyrics.txt` when the folder is writable. The current line follows the played audio frames through pause and seek. Use Page Up and Page Down to scroll plain lyrics. [LRCLIB API](https://lrclib.net/docs).

## Library

Default directories are independent of every player:

- Downloads: `~/Music/MusicDL/Downloads`
- Library: `~/Music/MusicDL/Library`

Downloaded files are indexed where they were saved. Import indexes existing files **without editing or moving them**. Add as many library roots as desired. Scans are explicit, symlinks are skipped, and content hashes identify identical files. No duplicate is deleted automatically.

```sh
musicdl config set libraryDirs '["~/Music/MusicDL/Library", "~/Music/Other"]'
musicdl library import ~/Music/Existing
musicdl library import ./album --copy
musicdl library scan
musicdl library 'artist name'
musicdl library inspect TRACK_ID
musicdl library duplicates
musicdl library missing
musicdl library edit TRACK_ID --title 'Correct title' --artist 'Correct artist'
musicdl library edit TRACK_ID --album 'Correct album' --write-tags
musicdl library organize ~/Music/Organized --structure artist-album
musicdl library organize ~/Music/Organized --structure artist-album --apply
musicdl library export ./library-index.json
musicdl export ./music-copy
```

Index edits affect the index. `--write-tags` previews the file update and asks for confirmation before writing tags and retaining a `.musicdl-backup-*` file. Organization displays the source and destination before applying changes interactively or with `--apply`. Folder exports copy files and retain embedded art, refuse existing files, and report conflicting names. Inspect the destination before retrying an interrupted device export. JSON exports are index manifests. Audio import accepts files and directories.

The migration preserves existing CLI option collisions involving `library convert --format`, `export --playlist NAME`, and `--yes` for export, playlist deletion and tag writes. Use interactive confirmation for CLI export, playlist deletion and tag writes.

## Playlists

Playlists reference indexed audio rather than duplicating it. Entry order is persistent; duplicate memberships are ignored. M3U and UTF-8 M3U8 imports support local relative/absolute paths and report missing or rejected remote entries. Exports default to relative paths and never replace an existing playlist file.

```sh
musicdl playlists create Favorites
musicdl playlists add Favorites TRACK_ID_1 TRACK_ID_2
musicdl playlists show Favorites
musicdl playlists remove Favorites TRACK_ID_1
musicdl playlists reorder Favorites TRACK_ID_2 TRACK_ID_3
musicdl playlists rename Favorites 'Night music'
musicdl playlists import ./old.m3u8 --name Imported
musicdl playlists export Imported ./imported.m3u8
musicdl playlists export Imported ./absolute.m3u8 --absolute
musicdl playlists delete Imported
```

An online collection can create a local ordered M3U8 with `--local-playlist [name]`. This request survives restarts, and the local playlist references completed tracks and already-indexed duplicates. Failed/unavailable tracks are omitted and reported. No second audio copy is created.

## Optional Canary3DS export

Canary3DS is an adapter, not a dependency of the library or downloader. To use an existing library such as `~/Documents/Canary-MP3-Test`, explicitly import it first. Nothing in that directory is edited automatically.

```sh
musicdl library import ~/Documents/Canary-MP3-Test
musicdl export /Volumes/SDCARD --device canary3ds
# Review the copy plan and confirm interactively.
```

Supply the **mounted SD card root**, not a literal `sdmc:` host path. MP3 copies go to `Music/MusicDL/`; playlists go to `3ds/Canary/Playlists/`, using `sdmc:/Music/MusicDL/...` references. Existing embedded artwork is preserved. Non-MP3 tracks are rejected; request MP3 downloads or convert copies first. Physical Canary playback and device-specific artwork limits still need validation on the device. No firmware, device files or existing library are modified by setup.

## Settings and storage

```sh
musicdl config
musicdl config path
musicdl config set format opus
musicdl config set theme amber       # aurora | amber | mono
musicdl config set concurrency 3
musicdl config set structure artist-album
musicdl config set filenameTemplate '{track} - {title} - {artist}'
```

Settings are validated and written atomically. macOS uses `~/Library/Application Support/MusicDL`, Linux follows XDG config/state directories, and Windows uses `%APPDATA%\MusicDL`. These contain `config.json`, the SQLite index/history/queue, staging and the worker ownership database. `MUSICDL_HOME` isolates configuration/state for tests or another profile; it does not redirect audio directories. See [config.example.json](config.example.json). Tool/URL-policy changes take effect after restarting. Local/private network URLs are disabled unless `allowLocalUrls` is explicitly enabled for trusted sources.

With `allowLocalUrls` disabled, MusicDL checks resolved destinations for yt-dlp and artwork requests, including new connections after redirects. The HTTP(S) guard connects directly to public addresses. Public mode supports HTTP-based formats handled by yt-dlp's native downloader. Media that needs a networked FFmpeg fallback, such as some live streams, reports an error in public mode. [yt-dlp network options](https://github.com/yt-dlp/yt-dlp#network-options).

Commands are executed as argument arrays without a shell. Downloaders' implicit configuration and external exec hooks are disabled for yt-dlp. Subprocess output and artwork are bounded; credentials/cookies and unrecognized URL query parameters are redacted from errors/JSON logging. No cookies, passwords or tokens are requested by MusicDL. Database and configuration files use private permissions where the platform supports them.

Use `musicdl doctor` to check your installed media tools.
