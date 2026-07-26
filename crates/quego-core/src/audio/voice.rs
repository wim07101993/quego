//! One playing instance of a cue, and the gain envelope that shapes it.
//!
//! Everything here runs on the audio thread. No allocation, no locking, no system calls.

use std::sync::Arc;

use crate::audio::clip::AudioClip;
use crate::protocol::{PlaybackId, VoicePhase, VoiceSpec};
use crate::show::{FadeCurve, FadeSpec, LoopMode};

/// What happens when a ramp reaches its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RampAction {
    /// Stay at the new level.
    Hold,
    /// Finish the voice.
    Stop,
    /// Hold the voice at its position.
    Pause,
}

/// A gain ramp in progress.
#[derive(Debug, Clone, Copy)]
struct Ramp {
    from: f32,
    position: u64,
    length: u64,
    curve: FadeCurve,
    action: RampAction,
}

/// A gain value that can be ramped towards a target over a number of frames.
#[derive(Debug, Clone, Copy)]
pub struct Envelope {
    gain: f32,
    target: f32,
    ramp: Option<Ramp>,
    completed: Option<RampAction>,
}

impl Envelope {
    /// An envelope resting at `gain`.
    pub fn held(gain: f32) -> Self {
        Self {
            gain,
            target: gain,
            ramp: None,
            completed: None,
        }
    }

    /// An envelope that ramps from `from` to `to` over `length` frames.
    pub fn ramping(from: f32, to: f32, length: u64, curve: FadeCurve, action: RampAction) -> Self {
        let mut envelope = Self::held(from);
        envelope.ramp_to(to, length, curve, action);
        envelope
    }

    /// Current gain, without advancing.
    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// The level this envelope is heading for.
    pub fn target(&self) -> f32 {
        self.target
    }

    /// True while a ramp is running.
    pub fn is_ramping(&self) -> bool {
        self.ramp.is_some()
    }

    /// Start a new ramp from the current gain to `to` over `length` frames.
    ///
    /// A zero length applies immediately, and still reports its action as completed so
    /// that an instant stop behaves like a zero-length fade to silence.
    pub fn ramp_to(&mut self, to: f32, length: u64, curve: FadeCurve, action: RampAction) {
        self.target = to;
        if length == 0 {
            self.gain = to;
            self.ramp = None;
            self.completed = Some(action);
            return;
        }
        self.ramp = Some(Ramp {
            from: self.gain,
            position: 0,
            length,
            curve,
            action,
        });
    }

    /// Advance by one frame, returning the gain to apply to that frame.
    #[inline]
    pub fn step(&mut self) -> f32 {
        if let Some(ramp) = &mut self.ramp {
            ramp.position += 1;
            let t = ramp.position as f32 / ramp.length as f32;
            self.gain = ramp.curve.gain_at(ramp.from, self.target, t);
            if ramp.position >= ramp.length {
                self.gain = self.target;
                self.completed = Some(ramp.action);
                self.ramp = None;
            }
        } else {
            self.gain = self.target;
        }
        self.gain
    }

    /// Take the action of a ramp that has just completed, if any.
    #[inline]
    pub fn take_completed(&mut self) -> Option<RampAction> {
        self.completed.take()
    }
}

/// One playing instance of a cue.
#[derive(Debug)]
pub struct Voice {
    playback_id: PlaybackId,
    clip: Arc<AudioClip>,
    /// Row-major `clip.channels * dest_channels` linear gains.
    matrix: Vec<f32>,
    dest_channels: usize,
    /// Absolute frame within the clip.
    position: usize,
    start_frame: usize,
    end_frame: usize,
    loop_mode: LoopMode,
    passes_completed: u32,
    pre_wait_remaining: u64,
    fade_out: FadeSpec,
    /// Fade length to run into the end point, in frames. Zero disables it.
    end_fade_frames: u64,
    /// Whether the current pass is the last one, so the end fade should run.
    end_fade_armed: bool,
    envelope: Envelope,
    paused: bool,
    finished: bool,
    /// Peak level of this voice over the last rendered block.
    peak: f32,
    sample_rate: u32,
}

