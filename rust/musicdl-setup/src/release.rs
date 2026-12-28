use crate::{
    Options, Summary,
    common::{executable, native_arch, normal_path, suffix, verified},
    install, launcher,
};
use musicdl_core::{
    error::{Error, Result},
    http::client_builder,
    safety::home_dir,
};
use reqwest::{StatusCode, Url, header::LOCATION, redirect::Policy};
use semver::Version;
use std::{fs, path::PathBuf, process::Command, time::Duration};

const REPOSITORY: &str = "yklucz/MusicDL";
const RELEASES: &str = "https://github.com/yklucz/MusicDL/releases";
const LATEST: &str = "https://github.com/yklucz/MusicDL/releases/latest";

fn error(message: impl Into<String>) -> Error {
    Error::new("UPDATE", message)
}

pub(crate) fn stable_version(version: &str) -> Result<Version> {
    let version = Version::parse(version).map_err(|_| error("Invalid MusicDL release version."))?;
    if !version.pre.is_empty() || !version.build.is_empty() {
        return Err(error("Expected a stable MusicDL version."));
    }
    Ok(version)
}

pub(crate) fn install_root() -> Result<PathBuf> {
    let home = home_dir()?;
    if cfg!(windows) {
        Ok(std::env::var_os("LOCALAPPDATA")
            .map_or_else(|| home.join("AppData/Local"), PathBuf::from)
            .join("MusicDL/release"))
    } else {
        Ok(home.join(".local/share/musicdl"))
    }
}

pub async fn setup(version: &str, check: bool, dry_run: bool, no_system: bool) -> Result<Summary> {
    let version = stable_version(version)?;
    let root = install_root()?;
    tokio::task::spawn_blocking(move || {
        if !check && !dry_run {
            fs::create_dir_all(&root)?;
        }
        install::run(
            Options {
                root,
                check,
                dry_run,
                no_system,
            },
            Some(version),
        )
    })
    .await
    .map_err(|cause| error(cause.to_string()))?
}

pub async fn setup_bundle(version: &str) -> Result<Summary> {
    if !cfg!(windows) {
        return Err(error("This offline bundle requires Windows."));
    }
    let version = stable_version(version)?;
    let root = install_root()?;
    tokio::task::spawn_blocking(move || {
        fs::create_dir_all(&root)?;
        install::run_bundle(
            Options {
                root,
                check: false,
                dry_run: false,
                no_system: true,
            },
            version,
        )
    })
    .await
    .map_err(|cause| error(cause.to_string()))?
}

pub(crate) fn installed(version: &Version) -> Result<bool> {
    let root = match fs::canonicalize(install_root()?) {
        Ok(root) => normal_path(root),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(cause) => return Err(cause.into()),
    };
    let current = normal_path(std::env::current_exe()?);
    Ok(current == launcher::release_binary(&root, version)
        || (cfg!(windows) && current == install::bundled_binary(&root, version)))
}

pub fn session_lock(version: &str) -> Result<Option<fs::File>> {
    if installed(&stable_version(version)?)? {
        return install::installation_lock(&install_root()?.join(".tools"), true).map(Some);
    }
    Ok(None)
}

fn asset_name() -> Result<String> {
    let platform = std::env::consts::OS;
    let arch = native_arch(platform)?;
    let os = match platform {
        "macos" => "apple-darwin",
        "linux" => "unknown-linux-gnu",
        "windows" => "pc-windows-msvc",
        _ => {
            return Err(error(
                "No MusicDL release is available for this operating system.",
            ));
        }
    };
    Ok(suffix(&format!("musicdl-{arch}-{os}")))
}

fn version_from_redirect(status: StatusCode, location: Option<&str>) -> Result<Version> {
    if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(error(
            "GitHub is temporarily limiting update checks. Try again later or use the one-command installer.",
        ));
    }
    if !matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    ) {
        return Err(error(format!(
            "GitHub did not return a stable release redirect ({status})."
        )));
    }
    let base = Url::parse(LATEST).expect("valid MusicDL release URL");
    let target = location
        .and_then(|location| base.join(location).ok())
        .ok_or_else(|| error("GitHub omitted the latest MusicDL release URL."))?;
    let prefix = format!("{RELEASES}/tag/v");
    let raw_version = target
        .as_str()
        .strip_prefix(&prefix)
        .ok_or_else(|| error("GitHub redirected to an unexpected MusicDL release URL."))?;
    stable_version(raw_version)
}

