use crate::{
    dashboard::choices,
    downloads::move_row,
    modal::{Modal, PromptKind, PromptReply},
};
use musicdl_core::{
    error::{Error, Result},
    settings::{Settings, TrackTransition},
};
use musicdl_engine::doctor::DoctorCheck;
use serde_json::{Value, json};

#[cfg(test)]
mod tab_tests;

#[derive(Default)]
pub(crate) struct SettingsPage {
    pub row: usize,
    pub editor: Option<Modal>,
    pub checking: bool,
    pub checks: Option<Vec<DoctorCheck>>,
    pub check_row: usize,
}

impl SettingsPage {
    pub fn move_selection(&mut self, backward: bool, config: &Settings) {
        if let Some(checks) = &self.checks {
            move_row(&mut self.check_row, backward, checks.len());
        } else if !self.checking {
            move_row(&mut self.row, backward, fields(config).len() + 1);
        }
    }

    pub fn show_checks(&mut self, checks: Vec<DoctorCheck>) {
        self.checking = false;
        self.check_row = 0;
        self.checks = Some(checks);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    Format,
    Theme,
    Concurrency,
    DownloadDirectory,
    FilenameTemplate,
    PlaylistFolders,
    DiscordPresence,
    DiscordApplicationId,
    TrackTransition,
    CrossfadeSeconds,
}

const FIELDS: [Field; 10] = [
    Field::Format,
    Field::Theme,
    Field::Concurrency,
    Field::DownloadDirectory,
    Field::FilenameTemplate,
    Field::PlaylistFolders,
    Field::DiscordPresence,
    Field::DiscordApplicationId,
    Field::TrackTransition,
    Field::CrossfadeSeconds,
];

pub(crate) fn fields(config: &Settings) -> &'static [Field] {
    if config.track_transition.uses_crossfade() {
        &FIELDS
    } else {
        &FIELDS[..FIELDS.len() - 1]
    }
}

