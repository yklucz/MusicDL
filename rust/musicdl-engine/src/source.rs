use crate::manager::effective_tuning;
use async_trait::async_trait;
use musicdl_core::{
    error::{Error, Result},
    safety::{contained, redact},
    settings::Settings,
    types::{Job, Progress, ResolvedInput, Track},
};
use musicdl_library::check_cancel;
use musicdl_media::{
    audio::{AudioInfo, AudioProcessor, ProcessedAudio, TuneOptions},
    process::{RunOptions, Runner},
    resolver::Resolver,
    runtime::ProviderRuntime,
    ytdlp::{with_deno, yt_download_args},
};
use serde_json::Value;
use std::{
    path::Path,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub type ProgressHandler = Arc<dyn Fn(Progress, &Track) -> Result<()> + Send + Sync>;
pub struct PipelineOutput {
    pub audio: ProcessedAudio,
    pub track: Track,
}

#[async_trait]
pub trait DownloadPipeline: Send + Sync {
    async fn probe_audio(&self, _: &Path, _: CancellationToken) -> Result<AudioInfo> {
        Err(Error::new("PROBE", "Audio probing is unavailable."))
    }
    async fn retag_album(
        &self,
        _: &Path,
        _: &Path,
        _: Option<&str>,
        _: CancellationToken,
    ) -> Result<AudioInfo> {
        Err(Error::new("METADATA", "Album tag updates are unavailable."))
    }
    async fn run(
        &self,
        job: &mut Job,
        staging: &Path,
        cancel: CancellationToken,
        update: ProgressHandler,
    ) -> Result<PipelineOutput>;
}

pub fn parse_progress(line: &str) -> Option<Progress> {
    let offset = line.find("MUSICDL_PROGRESS ")? + "MUSICDL_PROGRESS ".len();
    let value: Value = serde_json::from_str(&line[offset..]).ok()?;
    let number = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
    };
    let total = number("total_bytes").or_else(|| number("total_bytes_estimate"));
    let percent = number("downloaded_bytes")
        .zip(total)
        .and_then(|(downloaded, total)| {
            (total != 0.0).then(|| (downloaded / total * 100.0).clamp(0.0, 100.0))
        });
    Some(Progress {
        stage: "downloading".into(),
        percent,
        speed: number("speed"),
        eta: number("eta"),
        ..Progress::default()
    })
}

pub struct SourcePipeline {
    runner: Arc<dyn Runner>,
    config: Arc<RwLock<Settings>>,
    audio: Arc<AudioProcessor>,
}

impl SourcePipeline {
    pub fn new(
        runner: Arc<dyn Runner>,
        config: Arc<RwLock<Settings>>,
        audio: Arc<AudioProcessor>,
    ) -> Self {
        Self {
            runner,
            config,
            audio,
        }
    }
}

#[async_trait]
impl DownloadPipeline for SourcePipeline {
    async fn probe_audio(&self, file: &Path, cancel: CancellationToken) -> Result<AudioInfo> {
        self.audio.probe(file, cancel).await
    }

