//! Executable discovery shared by doctor, the provider, and audio processing.
use musicdl_core::{settings::bundled_tool, types::Tools};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct ProviderRuntime {
    pub tools: Tools,
    pub deno: String,
    pub path_prepend: Vec<PathBuf>,
}

pub(crate) fn bundled_tools(tools: Tools) -> Tools {
    launcher_tools(
        bundled_tools_from(tools, std::env::current_exe().ok().as_deref()),
        std::env::var_os("MUSICDL_MANAGED_YTDLP").as_deref(),
    )
}

fn launcher_tools(mut tools: Tools, downloader: Option<&OsStr>) -> Tools {
    if tools.ytdlp == "yt-dlp"
        && let Some(downloader) = downloader.filter(|path| Path::new(path).is_absolute())
    {
        tools.ytdlp = downloader.to_string_lossy().into_owned();
    }
    tools
}

fn bundled_tools_from(mut tools: Tools, executable: Option<&Path>) -> Tools {
    if let Some(executable) = executable {
        for (command, default) in [
            (&mut tools.ytdlp, "yt-dlp"),
            (&mut tools.ffmpeg, "ffmpeg"),
            (&mut tools.ffprobe, "ffprobe"),
        ] {
            if command == default
                && let Some(path) = bundled_tool(executable, default)
            {
                *command = path.to_string_lossy().into_owned();
            }
        }
    }
    tools
}