impl Voice {
    /// Build a voice from a spec, clamping its trim points to the clip.
    pub fn new(spec: VoiceSpec, dest_channels: usize) -> Self {
        let VoiceSpec {
            playback_id,
            clip,
            matrix,
            gain,
            fade_in,
            fade_out,
            fade_out_at_end,
            start_frame,
            end_frame,
            loop_mode,
            pre_wait_frames,
        } = spec;

        let sample_rate = clip.sample_rate;
        let start_frame = start_frame.min(clip.frames);
        let end_frame = end_frame.clamp(start_frame, clip.frames);

        let fade_in_frames = fade_in.frames(sample_rate);
        let envelope = if fade_in_frames > 0 {
            Envelope::ramping(0.0, gain, fade_in_frames, fade_in.curve, RampAction::Hold)
        } else {
            Envelope::held(gain)
        };

        let end_fade_frames = if fade_out_at_end {
            fade_out.frames(sample_rate)
        } else {
            0
        };

        let mut voice = Self {
            playback_id,
            clip,
            matrix,
            dest_channels,
            position: start_frame,
            start_frame,
            end_frame,
            loop_mode,
            passes_completed: 0,
            pre_wait_remaining: pre_wait_frames,
            fade_out,
            end_fade_frames,
            end_fade_armed: false,
            envelope,
            paused: false,
            // An empty trim region has nothing to play.
            finished: start_frame >= end_frame,
            peak: 0.0,
            sample_rate,
        };
        voice.end_fade_armed = voice.is_final_pass();
        voice
    }

    /// Identity of this playback.
    pub fn playback_id(&self) -> PlaybackId {
        self.playback_id
    }

    /// True once the voice has nothing left to render.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Current playback position as an absolute frame in the clip.
    pub fn position(&self) -> usize {
        self.position
    }

    /// First frame of the trimmed region.
    pub fn start_frame(&self) -> usize {
        self.start_frame
    }

    /// One past the last frame of the trimmed region.
    pub fn end_frame(&self) -> usize {
        self.end_frame
    }

    /// Current envelope gain.
    pub fn gain(&self) -> f32 {
        self.envelope.gain()
    }

    /// Peak level over the last rendered block.
    pub fn peak(&self) -> f32 {
        self.peak
    }

    /// Frames of pre-wait still to run.
    pub fn pre_wait_remaining(&self) -> u64 {
        self.pre_wait_remaining
    }

    /// The phase to report in status snapshots.
    pub fn phase(&self) -> VoicePhase {
        if self.finished {
            VoicePhase::Finished
        } else if self.paused {
            VoicePhase::Paused
        } else if self.pre_wait_remaining > 0 {
            VoicePhase::PreWait
        } else if self.envelope.is_ramping() {
            if self.envelope.target() < self.envelope.gain() {
                VoicePhase::FadingOut
            } else {
                VoicePhase::FadingIn
            }
        } else {
            VoicePhase::Playing
        }
    }

    /// Begin stopping this voice, fading first if `fade` has a duration.
    pub fn stop(&mut self, fade: &FadeSpec) {
        let frames = fade.frames(self.sample_rate);
        if frames == 0 {
            self.finished = true;
            self.envelope = Envelope::held(0.0);
            return;
        }
        // A stop overrides any end fade already running.
        self.end_fade_frames = 0;
        // Stopping during a pre-wait should simply drop the voice.
        if self.pre_wait_remaining > 0 {
            self.finished = true;
            return;
        }
        self.paused = false;
        self.envelope
            .ramp_to(0.0, frames, fade.curve, RampAction::Stop);
    }

    /// Stop immediately, without any fade.
    pub fn cut(&mut self) {
        self.finished = true;
        self.envelope = Envelope::held(0.0);
    }

    /// Hold the voice at its current position.
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// Resume a paused voice.
    pub fn resume(&mut self) {
        self.paused = false;
    }

