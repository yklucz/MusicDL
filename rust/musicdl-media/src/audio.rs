use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use indexmap::IndexMap;
use musicdl_core::{
    error::{Error, Result},
    http::client_builder,
    safety::{safe_segment, validate_url},
    types::{Tools, Track},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    metadata::{num, parse_json, str},
    process::{LineReporter, RunOptions, Runner},
};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioInfo {
    pub duration: f64,
    pub codec: String,
    pub bitrate: f64,
    pub tags: IndexMap<String, String>,
    pub has_artwork: bool,
}

const TUNED_COMMENT_LINE: &str = "MusicDL tuned copy [musicdl:tuned]";
// Detect discontinuities before converting the input clock to sample ticks.
// Registers 0 through 3 hold the input origin, expected start, furthest end and
// total uncovered gap. The last three are in samples, independent of input PTS.
// On a coarse clock, intersect the possible rounding offsets (4 and 5) from
// consecutive frames. A timestamp outside that range indicates a jump. Use
// the midpoint of the remaining offsets to predict the expected tick.
// After a jump, anchor the next span to its first timestamp.
// FFmpeg rounds ties away from zero, so the interval around a positive tick
// includes its lower edge and excludes its upper edge. Negative ticks reverse
// this, and zero excludes both edges. Inset the open edges farther than the
// rounding allowance on closed edges so touching ranges stay distinguishable.
// Registers 6 and 7 hold samples per tick and the observed rounding offset.
// Registers 8 and 9 hold the bounds implied by the current timestamp.
// Carry only the accumulated gap through asettb, at one second per gap sample
// so the coarse input clock can represent it. Restore it on the sample clock
// and let the resampler insert the silence. N keeps overlaps in decode order.
const EQ_TIMELINE: &str = concat!(
    "asetpts='st(6,TB*SR);",
    "if(eq(N,0),st(0,NAN);st(1,0);st(2,0);st(3,0);st(4,-0.500000001);st(5,0.500000001));",
    "if(not(isnan(PTS)),",
    "if(isnan(ld(0)),st(0,PTS-ld(1)/ld(6)));",
    "if(lte(ld(6),1),st(1,round(PTS*ld(6))-round(ld(0)*ld(6))),",
    "st(7,PTS-ld(0)-ld(1)/ld(6));",
    "st(8,ld(7)-if(gt(PTS,0),0.500000001,0.499999997));",
    "st(9,ld(7)+if(lt(PTS,0),0.500000001,0.499999997));",
    "if(lte(ld(8),ld(5))*gte(ld(9),ld(4)),",
    "st(4,max(ld(4),ld(8)));st(5,min(ld(5),ld(9))),",
    "st(8,ld(8)-ld(7));st(9,ld(9)-ld(7));",
    "st(7,ld(0)+ld(1)/ld(6)+(ld(4)+ld(5))/2);",
    "st(1,ld(1)+round((PTS-round(ld(7)+sgn(ld(7))*0.000000001))*ld(6)));",
    "st(0,PTS-ld(1)/ld(6));st(4,ld(8));st(5,ld(9)))));",
    "st(3,ld(3)+max(0,ld(1)-ld(2)));",
    "st(1,ld(1)+NB_SAMPLES);st(2,max(ld(2),ld(1)));round(ld(3)/TB)',",
    "asettb=1/sr,asetpts='N+round(PTS/SR)',",
    "aresample=async=1:min_comp=0:min_hard_comp=0"
);
// FFmpeg 4.4 has no latency option. With a 5 ms attack, the limiter emits each
// sample floor(sample_rate / 200) - 1 frames later. Trim that delay in sample units.
// The zero-weight input ends the mix at the original sample count. Keep the
// padded input first so FFmpeg 4.4 drains the final partial frame before stopping.
const EQ_LIMITER: &str = concat!(
    "asettb=1/sr,asetpts=PTS-STARTPTS,asplit[eq_clock][eq_audio];",
    "[eq_audio]apad=pad_dur=0.005,alimiter=limit=0.95:level=0:attack=5,",
    "asetpts=N-(floor(SR/200)-1),atrim=start_pts=0[eq_aligned];",
    "[eq_aligned][eq_clock]amix=inputs=2:duration=shortest:weights='1 0':normalize=0"
);

