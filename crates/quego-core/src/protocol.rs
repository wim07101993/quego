//! The contract between the control side and the realtime renderer.
//!
//! Commands travel one way over a bounded channel; status travels back through atomics in
//! [`crate::engine::EngineShared`]. Nothing here locks, and every allocation a command needs
//! happens on the control thread before it is sent.

use std::sync::Arc;

use crate::audio::clip::AudioClip;
use crate::show::{FadeSpec, LoopMode};

/// Identifies one playing instance of a cue.
///
/// A cue fired three times has three distinct playback ids, which is what lets the same
/// cue overlap itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PlaybackId(pub u64);

impl std::fmt::Display for PlaybackId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Everything the renderer needs to start one voice.
///
/// Built on the control thread, including the routing matrix, so the audio thread only has
/// to move it into a slot.
#[derive(Debug)]
pub struct VoiceSpec {
    /// Identity of this playback.
    pub playback_id: PlaybackId,
    /// The decoded audio, shared with the clip cache.
    pub clip: Arc<AudioClip>,
    /// Row-major `clip.channels * dest_channels` matrix of linear gains.
    pub matrix: Vec<f32>,
    /// Target playback gain, linear.
    pub gain: f32,
    /// Fade applied on start.
    pub fade_in: FadeSpec,
    /// Fade applied on stop, and before the end point when `fade_out_at_end` is set.
    pub fade_out: FadeSpec,
    /// Begin the fade-out early so it lands on the end point.
    pub fade_out_at_end: bool,
    /// First frame of the trimmed region.
    pub start_frame: usize,
    /// One past the last frame of the trimmed region.
    pub end_frame: usize,
    /// Looping behaviour.
    pub loop_mode: LoopMode,
    /// Silent delay before playback begins, in frames.
    pub pre_wait_frames: u64,
}

/// A message from the control side to the renderer.
#[derive(Debug)]
pub enum EngineCommand {
    /// Start a new voice. Boxed to keep the enum small.
    Start(Box<VoiceSpec>),
    /// Stop one voice, optionally fading first.
    Stop {
        /// Which playback to stop.
        id: PlaybackId,
        /// Fade to apply; instant means stop immediately.
        fade: FadeSpec,
    },
    /// Stop every voice, optionally fading first.
    StopAll {
        /// Fade to apply to all voices.
        fade: FadeSpec,
    },
    /// Cut all output immediately, ignoring fades.
    Panic,
    /// Hold a voice at its current position.
    Pause(PlaybackId),
    /// Resume a paused voice.
    Resume(PlaybackId),
    /// Change a voice's level, optionally fading to it.
    SetGain {
        /// Which playback to adjust.
        id: PlaybackId,
        /// New linear gain.
        gain: f32,
        /// Fade to apply on the way.
        fade: FadeSpec,
    },
    /// Jump a voice to an absolute frame within its clip.
    Seek {
        /// Which playback to move.
        id: PlaybackId,
        /// Target frame, clamped to the trimmed region.
        frame: usize,
    },
    /// Change a voice's looping behaviour while it plays.
    SetLoopMode {
        /// Which playback to adjust.
        id: PlaybackId,
        /// New looping behaviour.
        loop_mode: LoopMode,
    },
    /// Change the master level, optionally fading to it.
    SetMasterGain {
        /// New linear gain.
        gain: f32,
        /// Fade to apply on the way.
        fade: FadeSpec,
    },
}

/// What a voice is doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum VoicePhase {
    /// The slot is empty.
    #[default]
    Empty = 0,
    /// Counting down a pre-wait; not yet audible.
    PreWait = 1,
    /// Fading in.
    FadingIn = 2,
    /// Playing at its target level.
    Playing = 3,
    /// Fading out, and will stop when the fade completes.
    FadingOut = 4,
    /// Held at a position.
    Paused = 5,
    /// Finished, awaiting cleanup.
    Finished = 6,
}

impl VoicePhase {
    /// Reconstruct from the atomic representation.
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => VoicePhase::PreWait,
            2 => VoicePhase::FadingIn,
            3 => VoicePhase::Playing,
            4 => VoicePhase::FadingOut,
            5 => VoicePhase::Paused,
            6 => VoicePhase::Finished,
            _ => VoicePhase::Empty,
        }
    }

    /// Short label for status displays.
    pub fn label(self) -> &'static str {
        match self {
            VoicePhase::Empty => "",
            VoicePhase::PreWait => "wait",
            VoicePhase::FadingIn => "fade in",
            VoicePhase::Playing => "playing",
            VoicePhase::FadingOut => "fade out",
            VoicePhase::Paused => "paused",
            VoicePhase::Finished => "done",
        }
    }

    /// True while the voice still occupies a slot and may produce sound.
    pub fn is_active(self) -> bool {
        !matches!(self, VoicePhase::Empty | VoicePhase::Finished)
    }
}

