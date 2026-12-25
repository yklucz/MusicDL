//! Decode at most two local tracks ahead of one device stream.
use std::{
    collections::VecDeque,
    ffi::OsString,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use musicdl_core::error::{Error, Result};
use rtrb::{Consumer, Producer, RingBuffer};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::sleep,
};
use tokio_util::sync::CancellationToken;

use crate::{
    Request, Session, TrackCursor, TrackHandoff, decode, diagnostic,
    output::{self, Format, Marker, Output},
    smart,
};

pub(crate) struct Sequence {
    pub paths: Arc<[PathBuf]>,
    pub index: usize,
    pub fade_seconds: u8,
    pub smart: bool,
    pub handoffs: Option<mpsc::UnboundedSender<TrackHandoff>>,
}

const POLL: Duration = Duration::from_millis(2);
const BLOCK_FRAMES: usize = 1024;
// Per decoder. Unusually wide or fast devices may shorten the overlap.
const MAX_SAMPLES: usize = 4 * 1024 * 1024;

struct Song {
    pcm: Consumer<f32>,
    frames: usize,
    task: Option<JoinHandle<Result<()>>>,
    outcome: Option<Result<()>>,
}

impl Song {
    fn spawn(
        ffmpeg: &str,
        request: Request,
        input: Option<OsString>,
        format: Format,
        capacity: usize,
        cancel: &CancellationToken,
    ) -> Self {
        let (mut producer, pcm) = RingBuffer::new(capacity);
        let ffmpeg = ffmpeg.to_owned();
        let cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let input = match input {
                Some(input) => input,
                None => tokio::select! {
                    _ = cancel.cancelled() => return Err(Error::cancelled()),
                    input = decode::local_input(&request.path) => input?,
                },
            };
            if cancel.is_cancelled() {
                return Err(Error::cancelled());
            }
            let mut child = decode::decoder(&ffmpeg, input, &request, format)
                .spawn()
                .map_err(|error| {
                    Error::new(
                        "PLAYBACK_DECODE",
                        format!(
                            "Could not start FFmpeg for playback. {}",
                            diagnostic(&error.to_string())
                        ),
                    )
                })?;
            let (_sender, mut errors) = oneshot::channel();
            decode::feed(
                &mut child,
                &mut producer,
                format,
                &request.session,
                &mut errors,
                &cancel,
            )
            .await
        });
        Self {
            pcm,
            frames: 0,
            task: Some(task),
            outcome: None,
        }
    }

    async fn join(&mut self) {
        if let Some(task) = self.task.take() {
            self.outcome = Some(task.await.unwrap_or_else(|_| {
                Err(Error::new(
                    "PLAYBACK_DECODE",
                    "The playback decoder stopped unexpectedly.",
                ))
            }));
        }
    }

    async fn poll(&mut self) {
        if self.task.as_ref().is_some_and(JoinHandle::is_finished) {
            self.join().await;
        }
    }

    fn available(&self, channels: usize) -> usize {
        self.pcm.slots() / channels
    }

    fn beat_grid(
        &mut self,
        start: usize,
        frames: usize,
        format: Format,
    ) -> Option<smart::BeatGrid> {
        let chunk = self
            .pcm
            .read_chunk((start + frames) * format.channels)
            .ok()?;
        let (head, tail) = chunk.as_slices();
        smart::beat_grid(
            head.iter()
                .chain(tail)
                .skip(start * format.channels)
                .copied(),
            frames,
            format,
        )
    }

    fn take(&mut self, frames: usize, channels: usize, into: &mut Vec<f32>) {
        into.clear();
        into.extend(
            self.pcm
                .read_chunk(frames * channels)
                .expect("PCM already buffered"),
        );
        self.frames += frames;
    }
}

fn decoder_request(path: PathBuf, start: f64, filter: Option<String>) -> Request {
    Request {
        path,
        filter,
        duration: None,
        session: Arc::new(Session::new(start, false)),
        _temporary: None,
        sequence: None,
        seek_mode: decode::SeekMode::default(),
    }
}

struct Writer<'a> {
    pcm: &'a mut Producer<f32>,
    markers: &'a mut Producer<Marker>,
    session: &'a Arc<Session>,
    format: Format,
    written: u64,
    cancel: &'a CancellationToken,
    handoffs: Option<Handoffs<'a>>,
}

// Keep boundary records until the device has consumed them. The callback
// only updates a frame counter, so multiple boundaries in one buffer survive.
struct Handoffs<'a> {
    sender: &'a mpsc::UnboundedSender<TrackHandoff>,
    pending: VecDeque<Marker>,
}

