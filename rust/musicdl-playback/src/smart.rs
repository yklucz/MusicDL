//! Conservative beat alignment for buffered local PCM.
use crate::output::Format;

pub(super) const ANALYSIS_SECONDS: usize = 4;

pub(super) struct BeatGrid {
    period: usize,
    beat_frames: Vec<usize>,
    analyzed_frames: usize,
}

pub(super) fn beat_grid(
    samples: impl Iterator<Item = f32> + Clone,
    frames: usize,
    format: Format,
) -> Option<BeatGrid> {
    let rate = format.sample_rate as usize;
    let hop = rate / 100;
    if hop == 0 {
        return None;
    }
    let bins = frames / hop;
    let stride = (hop / 80).max(1);
    let mut onsets = Vec::with_capacity(bins);
    let mut previous = 0.0_f32;
    let mut coarse_samples = samples.clone();
    for bin in 0..bins {
        let mut power = 0.0;
        let mut count = 0;
        for frame in 0..hop {
            if frame % stride == 0 {
                for _ in 0..format.channels {
                    let sample = coarse_samples.next()?;
                    power += sample * sample;
                    count += 1;
                }
            } else {
                coarse_samples.nth(format.channels - 1)?;
            }
        }
        let energy = (32.0 * (power / count as f32).sqrt()).ln_1p();
        // The first bin has no preceding audio in this window.
        onsets.push(if bin == 0 {
            0.0
        } else {
            (energy - previous).max(0.0)
        });
        previous = energy;
    }
    let floor = onsets.iter().copied().fold(0.0_f32, f32::max) * 0.2;
    if floor < 0.02 {
        return None;
    }
    for onset in &mut onsets {
        if *onset < floor {
            *onset = 0.0;
        }
    }

    // Find the first strong local correlation peak. This favors a recurring
    // beat over longer multiples of the same period.
    let min_lag = rate * 60 / (200 * hop);
    let max_lag = (rate / hop).min(bins / 3);
    if max_lag < min_lag {
        return None;
    }
    let scores: Vec<_> = ((min_lag - 1)..=(max_lag + 1))
        .map(|lag| correlation(&onsets, lag))
        .collect();
    let best = scores[1..scores.len() - 1]
        .iter()
        .copied()
        .fold(0.0_f32, f32::max);
    let period = scores.windows(3).position(|peak| {
        peak[1] >= (best - 0.08).max(0.65) && peak[1] > peak[0] && peak[1] >= peak[2]
    })? + min_lag;

    // A plausible tempo alone is insufficient. Require at least four distinct
    // beats and a majority of the onset energy near a single phase.
    let mut phases = vec![0.0; period];
    for (position, &onset) in onsets.iter().enumerate().filter(|(_, onset)| **onset > 0.0) {
        for (offset, weight) in [1.0, 2.0, 3.0, 2.0, 1.0].into_iter().enumerate() {
            phases[(position + period + offset - 2) % period] += onset * weight;
        }
    }
    let phase = phases
        .into_iter()
        .enumerate()
        .max_by(|left, right| left.1.total_cmp(&right.1))?
        .0;
    let mut beat_peaks = vec![(0, 0.0_f32); bins.div_ceil(period) + 2];
    for (position, &onset) in onsets.iter().enumerate() {
        let shifted = position + period - phase;
        let nearest = (shifted + period / 2) / period;
        let peak = &mut beat_peaks[nearest];
        if shifted.abs_diff(nearest * period) <= 2 && onset > peak.1 {
            *peak = (position, onset);
        }
    }
    // The energy bins establish tempo and phase. Refine each accepted bin
    // against the PCM so the fade boundaries use the attack's sample frame.
    let mut beat_frames = Vec::new();
    let mut beat_strength = 0.0;
    for (position, strength) in beat_peaks
        .into_iter()
        .filter(|&(_, strength)| strength > 0.0)
    {
        let start = position * hop;
        let frame =
            strongest_rise(samples.clone(), start..start + hop, format.channels).or_else(|| {
                // A sustained attack can raise this bin's energy even when
                // the actual rise was at the end of the preceding bin.
                strongest_rise(
                    samples.clone(),
                    start.saturating_sub(hop)..start,
                    format.channels,
                )
            });
        if let Some(frame) = frame {
            beat_frames.push(frame);
            beat_strength += strength;
        }
    }
    if beat_frames.len() < 4 || beat_strength < onsets.iter().sum::<f32>() * 0.55 {
        return None;
    }
    Some(BeatGrid {
        period: period * hop,
        beat_frames,
        analyzed_frames: bins * hop,
    })
}

