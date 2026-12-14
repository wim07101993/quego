//! The realtime mixer.
//!
//! [`Renderer::process`] is the whole audio thread. It drains queued commands, sums every
//! active voice into the output buffer, applies the master envelope, meters the result and
//! publishes status. It never allocates, never locks and never blocks.

use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender};

use crate::audio::voice::{Envelope, RampAction, Voice};
use crate::engine::EngineShared;
use crate::protocol::{EngineCommand, PlaybackId, VoiceSpec};

/// Maximum number of simultaneously playing voices.
///
/// Slots are preallocated, so this is the hard ceiling on concurrency in exchange for a
/// realtime path that never touches the allocator.
pub const MAX_VOICES: usize = 64;

/// What the audio thread hands back, so that it is freed on the control thread instead.
pub enum Retired {
    /// A voice that played and has finished.
    Finished(Voice),
    /// A voice that never started, because every slot was busy.
    Rejected(Box<VoiceSpec>),
}

impl Retired {
    /// The playback this belonged to.
    pub fn playback_id(&self) -> PlaybackId {
        match self {
            Retired::Finished(voice) => voice.playback_id(),
            Retired::Rejected(spec) => spec.playback_id,
        }
    }
}

/// Mixes voices into an output buffer of arbitrary channel count.
pub struct Renderer {
    voices: Vec<Option<Voice>>,
    commands: Receiver<EngineCommand>,
    retired: Sender<Retired>,
    shared: Arc<EngineShared>,
    master: Envelope,
    channels: usize,
    sample_rate: u32,
    frames_rendered: u64,
    /// Per-channel peak scratch, sized once at construction.
    peaks: Vec<f32>,
}

impl Renderer {
    /// Build a renderer for a stream with the given rate and channel count.
    pub fn new(
        commands: Receiver<EngineCommand>,
        retired: Sender<Retired>,
        shared: Arc<EngineShared>,
        sample_rate: u32,
        channels: u16,
    ) -> Self {
        let channels = channels.max(1) as usize;
        Self {
            voices: (0..MAX_VOICES).map(|_| None).collect(),
            commands,
            retired,
            shared,
            master: Envelope::held(1.0),
            channels,
            sample_rate,
            frames_rendered: 0,
            peaks: vec![0.0; channels],
        }
    }

    /// Output channel count.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The shared status block.
    ///
    /// Backends clone this so their error callbacks can record dropouts.
    pub fn shared(&self) -> Arc<EngineShared> {
        Arc::clone(&self.shared)
    }

    /// Engine sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Render one block of interleaved audio.
    ///
    /// `out` must be a whole number of frames, i.e. its length must be a multiple of the
    /// channel count. Anything the backend hands us is overwritten, not added to.
    pub fn process(&mut self, out: &mut [f32]) {
        self.handle_commands();

        out.fill(0.0);
        if self.channels == 0 || out.is_empty() {
            return;
        }
        let frames = out.len() / self.channels;

        let mut active = 0_u32;
        for index in 0..self.voices.len() {
            let Some(voice) = self.voices[index].as_mut() else {
                continue;
            };
            let finished = voice.render(out);
            if finished {
                self.shared.clear_voice(index);
                // Hand the voice back to the control thread so its clip reference and
                // matrix are freed there rather than in this callback.
                if let Some(voice) = self.voices[index].take() {
                    let _ = self.retired.try_send(Retired::Finished(voice));
                }
            } else {
                self.shared.publish_voice(index, voice);
                active += 1;
            }
        }

        self.apply_master(out, frames);
        self.meter(out, frames);

        self.frames_rendered = self.frames_rendered.wrapping_add(frames as u64);
        self.shared.set_active_voices(active);
        self.shared.set_master_gain(self.master.gain());
        self.shared.set_frames_rendered(self.frames_rendered);
    }

    /// Apply the master envelope across the block.
    fn apply_master(&mut self, out: &mut [f32], frames: usize) {
        // Fast path: nothing to do at unity with no fade running.
        if !self.master.is_ramping() && self.master.gain() == 1.0 {
            return;
        }
        for frame in 0..frames {
            let gain = self.master.step();
            let _ = self.master.take_completed();
            if gain == 1.0 {
                continue;
            }
            for sample in &mut out[frame * self.channels..(frame + 1) * self.channels] {
                *sample *= gain;
            }
        }
    }

