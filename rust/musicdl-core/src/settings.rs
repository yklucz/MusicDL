use crate::{
    error::{Error, Result},
    safety::{expand_path, home_dir},
    types::{AudioTuning, Tools, bitrate_choices},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackTransition {
    #[default]
    Off,
    Gapless,
    Crossfade,
    Smart,
}

impl TrackTransition {
    pub fn uses_crossfade(self) -> bool {
        matches!(self, Self::Crossfade | Self::Smart)
    }

    fn is_off(&self) -> bool {
        *self == Self::Off
    }
}

const fn default_crossfade_seconds() -> u8 {
    5
}

fn is_default_crossfade(value: &u8) -> bool {
    *value == default_crossfade_seconds()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Settings {
    pub downloads_dir: String,
    pub library_dirs: Vec<String>,
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning: Option<AudioTuning>,
    #[serde(default, skip_serializing_if = "TrackTransition::is_off")]
    pub track_transition: TrackTransition,
    #[serde(
        default = "default_crossfade_seconds",
        skip_serializing_if = "is_default_crossfade"
    )]
    pub crossfade_seconds: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discord_application_id: Option<String>,
    #[serde(
        default = "discord_presence_default",
        skip_serializing_if = "is_enabled"
    )]
    pub discord_presence: bool,
    pub filename_template: String,
    pub structure: String,
    pub concurrency: u32,
    pub max_retries: u32,
    pub retry_base_ms: u32,
    pub large_batch_threshold: u32,
    pub theme: String,
    pub create_playlist: bool,
    #[serde(default = "playlist_folders_default")]
    pub playlist_folders: bool,
    pub allow_local_urls: bool,
    pub tools: Tools,
}

fn playlist_folders_default() -> bool {
    true
}

fn discord_presence_default() -> bool {
    true
}

fn is_enabled(value: &bool) -> bool {
    *value
}

pub fn discord_application_id(value: &str) -> Option<&str> {
    let id = value.trim();
    ((17..=20).contains(&id.len())
        && !id.starts_with('0')
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && id.parse::<u64>().is_ok())
    .then_some(id)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPaths {
    pub config: PathBuf,
    pub state: PathBuf,
    pub settings: PathBuf,
    pub database: PathBuf,
    pub staging: PathBuf,
    pub lock: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        // Default constructs values only. app_paths() reports a missing OS home before IO.
        defaults(dirs::home_dir().unwrap_or_default())
    }
}

pub fn defaults(home: impl AsRef<Path>) -> Settings {
    let home = home.as_ref();
    Settings {
        downloads_dir: home
            .join("Music/MusicDL/Downloads")
            .to_string_lossy()
            .into_owned(),
        library_dirs: vec![
            home.join("Music/MusicDL/Library")
                .to_string_lossy()
                .into_owned(),
        ],
        format: "mp3".into(),
        tuning: None,
        track_transition: TrackTransition::Off,
        crossfade_seconds: default_crossfade_seconds(),
        discord_application_id: None,
        discord_presence: true,
        filename_template: "{title} - {artist}".into(),
        structure: "flat".into(),
        concurrency: 3,
        max_retries: 3,
        retry_base_ms: 1000,
        large_batch_threshold: 20,
        theme: "aurora".into(),
        create_playlist: false,
        playlist_folders: true,
        allow_local_urls: false,
        tools: default_tools(),
    }
}

fn default_tools() -> Tools {
    let mut tools = Tools::default();
    if let Ok(executable) = std::env::current_exe() {
        // Portable tool paths are resolved when used so moving the folder cannot
        // make a saved default path stale.
        if bundled_tool(&executable, &tools.ytdlp).is_some() {
            return tools;
        }
        for directory in executable.ancestors().skip(1) {
            let bin = if cfg!(windows) {
                "Scripts/yt-dlp.exe"
            } else {
                "bin/yt-dlp"
            };
            if let Some(path) = [".tools/ytdlp", ".tools/spotdl"]
                .into_iter()
                .map(|venv| directory.join(venv).join(bin))
                .find(|file| file.is_file())
            {
                tools.ytdlp = path.to_string_lossy().into_owned();
                break;
            }
        }
    }
    tools
}

/// Look up a tool relative to the running binary, independent of the working directory.
pub fn bundled_tool(executable: &Path, name: &str) -> Option<PathBuf> {
    let directory = executable.parent()?.join("tools");
    let candidate = if cfg!(windows) {
        directory.join(format!("{name}.exe"))
    } else {
        directory.join(name)
    };
    let metadata = candidate.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(candidate)
}

pub fn app_paths() -> Result<AppPaths> {
    app_paths_from(std::env::consts::OS, &home_dir()?, |name| {
        std::env::var_os(name)
    })
}

