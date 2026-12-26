use std::{
    ffi::OsString, io::ErrorKind, path::Path, process::Stdio, sync::atomic::Ordering,
    time::Duration,
};

use musicdl_core::error::{Error, Result};
use rtrb::Producer;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::oneshot,
    time::sleep,
};
use tokio_util::sync::CancellationToken;

use crate::{
    Request, Session, diagnostic,
    output::{self, Format, Output},
};

pub(crate) fn missing_file(metadata: &std::io::Result<std::fs::Metadata>) -> bool {
    match metadata {
        Ok(metadata) => !metadata.is_file(),
        Err(error) => matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
    }
}

pub(crate) async fn path_missing(path: &Path) -> bool {
    missing_file(&tokio::fs::metadata(path).await)
}

fn missing_error() -> Error {
    Error::new(
        "PLAYBACK_MISSING",
        "Could not open the selected audio file. The file is missing or is no longer a regular file.",
    )
}

pub(crate) async fn report_missing_input(result: Result<()>, path: &Path) -> Result<()> {
    if result
        .as_ref()
        .is_err_and(|err| err.code == "PLAYBACK_DECODE")
        && path_missing(path).await
    {
        return Err(missing_error());
    }
    result
}

pub(crate) async fn local_input(path: &Path) -> Result<OsString> {
    let absolute =
        std::path::absolute(path).map_err(|error| io_error("Invalid audio file path.", error))?;
    let metadata = tokio::fs::metadata(&absolute).await;
    if missing_file(&metadata) {
        return Err(missing_error());
    }
    metadata.map_err(|error| io_error("Could not open the selected audio file.", error))?;
    let mut input = OsString::from("file:");
    input.push(absolute);
    Ok(input)
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) enum SeekMode {
    #[default]
    Input,
    Output,
}

impl SeekMode {
    fn from_version(banner: &str) -> Self {
        let major = banner
            .split_whitespace()
            .nth(2)
            .and_then(|version| version.trim_start_matches('n').split('.').next())
            .and_then(|major| major.parse::<u32>().ok());
        if banner.starts_with("ffmpeg version ") && major.is_some_and(|major| major >= 5) {
            Self::Input
        } else {
            Self::Output
        }
    }

    pub(crate) async fn detect(ffmpeg: &str) -> Self {
        let mut command = Command::new(ffmpeg);
        command
            .args(["-version"])
            .env_remove("FFREPORT")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        match tokio::time::timeout(Duration::from_secs(2), command.output()).await {
            Ok(Ok(output)) if output.status.success() => {
                Self::from_version(&String::from_utf8_lossy(&output.stdout))
            }
            _ => Self::Output,
        }
    }
}

pub(crate) fn decoder(ffmpeg: &str, input: OsString, request: &Request, format: Format) -> Command {
    let mut command = Command::new(ffmpeg);
    command
        .env_remove("MUSICDL_SPOTIFY_TOKEN")
        .env_remove("METADATA")
        .env_remove("FFREPORT")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-protocol_whitelist",
            "file",
        ]);
    // Older FFmpeg builds can crash seeking inside FLAC or Opus. Seek after
    // opening the input on those builds so FFmpeg decodes up to the offset.
    let seek = (request.session.start > 0.0).then(|| format!("{:.6}", request.session.start));
    if let Some(offset) = &seek
        && request.seek_mode == SeekMode::Input
    {
        command.args(["-accurate_seek", "-ss", offset]);
    }
    command.arg("-i").arg(input);
    if let Some(offset) = &seek
        && request.seek_mode == SeekMode::Output
    {
        command.args(["-ss", offset]);
    }
    command.args(["-map", "0:a:0", "-vn", "-sn", "-dn"]);
    if let Some(filter) = &request.filter {
        command.args(["-af", filter]);
    }
    if let Some(duration) = request.duration {
        command.args(["-t", &format!("{duration:.6}")]);
    }
    command
        .args([
            "-ar",
            &format.sample_rate.to_string(),
            "-ac",
            &format.channels.to_string(),
        ])
        .args(["-c:a", "pcm_f32le", "-f", "f32le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

fn io_error(message: &str, error: std::io::Error) -> Error {
    Error::new(
        "PLAYBACK_IO",
        format!("{message} {}", diagnostic(&error.to_string())),
    )
}

fn device_failure(error: std::result::Result<cpal::Error, oneshot::error::RecvError>) -> Error {
    match error {
        Ok(error) => output::device_error("Audio output failed.", error),
        Err(_) => Error::new("PLAYBACK_DEVICE", "Audio output stopped unexpectedly."),
    }
}

pub(crate) async fn play(
    ffmpeg: &str,
    input: OsString,
    request: &Request,
    mut output: Output,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut child = decoder(ffmpeg, input, request, output.format)
        .spawn()
        .map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                Error::new(
                    "TOOL_MISSING",
                    "FFmpeg is required for playback. Run musicdl doctor.",
                )
            } else {
                io_error("Could not start FFmpeg for playback.", error)
            }
        })?;
    let session = &request.session;
    let result = feed(
        &mut child,
        &mut output.samples,
        output.format,
        session,
        &mut output.errors,
        cancel,
    )
    .await;
    report_missing_input(result, &request.path).await?;
    session.decoded.store(true, Ordering::Release);
    session.ready.store(true, Ordering::Release);

    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Error::cancelled()),
        error = &mut output.errors => Err(device_failure(error)),
        () = async {
            while !session.drained.load(Ordering::Acquire) {
                sleep(Duration::from_millis(8)).await;
            }
        } => Ok(()),
    }
}