    /// Measure the peak of each output channel over the block.
    fn meter(&mut self, out: &[f32], frames: usize) {
        self.peaks.iter_mut().for_each(|p| *p = 0.0);
        for frame in 0..frames {
            let block = &out[frame * self.channels..(frame + 1) * self.channels];
            for (peak, sample) in self.peaks.iter_mut().zip(block) {
                let magnitude = sample.abs();
                if magnitude > *peak {
                    *peak = magnitude;
                }
            }
        }
        for (channel, peak) in self.peaks.iter().enumerate() {
            self.shared.set_channel_peak(channel, *peak);
        }
    }

    /// Drain and apply every queued command.
    fn handle_commands(&mut self) {
        while let Ok(command) = self.commands.try_recv() {
            match command {
                EngineCommand::Start(spec) => self.start_voice(spec),
                EngineCommand::Stop { id, fade } => {
                    if let Some(voice) = self.find(id) {
                        voice.stop(&fade);
                    }
                }
                EngineCommand::StopAll { fade } => {
                    for voice in self.voices.iter_mut().flatten() {
                        voice.stop(&fade);
                    }
                }
                EngineCommand::Panic => {
                    for voice in self.voices.iter_mut().flatten() {
                        voice.cut();
                    }
                    self.master = Envelope::held(self.master.target());
                }
                EngineCommand::Pause(id) => {
                    if let Some(voice) = self.find(id) {
                        voice.pause();
                    }
                }
                EngineCommand::Resume(id) => {
                    if let Some(voice) = self.find(id) {
                        voice.resume();
                    }
                }
                EngineCommand::SetGain { id, gain, fade } => {
                    if let Some(voice) = self.find(id) {
                        voice.set_gain(gain, &fade);
                    }
                }
                EngineCommand::Seek { id, frame } => {
                    if let Some(voice) = self.find(id) {
                        voice.seek(frame);
                    }
                }
                EngineCommand::SetLoopMode { id, loop_mode } => {
                    if let Some(voice) = self.find(id) {
                        voice.set_loop_mode(loop_mode);
                    }
                }
                EngineCommand::SetMasterGain { gain, fade } => {
                    let frames = fade.frames(self.sample_rate);
                    self.master
                        .ramp_to(gain, frames, fade.curve, RampAction::Hold);
                }
            }
        }
    }

    /// Place a new voice in the first free slot.
    fn start_voice(&mut self, spec: Box<VoiceSpec>) {
        match self.voices.iter().position(|slot| slot.is_none()) {
            Some(index) => {
                let voice = Voice::new(*spec, self.channels);
                self.shared.publish_voice(index, &voice);
                self.voices[index] = Some(voice);
            }
            None => {
                // Every slot is busy. Count it, and hand the spec back so the control thread
                // learns this playback is never going to appear.
                self.shared.note_dropped_voice();
                let _ = self.retired.try_send(Retired::Rejected(spec));
            }
        }
    }

    /// Find a voice by playback id.
    fn find(&mut self, id: PlaybackId) -> Option<&mut Voice> {
        self.voices
            .iter_mut()
            .flatten()
            .find(|voice| voice.playback_id() == id)
    }
}