fn absolute(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn qualified(command: &OsStr) -> bool {
    Path::new(command).components().count() > 1 || Path::new(command).is_absolute()
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    path.metadata()
        .is_ok_and(|info| info.is_file() && info.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(path: &Path) -> bool {
    path.is_file()
}

fn on_path(command: &OsStr, path: Option<&OsStr>, cwd: &Path) -> Option<PathBuf> {
    let mut names = vec![command.to_os_string()];
    if cfg!(windows) && Path::new(command).extension().is_none() {
        let mut name = command.to_os_string();
        name.push(".exe");
        names.push(name);
    }
    path.into_iter()
        .flat_map(std::env::split_paths)
        .flat_map(|directory| {
            let directory = absolute(&directory, cwd);
            names.iter().map(move |name| directory.join(name))
        })
        .find(|candidate| executable(candidate))
}

fn command_path(command: &OsStr, path: Option<&OsStr>, cwd: &Path) -> Option<PathBuf> {
    if qualified(command) {
        Some(absolute(Path::new(command), cwd))
    } else {
        on_path(command, path, cwd)
    }
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

impl ProviderRuntime {
    pub fn discover(tools: &Tools) -> Self {
        let tools = bundled_tools(tools.clone());
        Self::discover_from(
            &tools,
            std::env::var_os("MUSICDL_DENO").as_deref(),
            std::env::current_exe().ok().as_deref(),
            std::env::var_os("PATH").as_deref(),
            &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        )
    }

    fn discover_from(
        tools: &Tools,
        override_command: Option<&OsStr>,
        exe: Option<&Path>,
        path: Option<&OsStr>,
        cwd: &Path,
    ) -> Self {
        let name = if cfg!(windows) { "deno.exe" } else { "deno" };
        let tools = bundled_tools_from(tools.clone(), exe);
        let configured: Vec<_> = [&tools.ytdlp, &tools.ffmpeg, &tools.ffprobe]
            .into_iter()
            .filter_map(|command| command_path(OsStr::new(command), path, cwd))
            .filter_map(|command| command.parent().map(Path::to_path_buf))
            .collect();
        let mut candidates = Vec::new();
        // Explicitly configured providers may ship a sibling runtime.
        if let Some(command) = command_path(OsStr::new(&tools.ytdlp), path, cwd)
            && let Some(directory) = command.parent()
        {
            candidates.push(directory.join(name));
        }
        if let Some(bundled) = exe.and_then(|exe| bundled_tool(exe, "deno")) {
            candidates.push(bundled);
        }
        // Both direct binaries and library callers can find the stable managed
        // layout through configured tool ancestors; no launcher is required.
        for directory in configured
            .iter()
            .map(PathBuf::as_path)
            .chain(exe.and_then(Path::parent))
        {
            for parent in directory.ancestors() {
                candidates.push(parent.join(".tools").join("deno").join(name));
            }
        }
        let deno = if let Some(command) = override_command.filter(|value| !value.is_empty()) {
            // An explicit invalid override must fail visibly, not pick another tool.
            command_path(command, path, cwd)
                .map(|value| value.into_os_string())
                .unwrap_or_else(|| command.to_os_string())
        } else {
            candidates
                .into_iter()
                .find(|candidate| candidate.is_file())
                .or_else(|| on_path(OsStr::new(name), path, cwd))
                .map(|value| value.into_os_string())
                .unwrap_or_else(|| name.into())
        };
        let mut path_prepend = Vec::new();
        if qualified(&deno)
            && let Some(directory) = Path::new(&deno).parent()
        {
            push_unique(&mut path_prepend, directory.to_path_buf());
        }
        for directory in configured {
            push_unique(&mut path_prepend, directory);
        }
        Self {
            tools,
            deno: deno.to_string_lossy().into_owned(),
            path_prepend,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn own_executable(path: &Path) {
        fs::create_dir_all(path.parent().expect("parent")).expect("directories");
        fs::write(path, b"owned discovery fixture").expect("fixture");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("mode");
        }
    }

    #[test]
    fn executable_requires_a_regular_file_and_unix_execute_permission() {
        let temp = tempfile::tempdir().expect("isolated profile");
        let file = temp
            .path()
            .join(format!("tool{}", std::env::consts::EXE_SUFFIX));
        assert!(!executable(temp.path()));
        assert!(!executable(&file));

        own_executable(&file);
        assert!(executable(&file));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).expect("mode");
            assert!(!executable(&file));
        }
    }

    #[test]
    fn relocated_bundle_supplies_defaults_without_overriding_custom_commands() {
        let temp = tempfile::tempdir().expect("isolated profile");
        let original = temp.path().join("MusicDL");
        let moved = temp.path().join("MusicDL Bài hát user's folder");
        let filename = |name: &str| {
            if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.into()
            }
        };
        let bundled = |name| moved.join("tools").join(filename(name));
        let inherited = temp.path().join("inherited");
        for name in ["yt-dlp", "ffmpeg", "ffprobe", "deno"] {
            own_executable(&original.join("tools").join(filename(name)));
            own_executable(&inherited.join(filename(name)));
        }
        fs::rename(original, &moved).expect("move the package");
        let path = std::env::join_paths([&inherited]).expect("PATH");
        let exe = moved.join(filename("musicdl"));
        let defaults = Tools::default();
        let runtime =
            ProviderRuntime::discover_from(&defaults, None, Some(&exe), Some(&path), temp.path());
        assert_eq!(runtime.tools.ytdlp, bundled("yt-dlp").to_string_lossy());
        assert_eq!(runtime.tools.ffmpeg, bundled("ffmpeg").to_string_lossy());
        assert_eq!(runtime.tools.ffprobe, bundled("ffprobe").to_string_lossy());
        assert_eq!(runtime.deno, bundled("deno").to_string_lossy());
        assert_eq!(runtime.path_prepend, [moved.join("tools")]);

        let tools = Tools {
            ytdlp: "./custom downloader".into(),
            ffmpeg: "custom ffmpeg".into(),
            ..defaults
        };
        let deno = temp.path().join(filename("custom deno"));
        let runtime = ProviderRuntime::discover_from(
            &tools,
            Some(deno.as_os_str()),
            Some(&exe),
            Some(&path),
            temp.path(),
        );
        assert_eq!(runtime.tools.ytdlp, tools.ytdlp);
        assert_eq!(runtime.tools.ffmpeg, tools.ffmpeg);
        assert_eq!(runtime.tools.ffprobe, bundled("ffprobe").to_string_lossy());
        assert_eq!(runtime.deno, deno.to_string_lossy());
    }

    #[test]
    fn managed_discovery_follows_configured_tools_and_precedes_inherited_path() {
        let temp = tempfile::tempdir().expect("isolated profile");
        let root = temp.path().join("Bài hát user's install");
        let provider = root.join(".tools/spotdl/bin/yt-dlp");
        let name = if cfg!(windows) { "deno.exe" } else { "deno" };
        let managed = root.join(".tools/deno").join(name);
        let inherited = temp.path().join("inherited");
        own_executable(&managed);
        own_executable(&inherited.join(name));
        let tools = Tools {
            ytdlp: provider.to_string_lossy().into_owned(),
            ..Tools::default()
        };
        let path = std::env::join_paths([&inherited]).expect("PATH");
        let discovered = ProviderRuntime::discover_from(
            &tools,
            None,
            Some(&temp.path().join("elsewhere/musicdl")),
            Some(&path),
            temp.path(),
        );
        assert_eq!(Path::new(&discovered.deno), managed);
        assert_eq!(discovered.path_prepend[0], managed.parent().unwrap());
        assert!(
            discovered
                .path_prepend
                .contains(&provider.parent().unwrap().to_path_buf())
        );
        let sibling = provider.parent().unwrap().join(name);
        own_executable(&sibling);
        let selected = ProviderRuntime::discover_from(&tools, None, None, Some(&path), temp.path());
        assert_eq!(Path::new(&selected.deno), sibling);
        let missing = root.join("missing runtime");
        let selected = ProviderRuntime::discover_from(
            &tools,
            Some(missing.as_os_str()),
            None,
            Some(&path),
            temp.path(),
        );
        assert_eq!(selected.deno, missing.to_string_lossy());
    }

    #[test]
    fn executable_ancestors_relative_configuration_and_path_fallback_are_stable() {
        let temp = tempfile::tempdir().expect("isolated profile");
        let name = if cfg!(windows) { "deno.exe" } else { "deno" };
        let deno = temp.path().join(".tools/deno").join(name);
        own_executable(&deno);
        let selected = ProviderRuntime::discover_from(
            &Tools::default(),
            None,
            Some(&temp.path().join("bin/musicdl")),
            None,
            temp.path(),
        );
        assert_eq!(Path::new(&selected.deno), deno);
        let tools = Tools {
            ytdlp: ".tools/spotdl/bin/yt-dlp".into(),
            ..Tools::default()
        };
        let selected = ProviderRuntime::discover_from(&tools, None, None, None, temp.path());
        assert_eq!(Path::new(&selected.deno), deno);
        fs::remove_file(&deno).expect("remove owned fixture");
        let path = std::env::join_paths([deno.parent().unwrap()]).expect("PATH");
        own_executable(&deno);
        let selected = ProviderRuntime::discover_from(
            &Tools::default(),
            None,
            None,
            Some(&path),
            &temp.path().join("elsewhere"),
        );
        assert_eq!(Path::new(&selected.deno), deno);
    }
}
#[test]
fn launcher_downloader_overrides_only_the_default() {
    let temp = tempfile::tempdir().expect("isolated profile");
    let managed = temp.path().join("yt-dlp");
    let tools = launcher_tools(Tools::default(), Some(managed.as_os_str()));
    assert_eq!(tools.ytdlp, managed.to_string_lossy());
    let custom = Tools {
        ytdlp: "custom yt-dlp".into(),
        ..Tools::default()
    };
    let tools = launcher_tools(custom, Some(managed.as_os_str()));
    assert_eq!(tools.ytdlp, "custom yt-dlp");
}
