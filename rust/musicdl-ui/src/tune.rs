use musicdl_core::{
    settings::Settings,
    types::{AudioTuning, LibraryTrack},
};
use musicdl_media::audio::{Equalizer, TuneOptions, bitrate_choices, is_lossless};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

pub(crate) const EXCERPT_SECONDS: f64 = 20.0;
pub(crate) const BANDS: [&str; 5] = ["80 Hz", "250 Hz", "1 kHz", "4 kHz", "10 kHz"];
pub(crate) const PRESETS: [(&str, Equalizer); 4] = [
    ("Flat", Equalizer { gains: [0; 5] }),
    (
        "Bass Boost",
        Equalizer {
            gains: [6, 2, 0, 0, 0],
        },
    ),
    (
        "Vocals",
        Equalizer {
            gains: [-2, -2, 3, 2, 0],
        },
    ),
    (
        "Treble",
        Equalizer {
            gains: [0, 0, 0, 2, 5],
        },
    ),
];

pub(crate) const TRACK_ROW: usize = 0;
const FORMAT_ROW: usize = 1;
const BITRATE_ROW: usize = 2;
const PRESET_ROW: usize = 3;
const FIRST_BAND_ROW: usize = 4;
const FIELD_COUNT: usize = FIRST_BAND_ROW + BANDS.len();

pub(crate) struct PreparedPreview {
    pub path: PathBuf,
    pub staging: tempfile::TempDir,
    pub seconds: f64,
}

pub(crate) struct Tune {
    pub track: Option<LibraryTrack>,
    pub options: TuneOptions,
    pub field: usize,
    pub preview_task: Option<(u64, CancellationToken)>,
    pub export: Option<CancellationToken>,
    pub export_path: Option<PathBuf>,
    pub result: Option<LibraryTrack>,
    next_preview: u64,
}

impl Tune {
    pub fn new(settings: &Settings) -> Self {
        let tuning = settings
            .tuning
            .clone()
            .unwrap_or_else(|| AudioTuning::defaults(&settings.format))
            .for_format(&settings.format);
        Self {
            track: None,
            options: TuneOptions::from_tuning(&settings.format, &tuning),
            field: TRACK_ROW,
            preview_task: None,
            export: None,
            export_path: None,
            result: None,
            next_preview: 0,
        }
    }

    pub fn select_track(&mut self, track: LibraryTrack) {
        if self.options.format == "flac" && !is_lossless(&track.codec) {
            self.options.format = "mp3".into();
            self.options.bitrate_kbps = None;
        }
        self.track = Some(track);
    }

    pub fn move_focus(&mut self, backward: bool) {
        self.field = if backward {
            (self.field + FIELD_COUNT - 1) % FIELD_COUNT
        } else {
            (self.field + 1) % FIELD_COUNT
        };
    }

    pub fn adjust(&mut self, backward: bool) {
        match self.field {
            FORMAT_ROW => {
                let formats = if self
                    .track
                    .as_ref()
                    .is_none_or(|track| is_lossless(&track.codec))
                {
                    &["mp3", "m4a", "opus", "flac", "original"][..]
                } else {
                    &["mp3", "m4a", "opus", "original"][..]
                };
                let index = formats
                    .iter()
                    .position(|format| *format == self.options.format)
                    .unwrap_or(0);
                self.options.format = formats[advance(index, formats.len(), backward)].into();
                self.options.bitrate_kbps = None;
            }
            BITRATE_ROW => {
                let choices = bitrate_choices(&self.options.format);
                let current = choices
                    .iter()
                    .position(|&bitrate| Some(bitrate) == self.options.bitrate_kbps)
                    .map_or(0, |index| index + 1);
                let next = advance(current, choices.len() + 1, backward);
                self.options.bitrate_kbps = next.checked_sub(1).map(|index| choices[index]);
            }
            PRESET_ROW => {
                let index = PRESETS
                    .iter()
                    .position(|(_, eq)| *eq == self.options.equalizer);
                let next = index.map_or(0, |index| advance(index, PRESETS.len(), backward));
                self.options.equalizer = PRESETS[next].1;
            }
            FIRST_BAND_ROW..FIELD_COUNT => {
                let gain = &mut self.options.equalizer.gains[self.field - FIRST_BAND_ROW];
                *gain = (*gain + if backward { -1 } else { 1 }).clamp(-12, 12);
            }
            _ => {}
        }
    }

    pub fn begin_preview(&mut self, cancel: CancellationToken) -> u64 {
        self.cancel_preview();
        self.next_preview = self.next_preview.wrapping_add(1);
        self.preview_task = Some((self.next_preview, cancel));
        self.next_preview
    }

    pub fn cancel_preview(&mut self) {
        if let Some((_, cancel)) = self.preview_task.take() {
            cancel.cancel();
        }
    }
}

fn advance(index: usize, len: usize, backward: bool) -> usize {
    (index + if backward { len - 1 } else { 1 }) % len
}

pub(crate) fn preset_name(equalizer: Equalizer) -> &'static str {
    PRESETS
        .iter()
        .find(|(_, preset)| *preset == equalizer)
        .map_or("Custom", |(name, _)| name)
}
