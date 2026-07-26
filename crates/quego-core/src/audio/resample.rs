//! Offline sample-rate conversion.
//!
//! Clips are converted once, when they are loaded, so that the mixer only ever deals with
//! audio already at the device rate. That keeps the realtime path free of resampling work
//! and lets us spend a high-quality sinc filter here without any latency cost.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters};

use crate::error::{Error, Result};

/// Chunk size handed to the resampler. Large enough to be efficient, small enough that a
/// short clip does not pay for an oversized filter state.
const CHUNK_FRAMES: usize = 1024;

/// Convert interleaved audio from `from_rate` to `to_rate`.
///
/// Returns the input untouched when the rates already match.
pub fn resample_interleaved(
    samples: &[f32],
    channels: u16,
    from_rate: u32,
    to_rate: u32,
) -> Result<Vec<f32>> {
    let channels = channels.max(1) as usize;
    if from_rate == to_rate || samples.is_empty() {
        return Ok(samples.to_vec());
    }
    if from_rate == 0 || to_rate == 0 {
        return Err(Error::Resample {
            from: from_rate,
            to: to_rate,
            message: "sample rate must be non-zero".to_string(),
        });
    }

    let frames = samples.len() / channels;
    if frames == 0 {
        return Ok(Vec::new());
    }
    let ratio = to_rate as f64 / from_rate as f64;

    let error = |message: String| Error::Resample {
        from: from_rate,
        to: to_rate,
        message,
    };

    let mut resampler = Async::<f32>::new_sinc(
        ratio,
        1.0,
        &SincInterpolationParameters::default(),
        CHUNK_FRAMES,
        channels,
        FixedAsync::Input,
    )
    .map_err(|e| error(e.to_string()))?;

    let input = InterleavedSlice::new(&samples[..frames * channels], channels, frames)
        .map_err(|e| error(e.to_string()))?;

    let output = resampler
        .process_all(&input, frames, None)
        .map_err(|e| error(e.to_string()))?;

    Ok(output.take_data())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Generate an interleaved sine at `freq` Hz.
    fn sine(freq: f64, rate: u32, frames: usize, channels: u16) -> Vec<f32> {
        (0..frames)
            .flat_map(|frame| {
                let t = frame as f64 / rate as f64;
                let value = (t * freq * std::f64::consts::TAU).sin() as f32;
                (0..channels).map(move |_| value)
            })
            .collect()
    }

    #[test]
    fn matching_rates_pass_through_untouched() {
        let input = sine(440.0, 48_000, 480, 2);
        let output = resample_interleaved(&input, 2, 48_000, 48_000).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn upsampling_lengthens_by_the_ratio() {
        let frames = 44_100;
        let input = sine(440.0, 44_100, frames, 2);
        let output = resample_interleaved(&input, 2, 44_100, 48_000).unwrap();
        let out_frames = output.len() / 2;
        let expected = (frames as f64 * 48_000.0 / 44_100.0).round() as usize;
        assert!(
            out_frames.abs_diff(expected) <= 2,
            "got {out_frames} frames, expected about {expected}"
        );
    }

    #[test]
    fn downsampling_shortens_by_the_ratio() {
        let frames = 48_000;
        let input = sine(440.0, 48_000, frames, 1);
        let output = resample_interleaved(&input, 1, 48_000, 44_100).unwrap();
        let expected = (frames as f64 * 44_100.0 / 48_000.0).round() as usize;
        assert!(
            output.len().abs_diff(expected) <= 2,
            "got {} frames, expected about {expected}",
            output.len()
        );
    }

    #[test]
    fn preserves_the_signal() {
        // A 1 kHz tone resampled 44.1k -> 48k should stay a 1 kHz tone at roughly the same
        // amplitude. Check the amplitude away from the filter's edge transients.
        let input = sine(1000.0, 44_100, 44_100, 1);
        let output = resample_interleaved(&input, 1, 44_100, 48_000).unwrap();
        let interior = &output[4800..output.len() - 4800];
        let peak = interior.iter().fold(0.0_f32, |acc, s| acc.max(s.abs()));
        assert!(
            (peak - 1.0).abs() < 0.05,
            "peak amplitude drifted to {peak}"
        );

        // Count zero crossings to confirm the frequency survived.
        let crossings = interior
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count();
        let seconds = interior.len() as f64 / 48_000.0;
        let measured = crossings as f64 / seconds;
        assert!(
            (measured - 1000.0).abs() < 10.0,
            "measured {measured} Hz instead of 1000 Hz"
        );
    }

    #[test]
    fn keeps_channels_aligned() {
        // Left is a tone, right is silence. They must not bleed into each other.
        let frames = 8_000;
        let mut input = Vec::with_capacity(frames * 2);
        for frame in 0..frames {
            let t = frame as f64 / 32_000.0;
            input.push((t * 500.0 * std::f64::consts::TAU).sin() as f32);
            input.push(0.0);
        }
        let output = resample_interleaved(&input, 2, 32_000, 48_000).unwrap();
        let right_peak = output
            .iter()
            .skip(1)
            .step_by(2)
            .fold(0.0_f32, |acc, s| acc.max(s.abs()));
        assert!(
            right_peak < 1e-3,
            "silence leaked into the right channel: {right_peak}"
        );
    }

    #[test]
    fn rejects_zero_rates() {
        let input = sine(440.0, 48_000, 100, 1);
        assert!(resample_interleaved(&input, 1, 0, 48_000).is_err());
        assert!(resample_interleaved(&input, 1, 48_000, 0).is_err());
    }

    #[test]
    fn empty_input_is_empty_output() {
        assert!(
            resample_interleaved(&[], 2, 44_100, 48_000)
                .unwrap()
                .is_empty()
        );
    }
}