async fn latest(current: &Version, timeout: Duration) -> Result<Option<Version>> {
    let client = client_builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(timeout)
        .user_agent("MusicDL")
        .build()
        .map_err(|cause| error(cause.to_string()))?;
    let response = client.head(LATEST).send().await.map_err(|cause| {
        error(format!(
            "Could not reach GitHub to check for updates: {cause}"
        ))
    })?;
    let version = version_from_redirect(
        response.status(),
        response
            .headers()
            .get(LOCATION)
            .and_then(|header| header.to_str().ok()),
    )?;
    Ok((version > *current).then_some(version))
}

pub async fn available(version: &str) -> Option<String> {
    let current = stable_version(version).ok()?;
    if !installed(&current).ok()? {
        return None;
    }
    latest(&current, Duration::from_secs(4))
        .await
        .ok()?
        .map(|version| version.to_string())
}

pub async fn update(version: &str) -> Result<()> {
    let current = stable_version(version)?;
    let Some(version) = latest(&current, Duration::from_secs(15)).await? else {
        println!("MusicDL {current} is up to date.");
        return Ok(());
    };
    if !installed(&current)? {
        return Err(error(format!(
            "Use the one-command installer at https://github.com/{REPOSITORY} to switch to release updates."
        )));
    }
    let asset = asset_name()?;
    println!("Downloading MusicDL {version}…");
    tokio::task::spawn_blocking(move || install_update(&version, &asset))
        .await
        .map_err(|cause| error(cause.to_string()))?
}

fn install_update(version: &Version, asset: &str) -> Result<()> {
    // Pin both the checksum and the binary to the discovered tag. The latest
    // tag can change between requests.
    let url = format!("{RELEASES}/download/v{version}/{asset}");
    let bytes = verified(&url, asset, ".sha256").map_err(|cause| {
        error(format!(
            "Could not verify MusicDL {version}: {}",
            cause.message
        ))
    })?;
    let stage = tempfile::tempdir()?;
    let candidate = stage.path().join(suffix("musicdl"));
    fs::write(&candidate, bytes)?;
    executable(&candidate)?;
    let output = Command::new(&candidate).arg("--version").output()?;
    if !output.status.success()
        || String::from_utf8_lossy(&output.stdout).trim() != version.to_string()
    {
        return Err(error(
            "The downloaded executable did not report the selected version.",
        ));
    }
    let status = Command::new(&candidate)
        .args(["setup", "--release", "--no-system"])
        .status()?;
    if !status.success() {
        return Err(error(format!("MusicDL {version} setup failed ({status}).")));
    }
    println!("Updated to MusicDL {version}.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_stable_absolute_and_relative_release_redirects() {
        for target in [
            "https://github.com/yklucz/MusicDL/releases/tag/v1.10.0",
            "/yklucz/MusicDL/releases/tag/v1.10.0",
            "tag/v1.10.0",
        ] {
            let version = version_from_redirect(StatusCode::FOUND, Some(target)).unwrap();
            assert_eq!(version, Version::new(1, 10, 0));
            assert!(version > Version::new(1, 9, 0));
        }
    }

    #[test]
    fn refuses_redirects_outside_the_repo_and_non_stable_tags() {
        for target in [
            "https://github.com.example.com/yklucz/MusicDL/releases/tag/v1.1.0",
            "http://github.com/yklucz/MusicDL/releases/tag/v1.1.0",
            "https://github.com/another/MusicDL/releases/tag/v1.1.0",
            "/yklucz/MusicDL/releases/tag/v1.1.0-rc.1",
            "/yklucz/MusicDL/releases/tag/v1.1.0+build",
            "/yklucz/MusicDL/releases/tag/v1.1.0?download=yes",
            "/yklucz/MusicDL/releases/tag/v1.1.0/extra",
            "/yklucz/MusicDL/releases/tag/1.1.0",
            "/yklucz/MusicDL/releases/latest",
        ] {
            assert!(
                version_from_redirect(StatusCode::FOUND, Some(target)).is_err(),
                "{target}"
            );
        }
    }

    #[test]
    fn reports_http_errors_and_missing_location() {
        for status in [StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS] {
            let failure = version_from_redirect(status, None).unwrap_err();
            assert!(
                failure
                    .message
                    .contains("temporarily limiting update checks")
            );
        }
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::NOT_MODIFIED,
            StatusCode::OK,
        ] {
            assert!(version_from_redirect(status, None).is_err());
        }
        assert!(version_from_redirect(StatusCode::FOUND, None).is_err());
    }
}
