# Windows offline installer

The Windows offline installer workflow builds `MusicDL-Setup.exe` for x64 and ARM64. The installer selects the native payload and installs MusicDL, FFmpeg, ffprobe, yt-dlp, and Deno in the current user's managed MusicDL folder. Open a new terminal and run `musicdl` after setup. Installing from the saved EXE works offline.

The workflow produces test artifacts. The existing release workflow remains the publication path. Before adopting these artifacts in a stable release, verify the bundled media tool notices and corresponding sources, plus the checksums of the exact installers to be published.

## Verification

On the disposable GitHub runners, the first install runs with a temporary outbound firewall block. The test probes connectivity before and during the block, then removes the rule before moving on.

On clean Windows x64 and ARM64 machines, copy the workflow artifacts onto the machine, disconnect networking, and run the installer. Check that `musicdl doctor` reports all four tools from a new terminal. The fixture test uses a temporary profile and leaves the current user's PATH and MusicDL data alone.

```powershell
.\release\windows-smoke.ps1 -Artifacts <artifact-folder> -Target x86_64-pc-windows-msvc -FreshOnly
```

Use `aarch64-pc-windows-msvc` on ARM64.

The workflow also installs the checksum-verified v1.0.7 release and creates test settings, a download, and a playlist. It then builds a scratch copy of the v1.0.7 updater that uses a loopback release server, runs `musicdl update` against the candidate, and checks that the saved data matches.

Keep the per-architecture EXE and checksum assets available under their legacy names for existing updaters. Each fits the 256 MiB limit in v1.0.7. The universal EXE is the download to show users.