/// A snapshot of one playing voice, read from the shared atomics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceStatus {
    /// Which playback this is.
    pub playback_id: PlaybackId,
    /// Current phase.
    pub phase: VoicePhase,
    /// Playback position as an absolute frame in the clip.
    pub frame: u64,
    /// First frame of the trimmed region.
    pub start_frame: u64,
    /// One past the last frame of the trimmed region.
    pub end_frame: u64,
    /// Current envelope gain, linear.
    pub gain: f32,
    /// Peak level over the last rendered block, linear.
    pub peak: f32,
    /// Frames of pre-wait still to run.
    pub pre_wait_remaining: u64,
    /// Engine sample rate, for converting frames to seconds.
    pub sample_rate: u32,
}

impl VoiceStatus {
    /// Seconds played since the start point.
    pub fn elapsed(&self) -> f64 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        self.frame.saturating_sub(self.start_frame) as f64 / self.sample_rate as f64
    }

    /// Seconds left before the end point.
    pub fn remaining(&self) -> f64 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        self.end_frame.saturating_sub(self.frame) as f64 / self.sample_rate as f64
    }

    /// Seconds of pre-wait still to run.
    pub fn pre_wait_remaining_seconds(&self) -> f64 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        self.pre_wait_remaining as f64 / self.sample_rate as f64
    }

    /// Length of the trimmed region in seconds.
    pub fn duration(&self) -> f64 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        self.end_frame.saturating_sub(self.start_frame) as f64 / self.sample_rate as f64
    }

    /// Progress through the trimmed region, 0.0..=1.0.
    pub fn progress(&self) -> f32 {
        let span = self.end_frame.saturating_sub(self.start_frame);
        if span == 0 {
            return 0.0;
        }
        (self.frame.saturating_sub(self.start_frame) as f64 / span as f64).clamp(0.0, 1.0) as f32
    }
}

/// A snapshot of the whole engine, taken once per UI frame.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineStatus {
    /// Engine sample rate.
    pub sample_rate: u32,
    /// Output channel count.
    pub channels: u16,
    /// Current master gain, linear.
    pub master_gain: f32,
    /// One entry per active voice.
    pub voices: Vec<VoiceStatus>,
    /// Peak level per output channel over the last block, linear.
    pub channel_peaks: Vec<f32>,
    /// Count of dropouts reported by the backend since the engine started.
    pub xruns: u64,
    /// Total frames rendered since the engine started; a monotonic sample clock.
    pub frames_rendered: u64,
}

impl EngineStatus {
    /// Look up one voice by id.
    pub fn voice(&self, id: PlaybackId) -> Option<&VoiceStatus> {
        self.voices.iter().find(|v| v.playback_id == id)
    }

    /// Seconds of audio rendered since the engine started.
    pub fn uptime(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frames_rendered as f64 / self.sample_rate as f64
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_survives_the_atomic_round_trip() {
        for phase in [
            VoicePhase::Empty,
            VoicePhase::PreWait,
            VoicePhase::FadingIn,
            VoicePhase::Playing,
            VoicePhase::FadingOut,
            VoicePhase::Paused,
            VoicePhase::Finished,
        ] {
            assert_eq!(VoicePhase::from_u8(phase as u8), phase);
        }
        assert_eq!(VoicePhase::from_u8(200), VoicePhase::Empty);
    }

    #[test]
    fn voice_status_reports_position() {
        let status = VoiceStatus {
            playback_id: PlaybackId(1),
            phase: VoicePhase::Playing,
            frame: 72_000,
            start_frame: 48_000,
            end_frame: 144_000,
            gain: 1.0,
            peak: 0.5,
            pre_wait_remaining: 0,
            sample_rate: 48_000,
        };
        assert!((status.elapsed() - 0.5).abs() < 1e-9);
        assert!((status.remaining() - 1.5).abs() < 1e-9);
        assert!((status.duration() - 2.0).abs() < 1e-9);
        assert!((status.progress() - 0.25).abs() < 1e-6);
    }

    #[test]
    fn voice_status_handles_degenerate_spans() {
        let status = VoiceStatus {
            playback_id: PlaybackId(1),
            phase: VoicePhase::Playing,
            frame: 0,
            start_frame: 0,
            end_frame: 0,
            gain: 1.0,
            peak: 0.0,
            pre_wait_remaining: 0,
            sample_rate: 0,
        };
        assert_eq!(status.progress(), 0.0);
        assert_eq!(status.elapsed(), 0.0);
        assert_eq!(status.duration(), 0.0);
    }
}