fn app_paths_from(
    platform: &str,
    home: &Path,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<AppPaths> {
    let root = env("MUSICDL_HOME")
        .filter(|root| !root.is_empty())
        .map(expand_path)
        .transpose()?;
    let config = if let Some(root) = &root {
        root.clone()
    } else {
        match platform {
            "macos" | "darwin" => home.join("Library/Application Support/MusicDL"),
            "windows" | "win32" => PathBuf::from(
                env("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming").into_os_string()),
            )
            .join("MusicDL"),
            _ => PathBuf::from(
                env("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config").into_os_string()),
            )
            .join("musicdl"),
        }
    };
    let state = match root {
        Some(root) => root,
        None if platform == "linux" => PathBuf::from(
            env("XDG_STATE_HOME").unwrap_or_else(|| home.join(".local/state").into_os_string()),
        )
        .join("musicdl"),
        None => config.clone(),
    };
    Ok(AppPaths {
        settings: config.join("config.json"),
        database: state.join("musicdl.sqlite"),
        staging: state.join("staging"),
        lock: state.join("worker.lock"),
        config,
        state,
    })
}

pub fn validate_settings(mut value: Value) -> Result<Settings> {
    let invalid =
        |message: String| Error::new("CONFIG", format!("Invalid configuration: {message}"));
    let object = value
        .as_object_mut()
        .ok_or_else(|| invalid("expected an object".into()))?;
    for (name, min, max) in [
        ("concurrency", 1, 8),
        ("maxRetries", 0, 10),
        ("retryBaseMs", 10, 60_000),
        ("largeBatchThreshold", 2, 10_000),
    ] {
        let number = object
            .get(name)
            .and_then(Value::as_f64)
            .filter(|n| {
                n.is_finite() && n.fract() == 0.0 && *n >= f64::from(min) && *n <= f64::from(max)
            })
            .ok_or_else(|| invalid(format!("{name}: expected an integer from {min} to {max}")))?;
        object.insert(name.into(), Value::from(number as u32));
    }
    let mut settings: Settings =
        serde_json::from_value(value).map_err(|e| invalid(e.to_string()))?;
    if !(1..=12).contains(&settings.crossfade_seconds) {
        return Err(invalid(
            "crossfadeSeconds: expected an integer from 1 to 12".into(),
        ));
    }
    for (name, text) in [
        ("downloadsDir", settings.downloads_dir.as_str()),
        ("filenameTemplate", &settings.filename_template),
        ("tools.ytdlp", &settings.tools.ytdlp),
        ("tools.ffmpeg", &settings.tools.ffmpeg),
        ("tools.ffprobe", &settings.tools.ffprobe),
    ] {
        if text.is_empty() {
            return Err(invalid(format!("{name}: must not be empty")));
        }
    }
    if settings.library_dirs.is_empty() || settings.library_dirs.iter().any(String::is_empty) {
        return Err(invalid(
            "libraryDirs: provide at least one nonempty path".into(),
        ));
    }
    for (name, value, allowed) in [
        (
            "format",
            settings.format.as_str(),
            &["mp3", "m4a", "opus", "flac", "original"][..],
        ),
        (
            "structure",
            &settings.structure,
            &["flat", "artist-album"][..],
        ),
        ("theme", &settings.theme, &["aurora", "amber", "mono"][..]),
    ] {
        if !allowed.contains(&value) {
            return Err(invalid(format!("{name}: unsupported value {value}")));
        }
    }
    if let Some(tuning) = &settings.tuning
        && (tuning
            .gains
            .gains()
            .iter()
            .any(|gain| !(-12..=12).contains(gain))
            || tuning.bitrate_kbps.is_some_and(|rate| {
                !["mp3", "m4a", "opus"]
                    .iter()
                    .any(|format| bitrate_choices(format).contains(&rate))
            }))
    {
        return Err(invalid("tuning: invalid bitrate target or EQ gain".into()));
    }
    settings.discord_application_id = settings
        .discord_application_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            discord_application_id(value)
                .map(str::to_owned)
                .ok_or_else(|| {
                    invalid("discordApplicationId: enter a public Discord Application ID".into())
                })
        })
        .transpose()?;
    let template = &settings.filename_template;
    if template
        .chars()
        .any(|c| c == '/' || c == '\\' || c <= '\u{1f}')
        || template.contains("..")
        || invalid_template_token(template)
    {
        return Err(Error::new(
            "CONFIG",
            "Invalid filename template. Use {title}, {artist}, {album}, {track}, {id} without directory separators.",
        ));
    }
    settings.downloads_dir = expand_path(&settings.downloads_dir)?
        .to_string_lossy()
        .into_owned();
    settings.library_dirs = settings
        .library_dirs
        .iter()
        .map(|path| expand_path(path).map(|p| p.to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    Ok(settings)
}

fn invalid_template_token(template: &str) -> bool {
    template.match_indices('{').any(|(start, _)| {
        template[start + 1..].find('}').is_some_and(|end| {
            !matches!(
                &template[start + 1..start + 1 + end],
                "title" | "artist" | "album" | "track" | "id"
            )
        })
    })
}

pub fn load_settings(paths: &AppPaths) -> Result<Settings> {
    private_directory(&paths.config)?;
    private_directory(&paths.state)?;
    let bytes = match fs::read(&paths.settings) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Settings::default());
        }
        Err(error) => return Err(error.into()),
    };
    let value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).map_err(|_| {
        Error::new(
            "CONFIG",
            format!(
                "Configuration is not valid JSON: {}",
                paths.settings.display()
            ),
        )
    })?;
    validate_settings(value)
}

