use crate::{
    Options,
    common::{Context, consent, fail, normal_path},
    install::installation_lock,
    launcher, release,
};
use musicdl_core::{
    error::Result,
    lock::WorkerLock,
    safety::{expand_path, hash_file},
    settings::{AppPaths, app_paths},
    store::Store,
};
use std::{
    fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

pub async fn run(version: &str, purge: bool) -> Result<()> {
    let version = release::stable_version(version)?;
    if !release::installed(&version)? {
        return Err(fail(
            "Run uninstall through the managed MusicDL release launcher.",
        ));
    }
    let context = Context::new(
        Options {
            root: release::install_root()?,
            check: false,
            dry_run: false,
            no_system: true,
        },
        Some(version),
    )?;
    tokio::task::spawn_blocking(move || uninstall(&context, purge))
        .await
        .map_err(|cause| fail(cause.to_string()))?
}

fn uninstall(context: &Context, purge: bool) -> Result<()> {
    let tools = context.options.root.join(".tools");
    if normal_path(fs::canonicalize(&tools)?) != tools {
        return Err(fail("The MusicDL tools directory has been redirected."));
    }
    let _lock = installation_lock(&tools, false)?;
    let command = launcher::uninstall_launcher(context)?;
    let profile = app_paths()?;
    verify_profile_location(&profile.config, &profile.state, &tools)?;
    verify_saved_media_location(&profile.database, &tools)?;
    if is_file(&profile.settings)?
        && let Ok(settings) =
            serde_json::from_slice::<serde_json::Value>(&fs::read(&profile.settings)?)
    {
        let downloads = settings
            .get("downloadsDir")
            .and_then(|value| value.as_str())
            .into_iter();
        let library = settings
            .get("libraryDirs")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str());
        for directory in downloads.chain(library) {
            if within_installation(Path::new(directory), &tools)? {
                return Err(fail(
                    "Move music stored inside MusicDL's installation directory before uninstalling.",
                ));
            }
        }
    }
    println!("Uninstall MusicDL from {}.", context.options.root.display());

    let remove_data = if io::stdin().is_terminal() && io::stdout().is_terminal() {
        consent(&format!(
            "Delete MusicDL settings and state at {} and audio files still matching the download records? Keep imported, modified, and untracked audio.",
            profile.config.display(),
        ))?
    } else {
        false
    };
    if purge && !remove_data {
        return Err(fail(
            "Purge requires interactive confirmation. MusicDL was kept.",
        ));
    }
    if remove_data {
        purge_profile(&profile)?;
    } else {
        println!("MusicDL data kept at {}.", profile.config.display());
    }
    remove_installation(context, &command, &tools)?;
    Ok(())
}

fn within_installation(path: &Path, tools: &Path) -> Result<bool> {
    let path = expand_path(path)?;
    if path.starts_with(tools) {
        return Ok(true);
    }
    for ancestor in path.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(resolved) => {
                let suffix = path
                    .strip_prefix(ancestor)
                    .expect("ancestor of the same path");
                return Ok(normal_path(resolved).join(suffix).starts_with(tools));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

fn verify_profile_location(config: &Path, state: &Path, tools: &Path) -> Result<()> {
    if within_installation(config, tools)? || within_installation(state, tools)? {
        return Err(fail(
            "Move the MusicDL profile or state directory outside its installation directory before uninstalling.",
        ));
    }
    Ok(())
}

fn verify_saved_media_location(database: &Path, tools: &Path) -> Result<()> {
    if !database.try_exists()? {
        return Ok(());
    }
    for entry in Store::stored_media_paths(database)? {
        let path = expand_path(entry)?;
        if within_installation(&path, tools)? && path.try_exists()? {
            return Err(fail(format!(
                "Move saved music or playlists outside the MusicDL installation before uninstalling. Found {}.",
                path.display()
            )));
        }
    }
    Ok(())
}

fn is_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(cause) => Err(cause.into()),
    }
}

fn matching_download(path: &Path, expected: &str) -> Result<bool> {
    if !path.is_absolute() || !is_file(path)? {
        return Ok(false);
    }
    let canonical = normal_path(fs::canonicalize(path)?);
    // A new symlink or directory junction can redirect a saved path elsewhere.
    if canonical != path {
        return Ok(false);
    }
    Ok(expected.eq_ignore_ascii_case(&hash_file(path)?))
}

