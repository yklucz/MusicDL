use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use cpal::{
    FromSample, OutputStreamTimestamp, SampleFormat, SizedSample, StreamConfig, StreamInstant,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use musicdl_core::error::{Error, Result};
use rtrb::{Consumer, Producer, RingBuffer};
use tokio::sync::oneshot;

use crate::{Session, diagnostic};

#[derive(Clone, Copy)]
pub(crate) struct Format {
    pub channels: usize,
    pub sample_rate: u32,
}

pub(crate) struct Output {
    // The stream must remain alive while its callback consumes samples.
    pub _stream: cpal::Stream,
    pub format: Format,
    pub samples: Producer<f32>,
    pub errors: oneshot::Receiver<cpal::Error>,
}

pub(crate) fn device_error(message: &str, error: cpal::Error) -> Error {
    Error::new(
        "PLAYBACK_DEVICE",
        format!("{message} {}", diagnostic(&error.to_string())),
    )
}

pub(crate) fn open(session: Arc<Session>, volume: Arc<AtomicU8>) -> Result<Output> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| {
            Error::new(
                "PLAYBACK_DEVICE",
                "No default audio output device is available.",
            )
        })?;
    let default = device.default_output_config().map_err(|error| {
        device_error(
            "Could not configure the default audio output device.",
            error,
        )
    })?;
    let config = default.config();
    let format = Format {
        channels: usize::from(config.channels),
        sample_rate: config.sample_rate,
    };
    if format.channels == 0 || format.sample_rate == 0 {
        return Err(Error::new(
            "PLAYBACK_DEVICE",
            "The audio device reported an invalid output format.",
        ));
    }
    session
        .sample_rate
        .store(format.sample_rate, Ordering::Relaxed);

    // Buffer a fraction of a second, capped at 1 MiB even for high channel counts.
    let frames = (format.sample_rate as usize / 3)
        .max(2048)
        .min(262_144 / format.channels);
    let (samples, consumer) = RingBuffer::new(frames * format.channels);
    let (error_tx, errors) = oneshot::channel();
    let render = Render {
        session,
        volume,
        format,
        consumer,
        last_sample_end: None,
    };

    let stream = match default.sample_format() {
        SampleFormat::I8 => build::<i8>(&device, config, render, error_tx),
        SampleFormat::I16 => build::<i16>(&device, config, render, error_tx),
        SampleFormat::I24 => build::<cpal::I24>(&device, config, render, error_tx),
        SampleFormat::I32 => build::<i32>(&device, config, render, error_tx),
        SampleFormat::I64 => build::<i64>(&device, config, render, error_tx),
        SampleFormat::U8 => build::<u8>(&device, config, render, error_tx),
        SampleFormat::U16 => build::<u16>(&device, config, render, error_tx),
        SampleFormat::U24 => build::<cpal::U24>(&device, config, render, error_tx),
        SampleFormat::U32 => build::<u32>(&device, config, render, error_tx),
        SampleFormat::U64 => build::<u64>(&device, config, render, error_tx),
        SampleFormat::F32 => build::<f32>(&device, config, render, error_tx),
        SampleFormat::F64 => build::<f64>(&device, config, render, error_tx),
        format => {
            return Err(Error::new(
                "PLAYBACK_DEVICE",
                format!("Unsupported audio device format {format}."),
            ));
        }
    }
    .map_err(|error| device_error("Could not open the default audio output device.", error))?;
    stream
        .play()
        .map_err(|error| device_error("Could not start audio output.", error))?;
    Ok(Output {
        _stream: stream,
        format,
        samples,
        errors,
    })
}

fn build<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: StreamConfig,
    mut render: Render,
    error_tx: oneshot::Sender<cpal::Error>,
) -> std::result::Result<cpal::Stream, cpal::Error> {
    let mut error_tx = Some(error_tx);
    device.build_output_stream(
        config,
        move |data: &mut [T], info| render.fill(data, info.timestamp()),
        move |error| {
            // CPAL reports recoverable buffer underruns as well as device failures.
            if error.kind() != cpal::ErrorKind::Xrun
                && let Some(sender) = error_tx.take()
            {
                let _ = sender.send(error);
            }
        },
        Some(Duration::from_secs(3)),
    )
}

