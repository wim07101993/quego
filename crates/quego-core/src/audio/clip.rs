//! A fully decoded audio clip held in memory.
//!
//! Cue audio is decoded up front rather than streamed from disk. A show must not glitch
//! because the filesystem stalled mid-cue, and theatre cue files are small enough that
//! trading memory for that guarantee is the right call.

/// Number of buckets in the waveform overview. Enough detail to place a trim point by eye
/// at any zoom a UI is likely to offer, and cheap to compute and store.
pub const PEAK_BUCKETS: usize = 4096;

/// Minimum and maximum sample value across one bucket of the waveform overview.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PeakBucket {
    /// Most negative sample in the bucket.
    pub min: f32,
    /// Most positive sample in the bucket.
    pub max: f32,
}

impl PeakBucket {
    /// Largest absolute excursion in the bucket.
    pub fn magnitude(&self) -> f32 {
        self.min.abs().max(self.max.abs())
    }
}

/// Decoded, interleaved PCM audio at the engine's sample rate.
#[derive(Debug)]
pub struct AudioClip {
    /// Channel count.
    pub channels: u16,
    /// Sample rate of [`AudioClip::samples`], which is the engine's rate.
    pub sample_rate: u32,
    /// Frame count, i.e. `samples.len() / channels`.
    pub frames: usize,
    /// Interleaved samples.
    pub samples: Vec<f32>,
    /// Sample rate of the source file, before any conversion.
    pub source_sample_rate: u32,
    /// Channel-summed waveform overview for display.
    pub peaks: Vec<PeakBucket>,
    /// Loudest single sample anywhere in the clip, as a linear amplitude.
    ///
    /// Cheap to compute during load and needed constantly afterwards: to scale the waveform
    /// display, and to work out a normalisation gain.
    pub peak: f32,
}

/// Measured level of a region of audio.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LevelMeasurement {
    /// Loudest single sample, linear.
    pub peak: f32,
    /// Root-mean-square level, linear. A rough stand-in for perceived loudness, and much
    /// better than peak for matching one cue's loudness to another's.
    pub rms: f32,
}

impl LevelMeasurement {
    /// Peak level in dBFS.
    pub fn peak_db(&self) -> f32 {
        crate::units::gain_to_db(self.peak)
    }

    /// RMS level in dBFS.
    pub fn rms_db(&self) -> f32 {
        crate::units::gain_to_db(self.rms)
    }

    /// True when the region contains no signal at all.
    pub fn is_silent(&self) -> bool {
        self.peak <= 0.0
    }
}

impl AudioClip {
    /// Build a clip from interleaved samples, computing its waveform overview.
    pub fn new(
        samples: Vec<f32>,
        channels: u16,
        sample_rate: u32,
        source_sample_rate: u32,
    ) -> Self {
        let channels = channels.max(1);
        let frames = samples.len() / channels as usize;
        let peaks = compute_peaks(&samples, channels, frames);
        let peak = samples
            .iter()
            .fold(0.0_f32, |highest, sample| highest.max(sample.abs()));
        Self {
            channels,
            sample_rate,
            frames,
            samples,
            source_sample_rate,
            peaks,
            peak,
        }
    }

    /// Measure the peak and RMS level of `[start_frame, end_frame)`.
    ///
    /// Measures the region a cue will actually play, so trimming off a loud transient
    /// changes the answer, which is what makes normalisation match what is heard.
    pub fn measure(&self, start_frame: usize, end_frame: usize) -> LevelMeasurement {
        let channels = self.channels.max(1) as usize;
        let start = start_frame.min(self.frames);
        let end = end_frame.clamp(start, self.frames);
        if end == start {
            return LevelMeasurement::default();
        }

        let from = start * channels;
        let to = (end * channels).min(self.samples.len());
        let region = &self.samples[from..to];
        if region.is_empty() {
            return LevelMeasurement::default();
        }

        let mut peak = 0.0_f32;
        // Accumulate in f64: a long clip is tens of millions of squares, and f32 would
        // lose the quiet ones.
        let mut sum_squares = 0.0_f64;
        for sample in region {
            let magnitude = sample.abs();
            if magnitude > peak {
                peak = magnitude;
            }
            sum_squares += (*sample as f64) * (*sample as f64);
        }

        LevelMeasurement {
            peak,
            rms: (sum_squares / region.len() as f64).sqrt() as f32,
        }
    }

    /// Measure the whole clip.
    pub fn measure_all(&self) -> LevelMeasurement {
        self.measure(0, self.frames)
    }

