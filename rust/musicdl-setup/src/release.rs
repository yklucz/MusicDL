use crate::{
    Options, Summary,
    common::{download, executable, native_arch, normal_path, suffix},
    install, launcher,
};
use musicdl_core::{
    error::{Error, Result},
    safety::home_dir,
};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf, process::Command, time::Duration};

const REPOSITORY: &str = "yklucz/MusicDL";
const RELEASES: &str = "https://github.com/yklucz/MusicDL/releases";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: usize,
    digest: Option<String>,
}

struct Update {
    version: Version,
    name: String,
    digest: String,
    size: usize,
}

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

pub(crate) fn installed(version: &Version) -> Result<bool> {
    let root = match fs::canonicalize(install_root()?) {
        Ok(root) => normal_path(root),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(cause) => return Err(cause.into()),
    };
    Ok(normal_path(std::env::current_exe()?) == launcher::release_binary(&root, version))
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

fn newer_release(release: Release, current: &Version, asset_name: &str) -> Result<Option<Update>> {
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let version = stable_version(release.tag_name.strip_prefix('v').unwrap_or_default())?;
    if &version <= current {
        return Ok(None);
    }
    let mut assets = release
        .assets
        .into_iter()
        .filter(|asset| asset.name == asset_name);
    let asset = assets
        .next()
        .ok_or_else(|| error(format!("MusicDL {version} has no binary for this system.")))?;
    if assets.next().is_some() {
        return Err(error(
            "The release contains duplicate binaries for this system.",
        ));
    }
    let digest = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| {
            error("GitHub did not provide a valid SHA-256 digest for the release binary.")
        })?;
    Ok(Some(Update {
        version,
        name: asset.name,
        digest: digest.to_ascii_lowercase(),
        size: asset.size,
    }))
}

async fn latest(current: &Version, timeout: Duration) -> Result<Option<Update>> {
    let name = asset_name()?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .timeout(timeout)
        .user_agent("MusicDL")
        .build()
        .map_err(|cause| error(cause.to_string()))?;
    let mut response = client
        .get(format!(
            "https://api.github.com/repos/{REPOSITORY}/releases/latest"
        ))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|cause| error(format!("Could not check GitHub for updates: {cause}")))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(error("GitHub has no published stable MusicDL release."));
    }
    response = response
        .error_for_status()
        .map_err(|cause| error(format!("Could not check GitHub for updates: {cause}")))?;
    let mut json = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|cause| error(cause.to_string()))?
    {
        if json.len() + chunk.len() > 256 * 1024 {
            return Err(error("GitHub release metadata exceeds 256 KiB."));
        }
        json.extend_from_slice(&chunk);
    }
    let release = serde_json::from_slice(&json)
        .map_err(|cause| error(format!("Invalid GitHub release metadata: {cause}")))?;
    newer_release(release, current, &name)
}

pub async fn available(version: &str) -> Option<String> {
    let current = stable_version(version).ok()?;
    if !installed(&current).ok()? {
        return None;
    }
    latest(&current, Duration::from_secs(4))
        .await
        .ok()?
        .map(|update| update.version.to_string())
}

pub async fn update(version: &str) -> Result<()> {
    let current = stable_version(version)?;
    let Some(update) = latest(&current, Duration::from_secs(15)).await? else {
        println!("MusicDL {current} is up to date.");
        return Ok(());
    };
    if !installed(&current)? {
        return Err(error(format!(
            "Use the one-command installer at https://github.com/{REPOSITORY} to switch to release updates."
        )));
    }
    println!("Downloading MusicDL {}…", update.version);
    tokio::task::spawn_blocking(move || install_update(update))
        .await
        .map_err(|cause| error(cause.to_string()))?
}

fn verify(update: &Update, bytes: &[u8]) -> Result<()> {
    if bytes.len() != update.size || format!("{:x}", Sha256::digest(bytes)) != update.digest {
        return Err(error(
            "The downloaded binary failed size or SHA-256 verification.",
        ));
    }
    Ok(())
}

fn install_update(update: Update) -> Result<()> {
    let bytes = download(&format!(
        "{RELEASES}/download/v{}/{}",
        update.version, update.name
    ))?;
    verify(&update, &bytes)?;
    let stage = tempfile::tempdir()?;
    let candidate = stage.path().join(suffix("musicdl"));
    fs::write(&candidate, bytes)?;
    executable(&candidate)?;
    let output = Command::new(&candidate).arg("--version").output()?;
    if !output.status.success()
        || String::from_utf8_lossy(&output.stdout).trim() != update.version.to_string()
    {
        return Err(error(
            "The downloaded executable did not report the selected version.",
        ));
    }
    let status = Command::new(&candidate)
        .args(["setup", "--release", "--no-system"])
        .status()?;
    if !status.success() {
        return Err(error(format!(
            "MusicDL {} setup failed ({status}).",
            update.version
        )));
    }
    println!("Updated to MusicDL {}.", update.version);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str, name: &str, bytes: &[u8]) -> Release {
        serde_json::from_value(serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "assets": [{"name": name, "digest": format!("sha256:{:x}", Sha256::digest(bytes)), "size": bytes.len()}],
        })).unwrap()
    }

    #[test]
    fn compares_versions_numerically_and_checks_binary_integrity() {
        let current = Version::new(1, 9, 0);
        let name = "musicdl-x86_64-unknown-linux-gnu";
        let update = newer_release(fixture("v1.10.0", name, b"binary"), &current, name)
            .unwrap()
            .unwrap();
        assert_eq!(update.version, Version::new(1, 10, 0));
        assert!(verify(&update, b"binary").is_ok());
        assert!(verify(&update, b"Binary").is_err());
        assert!(verify(&update, b"short").is_err());
    }

    #[test]
    fn ignores_drafts_prereleases_and_non_upgrades() {
        let current = Version::new(1, 9, 0);
        for tag in ["v1.9.0", "v1.8.0"] {
            assert!(
                newer_release(fixture(tag, "binary", b""), &current, "binary")
                    .unwrap()
                    .is_none()
            );
        }
        let mut release = fixture("v2.0.0-rc.1", "binary", b"");
        release.prerelease = true;
        assert!(
            newer_release(release, &current, "binary")
                .unwrap()
                .is_none()
        );
        let mut release = fixture("v2.0.0", "binary", b"");
        release.draft = true;
        assert!(
            newer_release(release, &current, "binary")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn refuses_a_missing_binary_or_digest() {
        let current = Version::new(1, 0, 0);
        let mut release = fixture("v1.1.0", "other", b"");
        assert!(newer_release(fixture("v1.1.0", "other", b""), &current, "binary").is_err());
        release.assets[0].digest = None;
        assert!(newer_release(release, &current, "other").is_err());
    }
}