fn purge_profile(profile: &AppPaths) -> Result<()> {
    let has_db = is_file(&profile.database)?;
    let settings_known = is_file(&profile.settings)?
        && serde_json::from_slice::<serde_json::Value>(&fs::read(&profile.settings)?).is_ok_and(
            |settings| settings.get("downloadsDir").is_some() && settings.get("tools").is_some(),
        );
    if !has_db && !settings_known {
        println!(
            "No recognized MusicDL profile data at {}.",
            profile.config.display()
        );
        return Ok(());
    }
    for path in [&profile.config, &profile.state] {
        if path.try_exists()? && normal_path(fs::canonicalize(path)?) != expand_path(path)? {
            return Err(fail(
                "The MusicDL profile path has been redirected. Remove it manually after reviewing it.",
            ));
        }
    }
    let mut worker = WorkerLock::new(&profile.lock);
    if fs::symlink_metadata(&profile.lock).is_ok_and(|entry| !entry.is_file()) {
        return Err(fail("The MusicDL worker lock is not a regular file."));
    }
    worker.acquire()?;
    let mut removed = 0;
    if has_db {
        let staging = fs::canonicalize(&profile.staging)
            .is_ok_and(|path| normal_path(path) == profile.staging);
        for job in Store::recorded_downloads(&profile.database)? {
            if let Some((path, hash)) = job.completed_file
                && matching_download(Path::new(&path), &hash)?
            {
                fs::remove_file(path)?;
                removed += 1;
            }
            if staging
                && job.id.len() == 36
                && job.id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            {
                let directory = profile.staging.join(job.id);
                if fs::symlink_metadata(&directory).is_ok_and(|entry| entry.is_dir())
                    && fs::canonicalize(&directory).is_ok_and(|path| normal_path(path) == directory)
                {
                    fs::remove_dir_all(directory)?;
                }
            }
        }
    }
    let _ = fs::remove_dir(&profile.staging);
    worker.release()?;
    let mut files: Vec<PathBuf> = vec![profile.lock.clone()];
    if settings_known {
        files.push(profile.settings.clone());
    }
    if has_db {
        let database = profile.database.as_os_str();
        files.push(profile.database.clone());
        for suffix in ["-shm", "-wal", "-journal"] {
            let mut path = database.to_owned();
            path.push(suffix);
            files.push(path.into());
        }
    }
    for file in files {
        if is_file(&file)? {
            fs::remove_file(file)?;
        }
    }
    // An explicitly selected profile can share a folder with unrelated files.
    let _ = fs::remove_dir(&profile.state);
    if profile.config != profile.state {
        let _ = fs::remove_dir(&profile.config);
    }
    println!("Removed MusicDL profile data and {removed} verified downloads.");
    Ok(())
}

#[cfg(unix)]
fn remove_installation(context: &Context, command: &Path, tools: &Path) -> Result<()> {
    launcher::remove_shell_registration(context)?;
    fs::remove_file(command)?;
    fs::remove_dir_all(tools)?;
    let _ = fs::remove_dir(&context.options.root);
    println!("MusicDL was uninstalled.");
    Ok(())
}