    async fn retag_album(
        &self,
        source: &Path,
        output: &Path,
        album: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<AudioInfo> {
        self.audio.retag_album(source, output, album, cancel).await
    }

    async fn run(
        &self,
        job: &mut Job,
        staging: &Path,
        cancel: CancellationToken,
        update: ProgressHandler,
    ) -> Result<PipelineOutput> {
        let config = self
            .config
            .read()
            .map_err(|_| Error::new("CONFIG", "Settings lock failed."))?
            .clone();
        let mut track = job.track.clone();
        if track.provider == "spotify" && job.format == "flac" {
            return Err(Error::new(
                "LOSSY_SOURCE",
                "Spotify matching uses lossy YouTube sources. Choose MP3, M4A, Opus or original instead of FLAC.",
            ));
        }
        if track.provider != "spotify" && track.confidence != "manual" {
            let resolved = Resolver::new(
                self.runner.clone(),
                config.tools.clone(),
                config.allow_local_urls,
            )
            .resolve(&track.url, cancel.clone(), None)
            .await?;
            let ResolvedInput::Track { track: enriched } = resolved else {
                return Err(Error::new(
                    "SELECTION",
                    "A selected track unexpectedly resolved to a collection. Paste an individual track URL.",
                ));
            };
            let mut enriched = enriched;
            enriched.key = track.key.clone();
            enriched.url = track.url.clone();
            enriched.album = track.album.or(enriched.album);
            enriched.track_number = track.track_number.or(enriched.track_number);
            track = enriched;
        }
        // Match the source pipeline's in-memory enrichment before downloading:
        // history retains actual metadata even if no progress event is emitted.
        // Persisted job metadata still changes only through existing progress.
        job.track = track.clone();
        let runtime = ProviderRuntime::discover(&config.tools);
        let operation = cancel.child_token();
        let spotify = track.provider == "spotify";
        let mut catalog_track = None;
        let matched = if spotify {
            update(
                Progress {
                    stage: "matching audio on YouTube".into(),
                    ..Progress::default()
                },
                &track,
            )?;
            let resolver = Resolver::new(
                self.runner.clone(),
                config.tools.clone(),
                config.allow_local_urls,
            );
            if !track.is_spotify_text_entry()
                && (track.confidence == "manual"
                    || track.artist.as_deref().is_none_or(str::is_empty))
            {
                let ResolvedInput::Track { track: original } = resolver
                    .resolve(&track.url, operation.clone(), None)
                    .await?
                else {
                    return Err(Error::new(
                        "METADATA",
                        "The original Spotify recording could not be resolved.",
                    ));
                };
                catalog_track = Some(original);
            }
            let assessment = resolver
                .assess_spotify_audio(catalog_track.as_ref().unwrap_or(&track), operation.clone())
                .await?;
            track
                .extra
                .insert("matchConfidence".into(), assessment.confidence.into());
            let Some(matched) = assessment.track else {
                track.extra.remove("matchedYouTubeUrl");
                if let Some(candidate) = assessment.best_rejected {
                    track
                        .extra
                        .insert("bestCandidateTitle".into(), candidate.title.into());
                    track
                        .extra
                        .insert("bestCandidateUrl".into(), candidate.url.into());
                }
                job.track = track;
                return Err(Error::new(
                    "NO_MATCH",
                    format!(
                        "No reliable YouTube match found ({}% confidence, {}% required).",
                        assessment.confidence,
                        musicdl_media::ytdlp::SPOTIFY_MATCH_THRESHOLD,
                    ),
                ));
            };
            track
                .extra
                .insert("matchedYouTubeUrl".into(), matched.url.clone().into());
            job.track = track.clone();
            update(
                Progress {
                    stage: "YouTube match selected".into(),
                    ..Progress::default()
                },
                &track,
            )?;
            Some(matched)
        } else {
            None
        };
        let download_track = matched.as_ref().unwrap_or(&track);
        let callback_error = Arc::new(Mutex::new(None));
        let captured_track = track.clone();
        let progress = update.clone();
        let error_slot = callback_error.clone();
        let child_cancel = operation.clone();
        let line = Arc::new(move |line: &str| {
            if let Some(value) = parse_progress(line)
                && let Err(error) = progress(value, &captured_track)
            {
                if let Ok(mut slot) = error_slot.lock() {
                    *slot = Some(error);
                }
                child_cancel.cancel();
            }
        });
        check_cancel(&operation)?;
        let output = self
            .runner
            .run(
                &runtime.tools.ytdlp,
                &with_deno(
                    yt_download_args(
                        download_track,
                        &staging.join("source.%(ext)s"),
                        job.format == "flac",
                        !config.allow_local_urls,
                    ),
                    &runtime.deno,
                ),
                RunOptions {
                    cancel: operation.clone(),
                    timeout: Duration::from_secs(3600),
                    on_line: Some(line),
                    path_prepend: runtime.path_prepend,
                    public_ytdlp: !config.allow_local_urls,
                    ..RunOptions::default()
                },
            )
            .await;
        if let Some(error) = callback_error
            .lock()
            .map_err(|_| Error::new("IO", "Progress lock failed."))?
            .take()
        {
            return Err(error);
        }
        let output = output?;
        check_cancel(&cancel)?;
        let mut entries = tokio::fs::read_dir(staging).await?;
        let mut sources = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(extension) = name.strip_prefix("source.") else {
                continue;
            };
            if extension.is_empty()
                || extension.len() > 8
                || !extension.bytes().all(|ch| ch.is_ascii_alphanumeric())
                || ["part", "ytdl", "json", "jpg", "png", "webp"]
                    .iter()
                    .any(|excluded| extension.eq_ignore_ascii_case(excluded))
            {
                continue;
            }
            sources.push(entry.path());
        }
        if sources.len() != 1 {
            let reason = if sources.is_empty() {
                "yt-dlp finished without producing audio."
            } else {
                "yt-dlp produced multiple possible audio files."
            };
            let diagnostic = if spotify {
                redact(if output.stderr.trim().is_empty() {
                    &output.stdout
                } else {
                    &output.stderr
                })
            } else {
                String::new()
            };
            let retryable = [
                "timeout",
                "timed out",
                "connection",
                "network",
                "429",
                "502",
                "503",
                "504",
            ]
            .iter()
            .any(|word| diagnostic.to_lowercase().contains(word));
            return Err(Error {
                code: "INVALID_AUDIO".into(),
                message: format!(
                    "{reason} No file was published.{}",
                    if diagnostic.trim().is_empty() {
                        String::new()
                    } else {
                        format!(
                            " Provider: {}",
                            diagnostic
                                .chars()
                                .rev()
                                .take(1500)
                                .collect::<String>()
                                .chars()
                                .rev()
                                .collect::<String>()
                        )
                    }
                ),
                retryable,
            });
        }
        let source = &sources[0];
        let info = tokio::fs::symlink_metadata(source).await?;
        if !contained(staging, source) || !info.is_file() || info.file_type().is_symlink() {
            return Err(Error::new("UNSAFE_PATH", "Invalid downloaded file."));
        }
        update(
            Progress {
                stage: "processing".into(),
                ..Progress::default()
            },
            &track,
        )?;
        let mut tags = track.clone();
        if spotify
            && std::env::var("MUSICDL_LYRICS").as_deref() == Ok("1")
            && let Some(lyrics) = musicdl_media::lyrics::lookup(
                catalog_track.as_ref().unwrap_or(&track),
                cancel.clone(),
            )
            .await
        {
            tags.extra.insert("lyrics".into(), lyrics.into());
        }
        check_cancel(&cancel)?;
        let warning_track = track.clone();
        let warnings = update;
        let tuning = effective_tuning(job.download_options.as_ref());
        let audio = self
            .audio
            .process_download(
                source,
                staging,
                &TuneOptions::from_tuning(&job.format, &tuning),
                &tags,
                cancel,
                Some(Arc::new(move |message: &str| {
                    let _ = warnings(
                        Progress {
                            stage: message.into(),
                            ..Progress::default()
                        },
                        &warning_track,
                    );
                })),
            )
            .await?;
        Ok(PipelineOutput { audio, track })
    }
}