impl AudioInfo {
    pub fn has_tuned_marker(&self) -> bool {
        self.tags
            .get("comment")
            .is_some_and(|comment| comment.lines().any(|line| line == TUNED_COMMENT_LINE))
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessedAudio {
    pub file: PathBuf,
    pub extension: String,
    pub info: AudioInfo,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Equalizer {
    pub gains: musicdl_core::types::EqBands,
}

impl Equalizer {
    pub fn filter(&self) -> Result<Option<String>> {
        let gains = self.gains.gains();
        if gains.iter().any(|gain| !(-12..=12).contains(gain)) {
            return Err(Error::new("EQUALIZER", "EQ gains must be within ±12 dB."));
        }
        if self.gains.is_flat() {
            return Ok(None);
        }

        let mut filters = vec![EQ_TIMELINE.to_owned()];
        let boost = gains.iter().copied().max().unwrap_or(0);
        if boost > 0 {
            if matches!(self.gains, musicdl_core::types::EqBands::Six(_)) {
                // FFmpeg bypasses bands at and above Nyquist. Such bands
                // shouldn't reduce the entire track's level for headroom.
                let supported_boost = self
                    .gains
                    .frequencies()
                    .iter()
                    .zip(gains)
                    .filter(|&(_, &gain)| gain > 0)
                    .fold("0".to_owned(), |expr, (&frequency, &gain)| {
                        format!(
                            "max({expr},{gain}*gt(sample_rate,{}))",
                            u32::from(frequency) * 2
                        )
                    });
                filters.push(format!(
                    "volume='pow(10,-{supported_boost}/20)':precision=double"
                ));
            } else {
                filters.push(format!("volume=-{boost}dB:precision=double"));
            }
        }
        for (&frequency, &gain) in self.gains.frequencies().iter().zip(gains) {
            if gain != 0 {
                filters.push(format!("equalizer=f={frequency}:t=q:w=1:g={gain}:r=f64"));
            }
        }
        // Overlapping boosts can still sum above the preamp headroom.
        filters.push(EQ_LIMITER.into());
        Ok(Some(filters.join(",")))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TuneOptions {
    pub format: String,
    /// Target kbps. None selects the format's automatic settings.
    pub bitrate_kbps: Option<u16>,
    pub equalizer: Equalizer,
}

pub use musicdl_core::types::bitrate_choices;

impl TuneOptions {
    pub fn from_tuning(format: &str, tuning: &musicdl_core::types::AudioTuning) -> Self {
        Self {
            format: format.into(),
            bitrate_kbps: tuning.bitrate_kbps,
            equalizer: Equalizer {
                gains: tuning.gains,
            },
        }
    }

    pub fn validated_tuning(&self) -> Result<musicdl_core::types::AudioTuning> {
        self.encoding()?;
        Ok(musicdl_core::types::AudioTuning {
            bitrate_kbps: self.bitrate_kbps,
            gains: self.equalizer.gains,
        })
    }
    fn encoding(&self) -> Result<Encoding<'_>> {
        let format = self.format.as_str();
        if !matches!(format, "mp3" | "m4a" | "opus" | "flac" | "original") {
            return Err(Error::new("FORMAT", "Unknown audio format."));
        }
        if let Some(target) = self.bitrate_kbps
            && !bitrate_choices(format).contains(&target)
        {
            return Err(Error::new(
                "BITRATE",
                "Choose Auto or a target bitrate supported by this format.",
            ));
        }
        let filter = self.equalizer.filter()?;
        if format == "original" && filter.is_some() {
            return Err(Error::new(
                "FORMAT",
                "Original format requires the Flat EQ setting.",
            ));
        }
        Ok(Encoding {
            format,
            bitrate_kbps: self.bitrate_kbps,
            filter,
            tuned: true,
        })
    }
}

struct Encoding<'a> {
    format: &'a str,
    bitrate_kbps: Option<u16>,
    filter: Option<String>,
    tuned: bool,
}

impl<'a> Encoding<'a> {
    fn automatic(format: &'a str) -> Self {
        Self {
            format,
            bitrate_kbps: None,
            filter: None,
            tuned: false,
        }
    }

    fn extension(&self, source: &Path, info: &AudioInfo) -> String {
        if self.format != "original" {
            return self.format.into();
        }
        match info.codec.as_str() {
            "opus" => "opus",
            "aac" => "m4a",
            "vorbis" => "ogg",
            _ => source
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default(),
        }
        .into()
    }

    fn copies_audio(&self, info: &AudioInfo) -> bool {
        self.bitrate_kbps.is_none()
            && self.filter.is_none()
            && match self.format {
                "mp3" | "opus" | "flac" => self.format == info.codec,
                "m4a" => matches!(info.codec.as_str(), "aac" | "alac"),
                _ => true,
            }
    }

    fn add_args(&self, args: &mut Vec<String>, info: &AudioInfo, extension: &str) -> Result<()> {
        if self.format == "flac" && !is_lossless(&info.codec) {
            return Err(Error::new(
                "LOSSY_SOURCE",
                "FLAC requires a genuine lossless source. Converting lossy audio cannot restore quality.",
            ));
        }
        let auto_bitrate = self.bitrate_kbps.is_none();
        let copy = self.copies_audio(info);
        match self.format {
            "mp3" => {
                args.extend(["-c:a", if copy { "copy" } else { "libmp3lame" }].map(String::from));
                if !copy && auto_bitrate {
                    args.extend(["-q:a", "2"].map(String::from));
                }
                args.extend(["-id3v2_version", "3", "-write_id3v1", "1"].map(String::from));
            }
            "m4a" => {
                args.extend(["-c:a", if copy { "copy" } else { "aac" }].map(String::from));
                if !copy && auto_bitrate {
                    args.extend(["-b:a", "256k"].map(String::from));
                }
                args.extend(["-movflags", "+faststart"].map(String::from));
            }
            "opus" => {
                args.extend(["-c:a", if copy { "copy" } else { "libopus" }].map(String::from));
                if !copy {
                    if auto_bitrate {
                        args.extend(["-b:a", "160k"].map(String::from));
                    }
                    args.extend(["-vbr", "on"].map(String::from));
                }
            }
            "flac" => {
                let codec = if copy { "copy" } else { "flac" };
                args.extend(["-c:a", codec].map(String::from));
            }
            _ => {
                args.extend(["-c:a", "copy"].map(String::from));
                if info.codec == "mp3" && extension == "mp3" {
                    args.extend(["-id3v2_version", "3"].map(String::from));
                }
            }
        }
        if let Some(bitrate) = self.bitrate_kbps {
            args.extend(["-b:a".into(), format!("{bitrate}k")]);
        }
        if let Some(filter) = &self.filter {
            args.extend(["-af".into(), filter.clone()]);
        }
        Ok(())
    }
}

const LOCAL_PROTOCOLS: &str = "file,pipe";
const FFMPEG_ARGS: [&str; 7] = [
    "-hide_banner",
    "-loglevel",
    "error",
    "-nostdin",
    "-n",
    "-protocol_whitelist",
    LOCAL_PROTOCOLS,
];

pub fn is_lossless(codec: &str) -> bool {
    let value = codec.to_ascii_lowercase();
    ["flac", "alac", "wavpack", "ape", "shorten", "tta", "pcm_"]
        .iter()
        .any(|prefix| value.starts_with(prefix))
}
pub(crate) fn path_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn filename_for(track: &Track, extension: &str, template: &str) -> Result<String> {
    if template.contains(['/', '\\'])
        || template.contains("..")
        || template.chars().any(|ch| ch <= '\u{001f}')
    {
        return Err(Error::new(
            "CONFIG",
            "Invalid filename template: directories are not allowed.",
        ));
    }
    if extension.is_empty()
        || extension.len() > 8
        || !extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(Error::new("FORMAT", "Invalid output extension."));
    }
    let pattern = regex::Regex::new(r"\{([^}]+)\}")
        .map_err(|_| Error::new("CONFIG", "Invalid filename template."))?;
    let fields = BTreeMap::from([
        ("title", track.title.clone()),
        (
            "artist",
            track
                .artist
                .clone()
                .unwrap_or_else(|| "Unknown Artist".into()),
        ),
        (
            "album",
            track
                .album
                .clone()
                .unwrap_or_else(|| "Unknown Album".into()),
        ),
        (
            "track",
            format!("{:0>2}", track.track_number.unwrap_or(0.0).to_string()),
        ),
        ("id", track.id.clone()),
    ]);
    for captures in pattern.captures_iter(template) {
        let key = captures.get(1).map_or("", |value| value.as_str());
        if !fields.contains_key(key) {
            return Err(Error::new(
                "CONFIG",
                format!("Unknown filename template field: {key}"),
            ));
        }
    }
    let rendered = pattern.replace_all(template, |captures: &regex::Captures<'_>| {
        safe_segment(
            fields
                .get(captures.get(1).map_or("", |value| value.as_str()))
                .map_or("", String::as_str),
        )
    });
    Ok(format!("{}.{}", safe_segment(&rendered), extension))
}

pub fn conversion_args(
    input: &str,
    output: &str,
    format: &str,
    info: &AudioInfo,
    track: &Track,
    artwork: Option<&str>,
) -> Result<Vec<String>> {
    conversion_with_encoding(
        input,
        output,
        &Encoding::automatic(format),
        info,
        track,
        artwork,
    )
}

fn conversion_with_encoding(
    input: &str,
    output: &str,
    encoding: &Encoding<'_>,
    info: &AudioInfo,
    track: &Track,
    artwork: Option<&str>,
) -> Result<Vec<String>> {
    let extension = Path::new(output)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let format = encoding.format;
    let attached_picture = ["mp3", "m4a", "flac"].contains(&format)
        || (format == "original" && ["mp3", "m4a", "flac", "mp4"].contains(&extension.as_str()));
    let mut args = FFMPEG_ARGS.map(String::from).to_vec();
    args.extend(["-i", input].map(String::from));
    if let Some(artwork) = artwork.filter(|_| attached_picture) {
        args.extend(["-protocol_whitelist", LOCAL_PROTOCOLS, "-i", artwork].map(String::from));
    }
    args.extend(["-map", "0:a:0", "-map_metadata", "0"].map(String::from));
    if artwork.is_some() && attached_picture {
        args.extend(
            [
                "-map",
                "1:v:0",
                "-c:v",
                "mjpeg",
                "-disposition:v:0",
                "attached_pic",
                "-metadata:s:v",
                "title=Cover",
                "-metadata:s:v",
                "comment=Cover (front)",
            ]
            .map(String::from),
        );
    } else if artwork.is_none() && info.has_artwork && attached_picture {
        args.extend(
            [
                "-map",
                "0:v?",
                "-c:v",
                "copy",
                "-disposition:v:0",
                "attached_pic",
            ]
            .map(String::from),
        );
    } else {
        args.push("-vn".into());
    }
    encoding.add_args(&mut args, info, &extension)?;
    let album = track.album.clone().or_else(|| {
        // An empty value clears an inherited album for explicit text-list rows.
        (track.is_spotify_text_entry() && info.tags.contains_key("album")).then(String::new)
    });
    let tags = [
        ("title", Some(track.title.clone())),
        ("artist", track.artist.clone()),
        ("album", album),
        ("album_artist", track.album_artist.clone()),
        ("date", track.release_date.clone()),
        ("track", track.track_number.map(|value| value.to_string())),
        ("disc", track.disc_number.map(|value| value.to_string())),
        ("genre", track.genre.clone()),
        ("ISRC", track.isrc.clone()),
        (
            "lyrics",
            track
                .extra
                .get("lyrics")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ),
    ];
    for (key, value) in tags {
        if let Some(value) = value {
            let pair = format!("{key}={value}");
            args.extend(["-metadata".into(), pair.clone()]);
            if ["opus", "ogg"].contains(&extension.as_str()) {
                args.extend(["-metadata:s:a:0".into(), pair]);
            }
        }
    }
    if encoding.tuned {
        // Comment is carried by MP3, MP4, FLAC and Vorbis-style tags. Preserve
        // the release's own comment when marking a copy.
        let mut comment = info.tags.get("comment").cloned().unwrap_or_default();
        if !info.has_tuned_marker() {
            if !comment.is_empty() {
                comment.push('\n');
            }
            comment.push_str(TUNED_COMMENT_LINE);
        }
        let pair = format!("comment={comment}");
        args.extend(["-metadata".into(), pair.clone()]);
        if ["opus", "ogg"].contains(&extension.as_str()) {
            args.extend(["-metadata:s:a:0".into(), pair]);
        }
    }
    args.push(output.into());
    Ok(args)
}

#[derive(Clone)]
pub struct AudioProcessor {
    runner: Arc<dyn Runner>,
    tools: Tools,
    allow_local: bool,
}
impl AudioProcessor {
    pub fn new(runner: Arc<dyn Runner>, tools: Tools, allow_local: bool) -> Self {
        Self {
            runner,
            tools: crate::runtime::bundled_tools(tools),
            allow_local,
        }
    }
    pub async fn probe(&self, file: &Path, cancel: CancellationToken) -> Result<AudioInfo> {
        let result = self
            .runner
            .run(
                &self.tools.ffprobe,
                &[
                    "-v",
                    "error",
                    "-print_format",
                    "json",
                    "-show_format",
                    "-show_streams",
                    "-protocol_whitelist",
                    LOCAL_PROTOCOLS,
                ]
                .map(String::from)
                .into_iter()
                .chain([path_arg(file)])
                .collect::<Vec<_>>(),
                RunOptions {
                    cancel,
                    timeout: Duration::from_secs(30),
                    ..RunOptions::default()
                },
            )
            .await?;
        let data = parse_json(&result.stdout)?;
        let streams = data["streams"].as_array().map_or(&[][..], Vec::as_slice);
        let audio = streams
            .iter()
            .find(|value| value["codec_type"] == "audio")
            .ok_or_else(|| Error::new("INVALID_AUDIO", "No playable audio stream found."))?;
        let format = &data["format"];
        let fields: IndexMap<_, _> = [&format["tags"], &audio["tags"]]
            .into_iter()
            .filter_map(Value::as_object)
            .flat_map(|object| object.iter())
            .collect();
        let tags = fields
            .into_iter()
            .filter_map(|(key, value)| {
                value
                    .as_str()
                    .map(|value| (key.to_lowercase(), value.to_owned()))
            })
            .collect();
        let numeric = |value: &Value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|value| value.parse::<f64>().ok()))
                .filter(|value| value.is_finite())
                .unwrap_or(0.0)
        };
        let duration = if format["duration"].is_null() {
            &audio["duration"]
        } else {
            &format["duration"]
        };
        let bitrate = if audio["bit_rate"].is_null() {
            &format["bit_rate"]
        } else {
            &audio["bit_rate"]
        };
        Ok(AudioInfo {
            duration: numeric(duration),
            codec: str(&audio["codec_name"]).unwrap_or_else(|| "unknown".into()),
            bitrate: numeric(bitrate) / 1000.0,
            tags,
            has_artwork: streams.iter().any(|value| {
                value["codec_type"] == "video"
                    && num(&value["disposition"]["attached_pic"]) == Some(1.0)
            }),
        })
    }
    pub async fn retag_album(
        &self,
        source: &Path,
        output: &Path,
        album: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<AudioInfo> {
        let picture_comment = output.extension().is_some_and(|ext| {
            ["opus", "ogg", "oga"]
                .iter()
                .any(|candidate| ext == *candidate)
        });
        let mut args = FFMPEG_ARGS.map(String::from).to_vec();
        args.extend(["-i".into(), path_arg(source)]);
        let mut picture_metadata = None;
        if picture_comment && self.probe(source, cancel.clone()).await?.has_artwork {
            let parent = output.parent().unwrap_or_else(|| Path::new("."));
            let staging = tempfile::tempdir_in(parent)?;
            let cover = staging.path().join("cover");
            let mut extract = FFMPEG_ARGS.map(String::from).to_vec();
            extract.extend(["-i".into(), path_arg(source)]);
            extract.extend(
                [
                    "-map",
                    "0:v:0",
                    "-frames:v",
                    "1",
                    "-c:v",
                    "copy",
                    "-f",
                    "image2",
                    "-update",
                    "1",
                ]
                .map(String::from),
            );
            extract.push(path_arg(&cover));
            self.runner
                .run(
                    &self.tools.ffmpeg,
                    &extract,
                    RunOptions {
                        cancel: cancel.clone(),
                        timeout: Duration::from_secs(30),
                        ..RunOptions::default()
                    },
                )
                .await?;
            let block = self.picture_comment(&cover, cancel.clone()).await?;
            let metadata = staging.path().join("cover.ffmeta");
            tokio::fs::write(
                &metadata,
                format!(
                    ";FFMETADATA1\nMETADATA_BLOCK_PICTURE={}\n",
                    block.replace('=', "\\=")
                ),
            )
            .await?;
            args.extend(
                [
                    "-protocol_whitelist",
                    LOCAL_PROTOCOLS,
                    "-f",
                    "ffmetadata",
                    "-i",
                ]
                .map(String::from),
            );
            args.push(path_arg(&metadata));
            picture_metadata = Some(staging);
        }
        args.extend(
            [
                "-map",
                if picture_comment { "0:a" } else { "0" },
                "-map_metadata",
                "0",
                "-c",
                "copy",
            ]
            .map(String::from),
        );
        if picture_metadata.is_some() {
            args.extend(["-map_metadata", "1"].map(String::from));
        }
        let tag = format!("album={}", album.unwrap_or_default());
        args.extend([
            "-metadata".into(),
            tag.clone(),
            "-metadata:s:a:0".into(),
            tag,
        ]);
        if output
            .extension()
            .is_some_and(|extension| extension == "mp3")
        {
            args.extend(["-id3v2_version", "3"].map(String::from));
        }
        args.push(path_arg(output));
        self.render(&args, output, cancel, Duration::from_secs(120))
            .await
    }

    pub async fn process(
        &self,
        source: &Path,
        staging: &Path,
        format: &str,
        track: &Track,
        cancel: CancellationToken,
        warn: Option<LineReporter>,
    ) -> Result<ProcessedAudio> {
        self.process_with_encoding(
            source,
            staging,
            &Encoding::automatic(format),
            track,
            cancel,
            warn,
        )
        .await
    }

    /// Convert the whole track in a private staging directory.
    pub async fn process_tuned(
        &self,
        source: &Path,
        staging: &Path,
        options: &TuneOptions,
        track: &Track,
        cancel: CancellationToken,
    ) -> Result<ProcessedAudio> {
        let encoding = options.encoding()?;
        check_tune_source(source, &cancel).await?;
        self.process_with_encoding(source, staging, &encoding, track, cancel, None)
            .await
    }

    pub async fn process_download(
        &self,
        source: &Path,
        staging: &Path,
        options: &TuneOptions,
        track: &Track,
        cancel: CancellationToken,
        warn: Option<LineReporter>,
    ) -> Result<ProcessedAudio> {
        let mut encoding = options.encoding()?;
        encoding.tuned = false;
        self.process_with_encoding(source, staging, &encoding, track, cancel, warn)
            .await
    }

    /// Render an audition excerpt in a fresh, caller-owned staging directory.
    pub async fn tune_preview(
        &self,
        input: &Path,
        staging: &Path,
        options: &TuneOptions,
        start: f64,
        duration: f64,
        cancel: CancellationToken,
    ) -> Result<PathBuf> {
        if !start.is_finite() || start < 0.0 || !duration.is_finite() || duration <= 0.0 {
            return Err(Error::new("PREVIEW", "Choose a valid preview time range."));
        }
        let encoding = options.encoding()?;
        check_tune_source(input, &cancel).await?;
        let info = self.probe(input, cancel.clone()).await?;
        if info.duration > 0.0 && start >= info.duration {
            return Err(Error::new(
                "PREVIEW",
                "The preview must start before the end of the track.",
            ));
        }
        let copies_audio = encoding.copies_audio(&info);
        let extension = if copies_audio {
            // Decoding makes the trim sample-accurate, including for stream-copy exports.
            "wav".into()
        } else {
            encoding.extension(input, &info)
        };
        let file = staging.join(format!("preview.{extension}"));
        let mut args = FFMPEG_ARGS.map(String::from).to_vec();
        args.extend([
            "-ss".into(),
            format!("{start:.6}"),
            "-i".into(),
            path_arg(input),
        ]);
        args.extend(
            [
                "-map",
                "0:a:0",
                "-vn",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
            ]
            .map(String::from),
        );
        args.extend(["-t".into(), format!("{duration:.6}")]);
        if copies_audio {
            args.extend(["-c:a", "pcm_f32le"].map(String::from));
        } else {
            encoding.add_args(&mut args, &info, &extension)?;
        }
        args.push(path_arg(&file));
        self.render(&args, &file, cancel, Duration::from_secs(30))
            .await?;
        Ok(file)
    }

    async fn process_with_encoding(
        &self,
        source: &Path,
        staging: &Path,
        encoding: &Encoding<'_>,
        track: &Track,
        cancel: CancellationToken,
        warn: Option<LineReporter>,
    ) -> Result<ProcessedAudio> {
        let info = self.probe(source, cancel.clone()).await?;
        let extension = encoding.extension(source, &info);
        let file = staging.join(format!("processed.{extension}"));
        let picture_comment = ["opus", "ogg"].contains(&extension.as_str());
        let mut artwork = None;
        if let Some(url) = track
            .artwork_url
            .as_ref()
            .filter(|_| !info.has_artwork || picture_comment)
        {
            match self.artwork(url, staging, cancel.clone()).await {
                Ok(value) => artwork = Some(value),
                Err(error) if cancel.is_cancelled() || error.is_cancelled() => {
                    return Err(Error::cancelled());
                }
                Err(_) => {
                    if let Some(warn) = &warn {
                        warn(
                            "Cover artwork could not be retrieved; audio metadata will still be written.",
                        );
                    }
                }
            }
        }
        let mut args = conversion_with_encoding(
            &path_arg(source),
            &path_arg(&file),
            encoding,
            &info,
            track,
            artwork
                .as_ref()
                .map(|value| value.to_string_lossy())
                .as_deref(),
        )?;
        if picture_comment && artwork.is_none() && info.has_artwork {
            let file = staging.join("existing-cover.jpg");
            remove_if_exists(&file).await?;
            self.runner
                .run(
                    &self.tools.ffmpeg,
                    &[
                        "-v".into(),
                        "error".into(),
                        "-nostdin".into(),
                        "-n".into(),
                        "-protocol_whitelist".into(),
                        LOCAL_PROTOCOLS.into(),
                        "-i".into(),
                        path_arg(source),
                        "-map".into(),
                        "0:v:0".into(),
                        "-vf".into(),
                        "scale=512:512:force_original_aspect_ratio=decrease".into(),
                        "-frames:v".into(),
                        "1".into(),
                        "-q:v".into(),
                        "8".into(),
                        path_arg(&file),
                    ],
                    RunOptions {
                        cancel: cancel.clone(),
                        timeout: Duration::from_secs(30),
                        ..RunOptions::default()
                    },
                )
                .await?;
            artwork = Some(file);
        }
        if let Some(artwork) = artwork.filter(|_| picture_comment) {
            let block = self.picture_comment(&artwork, cancel.clone()).await?;
            args.splice(
                args.len() - 1..args.len() - 1,
                [
                    "-metadata".into(),
                    format!("METADATA_BLOCK_PICTURE={block}"),
                ],
            );
        }
        remove_if_exists(&file).await?;
        let info = self
            .render(&args, &file, cancel, Duration::from_secs(30 * 60))
            .await?;
        Ok(ProcessedAudio {
            file,
            extension,
            info,
        })
    }

    async fn picture_comment(&self, file: &Path, cancel: CancellationToken) -> Result<String> {
        if tokio::fs::metadata(file).await?.len() > 10 * 1024 * 1024 {
            return Err(Error::new("ARTWORK", "Artwork exceeds 10 MiB."));
        }
        let image = tokio::fs::read(file).await?;
        let mime = if image.starts_with(&[0xff, 0xd8, 0xff]) {
            b"image/jpeg".as_slice()
        } else if image.starts_with(b"\x89PNG\r\n\x1a\n") {
            b"image/png".as_slice()
        } else {
            return Err(Error::new(
                "ARTWORK",
                "Unsupported cover image for Ogg audio.",
            ));
        };
        let result = self
            .runner
            .run(
                &self.tools.ffprobe,
                &[
                    "-v".into(),
                    "error".into(),
                    "-show_entries".into(),
                    "stream=width,height".into(),
                    "-of".into(),
                    "json".into(),
                    "-protocol_whitelist".into(),
                    LOCAL_PROTOCOLS.into(),
                    path_arg(file),
                ],
                RunOptions {
                    cancel,
                    ..RunOptions::default()
                },
            )
            .await?;
        let data = parse_json(&result.stdout)?;
        let info = &data["streams"][0];
        encode_picture_block(
            &image,
            mime,
            num(&info["width"]).unwrap_or(512.0) as u32,
            num(&info["height"]).unwrap_or(512.0) as u32,
        )
    }

    async fn render(
        &self,
        args: &[String],
        file: &Path,
        cancel: CancellationToken,
        timeout: Duration,
    ) -> Result<AudioInfo> {
        // Some FFmpeg versions exit successfully when -n skips an existing output.
        match tokio::fs::symlink_metadata(file).await {
            Ok(_) => return Err(Error::new("EXISTS", "The audio output already exists.")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.runner
            .run(
                &self.tools.ffmpeg,
                args,
                RunOptions {
                    cancel: cancel.clone(),
                    timeout,
                    ..RunOptions::default()
                },
            )
            .await?;
        let output = self.probe(file, cancel).await?;
        if tokio::fs::metadata(file).await?.len() == 0 || output.duration <= 0.0 {
            return Err(Error::new(
                "INVALID_AUDIO",
                "Audio processing produced an empty file.",
            ));
        }
        Ok(output)
    }
    async fn artwork(
        &self,
        url: &str,
        staging: &Path,
        cancel: CancellationToken,
    ) -> Result<PathBuf> {
        validate_url(url, self.allow_local)?;
        let proxy = if self.allow_local {
            None
        } else {
            Some(crate::network::PublicProxy::start(&cancel).await?)
        };
        let mut client = client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20));
        if let Some(proxy) = &proxy {
            client = client.proxy(
                reqwest::Proxy::all(proxy.url())
                    .map_err(|_| Error::new("ARTWORK", "Artwork unavailable."))?,
            );
        }
        let client = client
            .build()
            .map_err(|_| Error::new("ARTWORK", "Artwork unavailable."))?;
        let raw = staging.join("cover.image");
        let file = staging.join("cover.jpg");
        let download = async {
            let response = client
                .get(url)
                .send()
                .await
                .map_err(|_| Error::new("ARTWORK", "Artwork unavailable."))?;
            if !response.status().is_success()
                || !response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.to_ascii_lowercase().starts_with("image/"))
            {
                return Err(Error::new("ARTWORK", "Artwork unavailable."));
            }
            let mut bytes = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| Error::new("ARTWORK", "Artwork unavailable."))?;
                if bytes.len().saturating_add(chunk.len()) > 10 * 1024 * 1024 {
                    return Err(Error::new("ARTWORK", "Artwork exceeds 10 MB."));
                }
                bytes.extend_from_slice(&chunk);
            }
            tokio::fs::write(&raw, bytes).await?;
            Ok(())
        };
        tokio::select! { biased; _ = cancel.cancelled() => return Err(Error::cancelled()), result = download => result? }
        remove_if_exists(&file).await?;
        self.runner
            .run(
                &self.tools.ffmpeg,
                &[
                    "-v".into(),
                    "error".into(),
                    "-nostdin".into(),
                    "-n".into(),
                    "-protocol_whitelist".into(),
                    LOCAL_PROTOCOLS.into(),
                    "-i".into(),
                    path_arg(&raw),
                    "-vf".into(),
                    "scale=512:512:force_original_aspect_ratio=decrease".into(),
                    "-frames:v".into(),
                    "1".into(),
                    "-q:v".into(),
                    "8".into(),
                    path_arg(&file),
                ],
                RunOptions {
                    cancel,
                    timeout: Duration::from_secs(30),
                    ..RunOptions::default()
                },
            )
            .await?;
        if tokio::fs::metadata(&file).await?.len() > 90_000 {
            return Err(Error::new(
                "ARTWORK",
                "Artwork is too large to embed safely.",
            ));
        }
        Ok(file)
    }
}