    /// True while the voice is held.
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Change the target level, fading to it if `fade` has a duration.
    pub fn set_gain(&mut self, gain: f32, fade: &FadeSpec) {
        let frames = fade.frames(self.sample_rate);
        self.envelope
            .ramp_to(gain, frames, fade.curve, RampAction::Hold);
    }

    /// Jump to an absolute frame, clamped to the trimmed region.
    pub fn seek(&mut self, frame: usize) {
        self.position = frame.clamp(
            self.start_frame,
            self.end_frame.saturating_sub(1).max(self.start_frame),
        );
        // Re-arm the end fade so seeking backwards out of it works as expected.
        if self.end_fade_frames > 0 {
            self.end_fade_armed = self.is_final_pass();
        }
    }

    /// Change looping behaviour mid-playback.
    pub fn set_loop_mode(&mut self, loop_mode: LoopMode) {
        self.loop_mode = loop_mode;
        self.end_fade_armed = self.is_final_pass();
    }

    /// Whether the pass now playing is the last one.
    fn is_final_pass(&self) -> bool {
        match self.loop_mode {
            LoopMode::Off => true,
            LoopMode::Forever => false,
            LoopMode::Times(times) => self.passes_completed + 1 >= times.max(1),
        }
    }

    /// Mix this voice into `out`, which is interleaved with `dest_channels` channels.
    ///
    /// Returns `true` when the voice has finished and its slot can be released.
    pub fn render(&mut self, out: &mut [f32]) -> bool {
        self.peak = 0.0;
        if self.finished {
            return true;
        }

        let dest_channels = self.dest_channels;
        if dest_channels == 0 || out.is_empty() {
            return self.finished;
        }
        let source_channels = self.clip.channels as usize;
        let frames = out.len() / dest_channels;
        let mut peak = 0.0_f32;

        for frame in 0..frames {
            if self.finished {
                break;
            }

            // A pre-wait is silence: hold position and let the clock run.
            if self.pre_wait_remaining > 0 {
                self.pre_wait_remaining -= 1;
                continue;
            }

            // A paused voice contributes nothing for the rest of the block.
            if self.paused {
                break;
            }

            self.arm_end_fade();

            let gain = self.envelope.step();
            if let Some(action) = self.envelope.take_completed() {
                match action {
                    RampAction::Hold => {}
                    RampAction::Stop => self.finished = true,
                    RampAction::Pause => self.paused = true,
                }
            }

            if gain != 0.0 {
                let base = self.position * source_channels;
                let source = &self.clip.samples[base..base + source_channels];
                let destination = &mut out[frame * dest_channels..(frame + 1) * dest_channels];

                for (channel, &sample) in source.iter().enumerate() {
                    let value = sample * gain;
                    let magnitude = value.abs();
                    if magnitude > peak {
                        peak = magnitude;
                    }
                    let row = &self.matrix[channel * dest_channels..(channel + 1) * dest_channels];
                    for (slot, &send) in destination.iter_mut().zip(row) {
                        *slot += value * send;
                    }
                }
            }

            self.advance();
        }

        self.peak = peak;
        self.finished
    }

    /// Start the fade into the end point once we are close enough to it.
    #[inline]
    fn arm_end_fade(&mut self) {
        if self.end_fade_frames == 0 || !self.end_fade_armed || self.envelope.is_ramping() {
            return;
        }
        let remaining = (self.end_frame - self.position) as u64;
        if remaining <= self.end_fade_frames {
            // Ramp over exactly the frames left, so the fade lands on the end point even
            // if we noticed late.
            self.envelope
                .ramp_to(0.0, remaining, self.fade_out.curve, RampAction::Stop);
            self.end_fade_armed = false;
        }
    }