pub(crate) async fn feed(
    child: &mut Child,
    producer: &mut Producer<f32>,
    format: Format,
    session: &Session,
    errors: &mut oneshot::Receiver<cpal::Error>,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut stdout = child.stdout.take().expect("decoder PCM pipe");
    let mut stderr = child.stderr.take().expect("decoder error pipe");
    let transfer = async {
        let ((), diagnostics) = tokio::try_join!(
            read_pcm(&mut stdout, producer, format, session),
            read_diagnostics(&mut stderr),
        )?;
        let status = child
            .wait()
            .await
            .map_err(|error| io_error("Could not wait for FFmpeg.", error))?;
        if status.success() {
            return Ok(());
        }
        let message = if diagnostics.is_empty() {
            format!("FFmpeg could not decode the selected audio ({status}).")
        } else {
            format!("FFmpeg could not decode the selected audio. {diagnostics}")
        };
        Err(Error::new("PLAYBACK_DECODE", message))
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Error::cancelled()),
        error = errors => Err(device_failure(error)),
        result = transfer => result,
    };
    if result.is_err() {
        // Explicitly reap the process before the worker releases an audition file.
        let _ = child.kill().await;
    }
    result
}

async fn read_pcm(
    stdout: &mut (impl AsyncRead + Unpin),
    producer: &mut Producer<f32>,
    format: Format,
    session: &Session,
) -> Result<()> {
    let frame_bytes = format.channels * size_of::<f32>();
    let prebuffer = (format.sample_rate as usize / 20 * format.channels)
        .clamp(format.channels, producer.buffer().capacity());
    let mut bytes = vec![0_u8; (16 * 1024).max(frame_bytes)];
    let mut pending = 0;
    let mut buffered = 0;
    loop {
        let writable_frames = (producer.slots() / format.channels).min(bytes.len() / frame_bytes);
        if writable_frames == 0 {
            sleep(Duration::from_millis(4)).await;
            continue;
        }
        let read = stdout
            .read(&mut bytes[pending..writable_frames * frame_bytes])
            .await
            .map_err(|error| io_error("Could not read FFmpeg audio.", error))?;
        if read == 0 {
            return if pending == 0 {
                Ok(())
            } else {
                Err(Error::new(
                    "PLAYBACK_DECODE",
                    "FFmpeg returned an incomplete audio frame.",
                ))
            };
        }
        let end = pending + read;
        let whole = end / frame_bytes * frame_bytes;
        let samples = bytes[..whole].as_chunks::<4>().0.iter().map(|sample| {
            let sample = f32::from_le_bytes(*sample);
            if sample.is_finite() { sample } else { 0.0 }
        });
        let chunk = producer
            .write_chunk_uninit(samples.len())
            .map_err(|_| Error::new("PLAYBACK_DECODE", "Could not buffer playback audio."))?;
        let written = chunk.fill_from_iter(samples);
        if buffered < prebuffer {
            buffered += written;
            if buffered >= prebuffer {
                session.ready.store(true, Ordering::Release);
            }
        }
        bytes.copy_within(whole..end, 0);
        pending = end - whole;
    }
}