pub fn save_settings(config: &Settings, paths: &AppPaths) -> Result<Settings> {
    let valid = validate_settings(serde_json::to_value(config)?)?;
    private_directory(&paths.config)?;
    let mut temporary = paths.settings.as_os_str().to_os_string();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(serde_json::to_string_pretty(&valid)?.as_bytes())?;
    file.write_all(b"\n")?;
    drop(file);
    fs::rename(&temporary, &paths.settings)?;
    Ok(valid)
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_settings_default_off_and_validate_crossfade_duration() -> Result<()> {
        let original = serde_json::to_value(Settings::default())?;
        let old = validate_settings(original.clone())?;
        assert_eq!(old.track_transition, TrackTransition::Off);
        assert_eq!(old.crossfade_seconds, 5);
        assert!(original.get("trackTransition").is_none());
        assert!(original.get("crossfadeSeconds").is_none());

        for mode in [TrackTransition::Crossfade, TrackTransition::Smart] {
            for (seconds, valid) in [(0, false), (1, true), (12, true), (13, false)] {
                let mut config = original.clone();
                config["trackTransition"] = serde_json::to_value(mode)?;
                config["crossfadeSeconds"] = serde_json::json!(seconds);
                let loaded = validate_settings(config);
                assert_eq!(loaded.is_ok(), valid);
                if let Ok(loaded) = loaded {
                    assert_eq!(loaded.track_transition, mode);
                    assert_eq!(loaded.crossfade_seconds, seconds);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn old_audio_and_optional_discord_settings_round_trip() -> Result<()> {
        use crate::types::EqBands;
        let profile = tempfile::tempdir()?;
        let mut config = serde_json::to_value(defaults(profile.path()))?;
        assert!(config.get("discordApplicationId").is_none());
        assert!(config.get("discordPresence").is_none());
        config["tuning"] = serde_json::json!({"bitrateKbps": 320, "gains": [6, 2, 0, 0, 0]});
        let old = validate_settings(config.clone())?;
        assert_eq!(
            old.tuning.as_ref().unwrap().gains,
            EqBands::Legacy([6, 2, 0, 0, 0])
        );
        assert_eq!(serde_json::to_value(&old)?["tuning"], config["tuning"]);
        assert!(old.discord_presence && old.discord_application_id.is_none());

        config["tuning"]["gains"] = serde_json::json!([6, 2, 0, 0, 0, 1]);
        config["discordApplicationId"] = serde_json::json!(" 123456789012345678 ");
        config["discordPresence"] = serde_json::json!(false);
        let edited = validate_settings(config.clone())?;
        assert_eq!(
            edited.tuning.unwrap().gains,
            EqBands::Six([6, 2, 0, 0, 0, 1])
        );
        assert_eq!(
            edited.discord_application_id.as_deref(),
            Some("123456789012345678")
        );
        assert!(!edited.discord_presence);
        config["discordApplicationId"] = serde_json::json!(" ");
        assert!(
            validate_settings(config.clone())?
                .discord_application_id
                .is_none()
        );
        config["discordApplicationId"] = serde_json::json!("not-an-id");
        assert!(validate_settings(config).is_err());
        Ok(())
    }

    #[test]
    fn platform_paths_keep_existing_locations_and_environment_precedence() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let home = &profile.path().join("home");
        let empty = |_: &str| None;
        assert_eq!(
            app_paths_from("darwin", home, empty)?.config,
            home.join("Library/Application Support/MusicDL")
        );
        let linux = app_paths_from("linux", home, empty)?;
        assert_eq!(linux.config, home.join(".config/musicdl"));
        assert_eq!(linux.state, home.join(".local/state/musicdl"));
        assert_eq!(
            app_paths_from("win32", home, empty)?.state,
            home.join("AppData/Roaming/MusicDL")
        );
        let isolated = profile.path().join("isolated/profile");
        let paths = app_paths_from("linux", home, |name| match name {
            "MUSICDL_HOME" => Some(isolated.as_os_str().to_owned()),
            "XDG_STATE_HOME" => Some(profile.path().join("elsewhere").into_os_string()),
            _ => None,
        })?;
        assert_eq!(paths.state, isolated);
        assert_eq!(paths.config, paths.state);
        let paths = app_paths_from("linux", home, |name| match name {
            "MUSICDL_HOME" | "XDG_CONFIG_HOME" => Some(OsString::new()),
            _ => None,
        })?;
        assert_eq!(paths.config, Path::new("musicdl"));
        Ok(())
    }
}