    /// Step the playhead, handling the end point and looping.
    #[inline]
    fn advance(&mut self) {
        self.position += 1;
        if self.position < self.end_frame {
            return;
        }

        self.passes_completed += 1;
        let repeat = match self.loop_mode {
            LoopMode::Off => false,
            LoopMode::Forever => true,
            LoopMode::Times(times) => self.passes_completed < times.max(1),
        };

        if repeat {
            self.position = self.start_frame;
            self.end_fade_armed = self.end_fade_frames > 0 && self.is_final_pass();
        } else {
            self.finished = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::show::Routing;

    const RATE: u32 = 48_000;

    /// A mono clip of constant 1.0 samples.
    fn dc_clip(frames: usize) -> Arc<AudioClip> {
        Arc::new(AudioClip::new(vec![1.0; frames], 1, RATE, RATE))
    }

    fn spec(clip: Arc<AudioClip>, dest_channels: usize) -> VoiceSpec {
        let frames = clip.frames;
        let channels = clip.channels as usize;
        VoiceSpec {
            playback_id: PlaybackId(1),
            matrix: Routing::default().matrix(channels, dest_channels),
            clip,
            gain: 1.0,
            fade_in: FadeSpec::instant(),
            fade_out: FadeSpec::instant(),
            fade_out_at_end: false,
            start_frame: 0,
            end_frame: frames,
            loop_mode: LoopMode::Off,
            pre_wait_frames: 0,
        }
    }

    /// Render a voice to completion in blocks, returning the interleaved output.
    fn render_all(
        voice: &mut Voice,
        dest_channels: usize,
        block: usize,
        max_blocks: usize,
    ) -> Vec<f32> {
        let mut collected = Vec::new();
        let mut buffer = vec![0.0; block * dest_channels];
        for _ in 0..max_blocks {
            buffer.fill(0.0);
            let done = voice.render(&mut buffer);
            collected.extend_from_slice(&buffer);
            if done {
                break;
            }
        }
        collected
    }

    #[test]
    fn plays_a_clip_once_at_unity() {
        let mut voice = Voice::new(spec(dc_clip(100), 1), 1);
        let out = render_all(&mut voice, 1, 64, 10);
        assert!(voice.is_finished());
        // The first 100 samples are the clip, the rest is silence.
        assert!(out[..100].iter().all(|s| (*s - 1.0).abs() < 1e-6));
        assert!(out[100..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn mono_spreads_across_a_stereo_bus() {
        let mut voice = Voice::new(spec(dc_clip(10), 2), 2);
        let mut buffer = vec![0.0; 20];
        voice.render(&mut buffer);
        // Both channels of every frame carry the signal.
        for frame in 0..10 {
            assert!((buffer[frame * 2] - 1.0).abs() < 1e-6);
            assert!((buffer[frame * 2 + 1] - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn respects_start_and_end_trim() {
        // A ramp clip so position is identifiable from the sample value.
        let clip = Arc::new(AudioClip::new(
            (0..100).map(|i| i as f32).collect(),
            1,
            RATE,
            RATE,
        ));
        let mut spec = spec(clip, 1);
        spec.start_frame = 20;
        spec.end_frame = 30;
        let mut voice = Voice::new(spec, 1);

        let out = render_all(&mut voice, 1, 64, 4);
        assert!(voice.is_finished());
        // Exactly frames 20..30 were played, then silence.
        for (index, expected) in (20..30).enumerate() {
            assert_eq!(out[index], expected as f32, "frame {index}");
        }
        assert!(out[10..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn an_empty_trim_region_finishes_immediately() {
        let mut spec = spec(dc_clip(100), 1);
        spec.start_frame = 50;
        spec.end_frame = 50;
        let mut voice = Voice::new(spec, 1);
        assert!(voice.is_finished());
        let mut buffer = vec![0.0; 64];
        assert!(voice.render(&mut buffer));
        assert!(buffer.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn trim_points_past_the_clip_are_clamped() {
        let mut spec = spec(dc_clip(50), 1);
        spec.start_frame = 10;
        spec.end_frame = 9_999;
        let voice = Voice::new(spec, 1);
        assert_eq!(voice.end_frame(), 50);
        assert_eq!(voice.start_frame(), 10);
    }

    #[test]
    fn fade_in_rises_from_silence_to_unity() {
        let mut spec = spec(dc_clip(2000), 1);
        spec.fade_in = FadeSpec {
            seconds: 1000.0 / RATE as f64,
            curve: FadeCurve::Linear,
        };
        let mut voice = Voice::new(spec, 1);

        let out = render_all(&mut voice, 1, 256, 20);
        assert!(out[0] < 0.02, "should start near silence, got {}", out[0]);
        assert!(
            (out[500] - 0.5).abs() < 0.02,
            "halfway should be about half, got {}",
            out[500]
        );
        assert!((out[1000] - 1.0).abs() < 1e-3, "should reach unity");
        // Monotonic rise through the fade.
        for i in 1..1000 {
            assert!(out[i] >= out[i - 1] - 1e-6, "not monotonic at {i}");
        }
    }

    #[test]
    fn fade_out_at_end_lands_on_the_end_point() {
        let mut spec = spec(dc_clip(2000), 1);
        spec.fade_out = FadeSpec {
            seconds: 500.0 / RATE as f64,
            curve: FadeCurve::Linear,
        };
        spec.fade_out_at_end = true;
        let mut voice = Voice::new(spec, 1);

        let out = render_all(&mut voice, 1, 128, 40);
        // Full level before the fade begins.
        assert!((out[1000] - 1.0).abs() < 1e-6);
        // Descending through the last 500 frames.
        assert!(
            out[1600] < 0.85,
            "fade should have begun, got {}",
            out[1600]
        );
        assert!(out[1900] < 0.25, "fade should be deep, got {}", out[1900]);
        assert!(out[1999].abs() < 0.02, "should land near silence");
        assert!(voice.is_finished());
    }

    #[test]
    fn stopping_with_a_fade_decays_then_finishes() {
        let mut voice = Voice::new(spec(dc_clip(48_000), 1), 1);
        let mut buffer = vec![0.0; 128];
        voice.render(&mut buffer);
        assert!((buffer[0] - 1.0).abs() < 1e-6);

        voice.stop(&FadeSpec {
            seconds: 256.0 / RATE as f64,
            curve: FadeCurve::Linear,
        });
        let out = render_all(&mut voice, 1, 128, 5);
        assert!(voice.is_finished(), "fade-out should end the voice");
        assert!(
            out[0] < 1.0 && out[0] > 0.9,
            "starts descending: {}",
            out[0]
        );
        assert!(out[255].abs() < 0.02, "ends near silence: {}", out[255]);
    }

    #[test]
    fn stopping_without_a_fade_cuts_immediately() {
        let mut voice = Voice::new(spec(dc_clip(48_000), 1), 1);
        voice.stop(&FadeSpec::instant());
        assert!(voice.is_finished());
        let mut buffer = vec![0.0; 64];
        assert!(voice.render(&mut buffer));
        assert!(buffer.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn pre_wait_delays_audio_without_losing_it() {
        let mut spec = spec(dc_clip(100), 1);
        spec.pre_wait_frames = 150;
        let mut voice = Voice::new(spec, 1);

        let out = render_all(&mut voice, 1, 64, 10);
        // Silent through the pre-wait, then the full clip.
        assert!(
            out[..150].iter().all(|s| *s == 0.0),
            "pre-wait must be silent"
        );
        assert!(out[150..250].iter().all(|s| (*s - 1.0).abs() < 1e-6));
        assert!(voice.is_finished());
    }

    #[test]
    fn pausing_holds_position_and_resuming_continues() {
        let clip = Arc::new(AudioClip::new(
            (0..1000).map(|i| i as f32).collect(),
            1,
            RATE,
            RATE,
        ));
        let mut voice = Voice::new(spec(clip, 1), 1);
        let mut buffer = vec![0.0; 100];
        voice.render(&mut buffer);
        assert_eq!(voice.position(), 100);

        voice.pause();
        buffer.fill(0.0);
        voice.render(&mut buffer);
        assert!(
            buffer.iter().all(|s| *s == 0.0),
            "paused voice must be silent"
        );
        assert_eq!(
            voice.position(),
            100,
            "position must not drift while paused"
        );

        voice.resume();
        buffer.fill(0.0);
        voice.render(&mut buffer);
        assert_eq!(buffer[0], 100.0, "resumes exactly where it paused");
    }

    #[test]
    fn looping_forever_wraps_to_the_start() {
        let clip = Arc::new(AudioClip::new(
            (0..10).map(|i| i as f32).collect(),
            1,
            RATE,
            RATE,
        ));
        let mut spec = spec(clip, 1);
        spec.loop_mode = LoopMode::Forever;
        let mut voice = Voice::new(spec, 1);

        let mut buffer = vec![0.0; 25];
        assert!(!voice.render(&mut buffer), "a forever loop never finishes");
        // Two and a half passes of 0..10.
        for (index, sample) in buffer.iter().enumerate() {
            assert_eq!(*sample, (index % 10) as f32, "sample {index}");
        }
    }

    #[test]
    fn looping_a_fixed_count_stops_after_the_last_pass() {
        let clip = Arc::new(AudioClip::new(vec![1.0; 10], 1, RATE, RATE));
        let mut spec = spec(clip, 1);
        spec.loop_mode = LoopMode::Times(3);
        let mut voice = Voice::new(spec, 1);

        let out = render_all(&mut voice, 1, 64, 4);
        assert!(voice.is_finished());
        assert!(out[..30].iter().all(|s| (*s - 1.0).abs() < 1e-6));
        assert!(
            out[30..].iter().all(|s| *s == 0.0),
            "stops after three passes"
        );
    }

    #[test]
    fn a_looping_voice_does_not_fade_at_its_end_point() {
        let mut spec = spec(dc_clip(1000), 1);
        spec.loop_mode = LoopMode::Forever;
        spec.fade_out = FadeSpec {
            seconds: 500.0 / RATE as f64,
            curve: FadeCurve::Linear,
        };
        spec.fade_out_at_end = true;
        let mut voice = Voice::new(spec, 1);

        let mut buffer = vec![0.0; 1000];
        voice.render(&mut buffer);
        // No dip before the wrap: the loop is seamless.
        assert!(buffer.iter().all(|s| (*s - 1.0).abs() < 1e-6));
    }

    #[test]
    fn setting_gain_with_a_fade_glides_to_the_new_level() {
        let mut voice = Voice::new(spec(dc_clip(48_000), 1), 1);
        voice.set_gain(
            0.25,
            &FadeSpec {
                seconds: 200.0 / RATE as f64,
                curve: FadeCurve::Linear,
            },
        );
        let mut buffer = vec![0.0; 400];
        voice.render(&mut buffer);
        assert!(buffer[0] > 0.9, "starts from the old level");
        assert!((buffer[199] - 0.25).abs() < 0.02, "reaches the new level");
        assert!((buffer[399] - 0.25).abs() < 1e-6, "then holds it");
        assert!(
            !voice.is_finished(),
            "a gain change must not stop the voice"
        );
    }

    #[test]
    fn seeking_moves_the_playhead_within_the_trim() {
        let clip = Arc::new(AudioClip::new(
            (0..1000).map(|i| i as f32).collect(),
            1,
            RATE,
            RATE,
        ));
        let mut spec = spec(clip, 1);
        spec.start_frame = 100;
        spec.end_frame = 200;
        let mut voice = Voice::new(spec, 1);

        voice.seek(150);
        let mut buffer = vec![0.0; 10];
        voice.render(&mut buffer);
        assert_eq!(buffer[0], 150.0);

        // Out-of-range seeks clamp instead of escaping the trim.
        voice.seek(0);
        assert_eq!(voice.position(), 100);
        voice.seek(99_999);
        assert!(voice.position() < 200);
    }

    #[test]
    fn explicit_routing_reaches_only_its_outputs() {
        let mut routing = Routing::default();
        routing.set(0, 5, 0.0);
        let mut spec = spec(dc_clip(10), 8);
        spec.matrix = routing.matrix(1, 8);
        let mut voice = Voice::new(spec, 8);

        let mut buffer = vec![0.0; 80];
        voice.render(&mut buffer);
        for frame in 0..10 {
            for channel in 0..8 {
                let value = buffer[frame * 8 + channel];
                if channel == 5 {
                    assert!((value - 1.0).abs() < 1e-6, "channel 5 should carry audio");
                } else {
                    assert_eq!(value, 0.0, "channel {channel} should be silent");
                }
            }
        }
    }

    #[test]
    fn voices_sum_into_a_shared_buffer() {
        let mut a = Voice::new(spec(dc_clip(10), 1), 1);
        let mut b = Voice::new(spec(dc_clip(10), 1), 1);
        let mut buffer = vec![0.0; 10];
        a.render(&mut buffer);
        b.render(&mut buffer);
        assert!(
            buffer.iter().all(|s| (*s - 2.0).abs() < 1e-6),
            "voices must add"
        );
    }

    #[test]
    fn phase_reflects_what_the_voice_is_doing() {
        let mut spec = spec(dc_clip(48_000), 1);
        spec.pre_wait_frames = 100;
        spec.fade_in = FadeSpec {
            seconds: 1000.0 / RATE as f64,
            curve: FadeCurve::Linear,
        };
        let mut voice = Voice::new(spec, 1);
        assert_eq!(voice.phase(), VoicePhase::PreWait);

        let mut buffer = vec![0.0; 200];
        voice.render(&mut buffer);
        assert_eq!(voice.phase(), VoicePhase::FadingIn);

        let mut buffer = vec![0.0; 2000];
        voice.render(&mut buffer);
        assert_eq!(voice.phase(), VoicePhase::Playing);

        voice.pause();
        assert_eq!(voice.phase(), VoicePhase::Paused);
        voice.resume();

        voice.stop(&FadeSpec {
            seconds: 1.0,
            curve: FadeCurve::Linear,
        });
        let mut buffer = vec![0.0; 64];
        voice.render(&mut buffer);
        assert_eq!(voice.phase(), VoicePhase::FadingOut);
    }

    #[test]
    fn peak_tracks_the_last_block() {
        let clip = Arc::new(AudioClip::new(vec![0.5; 100], 1, RATE, RATE));
        let mut voice = Voice::new(spec(clip, 1), 1);
        let mut buffer = vec![0.0; 50];
        voice.render(&mut buffer);
        assert!((voice.peak() - 0.5).abs() < 1e-6);

        // Once finished there is no signal, so the meter falls back to zero.
        let mut buffer = vec![0.0; 200];
        voice.render(&mut buffer);
        let mut buffer = vec![0.0; 200];
        voice.render(&mut buffer);
        assert_eq!(voice.peak(), 0.0);
    }

    #[test]
    fn envelope_zero_length_ramp_applies_at_once() {
        let mut envelope = Envelope::held(1.0);
        envelope.ramp_to(0.0, 0, FadeCurve::Linear, RampAction::Stop);
        assert_eq!(envelope.gain(), 0.0);
        assert_eq!(envelope.take_completed(), Some(RampAction::Stop));
        assert_eq!(envelope.take_completed(), None, "action is taken once");
    }

    #[test]
    fn envelope_ramp_takes_exactly_its_length() {
        let mut envelope = Envelope::ramping(0.0, 1.0, 4, FadeCurve::Linear, RampAction::Hold);
        let gains: Vec<f32> = (0..4).map(|_| envelope.step()).collect();
        assert_eq!(gains.len(), 4);
        assert!(
            (gains[3] - 1.0).abs() < 1e-6,
            "reaches target on the last frame"
        );
        assert_eq!(envelope.take_completed(), Some(RampAction::Hold));
        assert!(!envelope.is_ramping());
        assert_eq!(envelope.step(), 1.0, "then holds");
    }
}