impl Writer<'_> {
    fn publish_played(&mut self) {
        let Some(handoffs) = &mut self.handoffs else {
            return;
        };
        let rendered = self.session.queue_frames_played.load(Ordering::Acquire);
        let observed_at = Instant::now();
        while handoffs
            .pending
            .front()
            .is_some_and(|marker| marker.at < rendered)
        {
            let marker = handoffs.pending.pop_front().expect("a played marker");
            let start = if marker.index == self.session.initial_index {
                self.session.start
            } else {
                0.0
            };
            let sample_rate = f64::from(self.format.sample_rate);
            let elapsed = Duration::from_secs_f64((rendered - marker.at) as f64 / sample_rate);
            let _ = handoffs.sender.send(TrackHandoff {
                cursor: TrackCursor {
                    session: self.session.clone(),
                    index: Some(marker.index),
                },
                index: marker.index,
                position: start + marker.frame as f64 / sample_rate,
                played_at: observed_at.checked_sub(elapsed).unwrap_or(observed_at),
            });
        }
    }

    fn check_cancelled(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            Err(Error::cancelled())
        } else {
            Ok(())
        }
    }

    async fn wait(&mut self) -> Result<()> {
        self.publish_played();
        tokio::select! {
            _ = self.cancel.cancelled() => Err(Error::cancelled()),
            _ = sleep(POLL) => Ok(()),
        }
    }

    async fn mark(&mut self, index: usize, offset: usize) -> Result<()> {
        while self.markers.is_full() {
            self.session
                .ready
                .store(true, std::sync::atomic::Ordering::Release);
            self.wait().await?;
        }
        self.check_cancelled()?;
        let offset = offset as u64;
        let marker = Marker {
            at: self.written + offset,
            index,
            frame: offset,
        };
        self.markers.push(marker).map_err(|_| {
            Error::new(
                "PLAYBACK_QUEUE",
                "Could not publish the next track boundary.",
            )
        })?;
        if let Some(handoffs) = &mut self.handoffs {
            handoffs.pending.push_back(marker);
        }
        self.publish_played();
        Ok(())
    }

    async fn write(&mut self, pcm: &[f32]) -> Result<()> {
        let channels = self.format.channels;
        let mut remaining = pcm;
        while !remaining.is_empty() {
            self.check_cancelled()?;
            let count = remaining.len().min(self.pcm.slots()) / channels * channels;
            if count == 0 {
                self.wait().await?;
                continue;
            }
            self.pcm
                .write_chunk_uninit(count)
                .expect("device buffer has room")
                .fill_from_iter(remaining[..count].iter().copied());
            remaining = &remaining[count..];
            self.written += (count / channels) as u64;
            // Leave enough lead time for the worker when a decoder is still active.
            if self.written >= u64::from(self.format.sample_rate / 20) || self.pcm.is_full() {
                self.session
                    .ready
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        }
        Ok(())
    }
}

struct Queue<'a> {
    ffmpeg: &'a str,
    request: &'a Request,
    sequence: &'a Sequence,
    format: Format,
    fade: usize,
    analysis_frames: usize,
    capacity: usize,
    current: Song,
    upcoming: Option<Song>,
    cancel: CancellationToken,
}

impl<'a> Queue<'a> {
    fn new(
        ffmpeg: &'a str,
        input: OsString,
        request: &'a Request,
        sequence: &'a Sequence,
        format: Format,
        token: CancellationToken,
    ) -> Self {
        let max_frames = MAX_SAMPLES / format.channels;
        let base = (BLOCK_FRAMES * 4).min(max_frames);
        let limit = (max_frames - base) / 2;
        let rate = format.sample_rate as usize;
        let fade = (rate * usize::from(sequence.fade_seconds)).min(limit);
        let analysis_frames = if sequence.smart {
            (rate * smart::ANALYSIS_SECONDS).min(limit)
        } else {
            0
        };
        let capacity = (fade.max(analysis_frames) * 2 + base) * format.channels;
        let mut initial = decoder_request(
            request.path.clone(),
            request.session.start,
            request.filter.clone(),
        );
        initial.seek_mode = request.seek_mode;
        let current = Song::spawn(ffmpeg, initial, Some(input), format, capacity, &token);
        let mut queue = Queue {
            ffmpeg,
            request,
            sequence,
            format,
            fade,
            analysis_frames,
            capacity,
            current,
            upcoming: None,
            cancel: token.clone(),
        };
        queue.upcoming = queue.spawn(sequence.index + 1, None, 0.0);
        queue
    }

    fn spawn(&self, index: usize, input: Option<OsString>, start: f64) -> Option<Song> {
        let path = self.sequence.paths.get(index)?.clone();
        Some(Song::spawn(
            self.ffmpeg,
            decoder_request(path, start, self.request.filter.clone()),
            input,
            self.format,
            self.capacity,
            &self.cancel,
        ))
    }

    async fn shutdown(&mut self) {
        self.cancel.cancel();
        self.current.join().await;
        if let Some(mut next) = self.upcoming.take() {
            next.join().await;
        }
    }

