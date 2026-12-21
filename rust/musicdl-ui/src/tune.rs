use crate::modal::Modal;
use musicdl_core::{
    settings::Settings,
    types::{AudioTuning, EqBands, LibraryTrack},
};
use musicdl_media::audio::{Equalizer, TuneOptions, bitrate_choices, is_lossless};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

pub(crate) const EXCERPT_SECONDS: f64 = 20.0;
const LEGACY_PRESETS: [(&str, EqBands); 4] = [
    ("Flat", EqBands::Legacy([0; 5])),
    ("Bass Boost", EqBands::Legacy([6, 2, 0, 0, 0])),
    ("Vocals", EqBands::Legacy([-2, -2, 3, 2, 0])),
    ("Treble", EqBands::Legacy([0, 0, 0, 2, 5])),
];
const SIX_PRESETS: [(&str, EqBands); 13] = [
    ("Flat", EqBands::Six([0; 6])),
    ("Acoustic", EqBands::Six([1, 2, 0, 1, 3, 2])),
    ("Bass Boost", EqBands::Six([6, 4, 1, 0, 0, 0])),
    ("Bass Reducer", EqBands::Six([-6, -4, -1, 0, 0, 0])),
    ("Classical", EqBands::Six([3, 1, -1, 0, 2, 3])),
    ("Electronic", EqBands::Six([5, 3, -2, 0, 3, 4])),
    ("Hip-Hop", EqBands::Six([5, 3, -1, -1, 2, 3])),
    ("Jazz", EqBands::Six([3, 2, 0, 1, 2, 2])),
    ("Pop", EqBands::Six([-1, 1, 2, 3, 2, 0])),
    ("Rock", EqBands::Six([4, 2, -2, -1, 3, 4])),
    ("Spoken Word", EqBands::Six([-5, -2, 0, 3, 4, -2])),
    ("Treble", EqBands::Six([0, 0, 0, 1, 3, 6])),
    ("Vocals", EqBands::Six([-3, -2, 1, 3, 4, 0])),
];

pub(crate) const TRACK_ROW: usize = 0;
const FORMAT_ROW: usize = 1;
const BITRATE_ROW: usize = 2;
pub(crate) const PRESET_ROW: usize = 3;
pub(crate) const LAYOUT_ROW: usize = 4;
const FIRST_BAND_ROW: usize = 5;

pub(crate) struct PreparedPreview {
    pub path: PathBuf,
    pub staging: tempfile::TempDir,
    pub seconds: f64,
}

pub(crate) struct Tune {
    pub track: Option<LibraryTrack>,
    pub options: TuneOptions,
    saved_options: TuneOptions,
    pub field: usize,
    pub preset_picker: Option<Modal>,
    pub preview_task: Option<(u64, CancellationToken)>,
    pub export: Option<CancellationToken>,
    pub export_path: Option<PathBuf>,
    pub result: Option<LibraryTrack>,
    next_preview: u64,
}

impl Tune {
    pub fn new(settings: &Settings) -> Self {
        let options = download_options(settings);
        Self {
            track: None,
            saved_options: options.clone(),
            options,
            field: TRACK_ROW,
            preset_picker: None,
            preview_task: None,
            export: None,
            export_path: None,
            result: None,
            next_preview: 0,
        }
    }

    pub fn select_track(&mut self, track: LibraryTrack) {
        fit_options_to_track(&mut self.options, Some(&track));
        self.track = Some(track);
    }

    pub fn sync_download_settings(&mut self, settings: &Settings) {
        let mut previous = self.saved_options.clone();
        fit_options_to_track(&mut previous, self.track.as_ref());
        self.saved_options = download_options(settings);
        if self.options == previous {
            self.options = self.saved_options.clone();
            fit_options_to_track(&mut self.options, self.track.as_ref());
        }
        self.field = self.field.min(self.field_count() - 1);
    }

    pub fn mark_saved(&mut self) {
        self.saved_options = self.options.clone();
    }

    pub fn move_focus(&mut self, backward: bool) {
        self.field = advance(self.field, self.field_count(), backward);
    }

    fn field_count(&self) -> usize {
        FIRST_BAND_ROW + self.options.equalizer.gains.gains().len()
    }

    pub fn switch_layout(&mut self) {
        self.options.equalizer.gains = match self.options.equalizer.gains {
            EqBands::Legacy(_) => EqBands::Six([0; 6]),
            EqBands::Six(_) => EqBands::Legacy([0; 5]),
        };
        self.field = self.field.min(self.field_count() - 1);
    }

    pub fn reset_eq(&mut self) {
        self.options.equalizer.gains.gains_mut().fill(0);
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
                let presets = presets(self.options.equalizer.gains);
                let index = presets
                    .iter()
                    .position(|(_, gains)| *gains == self.options.equalizer.gains);
                let next = index.map_or(0, |index| advance(index, presets.len(), backward));
                self.options.equalizer.gains = presets[next].1;
            }
            LAYOUT_ROW => self.switch_layout(),
            FIRST_BAND_ROW.. => {
                if let Some(gain) = self
                    .options
                    .equalizer
                    .gains
                    .gains_mut()
                    .get_mut(self.field - FIRST_BAND_ROW)
                {
                    *gain = (*gain + if backward { -1 } else { 1 }).clamp(-12, 12);
                }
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

fn download_options(settings: &Settings) -> TuneOptions {
    let tuning = settings
        .tuning
        .clone()
        .unwrap_or_else(|| AudioTuning::defaults(&settings.format))
        .for_format(&settings.format);
    TuneOptions::from_tuning(&settings.format, &tuning)
}

fn fit_options_to_track(options: &mut TuneOptions, track: Option<&LibraryTrack>) {
    if options.format == "flac" && track.is_some_and(|track| !is_lossless(&track.codec)) {
        options.format = "mp3".into();
        options.bitrate_kbps = None;
    }
}

fn advance(index: usize, len: usize, backward: bool) -> usize {
    (index + if backward { len - 1 } else { 1 }) % len
}

pub(crate) fn preset_name(equalizer: Equalizer) -> &'static str {
    presets(equalizer.gains)
        .iter()
        .find(|(_, preset)| *preset == equalizer.gains)
        .map_or("Custom", |(name, _)| name)
}

pub(crate) fn presets(gains: EqBands) -> &'static [(&'static str, EqBands)] {
    match gains {
        EqBands::Legacy(_) => &LEGACY_PRESETS,
        EqBands::Six(_) => &SIX_PRESETS,
    }
}
