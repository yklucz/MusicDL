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
    let managed = context.tools().join("musicdl");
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
    let _ = posix_profiles(context)?;
    Ok(())
}

fn owner(context: &Context) -> Result<String> {
    Ok(serde_json::to_string(
        &serde_json::json!({"schema": 1, "root": text(&context.options.root)?}),
    )? + "\n")
}

pub fn install(context: &Context, source: &Path, media_bin: &Path) -> Result<PathBuf> {
    preflight(context)?;
    let managed = context.tools().join("musicdl");
    let executable = managed.join("bin").join(suffix("musicdl"));
    let target = command_path(context);
    let content = launcher_text(context, &executable, media_bin)?;
    let updates = posix_profiles(context)?;
    if !managed.exists() {
        fs::create_dir(&managed)?;
        let owner_file = managed.join("owner.json");
        if let Err(error) = atomic_write(&owner_file, owner(context)?.as_bytes(), 0o600) {
            let _ = fs::remove_dir(&managed);
            return Err(error);
        }
    }
    if fs::symlink_metadata(&executable)
        .is_ok_and(|metadata| !metadata.is_file() || metadata.file_type().is_symlink())
    {
        return Err(fail(format!(
            "Refusing unexpected executable at {}",
            executable.display()
        )));
    }
    let bytes = fs::read(source)?;
    if fs::read(&executable).ok().as_deref() != Some(bytes.as_slice()) {
        atomic_write(&executable, &bytes, 0o755)?;
    }
    if std::env::var_os("MUSICDL_SKIP_PATH").is_none() {
        if context.platform == "windows" {
            update_windows_path(context)?;
        } else {
            for (profile, content, mode) in updates {
                atomic_write(&profile, content.as_bytes(), mode)?;
            }
        }
    }
    if fs::read_to_string(&target).ok().as_deref() != Some(content.as_str()) {
        atomic_write(&target, content.as_bytes(), 0o755)?;
    }
    Ok(target)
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
    if context.platform == "windows" {
        let path = path.replace('%', "%%");
        let binary = binary.replace('%', "%%");
        return Ok(format!(
            "@echo off\r\nsetlocal DisableDelayedExpansion\r\nfor /f \"tokens=2 delims=:\" %%p in ('chcp') do set \"_MUSICDL_CODEPAGE=%%p\"\r\nchcp 65001 >nul\r\n{marker}\r\nset \"PATH={path};%PATH%\"\r\n\"{binary}\" %*\r\nset \"_MUSICDL_EXIT=%errorlevel%\"\r\nif defined _MUSICDL_CODEPAGE chcp %_MUSICDL_CODEPAGE% >nul\r\nexit /b %_MUSICDL_EXIT%\r\n"
        ));
    }
    Ok(format!(
        "#!/bin/sh\n{marker}\nexport PATH={}:\"$PATH\"\nexec {} \"$@\"\n",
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