async fn check_tune_source(source: &Path, cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(Error::cancelled());
    }
    if !tokio::fs::symlink_metadata(source).await?.is_file() {
        return Err(Error::new("UNSAFE_PATH", "Choose a regular audio file."));
    }
    Ok(())
}

async fn remove_if_exists(file: &Path) -> Result<()> {
    match tokio::fs::remove_file(file).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
pub fn picture_block(image: &[u8], width: u32, height: u32) -> Result<String> {
    encode_picture_block(image, b"image/jpeg", width, height)
}

fn encode_picture_block(image: &[u8], mime: &[u8], width: u32, height: u32) -> Result<String> {
    let size = u32::try_from(image.len())
        .map_err(|_| Error::new("ARTWORK", "Artwork is too large to embed safely."))?;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&3_u32.to_be_bytes());
    bytes.extend_from_slice(&(mime.len() as u32).to_be_bytes());
    bytes.extend_from_slice(mime);
    for value in [0, width, height, 24, 0, size] {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    bytes.extend_from_slice(image);
    Ok(STANDARD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use musicdl_core::types::EqBands;

    #[test]
    fn flat_eq_skips_filters_and_active_eq_leaves_headroom() {
        assert_eq!(Equalizer::default().filter().unwrap(), None);
        let filter = Equalizer {
            gains: EqBands::Legacy([2, -3, 6, -12, 12]),
        }
        .filter()
        .unwrap()
        .unwrap();
        assert!(filter.starts_with(&format!("{EQ_TIMELINE},volume=-12dB:")));
        for (frequency, gain) in [(80, 2), (250, -3), (1000, 6), (4000, -12), (10000, 12)] {
            assert!(filter.contains(&format!("equalizer=f={frequency}:t=q:w=1:g={gain}:")));
        }
        assert!(filter.ends_with(EQ_LIMITER));
        let cuts = Equalizer {
            gains: EqBands::Legacy([0, 0, -6, 0, 0]),
        }
        .filter()
        .unwrap()
        .unwrap();
        assert!(cuts.starts_with(&format!("{EQ_TIMELINE},equalizer=f=1000:")));
        assert_eq!(cuts.matches("equalizer=").count(), 1);
        for gain in [-13, 13] {
            assert_eq!(
                Equalizer {
                    gains: EqBands::Legacy([gain, 0, 0, 0, 0]),
                }
                .filter()
                .unwrap_err()
                .code,
                "EQUALIZER"
            );
        }
    }

    #[test]
    fn stored_jobs_keep_their_eq_layout_and_compare_by_encoding() {
        use musicdl_core::types::{AudioTuning, JobDownloadOptions};
        let tuning = |gains| {
            serde_json::from_value::<JobDownloadOptions>(
                serde_json::json!({"tuning": {"bitrateKbps": 320, "gains": gains}}),
            )
            .unwrap()
            .tuning
            .unwrap()
        };
        let old = tuning(serde_json::json!([6, 2, 0, 0, 0]));
        let new = tuning(serde_json::json!([6, 2, 0, 0, 0, 0]));
        let filter = |tuning: &AudioTuning| {
            TuneOptions::from_tuning("mp3", tuning)
                .equalizer
                .filter()
                .unwrap()
                .unwrap()
        };
        assert!(filter(&old).contains("equalizer=f=80:"));
        assert!(filter(&new).contains("equalizer=f=60:"));
        assert!(!old.matches_encoding(&new));
        assert!(
            tuning(serde_json::json!([0, 0, 0, 0, 0]))
                .matches_encoding(&AudioTuning::defaults("mp3"))
        );

        let all_bands = tuning(serde_json::json!([1, -2, 3, -4, 5, -6]));
        let new_filter = filter(&all_bands);
        for (frequency, gain) in [
            (60, 1),
            (150, -2),
            (400, 3),
            (1000, -4),
            (2400, 5),
            (15000, -6),
        ] {
            assert!(new_filter.contains(&format!("equalizer=f={frequency}:t=q:w=1:g={gain}:")));
        }
    }

    #[test]
    fn eq_limiter_preserves_duration_and_limits_peaks_on_short_inputs() {
        for sample_rate in [44_100, 48_000] {
            let source = format!("aevalsrc=1.2:s={sample_rate}:d=0.002");
            let original = render_test_pcm(&source, None);
            let limited = render_test_pcm(&source, Some(EQ_LIMITER));
            assert_eq!(limited.len(), original.len());
            assert!(
                limited
                    .iter()
                    .all(|&sample| (0.949..=0.951).contains(&sample))
            );
        }
    }

    #[test]
    fn eq_limiter_keeps_every_sample_aligned_when_no_limiting_is_needed() {
        // Use different signals on both channels so shifts or channel mixing are observable.
        for sample_rate in [8_000, 44_100, 48_000, 96_000] {
            for duration in [0.002, 0.025] {
                let source = format!(
                    "aevalsrc=0.2+0.1*sin(n/18)|0.4+0.1*cos(n/15):s={sample_rate}:d={duration}"
                );
                let original = render_test_pcm(&source, None);
                let filter = format!("{EQ_TIMELINE},{EQ_LIMITER}");
                assert_eq!(render_test_pcm(&source, Some(&filter)), original);
            }
        }
    }

    #[test]
    fn eq_limiter_preserves_length_when_the_audio_starts_late() {
        let source = "aevalsrc=1.2:s=48000:d=0.002";
        let shifted = format!("asetpts=PTS+0.02/TB,{EQ_TIMELINE},{EQ_LIMITER}");
        let limited = render_test_pcm(source, Some(&shifted));

        assert_eq!(limited.len(), 96);
        assert!(limited[0] >= 0.949, "unexpected silence before the signal");
    }

    #[test]
    fn eq_limiter_preserves_an_internal_timestamp_gap_at_its_original_sample() {
        let source = "aevalsrc=0.2+0.1*sin(n/18)|0.4+0.1*cos(n/15):s=48000:d=0.1";
        let original = render_test_pcm(source, None);
        let gap_start = 1024 * 2;
        for frames in [1, 12_000] {
            let filter =
                format!("asetpts='PTS+if(gte(N,1024),{frames},0)',{EQ_TIMELINE},{EQ_LIMITER}");
            let actual = render_test_pcm(source, Some(&filter));
            let gap_end = gap_start + frames * 2;

            assert_eq!(actual.len(), original.len() + frames * 2);
            assert_eq!(&actual[..gap_start], &original[..gap_start]);
            assert!(
                actual[gap_start..gap_end]
                    .iter()
                    .all(|&sample| sample == 0.0)
            );
            assert_eq!(&actual[gap_end..], &original[gap_start..]);
        }
    }

    #[test]
    fn eq_limiter_keeps_overlapping_samples_and_the_full_gap_after_them() {
        let source = "aevalsrc=0.2+0.1*sin(n/18)|0.4+0.1*cos(n/15):s=48000:d=0.1";
        let original = render_test_pcm(source, None);
        // Shift timestamps back 5 ms at the second frame, then make a forward gap.
        let gap_start = 3072 * 2;
        for gap in [0, 1, 12_000] {
            let filter = format!(
                "asetpts='PTS-240*gte(N,1024)+{gap}*gte(N,3072)',{EQ_TIMELINE},{EQ_LIMITER}"
            );
            let actual = render_test_pcm(source, Some(&filter));
            let gap_end = gap_start + gap * 2;

            assert_eq!(actual.len(), original.len() + gap * 2);
            assert_eq!(&actual[..gap_start], &original[..gap_start]);
            assert!(
                actual[gap_start..gap_end]
                    .iter()
                    .all(|&sample| sample == 0.0)
            );
            assert_eq!(&actual[gap_end..], &original[gap_start..]);
        }
    }

    #[test]
    fn eq_limiter_ignores_timestamp_rounding_and_preserves_real_discontinuities() {
        let source = "aevalsrc=0.2+0.1*sin(n/18)|0.4+0.1*cos(n/15):s=44100:d=0.25:n=733";
        let original = render_test_pcm(source, None);
        let gap_start = 733 * 4 * 2;
        // Starting between ticks gives rounding a nonzero phase.
        for offset in [0, 19] {
            for (overlap, gap) in [(0, 0), (441, 0), (0, 4410), (441, 4410)] {
                let filter = format!(
                    "asetpts='PTS+{offset}-{overlap}*gte(N,733)+{gap}*gte(N,2932)',\
                     asettb=1/1000,{EQ_TIMELINE},{EQ_LIMITER}"
                );
                let actual = render_test_pcm(source, Some(&filter));
                // Rounded timestamps resolve the gap width to one input tick.
                // Continuous and overlap-only cases must be sample exact.
                let tolerance = if gap == 0 { 0 } else { 45 * 2 };
                assert!(
                    actual.len().abs_diff(original.len() + gap * 2) <= tolerance,
                    "offset {offset}, overlap {overlap}, gap {gap}"
                );
                let gap_end = gap_start + (actual.len() - original.len());
                assert!(actual[..gap_start] == original[..gap_start]);
                assert!(
                    actual[gap_start..gap_end]
                        .iter()
                        .all(|&sample| sample == 0.0)
                );
                assert!(actual[gap_end..] == original[gap_start..]);
            }
        }
    }

    #[test]
    fn eq_limiter_preserves_a_one_tick_gap_on_a_millisecond_clock() {
        let source = "aevalsrc=0.2+0.1*sin(n/18)|0.4+0.1*cos(n/15):s=48000:d=0.12:n=480";
        let original = render_test_pcm(source, None);
        let gap_start = 1440 * 2;
        // At negative half ticks FFmpeg rounds toward the more negative tick.
        // Crossing zero can therefore look like a one-tick jump in continuous audio.
        for offset in [0, -24, 24, -504] {
            for (overlap, gap) in [(0, 0), (48, 0), (0, 48), (48, 48)] {
                let filter = format!(
                    "asetpts='PTS+{offset}-{overlap}*gte(N,480)+{gap}*gte(N,1440)',\
                     asettb=1/1000,{EQ_TIMELINE},{EQ_LIMITER}"
                );
                let actual = render_test_pcm(source, Some(&filter));
                let gap_end = gap_start + gap * 2;

                assert_eq!(
                    actual.len(),
                    original.len() + gap * 2,
                    "{offset} {overlap} {gap}"
                );
                assert!(actual[..gap_start] == original[..gap_start]);
                assert!(
                    actual[gap_start..gap_end]
                        .iter()
                        .all(|&sample| sample == 0.0)
                );
                assert!(actual[gap_end..] == original[gap_start..]);
            }
        }
    }

    fn render_test_pcm(source: &str, filter: Option<&str>) -> Vec<f64> {
        let mut command = std::process::Command::new("ffmpeg");
        command.args(["-v", "error", "-f", "lavfi", "-i", source]);
        if let Some(filter) = filter {
            command.args(["-af", filter]);
        }
        let result = command.args(["-f", "f32le", "pipe:1"]).output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let (frames, trailing) = result.stdout.as_chunks::<4>();
        assert!(trailing.is_empty());
        frames
            .iter()
            .map(|&bytes| f64::from(f32::from_le_bytes(bytes)))
            .collect()
    }

    #[test]
    fn six_band_headroom_ignores_boosts_above_the_source_bandwidth() {
        let filter = Equalizer {
            gains: EqBands::Six([0, 0, 0, 0, 0, 6]),
        }
        .filter()
        .unwrap()
        .unwrap();
        let measure = |sample_rate, filter: Option<&str>| {
            let samples = render_test_pcm(&format!("sine=f=500:r={sample_rate}:d=0.2"), filter);
            let centered = &samples[300..samples.len() - 300];
            (centered.iter().map(|value| value * value).sum::<f64>() / centered.len() as f64).sqrt()
        };
        let narrow = measure(16_000, Some(&filter)) / measure(16_000, None);
        assert!(
            (narrow - 1.0).abs() < 0.01,
            "narrow source volume ratio: {narrow}"
        );
        let wide = measure(48_000, Some(&filter)) / measure(48_000, None);
        assert!(
            (wide - 10_f64.powf(-6.0 / 20.0)).abs() < 0.01,
            "wide source volume ratio: {wide}"
        );
    }

    #[test]
    fn tune_encoding_validates_targets_and_forces_encoding_for_changes() {
        for (format, source, codec, targets) in [
            ("mp3", "mp3", "libmp3lame", &[128, 192, 256, 320][..]),
            ("m4a", "aac", "aac", &[128, 192, 256, 320][..]),
            ("opus", "opus", "libopus", &[96, 128, 160, 192, 256][..]),
            ("flac", "flac", "flac", &[][..]),
        ] {
            assert_eq!(bitrate_choices(format), targets);
            let info = AudioInfo {
                codec: source.into(),
                ..AudioInfo::default()
            };
            let mut options = TuneOptions {
                format: format.into(),
                bitrate_kbps: None,
                equalizer: Equalizer::default(),
            };
            let args_for = |options: &TuneOptions| {
                let mut args = Vec::new();
                options.encoding()?.add_args(&mut args, &info, format)?;
                Ok::<_, Error>(args)
            };
            assert_eq!(&args_for(&options).unwrap()[0..2], ["-c:a", "copy"]);
            for &bitrate in targets {
                options.bitrate_kbps = Some(bitrate);
                let args = args_for(&options).unwrap();
                assert_eq!(&args[0..2], ["-c:a", codec]);
                assert!(
                    args.windows(2)
                        .any(|pair| pair == ["-b:a", &format!("{bitrate}k")])
                );
                assert!(!args.iter().any(|arg| arg == "-q:a" || arg == "-af"));
            }
            options.bitrate_kbps = Some(1);
            assert_eq!(args_for(&options).unwrap_err().code, "BITRATE");
            options.bitrate_kbps = None;
            options.equalizer.gains.gains_mut()[0] = 2;
            let args = args_for(&options).unwrap();
            assert_eq!(&args[0..2], ["-c:a", codec]);
            assert!(args.iter().any(|arg| arg == "-af"));
        }

        assert!(bitrate_choices("original").is_empty());
        let mut options = TuneOptions {
            format: "original".into(),
            bitrate_kbps: Some(128),
            equalizer: Equalizer::default(),
        };
        assert!(matches!(options.encoding(), Err(error) if error.code == "BITRATE"));
        options.bitrate_kbps = None;
        options.equalizer.gains.gains_mut()[0] = 3;
        assert!(matches!(options.encoding(), Err(error) if error.code == "FORMAT"));
    }
}
