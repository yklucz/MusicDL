use crate::common::{
    Context, atomic_write, fail, lexical, ps_quote, sh_quote, suffix, text, valid_path,
};
use musicdl_core::error::Result;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const BEGIN: &str = "# >>> MusicDL PATH >>>";
const END: &str = "# <<< MusicDL PATH <<<";

fn command_path(context: &Context) -> PathBuf {
    context.bin.join(if context.platform == "windows" {
        "musicdl.cmd"
    } else {
        "musicdl"
    })
}

fn marker(context: &Context) -> Result<String> {
    let comment = if context.platform == "windows" {
        "rem"
    } else {
        "#"
    };
    Ok(format!(
        "{comment} MusicDL managed launcher {}",
        serde_json::to_string(text(&context.options.root)?)?
    ))
}

pub(crate) fn uninstall_launcher(context: &Context) -> Result<PathBuf> {
    let path = command_path(context);
    let expected = marker(context)?;
    if !read_owned_file(&path)?.is_some_and(|content| content.lines().any(|line| line == expected))
        || read_owned_file(&context.managed().join("owner.json"))? != Some(owner(context)?)
    {
        return Err(fail(
            "Cannot verify ownership of the MusicDL release and launcher.",
        ));
    }
    Ok(path)
}

fn owns_previous_checkout(context: &Context, content: &str) -> bool {
    if context.release.is_none() {
        return false;
    }
    let comment = if context.platform == "windows" {
        "rem"
    } else {
        "#"
    };
    let marker = format!("{comment} MusicDL managed launcher ");
    let Some(root) = content
        .lines()
        .find_map(|line| line.strip_prefix(&marker))
        .and_then(|value| serde_json::from_str::<PathBuf>(value).ok())
        .filter(|root| root.is_absolute())
    else {
        return false;
    };
    let owner = read_owned_file(&root.join(".tools/musicdl/owner.json"));
    owner.ok().flatten().is_some_and(|actual| {
        owner_at(&root).is_ok_and(|expected| actual == expected)
            && root.join("rust/app/Cargo.toml").is_file()
    })
}