impl std::fmt::Debug for Renderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Renderer")
            .field("channels", &self.channels)
            .field("sample_rate", &self.sample_rate)
            .field(
                "active_voices",
                &self.voices.iter().filter(|s| s.is_some()).count(),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::clip::AudioClip;
    use crate::protocol::{PlaybackId, VoicePhase, VoiceSpec};
    use crate::show::{FadeCurve, FadeSpec, LoopMode, Routing};

    const RATE: u32 = 48_000;

    struct Harness {
        renderer: Renderer,
        commands: Sender<EngineCommand>,
        shared: Arc<EngineShared>,
        retired: Receiver<Retired>,
        channels: usize,
    }

    fn harness(channels: u16) -> Harness {
        let (command_tx, command_rx) = crossbeam_channel::bounded(MAX_VOICES * 4);
        let (retire_tx, retire_rx) = crossbeam_channel::bounded(MAX_VOICES * 4);
        let shared = Arc::new(EngineShared::new(RATE, channels));
        let renderer = Renderer::new(command_rx, retire_tx, Arc::clone(&shared), RATE, channels);
        Harness {
            renderer,
            commands: command_tx,
            shared,
            retired: retire_rx,
            channels: channels as usize,
        }
    }

    fn spec(id: u64, level: f32, frames: usize, channels: usize) -> VoiceSpec {
        let clip = Arc::new(AudioClip::new(vec![level; frames], 1, RATE, RATE));
        VoiceSpec {
            playback_id: PlaybackId(id),
            matrix: Routing::default().matrix(1, channels),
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

    impl Harness {
        fn send(&self, command: EngineCommand) {
            self.commands.try_send(command).expect("queue has room");
        }

        fn render(&mut self, frames: usize) -> Vec<f32> {
            let mut buffer = vec![0.0; frames * self.channels];
            self.renderer.process(&mut buffer);
            buffer
        }
    }

    #[test]
    fn silence_when_nothing_is_playing() {
        let mut h = harness(2);
        let out = h.render(128);
        assert!(out.iter().all(|s| *s == 0.0));
        assert_eq!(h.shared.active_voices(), 0);
    }

    #[test]
    fn overwrites_whatever_the_backend_handed_us() {
        let mut h = harness(2);
        let mut buffer = vec![0.7; 128 * 2];
        h.renderer.process(&mut buffer);
        assert!(
            buffer.iter().all(|s| *s == 0.0),
            "stale buffer contents must not leak through"
        );
    }

    #[test]
    fn plays_a_started_voice() {
        let mut h = harness(2);
        h.send(EngineCommand::Start(Box::new(spec(1, 0.5, 480, 2))));
        let out = h.render(240);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert_eq!(h.shared.active_voices(), 1);

        let status = h.shared.snapshot();
        assert_eq!(status.voices.len(), 1);
        assert_eq!(status.voices[0].playback_id, PlaybackId(1));
        assert_eq!(status.voices[0].phase, VoicePhase::Playing);
    }

    #[test]
    fn mixes_several_voices_at_once() {
        let mut h = harness(2);
        for id in 1..=3 {
            h.send(EngineCommand::Start(Box::new(spec(id, 0.25, 480, 2))));
        }
        let out = h.render(240);
        assert!(
            (out[0] - 0.75).abs() < 1e-6,
            "three voices should sum, got {}",
            out[0]
        );
        assert_eq!(h.shared.active_voices(), 3);
        assert_eq!(h.shared.snapshot().voices.len(), 3);
    }

    #[test]
    fn the_same_cue_can_overlap_itself() {
        let mut h = harness(2);
        // Two voices sharing one clip, started a block apart.
        let clip = Arc::new(AudioClip::new(vec![0.5; 4800], 1, RATE, RATE));
        for id in 1..=2 {
            let mut s = spec(id, 0.5, 4800, 2);
            s.clip = Arc::clone(&clip);
            h.send(EngineCommand::Start(Box::new(s)));
            h.render(64);
        }
        let out = h.render(64);
        assert!((out[0] - 1.0).abs() < 1e-6, "both instances audible");
        assert_eq!(
            Arc::strong_count(&clip),
            3,
            "the clip is shared, not copied"
        );
    }

    #[test]
    fn releases_slots_when_voices_finish() {
        let mut h = harness(2);
        h.send(EngineCommand::Start(Box::new(spec(1, 1.0, 100, 2))));
        h.render(64);
        assert_eq!(h.shared.active_voices(), 1);

        // Past the end of the clip.
        h.render(128);
        assert_eq!(h.shared.active_voices(), 0);
        assert!(h.shared.snapshot().voices.is_empty());

        // The finished voice was handed back for disposal off the audio thread.
        assert!(h.retired.try_recv().is_ok());
    }

    #[test]
    fn stop_with_a_fade_then_finishes() {
        let mut h = harness(1);
        h.send(EngineCommand::Start(Box::new(spec(1, 1.0, 48_000, 1))));
        h.render(64);

        h.send(EngineCommand::Stop {
            id: PlaybackId(1),
            fade: FadeSpec {
                seconds: 128.0 / RATE as f64,
                curve: FadeCurve::Linear,
            },
        });
        let out = h.render(128);
        assert!(out[0] < 1.0 && out[0] > 0.9);
        assert!(out[127].abs() < 0.02);
        h.render(64);
        assert_eq!(h.shared.active_voices(), 0);
    }

    #[test]
    fn stop_all_stops_everything() {
        let mut h = harness(2);
        for id in 1..=4 {
            h.send(EngineCommand::Start(Box::new(spec(id, 0.2, 48_000, 2))));
        }
        h.render(64);
        assert_eq!(h.shared.active_voices(), 4);

        h.send(EngineCommand::StopAll {
            fade: FadeSpec::instant(),
        });
        h.render(64);
        assert_eq!(h.shared.active_voices(), 0);
    }

    #[test]
    fn panic_cuts_immediately_ignoring_fades() {
        let mut h = harness(2);
        for id in 1..=3 {
            let mut s = spec(id, 1.0, 48_000, 2);
            s.fade_out = FadeSpec::new(10.0);
            h.send(EngineCommand::Start(Box::new(s)));
        }
        h.render(64);

        h.send(EngineCommand::Panic);
        let out = h.render(64);
        assert!(out.iter().all(|s| *s == 0.0), "panic must silence at once");
        assert_eq!(h.shared.active_voices(), 0);
    }

    #[test]
    fn pause_and_resume_hold_position() {
        let mut h = harness(1);
        let clip = Arc::new(AudioClip::new(
            (0..10_000).map(|i| i as f32).collect(),
            1,
            RATE,
            RATE,
        ));
        let mut s = spec(1, 1.0, 10_000, 1);
        s.clip = clip;
        s.end_frame = 10_000;
        h.send(EngineCommand::Start(Box::new(s)));
        h.render(100);

        h.send(EngineCommand::Pause(PlaybackId(1)));
        let out = h.render(100);
        assert!(out.iter().all(|s| *s == 0.0), "paused output is silent");
        assert_eq!(h.shared.snapshot().voices[0].phase, VoicePhase::Paused);

        h.send(EngineCommand::Resume(PlaybackId(1)));
        let out = h.render(10);
        assert_eq!(out[0], 100.0, "resumes from where it stopped");
    }

    #[test]
    fn set_gain_changes_level_live() {
        let mut h = harness(1);
        h.send(EngineCommand::Start(Box::new(spec(1, 1.0, 48_000, 1))));
        h.render(64);

        h.send(EngineCommand::SetGain {
            id: PlaybackId(1),
            gain: 0.25,
            fade: FadeSpec::instant(),
        });
        let out = h.render(64);
        assert!((out[0] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn seek_moves_the_playhead() {
        let mut h = harness(1);
        let clip = Arc::new(AudioClip::new(
            (0..1000).map(|i| i as f32).collect(),
            1,
            RATE,
            RATE,
        ));
        let mut s = spec(1, 1.0, 1000, 1);
        s.clip = clip;
        h.send(EngineCommand::Start(Box::new(s)));
        h.render(10);

        h.send(EngineCommand::Seek {
            id: PlaybackId(1),
            frame: 500,
        });
        let out = h.render(4);
        assert_eq!(out[0], 500.0);
    }

    #[test]
    fn master_gain_scales_the_whole_mix() {
        let mut h = harness(2);
        h.send(EngineCommand::Start(Box::new(spec(1, 1.0, 48_000, 2))));
        h.send(EngineCommand::SetMasterGain {
            gain: 0.5,
            fade: FadeSpec::instant(),
        });
        let out = h.render(64);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((h.shared.master_gain() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn master_fade_ramps_the_mix() {
        let mut h = harness(1);
        h.send(EngineCommand::Start(Box::new(spec(1, 1.0, 48_000, 1))));
        h.send(EngineCommand::SetMasterGain {
            gain: 0.0,
            fade: FadeSpec {
                seconds: 256.0 / RATE as f64,
                curve: FadeCurve::Linear,
            },
        });
        let out = h.render(256);
        assert!(out[0] > 0.9, "starts near unity");
        assert!(out[255].abs() < 0.02, "ends near silence");
        // The voice is still playing; only the master came down.
        assert_eq!(h.shared.active_voices(), 1);
    }

    #[test]
    fn meters_report_per_channel_levels() {
        let mut h = harness(4);
        // Route a mono clip only to channel 2.
        let mut routing = Routing::default();
        routing.set(0, 2, 0.0);
        let mut s = spec(1, 0.8, 4800, 4);
        s.matrix = routing.matrix(1, 4);
        h.send(EngineCommand::Start(Box::new(s)));
        h.render(128);

        let status = h.shared.snapshot();
        assert_eq!(status.channel_peaks.len(), 4);
        assert!((status.channel_peaks[2] - 0.8).abs() < 1e-6);
        assert_eq!(status.channel_peaks[0], 0.0);
        assert_eq!(status.channel_peaks[1], 0.0);
        assert_eq!(status.channel_peaks[3], 0.0);
    }

    #[test]
    fn frame_clock_advances_with_rendering() {
        let mut h = harness(2);
        assert_eq!(h.shared.frames_rendered(), 0);
        h.render(256);
        assert_eq!(h.shared.frames_rendered(), 256);
        h.render(256);
        assert_eq!(h.shared.frames_rendered(), 512);
    }

    #[test]
    fn refuses_more_voices_than_there_are_slots() {
        let mut h = harness(1);
        for id in 0..(MAX_VOICES as u64 + 8) {
            h.commands
                .try_send(EngineCommand::Start(Box::new(spec(
                    id + 1,
                    0.001,
                    48_000,
                    1,
                ))))
                .expect("queue has room");
        }
        h.render(64);
        assert_eq!(h.shared.active_voices() as usize, MAX_VOICES);
        assert_eq!(
            h.shared.dropped_voices(),
            8,
            "the excess is counted, not silently lost"
        );
        // And handed back, so the control thread knows those playbacks will never appear.
        let rejected: Vec<u64> = h
            .retired
            .try_iter()
            .filter_map(|retired| match retired {
                Retired::Rejected(spec) => Some(spec.playback_id.0),
                Retired::Finished(_) => None,
            })
            .collect();
        let expected: Vec<u64> = (MAX_VOICES as u64 + 1..=MAX_VOICES as u64 + 8).collect();
        assert_eq!(rejected, expected);
    }

    #[test]
    fn commands_for_unknown_voices_are_ignored() {
        let mut h = harness(2);
        h.send(EngineCommand::Stop {
            id: PlaybackId(999),
            fade: FadeSpec::instant(),
        });
        h.send(EngineCommand::Pause(PlaybackId(999)));
        h.send(EngineCommand::Seek {
            id: PlaybackId(999),
            frame: 10,
        });
        let out = h.render(64);
        assert!(out.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn handles_an_odd_buffer_length() {
        // Backends occasionally hand over a partial frame; it must not panic.
        let mut h = harness(3);
        h.send(EngineCommand::Start(Box::new(spec(1, 1.0, 4800, 3))));
        let mut buffer = vec![0.0; 100]; // not a multiple of 3
        h.renderer.process(&mut buffer);
        let mut buffer = vec![0.0; 0];
        h.renderer.process(&mut buffer);
    }

    #[test]
    fn loop_mode_can_be_changed_while_playing() {
        let mut h = harness(1);
        let mut s = spec(1, 1.0, 100, 1);
        s.loop_mode = LoopMode::Forever;
        h.send(EngineCommand::Start(Box::new(s)));
        h.render(250);
        assert_eq!(h.shared.active_voices(), 1, "still looping");

        h.send(EngineCommand::SetLoopMode {
            id: PlaybackId(1),
            loop_mode: LoopMode::Off,
        });
        h.render(250);
        assert_eq!(h.shared.active_voices(), 0, "stops at the end of the pass");
    }
}