impl Field {
    pub fn label(self) -> &'static str {
        match self {
            Self::Format => "Output format",
            Self::Theme => "Theme",
            Self::Concurrency => "Concurrency",
            Self::DownloadDirectory => "Download directory",
            Self::FilenameTemplate => "Filename template",
            Self::PlaylistFolders => "Playlist folders",
            Self::DiscordPresence => "Discord presence",
            Self::DiscordApplicationId => "Discord Application ID",
            Self::TrackTransition => "Track transitions",
            Self::CrossfadeSeconds => "Crossfade duration",
        }
    }

    pub fn value(self, config: &Settings) -> String {
        match self {
            Self::Format => config.format.to_uppercase(),
            Self::TrackTransition => match config.track_transition {
                TrackTransition::Off => "Off",
                TrackTransition::Gapless => "Gapless",
                TrackTransition::Crossfade => "Crossfade",
                TrackTransition::Smart => "Smart",
            }
            .into(),
            Self::CrossfadeSeconds => format!("{} sec", config.crossfade_seconds),
            Self::Theme => config.theme.clone(),
            Self::Concurrency => config.concurrency.to_string(),
            Self::DownloadDirectory => config.downloads_dir.clone(),
            Self::FilenameTemplate => config.filename_template.clone(),
            Self::PlaylistFolders => if config.playlist_folders { "On" } else { "Off" }.into(),
            Self::DiscordPresence if !config.discord_presence => "Off".into(),
            Self::DiscordPresence if config.discord_application_id.is_none() => {
                "Set up with an Application ID".into()
            }
            Self::DiscordPresence => "On".into(),
            Self::DiscordApplicationId => config
                .discord_application_id
                .clone()
                .unwrap_or_else(|| "Optional".into()),
        }
    }

    pub fn editor(self, config: &Settings) -> Modal {
        let (kind, message, options, initial) = match self {
            Self::TrackTransition => (
                PromptKind::Select,
                self.label(),
                choices(&[
                    ("off", "Off"),
                    ("gapless", "Gapless"),
                    ("crossfade", "Crossfade"),
                    ("smart", "Smart"),
                ]),
                self.value(config).to_ascii_lowercase(),
            ),
            Self::CrossfadeSeconds => (
                PromptKind::Text,
                "Crossfade duration in seconds (1–12)",
                Vec::new(),
                config.crossfade_seconds.to_string(),
            ),
            Self::Format => (
                PromptKind::Select,
                self.label(),
                choices(&[
                    ("mp3", "MP3"),
                    ("m4a", "M4A"),
                    ("opus", "Opus"),
                    ("flac", "FLAC"),
                    ("original", "Original"),
                ]),
                config.format.clone(),
            ),
            Self::Theme => (
                PromptKind::Select,
                self.label(),
                choices(&[("aurora", "aurora"), ("amber", "amber"), ("mono", "mono")]),
                config.theme.clone(),
            ),
            Self::PlaylistFolders => (
                PromptKind::Confirm,
                "Use folders for playlists and albums?",
                choices(&[("yes", "On"), ("no", "Off")]),
                if config.playlist_folders { "yes" } else { "no" }.into(),
            ),
            Self::DiscordPresence => (
                PromptKind::Confirm,
                "Share now playing with Discord Desktop?",
                choices(&[("yes", "On"), ("no", "Off")]),
                if config.discord_presence { "yes" } else { "no" }.into(),
            ),
            Self::DiscordApplicationId => (
                PromptKind::Text,
                "Enter your public Application ID from the Discord Developer Portal, or leave blank.",
                Vec::new(),
                config.discord_application_id.clone().unwrap_or_default(),
            ),
            Self::Concurrency => (
                PromptKind::Text,
                "Concurrent downloads (1–8)",
                Vec::new(),
                config.concurrency.to_string(),
            ),
            Self::FilenameTemplate => (
                PromptKind::Text,
                "Template fields: {title}, {artist}, {album}, {track}, {id}",
                Vec::new(),
                config.filename_template.clone(),
            ),
            Self::DownloadDirectory => (
                PromptKind::Text,
                self.label(),
                Vec::new(),
                config.downloads_dir.clone(),
            ),
        };
        Modal::new(kind, message.into(), options, initial, Vec::new())
    }

    pub fn patch(self, reply: PromptReply) -> Result<Value> {
        Ok(match (self, reply) {
            (Self::Format, PromptReply::Text(value)) => json!({ "format": value }),
            (Self::TrackTransition, PromptReply::Text(value)) => {
                json!({ "trackTransition": value })
            }
            (Self::CrossfadeSeconds, PromptReply::Text(value)) => {
                let seconds = value
                    .trim()
                    .parse::<u8>()
                    .ok()
                    .filter(|seconds| (1..=12).contains(seconds))
                    .ok_or_else(|| {
                        Error::new(
                            "CONFIG",
                            "Crossfade duration must be an integer from 1 to 12.",
                        )
                    })?;
                json!({ "crossfadeSeconds": seconds })
            }
            (Self::Theme, PromptReply::Text(value)) => json!({ "theme": value }),
            (Self::Concurrency, PromptReply::Text(value)) => {
                json!({ "concurrency": numeric_input(&value)? })
            }
            (Self::DownloadDirectory, PromptReply::Text(value)) => json!({ "downloadsDir": value }),
            (Self::FilenameTemplate, PromptReply::Text(value)) => {
                json!({ "filenameTemplate": value })
            }
            (Self::PlaylistFolders, PromptReply::Confirm(value)) => {
                json!({ "playlistFolders": value })
            }
            (Self::DiscordPresence, PromptReply::Confirm(value)) => {
                json!({ "discordPresence": value })
            }
            (Self::DiscordApplicationId, PromptReply::Text(value)) => {
                json!({ "discordApplicationId": value })
            }
            _ => return Err(Error::new("CONFIG", "Invalid settings input.")),
        })
    }
}

fn numeric_input(text: &str) -> Result<f64> {
    let text = text.trim_matches(musicdl_core::safety::js_space);
    let invalid = || Error::new("CONFIG", "Concurrency must be an integer from 1 to 8.");
    if text.is_empty() {
        return Ok(0.0);
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(digits) = text.strip_prefix(prefix) {
            if digits.starts_with('+') {
                return Err(invalid());
            }
            return u64::from_str_radix(digits, radix)
                .map(|number| number as f64)
                .map_err(|_| invalid());
        }
    }
    text.parse().map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::numeric_input;

    #[test]
    fn numeric_editor_matches_javascript_literal_acceptance() {
        for (text, expected) in [
            ("0x4", 4.0),
            ("0b10", 2.0),
            ("0o7", 7.0),
            ("2e0", 2.0),
            ("", 0.0),
        ] {
            assert_eq!(numeric_input(text).expect("supported number"), expected);
        }
        for text in ["0x+4", "0x", "-0x2", "eight"] {
            assert!(numeric_input(text).is_err());
        }
    }
}