async fn read_diagnostics(stderr: &mut (impl AsyncRead + Unpin)) -> Result<String> {
    let mut bytes = [0_u8; 4096];
    let mut retained = Vec::new();
    loop {
        let count = stderr
            .read(&mut bytes)
            .await
            .map_err(|error| io_error("Could not read FFmpeg diagnostics.", error))?;
        if count == 0 {
            return Ok(diagnostic(&String::from_utf8_lossy(&retained)));
        }
        let keep = count.min(8192 - retained.len());
        retained.extend_from_slice(&bytes[..keep]);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rtrb::RingBuffer;
    use tokio::{io::AsyncWriteExt, time::timeout};

    use super::*;

    #[test]
    fn older_ffmpeg_seeks_after_opening_the_input() {
        for (banner, expected) in [
            ("ffmpeg version 4.4.2-0ubuntu0 Copyright", SeekMode::Output),
            ("ffmpeg version n4.4.4 Copyright", SeekMode::Output),
            ("ffmpeg version 5.1.6 Copyright", SeekMode::Input),
            ("ffmpeg version n9.1 Copyright", SeekMode::Input),
            ("ffmpeg version N-122165 Copyright", SeekMode::Output),
            ("wrapper banner", SeekMode::Output),
        ] {
            assert_eq!(SeekMode::from_version(banner), expected, "{banner}");
        }

        for (start, mode, option_before_input) in [
            (0.0, SeekMode::Output, None),
            (0.75, SeekMode::Output, Some(false)),
            (0.75, SeekMode::Input, Some(true)),
        ] {
            let request = Request {
                path: "track.flac".into(),
                filter: None,
                duration: None,
                session: Arc::new(Session::new(start, false)),
                _temporary: None,
                sequence: None,
                seek_mode: mode,
            };
            let command = decoder(
                "ffmpeg",
                "file:track.flac".into(),
                &request,
                Format {
                    channels: 2,
                    sample_rate: 48_000,
                },
            );
            let args: Vec<_> = command.as_std().get_args().collect();
            let input = args.iter().position(|arg| *arg == "-i").unwrap();
            let seek = args.iter().position(|arg| *arg == "-ss");
            assert_eq!(seek.map(|seek| seek < input), option_before_input);
            if let Some(seek) = seek {
                assert_eq!(args[seek + 1], "0.750000");
            }
        }
    }

    const SAMPLE_RATE: u32 = 8_000;

    fn write_wav(path: &Path) -> std::io::Result<()> {
        let audio_bytes = 2 * SAMPLE_RATE * 2;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + audio_bytes).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes()); // PCM format header length
        wav.extend(1_u16.to_le_bytes()); // Integer PCM
        wav.extend(1_u16.to_le_bytes()); // Mono
        wav.extend(SAMPLE_RATE.to_le_bytes());
        wav.extend((2 * SAMPLE_RATE).to_le_bytes());
        wav.extend(2_u16.to_le_bytes()); // Block alignment
        wav.extend(16_u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(audio_bytes.to_le_bytes());
        for frame in 0..2 * SAMPLE_RATE {
            let value = if frame < SAMPLE_RATE {
                8192_i16
            } else {
                16_384_i16
            };
            wav.extend(value.to_le_bytes());
        }
        std::fs::write(path, wav)
    }

    #[tokio::test]
    async fn seek_and_excerpt_decode_exact_pcm() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("-Thử [1]; music.wav");
        write_wav(&path)?;
        let input = local_input(&path).await?;
        let request = Request {
            path,
            duration: Some(0.25),
            filter: Some("volume=0.5".into()),
            session: Arc::new(Session::new(1.25, false)),
            _temporary: None,
            sequence: None,
            seek_mode: SeekMode::default(),
        };
        let format = Format {
            channels: 1,
            sample_rate: SAMPLE_RATE,
        };
        let mut child = decoder("ffmpeg", input, &request, format).spawn()?;
        let (mut producer, mut consumer) = RingBuffer::new(4096);
        let (_sender, mut errors) = oneshot::channel();
        timeout(
            Duration::from_secs(5),
            feed(
                &mut child,
                &mut producer,
                format,
                &request.session,
                &mut errors,
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("FFmpeg excerpt timed out")?;
        assert_eq!(consumer.slots(), 2_000);
        assert!(
            consumer
                .read_chunk(2_000)
                .unwrap()
                .into_iter()
                .all(|sample| sample == 0.25)
        );
        assert!(child.try_wait()?.is_some_and(|status| status.success()));
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_reaps_backpressured_decoder() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("generated.wav");
        write_wav(&path)?;
        let input = local_input(&path).await?;
        let request = Request {
            path,
            duration: None,
            filter: None,
            session: Arc::new(Session::new(0.0, true)),
            _temporary: None,
            sequence: None,
            seek_mode: SeekMode::default(),
        };
        let format = Format {
            channels: 2,
            sample_rate: 192_000,
        };
        let mut child = decoder("ffmpeg", input, &request, format).spawn()?;
        let (mut producer, consumer) = RingBuffer::new(8);
        let (_sender, mut errors) = oneshot::channel();
        let cancel = CancellationToken::new();
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                feed(
                    &mut child,
                    &mut producer,
                    format,
                    &request.session,
                    &mut errors,
                    &cancel
                ),
                async {
                    while !request.session.ready.load(Ordering::Acquire) {
                        sleep(Duration::from_millis(5)).await;
                    }
                    cancel.cancel();
                },
            )
        })
        .await
        .expect("FFmpeg cancellation timed out");
        assert!(result.is_err_and(|error| error.is_cancelled()));
        assert_eq!(consumer.slots(), 8);
        assert!(child.try_wait()?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn reports_a_decoder_failure() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("invalid.wav");
        std::fs::write(&path, b"invalid audio")?;
        let input = local_input(&path).await?;
        let request = Request {
            path,
            duration: None,
            filter: None,
            session: Arc::new(Session::new(0.0, false)),
            _temporary: None,
            sequence: None,
            seek_mode: SeekMode::default(),
        };
        let format = Format {
            channels: 1,
            sample_rate: SAMPLE_RATE,
        };
        let mut child = decoder("ffmpeg", input, &request, format).spawn()?;
        let (mut producer, consumer) = RingBuffer::new(32);
        let (_sender, mut errors) = oneshot::channel();
        let result = timeout(
            Duration::from_secs(5),
            feed(
                &mut child,
                &mut producer,
                format,
                &request.session,
                &mut errors,
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("FFmpeg failure timed out");
        assert!(result.is_err_and(|error| error.code == "PLAYBACK_DECODE"));
        assert_eq!(consumer.slots(), 0);
        assert!(child.try_wait()?.is_some_and(|status| !status.success()));
        Ok(())
    }

    #[tokio::test]
    async fn reassembles_fragmented_channel_frames() -> Result<()> {
        let (mut writer, mut reader) = tokio::io::duplex(3);
        let (mut producer, mut consumer) = RingBuffer::new(8);
        let session = Session::new(0.0, false);
        let format = Format {
            channels: 2,
            sample_rate: SAMPLE_RATE,
        };
        let expected = [0.25_f32, -0.25, 0.75, -0.75];
        let bytes: Vec<_> = expected
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let (sent, received) = tokio::join!(
            async move { writer.write_all(&bytes).await },
            read_pcm(&mut reader, &mut producer, format, &session)
        );
        sent?;
        received?;
        assert!(consumer.read_chunk(4).unwrap().into_iter().eq(expected));
        let bytes = 0.25_f32.to_le_bytes();
        let mut truncated = &bytes[..];
        let error = read_pcm(&mut truncated, &mut producer, format, &session)
            .await
            .unwrap_err();
        assert_eq!(error.code, "PLAYBACK_DECODE");
        Ok(())
    }
}