fn read_owned_file(file: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(file) {
        Ok(metadata)
            if metadata.is_file()
                && !metadata.file_type().is_symlink()
                && metadata.len() <= 1024 * 1024 =>
        {
            Ok(Some(fs::read_to_string(file)?))
        }
        Ok(_) => Err(fail(format!(
            "Expected a regular managed file at {}",
            file.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn preflight(context: &Context) -> Result<()> {
    let command = command_path(context);
    match fs::symlink_metadata(&command) {
        Ok(metadata) => {
            let legacy = context.options.root.join("bin/musicdl.mjs");
            let owned = if metadata.file_type().is_symlink() {
                let linked = fs::read_link(&command)?;
                lexical(&context.bin.join(linked)) == legacy
            } else if let Some(content) = read_owned_file(&command)? {
                let expected = marker(context)?;
                content.lines().any(|line| line == expected)
                    || owns_previous_checkout(context, &content)
                    || context.platform == "windows"
                        && content == format!("@echo off\r\nnode \"{}\" %*\r\n", text(&legacy)?)
            } else {
                false
            };
            if !owned {
                return Err(fail(format!(
                    "Refusing unrelated launcher at {}",
                    command.display()
                )));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let managed = context.managed();
    match fs::symlink_metadata(&managed) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            let expected = owner(context)?;
            if read_owned_file(&managed.join("owner.json"))?.as_deref() != Some(expected.as_str()) {
                return Err(fail(format!(
                    "Refusing an unowned installation directory at {}",
                    managed.display()
                )));
            }
        }
        Ok(_) => {
            return Err(fail(format!(
                "Refusing an unowned installation path at {}",
                managed.display()
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if let Some(release) = &context.release
        && let Some(installed) = read_owned_file(&managed.join("current"))?
    {
        let installed = semver::Version::parse(installed.trim())
            .map_err(|_| fail("The MusicDL release pointer is invalid."))?;
        if installed > *release {
            return Err(fail("A newer MusicDL release is already installed."));
        }
    }
    let _ = posix_profiles(context)?;
    Ok(())
}

fn owner(context: &Context) -> Result<String> {
    owner_at(&context.options.root)
}

fn owner_at(root: &Path) -> Result<String> {
    Ok(serde_json::to_string(&serde_json::json!({"schema": 1, "root": text(root)?}))? + "\n")
}

pub(crate) fn release_binary(root: &Path, version: &semver::Version) -> PathBuf {
    root.join(".tools/musicdl/bin")
        .join(suffix(&format!("musicdl-{version}")))
}

pub(crate) fn prepare(context: &Context) -> Result<()> {
    preflight(context)?;
    let managed = context.managed();
    if !managed.exists() {
        fs::create_dir(&managed)?;
        let owner_file = managed.join("owner.json");
        if let Err(error) = atomic_write(&owner_file, owner(context)?.as_bytes(), 0o600) {
            let _ = fs::remove_dir(&managed);
            return Err(error);
        }
    }
    Ok(())
}

pub fn install(context: &Context, source: &Path, media_bin: &Path) -> Result<PathBuf> {
    prepare(context)?;
    let executable = match &context.release {
        Some(version) => release_binary(&context.options.root, version),
        None => context.managed().join("bin").join(suffix("musicdl")),
    };
    if fs::symlink_metadata(&executable)
        .is_ok_and(|metadata| !metadata.is_file() || metadata.file_type().is_symlink())
    {
        return Err(fail(format!(
            "Refusing unexpected executable at {}",
            executable.display()
        )));
    }
    let bytes = fs::read(source)?;
    match fs::read(&executable) {
        Ok(previous) if previous == bytes => {}
        Ok(_) if context.release.is_some() => {
            return Err(fail(format!(
                "Different executable already installed as {}.",
                executable.display()
            )));
        }
        Ok(_) => atomic_write(&executable, &bytes, 0o755)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            atomic_write(&executable, &bytes, 0o755)?;
        }
        Err(error) => return Err(error.into()),
    }
    activate(context, &executable, media_bin)
}

pub(crate) fn activate(context: &Context, executable: &Path, media_bin: &Path) -> Result<PathBuf> {
    let target = command_path(context);
    let content = launcher_text(context, executable, media_bin)?;
    let updates = posix_profiles(context)?;
    if std::env::var_os("MUSICDL_SKIP_PATH").is_none() {
        if context.platform == "windows" {
            update_windows_path(context)?;
        } else {
            for (profile, content, mode) in updates {
                atomic_write(&profile, content.as_bytes(), mode)?;
            }
        }
    }
    if let Some(version) = &context.release {
        let extension = if context.platform == "windows" {
            "cmd"
        } else {
            "sh"
        };
        let managed = context.managed();
        let forward = managed
            .join("bin")
            .join(format!("launch-{version}.{extension}"));
        write_launcher(&forward, &content)?;
        write_command(&target, &stable_launcher(context)?)?;
        let current = managed.join("current");
        let newline = if context.platform == "windows" {
            "\r\n"
        } else {
            "\n"
        };
        let selected = format!("{version}{newline}");
        if read_owned_file(&current)?.as_deref() != Some(selected.as_str()) {
            atomic_write(&current, selected.as_bytes(), 0o600)?;
        }
    } else {
        write_command(&target, &content)?;
    }
    Ok(target)
}

fn write_command(target: &Path, content: &str) -> Result<()> {
    // Preflight also permits the old owned symlink. Replace the link itself.
    if fs::symlink_metadata(target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        atomic_write(target, content.as_bytes(), 0o755)
    } else {
        write_launcher(target, content)
    }
}

fn write_launcher(target: &Path, content: &str) -> Result<()> {
    if read_owned_file(target)?.as_deref() != Some(content) {
        atomic_write(target, content.as_bytes(), 0o755)?;
    }
    Ok(())
}

fn stable_launcher(context: &Context) -> Result<String> {
    let marker = marker(context)?;
    let root = context.managed();
    let current = root.join("current");
    let bin = root.join("bin");
    if context.platform == "windows" {
        let current = text(&current)?.replace('%', "%%");
        let bin = text(&bin)?.replace('%', "%%");
        let command_dir = text(&context.bin)?.replace('%', "%%");
        // Validate the first line through delayed expansion. Interpolating an
        // unchecked pointer through percent expansion can change batch syntax.
        let validate = concat!(
            "setlocal EnableDelayedExpansion\r\n",
            "set \"_MUSICDL_REST=!_MUSICDL_RELEASE!\"\r\n",
            "for %%D in (0 1 2 3 4 5 6 7 8 9 .) do set \"_MUSICDL_REST=!_MUSICDL_REST:%%D=!\"\r\n",
            "if defined _MUSICDL_REST goto unreadable\r\n",
            "set \"_MUSICDL_VALID=\"\r\n",
            "for /f \"tokens=1-4 delims=.\" %%a in (\"!_MUSICDL_RELEASE!\") do (\r\n",
            "  if not \"%%d\"==\"\" goto unreadable\r\n",
            "  if \"%%c\"==\"\" goto unreadable\r\n",
            "  if not \"%%a.%%b.%%c\"==\"!_MUSICDL_RELEASE!\" goto unreadable\r\n",
            "  set \"_MUSICDL_VALID=1\"\r\n",
            ")\r\n",
            "if not defined _MUSICDL_VALID goto unreadable\r\n",
            "endlocal\r\n",
        );
        return Ok(format!(
            "@echo off\r\nsetlocal DisableDelayedExpansion\r\nfor /f \"tokens=2 delims=:\" %%p in ('chcp') do set \"_MUSICDL_CODEPAGE=%%p\"\r\nchcp 65001 >nul\r\n{marker}\r\nset \"_MUSICDL_RELEASE=\"\r\nset /p \"_MUSICDL_RELEASE=\"<\"{current}\"\r\nif not defined _MUSICDL_RELEASE goto unreadable\r\n{validate}set \"MUSICDL_BIN_DIR={command_dir}\"\r\n\"{bin}\\launch-%_MUSICDL_RELEASE%.cmd\" %*\r\n:unreadable\r\nif defined _MUSICDL_CODEPAGE chcp %_MUSICDL_CODEPAGE% >nul\r\nexit /b 1\r\n"
        ));
    }
    let current = sh_quote(text(&current)?);
    let bin = sh_quote(text(&bin)?);
    let command_dir = sh_quote(text(&context.bin)?);
    Ok(format!(
        "#!/bin/sh\n{marker}\nIFS= read -r release < {current} || exit 1\ncase \"$release\" in ''|*[!0-9.]*) exit 1;; esac\nexport MUSICDL_BIN_DIR={command_dir}\nexec {bin}/\"launch-$release.sh\" \"$@\"\n"
    ))
}

#[cfg(unix)]
pub(crate) fn remove_shell_registration(context: &Context) -> Result<()> {
    let launcher = command_path(context);
    let mut shared = false;
    for entry in fs::read_dir(&context.bin)? {
        if entry?.path() != launcher {
            shared = true;
            break;
        }
    }
    for name in [
        ".zshrc",
        ".bashrc",
        ".bash_profile",
        ".bash_login",
        ".profile",
        ".config/fish/conf.d/musicdl.fish",
    ] {
        let path = context.home.join(name);
        if fs::symlink_metadata(&path).is_ok_and(|entry| !entry.is_file()) {
            continue;
        }
        let Some(existing) = read_owned_file(&path)? else {
            continue;
        };
        if let Some(updated) = remove_profile(&existing, &context.bin, shared)? {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path)?.permissions().mode() & 0o777;
            atomic_write(&path, updated.as_bytes(), mode)?;
        }
    }
    Ok(())
}

#[cfg(any(unix, test))]
fn remove_profile(old: &str, bin: &Path, shared: bool) -> Result<Option<String>> {
    let Some((start, body)) = old.split_once(&format!("{BEGIN}\n")) else {
        return Ok(None);
    };
    let Some((settings, rest)) = body.split_once(&format!("{END}\n")) else {
        return Ok(None);
    };
    let bin = text(bin)?;
    let fish = bin.replace('\\', "\\\\").replace('\'', "\\'");
    let assigned = format!("  *) export PATH={}:\"$PATH\" ;;", sh_quote(bin));
    if settings
        .lines()
        .any(|line| line == assigned || line == format!("fish_add_path -- '{fish}'"))
    {
        if shared {
            let cleaned = settings.replace("\nalias musicdl='noglob musicdl'\n", "\n");
            Ok((cleaned != settings).then(|| format!("{start}{BEGIN}\n{cleaned}{END}\n{rest}")))
        } else {
            Ok(Some(format!("{start}{rest}")))
        }
    } else {
        Ok(None)
    }
}

fn launcher_text(context: &Context, executable: &Path, media_bin: &Path) -> Result<String> {
    valid_path(executable)?;
    let marker = marker(context)?;
    let mut directories = vec![context.tools().join("deno"), media_bin.into()];
    if context.platform == "macos" {
        directories.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
    }
    let path = std::env::join_paths(directories).map_err(|error| fail(error.to_string()))?;
    let path = text(Path::new(&path))?;
    let binary = text(executable)?;
    let downloader = media_bin.join(suffix("yt-dlp"));
    let downloader = text(&downloader)?;
    if context.platform == "windows" {
        let path = path.replace('%', "%%");
        let binary = binary.replace('%', "%%");
        let managed = if context.release.is_some() {
            format!(
                "set \"MUSICDL_MANAGED_YTDLP={}\"\r\n",
                downloader.replace('%', "%%")
            )
        } else {
            String::new()
        };
        return Ok(format!(
            "@echo off\r\nsetlocal DisableDelayedExpansion\r\nif not defined _MUSICDL_CODEPAGE for /f \"tokens=2 delims=:\" %%p in ('chcp') do set \"_MUSICDL_CODEPAGE=%%p\"\r\nchcp 65001 >nul\r\n{marker}\r\nset \"PATH={path};%PATH%\"\r\n{managed}\"{binary}\" %*\r\nset \"_MUSICDL_EXIT=%errorlevel%\"\r\nif defined _MUSICDL_CODEPAGE chcp %_MUSICDL_CODEPAGE% >nul\r\nexit /b %_MUSICDL_EXIT%\r\n"
        ));
    }
    let managed = if context.release.is_some() {
        format!("export MUSICDL_MANAGED_YTDLP={}\n", sh_quote(downloader))
    } else {
        String::new()
    };
    Ok(format!(
        "#!/bin/sh\n{marker}\nexport PATH={}:\"$PATH\"\n{managed}exec {} \"$@\"\n",
        sh_quote(path),
        sh_quote(binary)
    ))
}

fn posix_profiles(context: &Context) -> Result<Vec<(PathBuf, String, u32)>> {
    if context.platform == "windows" || std::env::var_os("MUSICDL_SKIP_PATH").is_some() {
        return Ok(Vec::new());
    }
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "bash".into());
    let name = Path::new(&shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("bash");
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    if name != "zsh" && std::env::split_paths(&inherited).any(|path| path == context.bin) {
        return Ok(Vec::new());
    }
    let login = [".bash_profile", ".bash_login"]
        .into_iter()
        .find(|file| context.home.join(file).is_file())
        .unwrap_or(".profile");
    let profiles = match name {
        "zsh" => vec![".zshrc"],
        "bash" => vec![".bashrc", login],
        "sh" => vec![".profile"],
        "fish" => vec![".config/fish/conf.d/musicdl.fish"],
        _ => {
            return Err(fail(format!(
                "Unsupported shell {name}. Add {} to PATH, then rerun the installer.",
                context.bin.display()
            )));
        }
    };
    let argument = sh_quote(text(&context.bin)?);
    let mut body = if name == "fish" {
        // Fish only treats a backslash specially inside a single-quoted token when it precedes a quote or backslash.
        format!(
            "fish_add_path -- '{}'",
            text(&context.bin)?
                .replace('\\', "\\\\")
                .replace('\'', "\\'")
        )
    } else {
        format!(
            "case \":$PATH:\" in\n  *:{argument}:*) ;;\n  *) export PATH={argument}:\"$PATH\" ;;\nesac"
        )
    };
    if name == "zsh" {
        body.push_str("\nalias musicdl='noglob musicdl'");
    }
    let mut changes = Vec::new();
    for profile in profiles {
        let path = context.home.join(profile);
        let old = read_owned_file(&path)?.unwrap_or_default();
        let updated = update_profile(&old, &body)?;
        if old != updated {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                fs::metadata(&path).map_or(0o600, |metadata| metadata.permissions().mode() & 0o777)
            };
            #[cfg(not(unix))]
            let mode = 0o600;
            changes.push((path, updated, mode));
        }
    }
    Ok(changes)
}

fn update_profile(old: &str, body: &str) -> Result<String> {
    let block = format!("{BEGIN}\n{body}\n{END}");
    match (
        old.match_indices(BEGIN).collect::<Vec<_>>().as_slice(),
        old.match_indices(END).collect::<Vec<_>>().as_slice(),
    ) {
        ([], []) => Ok(format!(
            "{old}{}{block}\n",
            if old.is_empty() || old.ends_with('\n') {
                ""
            } else {
                "\n"
            }
        )),
        ([(start, _)], [(finish, _)]) if finish > start => Ok(format!(
            "{}{block}{}",
            &old[..*start],
            &old[finish + END.len()..]
        )),
        _ => Err(fail(
            "Malformed MusicDL PATH block. Repair the profile or add the command directory to PATH manually.",
        )),
    }
}

fn update_windows_path(context: &Context) -> Result<()> {
    let bin = ps_quote(text(&context.bin)?);
    let script = format!(
        "$ErrorActionPreference='Stop'; $p=[Environment]::GetEnvironmentVariable('Path','User'); $bin={bin}; if (@($p -split ';' | ForEach-Object {{ $_.Trim().TrimEnd('\\') }}) -inotcontains $bin.TrimEnd('\\')) {{ [Environment]::SetEnvironmentVariable('Path', (($bin,$p | Where-Object {{ $_ }}) -join ';'), 'User') }}"
    );
    context.powershell(&script)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unregister_preserves_unrelated_shell_content() {
        let bin = Path::new("/home/example/.local/bin");
        let original = "# custom setup\nexport EDITOR=vim\n";
        let profile = update_profile(
            original,
            "  *) export PATH='/home/example/.local/bin':\"$PATH\" ;;",
        )
        .unwrap();
        assert_eq!(
            remove_profile(&profile, bin, false).unwrap().as_deref(),
            Some(original)
        );
        assert_eq!(
            remove_profile(&profile, Path::new("/other/bin"), false).unwrap(),
            None
        );
        assert_eq!(remove_profile(&profile, bin, true).unwrap(), None);
        let zsh = profile.replace(END, &format!("alias musicdl='noglob musicdl'\n{END}"));
        assert_eq!(
            remove_profile(&zsh, bin, true).unwrap().as_deref(),
            Some(profile.as_str())
        );
    }

    #[test]
    fn profile_replaces_its_own_block_without_duplicate_or_unrelated_changes() {
        let original = "# custom settings\nexport EDITOR=vim\n";
        let first = update_profile(original, "add first").unwrap();
        assert!(first.starts_with(original));
        assert_eq!(first, update_profile(&first, "add first").unwrap());
        let changed = update_profile(&first, "add second").unwrap();
        assert!(changed.starts_with(original));
        assert_eq!(changed.matches(BEGIN).count(), 1);
        assert!(changed.contains("add second") && !changed.contains("add first"));
        assert!(update_profile(&format!("{BEGIN}\n"), "add first").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn selects_a_new_release_without_replacing_the_launcher_or_old_binary() {
        let sandbox = tempfile::tempdir().unwrap();
        let home = sandbox.path().join("user with spaces");
        fs::create_dir(&home).unwrap();
        let root = home.join("release");
        fs::create_dir_all(root.join(".tools")).unwrap();
        let first = semver::Version::new(1, 0, 0);
        let second = semver::Version::new(1, 1, 0);
        let mut context = Context {
            options: crate::Options {
                root: root.clone(),
                check: false,
                dry_run: false,
                no_system: true,
            },
            home: home.clone(),
            bin: home.join("bin"),
            path: Default::default(),
            platform: std::env::consts::OS,
            arch: std::env::consts::ARCH.into(),
            release: Some(first.clone()),
        };
        // Only the managed launcher changes when migrating from the checkout.
        let checkout = home.join("source");
        fs::create_dir_all(checkout.join("rust/app")).unwrap();
        fs::create_dir_all(checkout.join(".tools/musicdl")).unwrap();
        fs::write(checkout.join("rust/app/Cargo.toml"), b"").unwrap();
        fs::write(
            checkout.join(".tools/musicdl/owner.json"),
            owner_at(&checkout).unwrap(),
        )
        .unwrap();
        fs::create_dir(&context.bin).unwrap();
        fs::write(
            command_path(&context),
            format!(
                "#!/bin/sh\n# MusicDL managed launcher {}\n",
                serde_json::to_string(&checkout).unwrap()
            ),
        )
        .unwrap();
        let candidate = sandbox.path().join("candidate");
        let first_binary = b"#!/bin/sh\necho 1.0.0\n";
        fs::write(&candidate, first_binary).unwrap();
        let launcher = install(&context, &candidate, &home.join("media")).unwrap();
        let stable = fs::read(&launcher).unwrap();
        let launch = || {
            let output = std::process::Command::new(&launcher).output().unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap()
        };
        assert_eq!(launch().trim(), "1.0.0");

        let newer_binary = b"#!/bin/sh\necho 1.1.0\n";
        fs::write(&candidate, newer_binary).unwrap();
        context.release = Some(second.clone());
        install(&context, &candidate, &home.join("media")).unwrap();
        install(&context, &candidate, &home.join("media")).unwrap();
        assert_eq!(launch().trim(), "1.1.0");
        assert_eq!(fs::read(&launcher).unwrap(), stable);
        assert_eq!(
            fs::read(release_binary(&root, &first)).unwrap(),
            first_binary
        );
        assert_eq!(
            fs::read(release_binary(&root, &second)).unwrap(),
            newer_binary
        );
        context.release = Some(first);
        assert!(install(&context, &candidate, &home.join("media")).is_err());
        assert_eq!(launch().trim(), "1.1.0");
    }

    #[test]
    fn refuses_unrelated_launcher_and_accepts_exact_legacy_symlink() {
        let sandbox = tempfile::tempdir().unwrap();
        let path = sandbox.path().join("MusicDL Épreuve");
        let bin = sandbox.path().join("bin");
        fs::create_dir(&path).unwrap();
        fs::create_dir(&bin).unwrap();
        let context = Context {
            options: crate::Options {
                root: path.clone(),
                check: false,
                dry_run: false,
                no_system: true,
            },
            home: sandbox.path().into(),
            bin: bin.clone(),
            path: Default::default(),
            platform: std::env::consts::OS,
            arch: std::env::consts::ARCH.into(),
            release: None,
        };
        let command = command_path(&context);
        fs::write(&command, b"personal existing launcher").unwrap();
        assert!(preflight(&context).is_err());
        assert_eq!(fs::read(&command).unwrap(), b"personal existing launcher");
        #[cfg(unix)]
        {
            fs::remove_file(&command).unwrap();
            std::os::unix::fs::symlink(path.join("bin/musicdl.mjs"), &command).unwrap();
            preflight(&context).unwrap();
        }
    }
}