    async fn overlap(&mut self, available: usize, writer: &mut Writer<'_>) -> Result<usize> {
        let Some(next) = &mut self.upcoming else {
            return Ok(0);
        };
        let wanted = available
            .min(self.fade)
            .min((self.current.frames + available) / 2);
        if wanted < 2 {
            return Ok(0);
        }
        // Use only a portion of the queued audio as runway while waiting for
        // prefetch. During initial buffering a short track has no device deadline.
        let queued = (writer.pcm.buffer().capacity() - writer.pcm.slots()) / self.format.channels;
        let seconds = if writer.written == 0 {
            0.15
        } else {
            (queued as f64 / f64::from(self.format.sample_rate) - 0.03).clamp(0.0, 0.15)
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(seconds);
        loop {
            next.poll().await;
            if matches!(next.outcome, Some(Err(_))) {
                return Ok(0);
            }
            let buffered = next.available(self.format.channels) / 2;
            if buffered >= wanted
                || next.outcome.is_some()
                || tokio::time::Instant::now() >= deadline
            {
                let overlap = wanted.min(buffered);
                if overlap < 2 {
                    return Ok(0);
                }
                if self.analysis_frames == 0 {
                    return Ok(overlap);
                }
                let format = self.format;
                let tail = available.min(self.analysis_frames);
                let head = next.available(format.channels).min(self.analysis_frames);
                let aligned = self
                    .current
                    .beat_grid(available - tail, tail, format)
                    .zip(next.beat_grid(0, head, format))
                    .and_then(|(outgoing, incoming)| {
                        smart::aligned_overlap(
                            outgoing,
                            incoming,
                            tail,
                            overlap,
                            format.sample_rate,
                        )
                    });
                return Ok(aligned.unwrap_or(overlap));
            }
            writer.wait().await?;
        }
    }

    async fn drain(&mut self, writer: &mut Writer<'_>) -> Result<()> {
        let channels = self.format.channels;
        let mut outgoing = Vec::new();
        let mut incoming = Vec::new();
        let mut index = self.sequence.index;
        let mut marked = false;

        loop {
            writer.check_cancelled()?;
            self.current.poll().await;
            let done = self.current.outcome.is_some();
            let available = self.current.available(channels);
            let reserve =
                if self.upcoming.is_some() && !matches!(self.current.outcome, Some(Err(_))) {
                    self.fade.max(self.analysis_frames)
                } else {
                    0
                };
            let count = available.saturating_sub(reserve).min(BLOCK_FRAMES);
            if count > 0 {
                if !marked {
                    writer.mark(index, 0).await?;
                    marked = true;
                }
                self.current.take(count, channels, &mut outgoing);
                writer.write(&outgoing).await?;
                continue;
            }
            if !done {
                writer.wait().await?;
                continue;
            }
            if self.current.frames + available == 0 && matches!(self.current.outcome, Some(Ok(())))
            {
                return Err(Error::new(
                    "PLAYBACK_DECODE",
                    "The selected file contained no audio.",
                ));
            }

            let overlap = self.overlap(available, writer).await?;
            let plain = available - overlap;
            if !marked && available > 0 {
                writer.mark(index, 0).await?;
            }
            if plain > 0 {
                self.current.take(plain, channels, &mut outgoing);
                writer.write(&outgoing).await?;
            }
            if let Some(Err(error)) = self.current.outcome.take() {
                return Err(error);
            }
            let Some(next) = &mut self.upcoming else {
                return Ok(());
            };
            index += 1;
            if overlap > 0 {
                self.current.take(overlap, channels, &mut outgoing);
                next.take(overlap, channels, &mut incoming);
                mix_overlap(&mut outgoing, &incoming, channels);
                writer.mark(index, overlap / 2).await?;
                writer.write(&outgoing).await?;
            }
            self.current = self
                .upcoming
                .take()
                .expect("the next decoder remains owned across awaits");
            // At most the current track and its immediate successor are decoded.
            self.upcoming = self.spawn(index + 1, None, 0.0);
            marked = overlap > 0;
        }
    }
}

pub(crate) async fn play(
    ffmpeg: &str,
    input: OsString,
    request: &Request,
    sequence: &Sequence,
    mut output: Output,
    cancel: &CancellationToken,
) -> Result<()> {
    use std::sync::atomic::Ordering::Release;

    let token = cancel.child_token();
    let format = output.format;
    let mut queue = Queue::new(ffmpeg, input, request, sequence, format, token.clone());
    let mut writer = Writer {
        pcm: &mut output.samples,
        markers: output
            .markers
            .as_mut()
            .expect("queue output has a marker channel"),
        session: &request.session,
        format,
        written: 0,
        cancel: &token,
        handoffs: sequence.handoffs.as_ref().map(|sender| Handoffs {
            sender,
            pending: VecDeque::new(),
        }),
    };

    let result = {
        let run = queue.drain(&mut writer);
        tokio::pin!(run);
        tokio::select! {
            biased;
            error = &mut output.errors => {
                token.cancel();
                let _ = run.await;
                return_after_device_error(error)
            }
            result = &mut run => result,
        }
    };
    queue.shutdown().await;
    if cancel.is_cancelled()
        || result
            .as_ref()
            .is_err_and(|error| error.code == "PLAYBACK_DEVICE")
    {
        return result;
    }

    request.session.decoded.store(true, Release);
    request.session.ready.store(true, Release);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Error::cancelled()),
        error = &mut output.errors => return_after_device_error(error),
        () = async {
            loop {
                let drained = request.session.drained.load(Ordering::Acquire);
                writer.publish_played();
                if drained { break; }
                sleep(POLL).await;
            }
        } => result,
    }
}

fn return_after_device_error(
    error: std::result::Result<cpal::Error, oneshot::error::RecvError>,
) -> Result<()> {
    Err(match error {
        Ok(error) => output::device_error("Audio output failed.", error),
        Err(_) => Error::new("PLAYBACK_DEVICE", "Audio output stopped unexpectedly."),
    })
}