fn strongest_rise(
    samples: impl Iterator<Item = f32>,
    frames: std::ops::Range<usize>,
    channels: usize,
) -> Option<usize> {
    let previous_frame = frames.start.saturating_sub(1);
    let mut samples = samples.skip(previous_frame * channels);
    let mut previous_power = frame_power(&mut samples, channels)?;
    let mut peak_rise = 0.0;
    let mut onset = None;
    for frame in previous_frame + 1..frames.end {
        let power = frame_power(&mut samples, channels)?;
        let rise = power - previous_power;
        if rise > peak_rise {
            peak_rise = rise;
            onset = Some(frame);
        }
        previous_power = power;
    }
    onset
}

fn frame_power(samples: &mut impl Iterator<Item = f32>, channels: usize) -> Option<f32> {
    (0..channels).try_fold(0.0, |power, _| {
        let sample = samples.next()?;
        Some(power + sample * sample)
    })
}

fn correlation(onsets: &[f32], lag: usize) -> f32 {
    let (mut dot, mut left_power, mut right_power) = (0.0, 0.0, 0.0);
    for (&left, &right) in onsets.iter().zip(&onsets[lag..]) {
        dot += left * right;
        left_power += left * left;
        right_power += right * right;
    }
    if left_power > 0.0 && right_power > 0.0 {
        dot / (left_power * right_power).sqrt()
    } else {
        0.0
    }
}

pub(super) fn aligned_overlap(
    outgoing: BeatGrid,
    incoming: BeatGrid,
    tail_frames: usize,
    overlap: usize,
    sample_rate: u32,
) -> Option<usize> {
    let reference_period = (outgoing.period + incoming.period) / 2;
    let drift = outgoing.period.abs_diff(incoming.period);
    if drift * 100 > reference_period * 3
        || drift * overlap.div_ceil(reference_period) > sample_rate as usize / 20
    {
        return None;
    }

    let minimum_overlap = (overlap / 2).max(sample_rate as usize / 4);
    let maximum_shift = overlap
        .checked_sub(minimum_overlap)?
        .min(outgoing.period - 1);
    let start = overlap.saturating_sub(tail_frames);
    let outgoing_end = (overlap + outgoing.analyzed_frames)
        .checked_sub(tail_frames)?
        .min(overlap);

    // Place the detected onsets on the same timeline and keep the audio
    // covered by the fixed fade as the reference window.
    let outgoing_origin = overlap as i64 - tail_frames as i64;
    let fixed_window = start as i64..outgoing_end as i64;
    let fixed_outgoing: Vec<_> = outgoing
        .beat_frames
        .into_iter()
        .map(|beat| beat as i64 + outgoing_origin)
        .filter(|beat| fixed_window.contains(beat))
        .collect();
    let maximum_offset = (outgoing.period / 2) as u64;
    let fixed_pairs: Vec<_> = incoming
        .beat_frames
        .into_iter()
        .map(|beat| beat as i64)
        .filter(|beat| fixed_window.contains(beat))
        .filter_map(|beat| {
            let matched = nearest_beat(&fixed_outgoing, beat, maximum_offset)?;
            Some((beat, matched))
        })
        .collect();
    let [_, (second, _), ..] = fixed_pairs.as_slice() else {
        return None;
    };
    let maximum_shift = (maximum_shift as i64).min(fixed_window.end - *second - 1);

    // Compare the same incoming beats in both fades. Prefer the longer fade
    // when two shifts have the same mean squared error.
    let mut best = None;
    for shift in 1..=maximum_shift {
        let start = fixed_outgoing.partition_point(|&beat| beat < shift);
        let shifted_outgoing = &fixed_outgoing[start..];
        if shifted_outgoing.len() < 2 {
            break;
        }
        let mut previous_pair = None;
        let mut fixed_error = 0;
        let mut fixed_worst = 0;
        let mut shifted_error = 0;
        let mut shifted_worst = 0;
        let mut pair_count = 0;
        for &(incoming_beat, fixed_beat) in &fixed_pairs {
            let shifted_incoming = incoming_beat + shift;
            if shifted_incoming >= fixed_window.end {
                break;
            }
            let Some(shifted_beat) =
                nearest_beat(shifted_outgoing, shifted_incoming, maximum_offset)
            else {
                continue;
            };
            if previous_pair.is_some_and(|(last_fixed, last_shifted)| {
                fixed_beat == last_fixed || shifted_beat == last_shifted
            }) {
                continue;
            }
            previous_pair = Some((fixed_beat, shifted_beat));
            let fixed_offset = incoming_beat.abs_diff(fixed_beat);
            let shifted_offset = shifted_incoming.abs_diff(shifted_beat);
            fixed_error += fixed_offset * fixed_offset;
            shifted_error += shifted_offset * shifted_offset;
            fixed_worst = fixed_worst.max(fixed_offset);
            shifted_worst = shifted_worst.max(shifted_offset);
            pair_count += 1;
        }
        if pair_count >= 2
            && shifted_error < fixed_error
            && shifted_worst <= fixed_worst
            && best.is_none_or(|(best_error, best_count, _)| {
                shifted_error * best_count < best_error * pair_count
            })
        {
            best = Some((shifted_error, pair_count, shift));
        }
    }
    best.map(|(_, _, shift)| overlap - shift as usize)
}