struct Render {
    session: Arc<Session>,
    volume: Arc<AtomicU8>,
    format: Format,
    consumer: Consumer<f32>,
    last_sample_end: Option<StreamInstant>,
}

impl Render {
    fn fill<T: SizedSample + FromSample<f32>>(
        &mut self,
        data: &mut [T],
        timestamp: OutputStreamTimestamp,
    ) {
        let session = &self.session;
        if session.stopped.load(Ordering::Relaxed) {
            data.fill(T::EQUILIBRIUM);
            return;
        }

        let mut consumed = 0;
        if session.ready.load(Ordering::Acquire) && !session.paused.load(Ordering::Relaxed) {
            let channels = self.format.channels;
            let count = data.len().min(self.consumer.slots()) / channels * channels;
            if count > 0
                && let Ok(samples) = self.consumer.read_chunk(count)
            {
                let gain = f32::from(self.volume.load(Ordering::Relaxed)) / 100.0;
                for (slot, sample) in data.iter_mut().zip(samples) {
                    *slot = T::from_sample((sample * gain).clamp(-1.0, 1.0));
                }
                consumed = count;
                let frames = (consumed / channels) as u64;
                session.frames_played.fetch_add(frames, Ordering::Release);
                let length =
                    Duration::from_secs_f64(frames as f64 / f64::from(self.format.sample_rate));
                self.last_sample_end = timestamp.playback.checked_add(length);
            }
        }
        data[consumed..].fill(T::EQUILIBRIUM);

        // Let the device play its final queued frames before the worker closes the stream.
        if session.decoded.load(Ordering::Acquire)
            && self.consumer.is_empty()
            && self
                .last_sample_end
                .is_none_or(|end| timestamp.callback >= end)
        {
            session.drained.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlaybackStatus;

    fn timestamp(callback: u64, playback: u64) -> OutputStreamTimestamp {
        OutputStreamTimestamp {
            callback: StreamInstant::from_millis(callback),
            playback: StreamInstant::from_millis(playback),
        }
    }

    #[test]
    fn output_counts_frames_and_waits_for_the_last_buffer() {
        let session = Arc::new(Session::new(4.25, false));
        let format = Format {
            channels: 2,
            sample_rate: 8_000,
        };
        session
            .sample_rate
            .store(format.sample_rate, Ordering::Relaxed);
        let volume = Arc::new(AtomicU8::new(50));
        let (mut input, consumer) = RingBuffer::new(8);
        let (_, remaining) = input.push_partial_slice(&[0.5, -0.5, 1.0, 0.25]);
        assert!(remaining.is_empty());
        let mut render = Render {
            session: session.clone(),
            volume: volume.clone(),
            format,
            consumer,
            last_sample_end: None,
        };
        let mut output = [1.0_f32; 6];
        assert_eq!(session.snapshot().status, PlaybackStatus::Loading);
        session.paused.store(true, Ordering::Relaxed);
        assert_eq!(session.snapshot().status, PlaybackStatus::Paused);
        session.ready.store(true, Ordering::Release);
        render.fill(&mut output, timestamp(2, 4));
        assert_eq!(output, [0.0; 6]);
        assert_eq!(session.snapshot().status, PlaybackStatus::Paused);
        assert_eq!(session.snapshot().position, 4.25);

        session.paused.store(false, Ordering::Relaxed);
        assert_eq!(session.snapshot().status, PlaybackStatus::Playing);
        session.decoded.store(true, Ordering::Release);
        render.fill(&mut output, timestamp(4, 8));
        assert_eq!(output, [0.25, -0.25, 0.5, 0.125, 0.0, 0.0]);
        assert_eq!(session.snapshot().position, 4.25 + 2.0 / 8_000.0);
        render.fill(&mut output, timestamp(8, 10));
        assert_eq!(session.snapshot().status, PlaybackStatus::Playing);
        render.fill(&mut output, timestamp(9, 11));
        assert_eq!(output, [0.0; 6]);
        assert_eq!(session.snapshot().status, PlaybackStatus::Finished);
        assert_eq!(session.snapshot().position, 4.25 + 2.0 / 8_000.0);
    }
}