fn mix_overlap(outgoing: &mut [f32], incoming: &[f32], channels: usize) {
    let frames = outgoing.len() / channels;
    let last = (frames - 1) as f32;
    let equal_power =
        |frame: usize| (std::f32::consts::FRAC_PI_2 * (frame as f32 / last)).sin_cos();
    let use_linear = outgoing
        .iter()
        .zip(incoming)
        .enumerate()
        .any(|(i, (&a, &b))| {
            let (fade_in, fade_out) = equal_power(i / channels);
            (a * fade_out + b * fade_in).abs() > 1.0
        });

    for (i, (a, &b)) in outgoing.iter_mut().zip(incoming).enumerate() {
        let frame = i / channels;
        if frame == frames - 1 {
            *a = b;
        } else if frame != 0 {
            let (fade_in, fade_out) = if use_linear {
                let fraction = frame as f32 / last;
                (fraction, 1.0 - fraction)
            } else {
                equal_power(frame)
            };
            *a = *a * fade_out + b * fade_in;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    const RATE: u32 = 8_000;

    fn write_wav(path: &std::path::Path, samples: &[i16]) -> Result<()> {
        let bytes = (samples.len() * 2) as u32;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend(1_u16.to_le_bytes());
        wav.extend(RATE.to_le_bytes());
        wav.extend((RATE * 2).to_le_bytes());
        wav.extend(2_u16.to_le_bytes());
        wav.extend(16_u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(bytes.to_le_bytes());
        for sample in samples {
            wav.extend(sample.to_le_bytes());
        }
        std::fs::write(path, wav)?;
        Ok(())
    }

    async fn render(
        left: &[i16],
        right: Option<&[i16]>,
        fade_seconds: u8,
    ) -> Result<(Result<()>, Vec<f32>, Vec<Marker>)> {
        let temp = tempfile::tempdir()?;
        let first = temp.path().join("first.wav");
        let second = temp.path().join("second.wav");
        write_wav(&first, left)?;
        if let Some(right) = right {
            write_wav(&second, right)?;
        }
        render_paths(
            vec![first, second].into(),
            fade_seconds,
            left.len() + right.map_or(0, <[i16]>::len),
        )
        .await
    }

    async fn render_paths(
        paths: Arc<[PathBuf]>,
        fade_seconds: u8,
        capacity: usize,
    ) -> Result<(Result<()>, Vec<f32>, Vec<Marker>)> {
        render_paths_at(
            paths,
            (fade_seconds, false),
            capacity,
            0.0,
            decode::SeekMode::Input,
        )
        .await
    }

    async fn render_paths_at(
        paths: Arc<[PathBuf]>,
        (fade_seconds, smart): (u8, bool),
        capacity: usize,
        start: f64,
        seek_mode: decode::SeekMode,
    ) -> Result<(Result<()>, Vec<f32>, Vec<Marker>)> {
        let first = paths[0].clone();
        let sequence = Sequence {
            paths,
            index: 0,
            fade_seconds,
            smart,
            handoffs: None,
        };
        let mut request = decoder_request(first.clone(), start, None);
        request.seek_mode = seek_mode;
        let format = Format {
            sample_rate: RATE,
            channels: 1,
        };
        let cancel = CancellationToken::new();
        let mut queue = Queue::new(
            "ffmpeg",
            decode::local_input(&first).await?,
            &request,
            &sequence,
            format,
            cancel.clone(),
        );
        if smart && let Some(next) = &mut queue.upcoming {
            // These fixtures fit entirely in the decoder ring. Prime analysis
            // before rendering so the test is independent of process startup.
            timeout(Duration::from_secs(5), next.join())
                .await
                .expect("fixture prefetched");
        }
        let (mut producer, mut pcm) = RingBuffer::new(capacity);
        let (mut markers, mut boundaries) = RingBuffer::new(8);
        let mut writer = Writer {
            pcm: &mut producer,
            markers: &mut markers,
            session: &request.session,
            format,
            written: 0,
            cancel: &cancel,
            handoffs: None,
        };
        let result = timeout(Duration::from_secs(10), queue.drain(&mut writer)).await;
        queue.shutdown().await;
        Ok((
            result.expect("queue rendering timed out"),
            pcm.read_chunk(pcm.slots()).unwrap().into_iter().collect(),
            std::iter::from_fn(|| boundaries.pop().ok()).collect(),
        ))
    }

    #[tokio::test]
    async fn smart_aligns_stable_transients_and_keeps_the_incoming_handoff_clock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let left = temp.path().join("left.wav");
        let right = temp.path().join("right.wav");
        let rate = RATE as usize;
        let frames = rate * 6;
        let period = rate / 2;
        let outgoing_phase = rate / 10;
        let incoming_phase = rate / 4;
        for (path, phase) in [(&left, outgoing_phase), (&right, incoming_phase)] {
            let mut samples = vec![0; frames];
            for beat in (phase..frames).step_by(period) {
                samples[beat..beat + rate / 100].fill(i16::MAX);
            }
            write_wav(path, &samples)?;
        }
        let (result, samples, markers) = render_paths_at(
            vec![left, right].into(),
            (2, true),
            frames * 2,
            0.0,
            decode::SeekMode::Input,
        )
        .await?;
        result?;
        let overlap = frames * 2 - samples.len();
        assert_eq!(overlap, rate * 165 / 100);
        assert_eq!((frames - overlap + incoming_phase) % period, outgoing_phase);
        assert!(samples.iter().all(|sample| sample.abs() <= 1.0));
        assert_eq!([markers[0].index, markers[1].index], [0, 1]);
        assert_eq!(markers[1].at as usize, frames - overlap / 2);
        assert_eq!(markers[1].frame as usize, overlap / 2);
        Ok(())
    }

    #[tokio::test]
    async fn smart_improves_measured_alignment_for_close_tempos() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let left = temp.path().join("left.wav");
        let right = temp.path().join("right.wav");
        let rate = RATE as usize;
        let frames = rate * 6;
        let (outgoing_phase, incoming_phase) = (rate * 40 / 1_000, rate / 10);
        let (outgoing_period, incoming_period) = (rate * 34 / 100, rate * 35 / 100);
        for (path, phase, period) in [
            (&left, outgoing_phase, outgoing_period),
            (&right, incoming_phase, incoming_period),
        ] {
            let mut samples = vec![0; frames];
            for beat in (phase..frames - rate / 100).step_by(period) {
                samples[beat..beat + rate / 100].fill(i16::MAX);
            }
            write_wav(path, &samples)?;
        }
        let (result, samples, markers) = render_paths_at(
            vec![left, right].into(),
            (1, true),
            frames * 2,
            0.0,
            decode::SeekMode::Input,
        )
        .await?;
        result?;
        let overlap = frames * 2 - samples.len();
        let errors_ms = |overlap| {
            (incoming_phase..overlap)
                .step_by(incoming_period)
                .map(|beat| {
                    let phase = (frames - overlap + beat - outgoing_phase) % outgoing_period;
                    phase.min(outgoing_period - phase) * 1_000 / rate
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(errors_ms(rate), [40, 30, 20]);
        // The averaged-period calculation used to produce [45, 55, 65] ms.
        assert_eq!(errors_ms(overlap), [10, 0, 10]);
        assert_eq!(markers[1].at as usize, frames - overlap / 2);
        assert_eq!(markers[1].frame as usize, overlap / 2);
        Ok(())
    }

    #[tokio::test]
    async fn smart_finds_a_smaller_shift_for_a_one_second_fade() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let left = temp.path().join("left.wav");
        let right = temp.path().join("right.wav");
        let frames_per_ms = RATE as usize / 1_000;
        let frames = 6_000 * frames_per_ms;
        for (path, phase_ms, period_ms) in [(&left, 280, 490), (&right, 150, 500)] {
            let mut samples = vec![0; frames];
            for beat in (phase_ms..5_990).step_by(period_ms) {
                let start = beat * frames_per_ms;
                samples[start..start + 10 * frames_per_ms].fill(i16::MAX);
            }
            write_wav(path, &samples)?;
        }

        let (result, samples, markers) = render_paths_at(
            vec![left, right].into(),
            (1, true),
            frames * 2,
            0.0,
            decode::SeekMode::Input,
        )
        .await?;
        result?;
        let overlap = frames * 2 - samples.len();
        // The 25 ms shift cuts the two beat offsets from 30/20 ms to 5/5 ms.
        assert_eq!(overlap, 975 * frames_per_ms);
        assert_eq!(markers[1].at as usize, frames - overlap / 2);
        assert_eq!(markers[1].frame as usize, overlap / 2);
        Ok(())
    }

    #[tokio::test]
    async fn smart_uses_the_attack_frame_to_keep_the_second_beat_inside_the_fade() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let left = temp.path().join("left.wav");
        let right = temp.path().join("right.wav");
        let frames_per_ms = RATE as usize / 1_000;
        let frames = 6_000 * frames_per_ms;
        for (path, phase_ms, period_ms, level) in
            [(&left, 110, 490, -20_000), (&right, 108, 500, 20_000)]
        {
            let mut samples = vec![0; frames];
            for beat in (phase_ms..5_998).step_by(period_ms) {
                let start = beat * frames_per_ms;
                samples[start..start + 2 * frames_per_ms].fill(level);
            }
            write_wav(path, &samples)?;
        }

        let (result, smart, markers) = render_paths_at(
            vec![left, right].into(),
            (1, true),
            frames * 2,
            0.0,
            decode::SeekMode::Input,
        )
        .await?;
        result?;
        let overlap = frames * 2 - smart.len();
        // The second attack plays at 608 ms. Its 600 ms analysis bin used
        // to make a 605 ms fade look valid even though the beat came later.
        assert_eq!(overlap, 613 * frames_per_ms);
        let fade = &smart[frames - overlap..frames];
        assert!(fade[608 * frames_per_ms] > 0.0);
        assert_eq!(markers[1].at as usize, frames - overlap / 2);
        assert_eq!(markers[1].frame as usize, overlap / 2);
        Ok(())
    }

    #[tokio::test]
    async fn smart_keeps_the_fixed_fade_when_the_matching_beat_is_outside_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let left = temp.path().join("left.wav");
        let right = temp.path().join("right.wav");
        let rate = RATE as usize;
        let frames_per_ms = rate / 1_000;
        let frames = rate * 6;
        let [outgoing, incoming] = [(120, 490), (30, 500)].map(|(phase_ms, period_ms)| {
            let mut samples = vec![0; frames];
            for beat in (phase_ms..5_990).step_by(period_ms) {
                let start = beat * frames_per_ms;
                samples[start..start + 10 * frames_per_ms].fill(i16::MAX);
            }
            samples
        });
        write_wav(&left, &outgoing)?;
        write_wav(&right, &incoming)?;

        let (result, smart, markers) = render_paths_at(
            vec![left, right].into(),
            (1, true),
            frames * 2,
            0.0,
            decode::SeekMode::Input,
        )
        .await?;
        result?;

        // The grid predicts an outgoing beat at EOF. Using it as a second
        // pair would shorten the fade to about 530 ms without aligning two beats.
        assert_eq!(frames * 2 - smart.len(), rate);
        let [mut fixed, incoming] = [outgoing, incoming].map(|samples| {
            samples
                .into_iter()
                .map(|sample| f32::from(sample) / 32_768.0)
                .collect::<Vec<_>>()
        });
        mix_overlap(&mut fixed[frames - rate..], &incoming[..rate], 1);
        fixed.extend_from_slice(&incoming[rate..]);
        assert!(smart == fixed);
        assert_eq!(markers[1].at as usize, frames - rate / 2);
        assert_eq!(markers[1].frame as usize, rate / 2);
        Ok(())
    }

    #[tokio::test]
    async fn smart_keeps_fixed_fade_when_either_side_lacks_two_detected_beats() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let left = temp.path().join("left.wav");
        let right = temp.path().join("right.wav");
        let rate = RATE as usize;
        let frames_per_ms = rate / 1_000;
        let frames = rate * 6;
        let pulses = |phase_ms, fade: std::ops::Range<usize>, beats_to_keep| {
            let mut samples = vec![0; frames];
            let mut fade_beats = 0;
            for beat in (phase_ms..5_990).step_by(500) {
                if fade.contains(&beat) {
                    fade_beats += 1;
                    if fade_beats > beats_to_keep {
                        continue;
                    }
                }
                let start = beat * frames_per_ms;
                samples[start..start + 10 * frames_per_ms].fill(i16::MAX);
            }
            samples
        };

        // Both tracks have a clear rhythm outside the fade. That rhythm must
        // not fill in missing beats while the two tracks are actually mixed.
        for (tail_beats, head_beats) in [(0, 0), (0, 2), (2, 0), (1, 2), (2, 1)] {
            write_wav(&left, &pulses(320, 5_000..6_000, tail_beats))?;
            write_wav(&right, &pulses(100, 0..1_000, head_beats))?;
            let (result, smart, markers) = render_paths_at(
                vec![left.clone(), right.clone()].into(),
                (1, true),
                frames * 2,
                0.0,
                decode::SeekMode::Input,
            )
            .await?;
            result?;
            assert_eq!(
                frames * 2 - smart.len(),
                rate,
                "outgoing fade beats: {tail_beats}, incoming fade beats: {head_beats}"
            );
            assert_eq!(markers[1].at as usize, frames - rate / 2);
            assert_eq!(markers[1].frame as usize, rate / 2);
        }
        Ok(())
    }

    #[tokio::test]
    async fn smart_falls_back_to_the_fixed_fade_without_a_steady_beat() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("flat.wav");
        let frames = RATE as usize * 5;
        write_wav(&path, &vec![4_096; frames])?;
        let (result, smart, _) = render_paths_at(
            vec![path.clone(), path].into(),
            (2, true),
            frames * 2,
            0.0,
            decode::SeekMode::Input,
        )
        .await?;
        result?;
        let overlap = RATE as usize * 2;
        let mut fixed = vec![0.125; frames * 2 - overlap];
        mix_overlap(
            &mut fixed[frames - overlap..frames],
            &vec![0.125; overlap],
            1,
        );
        assert_eq!(smart, fixed);
        Ok(())
    }

    #[tokio::test]
    async fn gapless_and_crossfade_preserve_order_across_a_delayed_opt_in() -> Result<()> {
        use crate::{PlaybackQueue, QueuePosition};

        let temp = tempfile::tempdir()?;
        let paths: Arc<[PathBuf]> = ["first", "private-short", "private-current", "next"]
            .into_iter()
            .map(|title| temp.path().join(format!("{title}.wav")))
            .collect();
        for (path, length) in paths.iter().zip([1_600, 320, 1_600, 1_600]) {
            write_wav(path, &vec![0; length])?;
        }
        let format = Format {
            sample_rate: RATE,
            channels: 1,
        };

        for fade_seconds in [0, 1] {
            let playback_queue = Arc::new(PlaybackQueue::new(paths.clone()));
            let (sender, mut received) = mpsc::unbounded_channel();
            let sequence = Sequence {
                paths: paths.clone(),
                index: 0,
                fade_seconds,
                smart: false,
                handoffs: Some(sender),
            };
            let mut request = decoder_request(paths[0].clone(), 0.0, None);
            Arc::get_mut(&mut request.session).unwrap().queue_start = Some(QueuePosition {
                queue: playback_queue.clone(),
                index: 0,
            });
            request.session.track_index.store(0, Ordering::Relaxed);
            let cancel = CancellationToken::new();
            let mut queue = Queue::new(
                "ffmpeg",
                decode::local_input(&paths[0]).await?,
                &request,
                &sequence,
                format,
                cancel.clone(),
            );
            // The test verifies handoff timing without depending on how quickly
            // the CI machine can start the second decoder.
            timeout(
                Duration::from_secs(5),
                queue.upcoming.as_mut().expect("a second track").join(),
            )
            .await
            .expect("short fixture decoded");
            let (mut pcm, _samples) = RingBuffer::new(8_192);
            let (mut markers, boundaries) = RingBuffer::new(8);
            let mut writer = Writer {
                pcm: &mut pcm,
                markers: &mut markers,
                session: &request.session,
                format,
                written: 0,
                cancel: &cancel,
                handoffs: sequence.handoffs.as_ref().map(|sender| Handoffs {
                    sender,
                    pending: VecDeque::new(),
                }),
            };
            let result = timeout(Duration::from_secs(5), queue.drain(&mut writer)).await;
            queue.shutdown().await;
            result.expect("fixture rendering finished")?;

            // Prefetch emits nothing. Once the device starts, keep the first
            // cursor to simulate an artwork lookup that finishes after handoff.
            assert!(received.try_recv().is_err());
            assert!(playback_queue.rendered_through().is_none());
            let mut device = output::Timeline::new(boundaries);
            device.advance(1, &request.session);
            writer.publish_played();
            let first = received.try_recv().expect("first track started");
            assert_eq!(first.index, 0);
            assert!(first.cursor.is_playing());

            // An entire short track plays with presence off. Save the opt-in
            // cutoff before the worker has reported either private boundary.
            let next = writer.handoffs.as_ref().unwrap().pending.back().unwrap().at;
            device.advance(next - 1, &request.session);
            assert!(
                !first.cursor.is_playing(),
                "a stale cover must fail even before the receiver sees a handoff"
            );
            assert!(received.try_recv().is_err());
            let cutoff = playback_queue
                .rendered_through()
                .expect("private track reached by the device");

            // The worker resumes only after the next public track starts and
            // delivers both private entries and the public one together.
            device.advance(writer.written - next, &request.session);
            writer.publish_played();
            let short = received.try_recv().expect("short track was delivered");
            let private = received.try_recv().expect("private track was delivered");
            let public = received.try_recv().expect("public track was delivered");
            assert_eq!([short.index, private.index, public.index], [1, 2, 3]);
            assert!(short.played_at < private.played_at && private.played_at < public.played_at);
            assert_eq!(short.position > 0.0, fade_seconds != 0);
            assert_eq!(cutoff.index, private.index);
            assert!(
                short
                    .cursor
                    .queue_position()
                    .unwrap()
                    .is_at_or_before(&cutoff)
            );
            assert!(
                private
                    .cursor
                    .queue_position()
                    .unwrap()
                    .is_at_or_before(&cutoff)
            );
            assert!(
                !public
                    .cursor
                    .queue_position()
                    .unwrap()
                    .is_at_or_before(&cutoff)
            );
            assert!(!short.cursor.is_playing());
            assert!(public.cursor.is_playing());
            assert!(received.try_recv().is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn gapless_matches_the_unsplit_signal_including_recorded_silence() -> Result<()> {
        let input: Vec<_> = (0..16_011)
            .map(|i| {
                if (7_900..8_100).contains(&i) {
                    0
                } else {
                    (i % 1024) as i16 - 512
                }
            })
            .collect();
        let cut = 8_003;
        let (result, audio, markers) = render(&input[..cut], Some(&input[cut..]), 0).await?;
        result?;
        assert!(
            audio
                .iter()
                .copied()
                .eq(input.iter().map(|&x| f32::from(x) / 32768.0))
        );
        assert_eq!(
            markers
                .iter()
                .map(|m| (m.at, m.index, m.frame))
                .collect::<Vec<_>>(),
            [(0, 0, 0), (cut as u64, 1, 0)]
        );
        Ok(())
    }

    #[tokio::test]
    async fn crossfade_uses_decoded_tail_and_incoming_clock_without_repeating_frames() -> Result<()>
    {
        let frames = (RATE * 3) as usize;
        let fade = RATE as usize;
        let (result, audio, markers) =
            render(&vec![8192; frames], Some(&vec![16384; frames]), 1).await?;
        result?;
        let boundary = frames - fade;
        assert_eq!(audio.len(), frames * 2 - fade);
        assert!(audio[..=boundary].iter().all(|&sample| sample == 0.25));
        assert!(audio[frames - 1..].iter().all(|&sample| sample == 0.5));
        assert!(audio[boundary + fade / 2] > 0.5);
        assert_eq!(markers.len(), 2);
        assert_eq!(markers[1].index, 1);
        assert_eq!(markers[1].at, (boundary + fade / 2) as u64);
        assert_eq!(markers[1].frame, (fade / 2) as u64);
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_next_track_preserves_outgoing_audio_and_reports_error() -> Result<()> {
        let frames = RATE as usize;
        let (result, audio, markers) = render(&vec![16384; frames], None, 1).await?;
        assert!(result.is_err_and(|error| error.code == "PLAYBACK_IO"));
        assert_eq!(markers.len(), 1);
        assert_eq!(audio.len(), frames);
        assert!(audio.iter().all(|&sample| sample == 0.5));
        Ok(())
    }

    #[tokio::test]
    async fn gapless_joins_independently_encoded_frames_with_codec_padding() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let left = temporary.path().join("left.wav");
        let right = temporary.path().join("right.wav");
        let frames = RATE as usize;
        write_wav(&left, &vec![3000; frames])?;
        write_wav(&right, &vec![6000; frames])?;

        for (extension, encoder) in [("flac", "flac"), ("mp3", "libmp3lame"), ("opus", "libopus")] {
            let first = temporary.path().join(format!("first.{extension}"));
            let second = temporary.path().join(format!("second.{extension}"));
            for (source, target) in [(&left, &first), (&right, &second)] {
                let output = tokio::process::Command::new("ffmpeg")
                    .args(["-v", "error", "-nostdin", "-i"])
                    .arg(source)
                    .args(["-ar", "48000", "-c:a", encoder])
                    .arg(target)
                    .output()
                    .await?;
                assert!(
                    output.status.success(),
                    "{extension}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            let (result, expected_left, _) =
                render_paths(vec![first.clone()].into(), 0, 2 * frames).await?;
            result?;
            let (result, expected_right, _) =
                render_paths(vec![second.clone()].into(), 0, 2 * frames).await?;
            result?;
            let (result, audio, markers) =
                render_paths(vec![first, second].into(), 0, 3 * frames).await?;
            result?;
            assert_eq!(
                expected_left.len(),
                frames,
                "{extension} start and end padding"
            );
            assert_eq!(
                expected_right.len(),
                frames,
                "{extension} start and end padding"
            );
            assert_eq!(markers[1].at, frames as u64, "{extension} boundary");
            assert!(
                audio
                    .into_iter()
                    .eq(expected_left.into_iter().chain(expected_right))
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn sequential_seek_keeps_flac_and_opus_frame_boundaries() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("first.wav");
        let next = directory.path().join("next.wav");
        let frames = RATE as usize * 2;
        let seek_frames = RATE as usize * 3 / 4;
        let signal: Vec<_> = (0..frames)
            .map(|i| ((i * 13) % 1024) as i16 - 512)
            .collect();
        write_wav(&first, &signal)?;
        write_wav(&next, &vec![4096; frames])?;

        for (extension, encoder) in [("flac", "flac"), ("opus", "libopus")] {
            let encoded = directory.path().join(format!("seek.{extension}"));
            let output = tokio::process::Command::new("ffmpeg")
                .args(["-v", "error", "-nostdin", "-i"])
                .arg(&first)
                .args(["-ar", "48000", "-c:a", encoder])
                .arg(&encoded)
                .output()
                .await?;
            assert!(
                output.status.success(),
                "{extension}: {}",
                String::from_utf8_lossy(&output.stderr)
            );

            let (full_result, full, _) =
                render_paths(vec![encoded.clone()].into(), 0, frames * 2).await?;
            full_result?;
            let (sought_result, sought, markers) = render_paths_at(
                vec![encoded, next.clone()].into(),
                (0, false),
                frames * 3,
                0.75,
                decode::SeekMode::Output,
            )
            .await?;
            sought_result?;
            let boundary = frames - seek_frames;
            assert_eq!(markers[1].at, boundary as u64, "{extension}");
            assert_eq!(sought.len(), boundary + frames, "{extension}");
            assert!(
                sought[..boundary] == full[seek_frames..],
                "{extension} seek shifted samples"
            );
            assert!(
                sought[boundary..].iter().all(|&sample| sample == 0.125),
                "{extension} altered the next track"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn restarting_a_stalled_queue_reaps_both_decoders() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("long.wav");
        write_wav(&first, &vec![8192; RATE as usize * 5])?;
        let sequence = Sequence {
            paths: vec![first.clone(), first.clone()].into(),
            index: 0,
            fade_seconds: 1,
            smart: false,
            handoffs: None,
        };
        let request = decoder_request(first.clone(), 0.0, None);
        let format = Format {
            sample_rate: RATE,
            channels: 1,
        };
        let cancel = CancellationToken::new();
        let mut queue = Queue::new(
            "ffmpeg",
            decode::local_input(&first).await?,
            &request,
            &sequence,
            format,
            cancel.clone(),
        );
        let (mut producer, _unread_output) = RingBuffer::new(8);
        let (mut markers, _unread_markers) = RingBuffer::new(8);
        let mut writer = Writer {
            pcm: &mut producer,
            markers: &mut markers,
            session: &request.session,
            format,
            written: 0,
            cancel: &cancel,
            handoffs: None,
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(queue.drain(&mut writer), async {
                while !request
                    .session
                    .ready
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    sleep(POLL).await;
                }
                cancel.cancel();
            })
        })
        .await
        .expect("queued playback did not cancel");
        assert!(result.is_err_and(|error| error.is_cancelled()));
        assert!(queue.upcoming.is_some());
        timeout(Duration::from_secs(5), queue.shutdown())
            .await
            .expect("queued decoders were not reaped");
        assert!(queue.current.task.is_none() && queue.upcoming.is_none());
        Ok(())
    }

    #[test]
    fn the_same_gain_curve_applies_to_both_channels_without_overload() {
        let mut outgoing = vec![1.0, -0.25, 1.0, -0.25, 1.0, -0.25];
        let incoming = [1.0, 0.75, 1.0, 0.75, 1.0, 0.75];
        mix_overlap(&mut outgoing, &incoming, 2);
        assert_eq!(outgoing, [1.0, -0.25, 1.0, 0.25, 1.0, 0.75]);
    }
}