fn nearest_beat(beats: &[i64], frame: i64, maximum_offset: u64) -> Option<i64> {
    let next = beats.partition_point(|&beat| beat < frame);
    [beats[..next].last(), beats.get(next)]
        .into_iter()
        .flatten()
        .copied()
        .min_by_key(|&beat| beat.abs_diff(frame))
        .filter(|&beat| beat.abs_diff(frame) <= maximum_offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_attacks_that_begin_just_before_an_analysis_bin() {
        for sample_rate in [8_000, 48_000] {
            let format = Format {
                sample_rate,
                channels: 1,
            };
            let hop = sample_rate as usize / 100;
            let mut samples = vec![0.0; sample_rate as usize * 4];
            let attacks: Vec<_> = (11 * hop - 1..samples.len() - hop)
                .step_by(sample_rate as usize / 2)
                .collect();
            for &frame in &attacks {
                samples[frame..frame + hop].fill(1.0);
            }
            let grid = beat_grid(samples.iter().copied(), samples.len(), format)
                .expect("steady beat across bin boundaries");
            assert_eq!(grid.beat_frames, attacks, "{sample_rate} Hz");
        }
    }

    fn regular_grid(period: usize, first_beat: usize) -> BeatGrid {
        let analyzed_frames = 32_000;
        BeatGrid {
            period,
            beat_frames: (first_beat..analyzed_frames).step_by(period).collect(),
            analyzed_frames,
        }
    }

    #[test]
    fn incompatible_tempo_or_drift_leaves_the_fixed_fade() {
        for (period, overlap) in [(4_800, 16_000), (4_080, 48_000)] {
            assert_eq!(
                aligned_overlap(
                    regular_grid(4_000, 800),
                    regular_grid(period, 2_000),
                    32_000,
                    overlap,
                    8_000,
                ),
                None
            );
        }
    }

    #[test]
    fn keeps_the_fixed_fade_when_a_shift_worsens_the_full_overlap() {
        // The first two beats suggest shifting by 5 ms. A third beat is
        // still in that fade, and including it makes the fixed fade better.
        assert_eq!(
            aligned_overlap(
                regular_grid(2_720, 400),
                regular_grid(2_800, 800),
                32_000,
                8_000,
                8_000,
            ),
            None
        );
    }
}