#[cfg(windows)]
fn remove_installation(context: &Context, command: &Path, tools: &Path) -> Result<()> {
    use std::process::{Command, Stdio};

    let pending = tools.join("uninstall.pending");
    let hash = hash_file(command)?;
    let windows =
        std::env::var_os("SystemRoot").ok_or_else(|| fail("Cannot locate Windows PowerShell."))?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending)?;
    let child =
        Command::new(PathBuf::from(windows).join("System32/WindowsPowerShell/v1.0/powershell.exe"))
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                include_str!("uninstall-windows.ps1"),
            ])
            .env("MUSICDL_REMOVE_PID", std::process::id().to_string())
            .env("MUSICDL_REMOVE_COMMAND", command)
            .env("MUSICDL_REMOVE_COMMAND_HASH", hash)
            .env("MUSICDL_REMOVE_TOOLS", tools)
            .env(
                "MUSICDL_REMOVE_PATH",
                if context.bin == context.home.join("AppData/Local/MusicDL/bin")
                    && std::env::var_os("MUSICDL_SKIP_PATH").is_none()
                {
                    "1"
                } else {
                    "0"
                },
            )
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::null())
            .spawn();
    if let Err(error) = child {
        let _ = fs::remove_file(&pending);
        return Err(error.into());
    }
    println!("MusicDL will finish uninstalling after this process exits.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_protects_an_existing_download_in_the_tools_directory() -> Result<()> {
        use musicdl_core::{
            store::{JobPatch, Patch},
            types::Job,
        };

        let temp = tempfile::tempdir()?;
        let root = normal_path(fs::canonicalize(temp.path())?);
        let tools = root.join("install/.tools");
        fs::create_dir_all(&tools)?;
        let database = root.join("musicdl.sqlite");
        let store = Store::open(&database)?;
        let output = tools.join("Custom output.mp3");
        store.add_job(&Job {
            id: "fixture".into(),
            status: "completed".into(),
            ..Job::default()
        })?;
        store.update_job(
            "fixture",
            &JobPatch {
                output_path: Patch::Value(output.to_string_lossy().into_owned()),
                ..JobPatch::default()
            },
        )?;
        store.close()?;

        fs::write(&output, b"saved audio")?;
        let error = verify_saved_media_location(&database, &tools).unwrap_err();
        assert!(error.message.contains("Custom output.mp3"));
        assert_eq!(fs::read(&output)?, b"saved audio");
        fs::rename(&output, root.join("Moved output.mp3"))?;
        verify_saved_media_location(&database, &tools)?;
        Ok(())
    }

    #[test]
    fn recorded_audio_must_still_match_and_cannot_be_a_link() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = normal_path(fs::canonicalize(directory.path())?).join("a.mp3");
        fs::write(&path, b"saved audio")?;
        let hash = hash_file(&path)?;
        assert!(matching_download(&path, &hash)?);
        #[cfg(unix)]
        {
            let link = path.with_file_name("link.mp3");
            std::os::unix::fs::symlink(&path, &link)?;
            assert!(!matching_download(&link, &hash)?);
        }
        fs::write(&path, b"replacement audio")?;
        assert!(!matching_download(&path, &hash)?);
        Ok(())
    }

    #[test]
    fn rejects_separate_state_inside_the_installation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = normal_path(fs::canonicalize(temp.path())?);
        let tools = root.join("install/.tools");
        fs::create_dir_all(&tools)?;
        let config = root.join("configuration");
        assert!(verify_profile_location(&config, &root.join("state"), &tools).is_ok());
        assert!(verify_profile_location(&config, &tools.join("state/musicdl"), &tools).is_err());
        #[cfg(unix)]
        {
            let link = root.join("state-link");
            std::os::unix::fs::symlink(&tools, &link)?;
            assert!(verify_profile_location(&config, &link.join("musicdl"), &tools).is_err());
        }
        Ok(())
    }

    #[test]
    fn purge_removes_only_verified_downloads_and_profile_files() -> Result<()> {
        use musicdl_core::store::{JobPatch, Patch};
        use musicdl_core::types::Job;

        let temp = tempfile::tempdir()?;
        let root = normal_path(fs::canonicalize(temp.path())?);
        let directory = root.join("profile");
        fs::create_dir(&directory)?;
        let profile = AppPaths {
            config: directory.clone(),
            state: directory.clone(),
            database: directory.join("musicdl.sqlite"),
            settings: directory.join("config.json"),
            lock: directory.join("worker.lock"),
            staging: directory.join("staging"),
        };
        fs::write(
            &profile.settings,
            br#"{"downloadsDir":"downloads","tools":{}}"#,
        )?;
        let other_profile_file = directory.join("unrelated.txt");
        fs::write(&other_profile_file, "keep")?;
        let store = Store::open(&profile.database)?;
        let verified = root.join("verified.mp3");
        let changed = root.join("changed.mp3");
        let imported = root.join("imported.mp3");
        let job_id = "07c5176a-46ed-4713-83c7-7d019fb0027a";
        let job_staging = profile.staging.join(job_id);
        fs::create_dir_all(&job_staging)?;
        let unknown_staging = profile.staging.join("keep.txt");
        fs::write(&unknown_staging, "keep")?;
        fs::write(&verified, b"saved audio")?;
        let hash = hash_file(&verified)?;
        for (id, output, contents) in [
            (job_id, &verified, b"saved audio".as_slice()),
            ("two", &changed, b"new recording".as_slice()),
        ] {
            fs::write(output, contents)?;
            store.add_job(&Job {
                id: id.into(),
                status: "completed".into(),
                ..Job::default()
            })?;
            store.update_job(
                id,
                &JobPatch {
                    output_path: Patch::Value(output.to_string_lossy().into_owned()),
                    file_hash: Patch::Value(hash.clone()),
                    ..JobPatch::default()
                },
            )?;
        }
        drop(store);
        fs::write(&imported, b"saved audio")?;
        purge_profile(&profile)?;
        assert!(!verified.exists() && !profile.settings.exists() && !profile.database.exists());
        assert!(changed.exists() && imported.exists() && other_profile_file.exists());
        assert!(!job_staging.exists() && unknown_staging.exists());
        Ok(())
    }
}