    /// Clip length in seconds.
    pub fn duration(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frames as f64 / self.sample_rate as f64
        }
    }

    /// Convert a time in seconds to a frame index, clamped to the clip.
    pub fn frame_at(&self, seconds: f64) -> usize {
        if seconds <= 0.0 {
            return 0;
        }
        let frame = (seconds * self.sample_rate as f64).round();
        if frame >= self.frames as f64 {
            self.frames
        } else {
            frame as usize
        }
    }

    /// Convert a frame index to a time in seconds.
    pub fn time_at(&self, frame: usize) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            frame as f64 / self.sample_rate as f64
        }
    }

    /// True when the clip needed sample-rate conversion on load.
    pub fn was_resampled(&self) -> bool {
        self.source_sample_rate != self.sample_rate
    }

    /// Approximate memory footprint of the decoded audio, in bytes.
    pub fn memory_bytes(&self) -> usize {
        self.samples.len() * std::mem::size_of::<f32>()
            + self.peaks.len() * std::mem::size_of::<PeakBucket>()
    }

    /// Summarise the waveform over `[start_frame, end_frame)` into `bucket_count` buckets.
    ///
    /// Reads from the precomputed overview, so this is cheap enough to call every frame
    /// while a trim handle is being dragged.
    pub fn waveform(
        &self,
        start_frame: usize,
        end_frame: usize,
        bucket_count: usize,
    ) -> Vec<PeakBucket> {
        let mut out = vec![PeakBucket::default(); bucket_count];
        if bucket_count == 0 || self.peaks.is_empty() || self.frames == 0 {
            return out;
        }
        let start = start_frame.min(self.frames);
        let end = end_frame.clamp(start, self.frames);
        if end == start {
            return out;
        }

        let peaks_per_frame = self.peaks.len() as f64 / self.frames as f64;
        let first = (start as f64 * peaks_per_frame) as usize;
        let last = ((end as f64 * peaks_per_frame).ceil() as usize).min(self.peaks.len());
        let span = last.saturating_sub(first).max(1);

        for (index, bucket) in out.iter_mut().enumerate() {
            let lo = first + index * span / bucket_count;
            let hi = (first + (index + 1) * span / bucket_count).max(lo + 1);
            let hi = hi.min(self.peaks.len());
            let mut min = 0.0_f32;
            let mut max = 0.0_f32;
            for peak in &self.peaks[lo.min(self.peaks.len())..hi] {
                min = min.min(peak.min);
                max = max.max(peak.max);
            }
            *bucket = PeakBucket { min, max };
        }
        out
    }
}

/// Compute the waveform overview by summing channels to mono.
fn compute_peaks(samples: &[f32], channels: u16, frames: usize) -> Vec<PeakBucket> {
    if frames == 0 {
        return Vec::new();
    }
    let channels = channels as usize;
    let bucket_count = PEAK_BUCKETS.min(frames);
    let mut peaks = vec![PeakBucket::default(); bucket_count];
    let scale = 1.0 / channels as f32;

    for (index, bucket) in peaks.iter_mut().enumerate() {
        let start = index * frames / bucket_count;
        let end = ((index + 1) * frames / bucket_count)
            .max(start + 1)
            .min(frames);
        let mut min = f32::MAX;
        let mut max = f32::MIN;
        for frame in start..end {
            let base = frame * channels;
            let mut sum = 0.0;
            for channel in 0..channels {
                sum += samples.get(base + channel).copied().unwrap_or(0.0);
            }
            let value = sum * scale;
            min = min.min(value);
            max = max.max(value);
        }
        *bucket = PeakBucket {
            min: if min == f32::MAX { 0.0 } else { min },
            max: if max == f32::MIN { 0.0 } else { max },
        };
    }
    peaks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp_clip(frames: usize, channels: u16, rate: u32) -> AudioClip {
        let samples: Vec<f32> = (0..frames * channels as usize)
            .map(|i| (i % 100) as f32 / 100.0)
            .collect();
        AudioClip::new(samples, channels, rate, rate)
    }

    #[test]
    fn reports_geometry_and_duration() {
        let clip = ramp_clip(48_000, 2, 48_000);
        assert_eq!(clip.frames, 48_000);
        assert_eq!(clip.channels, 2);
        assert!((clip.duration() - 1.0).abs() < 1e-9);
        assert!(!clip.was_resampled());
    }

    #[test]
    fn maps_between_time_and_frames() {
        let clip = ramp_clip(48_000, 2, 48_000);
        assert_eq!(clip.frame_at(0.5), 24_000);
        assert_eq!(clip.frame_at(-1.0), 0);
        assert_eq!(clip.frame_at(99.0), 48_000, "clamps past the end");
        assert!((clip.time_at(24_000) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn peaks_track_the_signal() {
        // A full-scale square wave: every bucket should span the full range.
        let frames = 10_000;
        let samples: Vec<f32> = (0..frames)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let clip = AudioClip::new(samples, 1, 48_000, 48_000);
        assert!(!clip.peaks.is_empty());
        for peak in &clip.peaks {
            assert!((peak.max - 1.0).abs() < 1e-6);
            assert!((peak.min + 1.0).abs() < 1e-6);
        }

        let view = clip.waveform(0, clip.frames, 64);
        assert_eq!(view.len(), 64);
        assert!(view.iter().all(|p| p.magnitude() > 0.9));
    }

    #[test]
    fn silence_reads_as_silence() {
        let clip = AudioClip::new(vec![0.0; 4096], 1, 48_000, 48_000);
        assert!(clip.peaks.iter().all(|p| p.magnitude() == 0.0));
        let view = clip.waveform(0, clip.frames, 16);
        assert!(view.iter().all(|p| p.magnitude() == 0.0));
    }

    #[test]
    fn waveform_handles_degenerate_requests() {
        let clip = ramp_clip(1000, 2, 48_000);
        assert!(clip.waveform(0, 0, 8).iter().all(|p| p.magnitude() == 0.0));
        assert_eq!(clip.waveform(0, clip.frames, 0).len(), 0);
        // Ranges past the end are clamped rather than panicking.
        assert_eq!(clip.waveform(900, 99_999, 8).len(), 8);
    }

    #[test]
    fn empty_clip_is_harmless() {
        let clip = AudioClip::new(Vec::new(), 2, 48_000, 48_000);
        assert_eq!(clip.frames, 0);
        assert_eq!(clip.duration(), 0.0);
        assert!(clip.peaks.is_empty());
        assert_eq!(clip.waveform(0, 0, 4).len(), 4);
    }
}
