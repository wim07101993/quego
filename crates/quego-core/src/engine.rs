//! Engine plumbing: the lock-free status block, the control-side handle, and the
//! backend-agnostic startup dance.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

use crossbeam_channel::{Receiver, Sender, TrySendError};

use crate::audio::render::{MAX_VOICES, Renderer};
use crate::audio::voice::Voice;
use crate::backend::{AudioBackend, AudioStream, RendererFactory, StreamInfo, StreamRequest};
use crate::error::{Error, Result};
use crate::protocol::{EngineCommand, EngineStatus, PlaybackId, VoicePhase, VoiceStatus};

/// Depth of the command queue. Deep enough that firing a whole stack of cues at once never
/// blocks the control thread, shallow enough to stay in cache.
pub const COMMAND_QUEUE_DEPTH: usize = 256;

/// Status of one voice slot, published by the audio thread and read by the UI.
///
/// `playback_id` acts as the guard: it is written last with release ordering, and a value of
/// zero means the slot is empty. The remaining fields are plain relaxed loads, so a reader
/// can occasionally observe a mix of two adjacent blocks. For progress bars and meters that
/// is invisible, and it buys a status path with no locks at all.
#[derive(Debug, Default)]
pub struct SlotStatus {
    playback_id: AtomicU64,
    frame: AtomicU64,
    start_frame: AtomicU64,
    end_frame: AtomicU64,
    pre_wait_remaining: AtomicU64,
    gain_bits: AtomicU32,
    peak_bits: AtomicU32,
    phase: AtomicU8,
}

/// State shared between the audio thread and the control side.
#[derive(Debug)]
pub struct EngineShared {
    slots: Box<[SlotStatus]>,
    channel_peak_bits: Box<[AtomicU32]>,
    master_gain_bits: AtomicU32,
    active_voices: AtomicU32,
    dropped_voices: AtomicU64,
    errors: AtomicU64,
    frames_rendered: AtomicU64,
    sample_rate: AtomicU32,
    channels: AtomicU32,
}

impl EngineShared {
    /// Allocate a status block for a stream with `channels` outputs.
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        Self {
            slots: (0..MAX_VOICES).map(|_| SlotStatus::default()).collect(),
            channel_peak_bits: (0..channels as usize).map(|_| AtomicU32::new(0)).collect(),
            master_gain_bits: AtomicU32::new(1.0_f32.to_bits()),
            active_voices: AtomicU32::new(0),
            dropped_voices: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            frames_rendered: AtomicU64::new(0),
            sample_rate: AtomicU32::new(sample_rate),
            channels: AtomicU32::new(channels as u32),
        }
    }

    /// Engine sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    /// Output channel count.
    pub fn channels(&self) -> u16 {
        self.channels.load(Ordering::Relaxed) as u16
    }

    /// Number of voices currently occupying slots.
    pub fn active_voices(&self) -> u32 {
        self.active_voices.load(Ordering::Relaxed)
    }

    /// Count of `Start` commands rejected because every slot was busy.
    pub fn dropped_voices(&self) -> u64 {
        self.dropped_voices.load(Ordering::Relaxed)
    }

    /// Count of errors reported by the backend since the engine started.
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Record a backend error, e.g. a dropout. Safe to call from any thread.
    pub fn note_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a voice that could not be started for want of a free slot.
    pub(crate) fn note_dropped_voice(&self) {
        self.dropped_voices.fetch_add(1, Ordering::Relaxed);
    }

    /// Total frames rendered; a monotonic sample clock for scheduling.
    pub fn frames_rendered(&self) -> u64 {
        self.frames_rendered.load(Ordering::Relaxed)
    }

    /// Publish the frame counter after a block.
    pub(crate) fn set_frames_rendered(&self, frames: u64) {
        self.frames_rendered.store(frames, Ordering::Relaxed);
    }

    /// Publish the current master gain.
    pub(crate) fn set_master_gain(&self, gain: f32) {
        self.master_gain_bits
            .store(gain.to_bits(), Ordering::Relaxed);
    }

    /// Current master gain, linear.
    pub fn master_gain(&self) -> f32 {
        f32::from_bits(self.master_gain_bits.load(Ordering::Relaxed))
    }

    /// Publish the active voice count.
    pub(crate) fn set_active_voices(&self, count: u32) {
        self.active_voices.store(count, Ordering::Relaxed);
    }

    /// Publish the peak level of one output channel.
    pub(crate) fn set_channel_peak(&self, channel: usize, peak: f32) {
        if let Some(slot) = self.channel_peak_bits.get(channel) {
            slot.store(peak.to_bits(), Ordering::Relaxed);
        }
    }

    /// Peak level of one output channel over the last block.
    pub fn channel_peak(&self, channel: usize) -> f32 {
        self.channel_peak_bits
            .get(channel)
            .map(|bits| f32::from_bits(bits.load(Ordering::Relaxed)))
            .unwrap_or(0.0)
    }

    /// Publish the state of one voice slot.
    pub(crate) fn publish_voice(&self, index: usize, voice: &Voice) {
        let Some(slot) = self.slots.get(index) else {
            return;
        };
        slot.frame.store(voice.position() as u64, Ordering::Relaxed);
        slot.start_frame
            .store(voice.start_frame() as u64, Ordering::Relaxed);
        slot.end_frame
            .store(voice.end_frame() as u64, Ordering::Relaxed);
        slot.pre_wait_remaining
            .store(voice.pre_wait_remaining(), Ordering::Relaxed);
        slot.gain_bits
            .store(voice.gain().to_bits(), Ordering::Relaxed);
        slot.peak_bits
            .store(voice.peak().to_bits(), Ordering::Relaxed);
        slot.phase.store(voice.phase() as u8, Ordering::Relaxed);
        // Written last: this is what makes the rest of the slot readable.
        slot.playback_id
            .store(voice.playback_id().0, Ordering::Release);
    }

    /// Mark a voice slot as empty.
    pub(crate) fn clear_voice(&self, index: usize) {
        if let Some(slot) = self.slots.get(index) {
            slot.phase.store(VoicePhase::Empty as u8, Ordering::Relaxed);
            slot.peak_bits.store(0, Ordering::Relaxed);
            slot.playback_id.store(0, Ordering::Release);
        }
    }

    /// Take a consistent-enough snapshot of the whole engine for one UI frame.
    pub fn snapshot(&self) -> EngineStatus {
        let sample_rate = self.sample_rate();
        let channels = self.channels();

        let mut voices = Vec::new();
        for slot in self.slots.iter() {
            let id = slot.playback_id.load(Ordering::Acquire);
            if id == 0 {
                continue;
            }
            let phase = VoicePhase::from_u8(slot.phase.load(Ordering::Relaxed));
            if !phase.is_active() {
                continue;
            }
            voices.push(VoiceStatus {
                playback_id: PlaybackId(id),
                phase,
                frame: slot.frame.load(Ordering::Relaxed),
                start_frame: slot.start_frame.load(Ordering::Relaxed),
                end_frame: slot.end_frame.load(Ordering::Relaxed),
                gain: f32::from_bits(slot.gain_bits.load(Ordering::Relaxed)),
                peak: f32::from_bits(slot.peak_bits.load(Ordering::Relaxed)),
                pre_wait_remaining: slot.pre_wait_remaining.load(Ordering::Relaxed),
                sample_rate,
            });
        }
        // Oldest first, so the transport list does not jump around as slots are reused.
        voices.sort_unstable_by_key(|v| v.playback_id.0);

        let channel_peaks = (0..channels as usize)
            .map(|c| self.channel_peak(c))
            .collect();

        EngineStatus {
            sample_rate,
            channels,
            master_gain: self.master_gain(),
            voices,
            channel_peaks,
            xruns: self.errors(),
            frames_rendered: self.frames_rendered(),
        }
    }
}

/// A running audio engine: the open stream plus the channels that drive it.
pub struct Engine {
    stream: Box<dyn AudioStream>,
    commands: Sender<EngineCommand>,
    /// Finished voices come back here to be dropped off the audio thread, so that freeing
    /// a clip reference never happens inside the callback.
    retired: Receiver<Voice>,
    shared: Arc<EngineShared>,
}

impl Engine {
    /// Open an output stream on `backend` and start rendering.
    pub fn start(backend: &dyn AudioBackend, request: &StreamRequest) -> Result<Self> {
        let (command_tx, command_rx) = crossbeam_channel::bounded(COMMAND_QUEUE_DEPTH);
        let (retire_tx, retire_rx) = crossbeam_channel::bounded(MAX_VOICES * 2);

        // The backend decides the final sample rate and channel count while opening the
        // stream, so the renderer can only be built from inside that call. This cell
        // carries the shared status block back out to us.
        let shared_cell: Arc<std::sync::Mutex<Option<Arc<EngineShared>>>> =
            Arc::new(std::sync::Mutex::new(None));

        let factory: RendererFactory = {
            let shared_cell = Arc::clone(&shared_cell);
            Box::new(move |info: &StreamInfo| {
                let shared = Arc::new(EngineShared::new(info.sample_rate, info.channels));
                if let Ok(mut cell) = shared_cell.lock() {
                    *cell = Some(Arc::clone(&shared));
                }
                Renderer::new(
                    command_rx,
                    retire_tx,
                    Arc::clone(&shared),
                    info.sample_rate,
                    info.channels,
                )
            })
        };

        let stream = backend.open_output(request, factory)?;

        let shared = shared_cell
            .lock()
            .map_err(|_| Error::Backend("engine setup was poisoned".to_string()))?
            .take()
            .ok_or_else(|| {
                Error::Backend("backend opened a stream without building a renderer".to_string())
            })?;

        stream.play()?;

        Ok(Self {
            stream,
            commands: command_tx,
            retired: retire_rx,
            shared,
        })
    }

    /// Details of the open stream.
    pub fn info(&self) -> &StreamInfo {
        self.stream.info()
    }

    /// The shared status block.
    pub fn shared(&self) -> &Arc<EngineShared> {
        &self.shared
    }

    /// Engine sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.shared.sample_rate()
    }

    /// Output channel count.
    pub fn channels(&self) -> u16 {
        self.shared.channels()
    }

    /// Take a status snapshot.
    pub fn status(&self) -> EngineStatus {
        self.shared.snapshot()
    }

    /// Send a command to the renderer.
    ///
    /// Returns an error only if the queue is full or the audio thread has gone away, both
    /// of which the caller should surface rather than ignore.
    pub fn send(&self, command: EngineCommand) -> Result<()> {
        match self.commands.try_send(command) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(Error::Backend(
                "audio command queue is full; the audio thread may be stalled".to_string(),
            )),
            Err(TrySendError::Disconnected(_)) => Err(Error::EngineNotRunning),
        }
    }

    /// Drop any voices the audio thread has finished with.
    ///
    /// Called from the control thread once per UI frame. This is what keeps deallocation
    /// out of the realtime callback.
    pub fn collect_retired(&self) -> usize {
        let mut count = 0;
        while self.retired.try_recv().is_ok() {
            count += 1;
        }
        count
    }

    /// Pause the underlying stream. Playback positions are held.
    pub fn pause_stream(&self) -> Result<()> {
        self.stream.pause()
    }

    /// Resume the underlying stream.
    pub fn resume_stream(&self) -> Result<()> {
        self.stream.play()
    }
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("info", self.stream.info())
            .field("active_voices", &self.shared.active_voices())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::clip::AudioClip;
    use crate::protocol::VoiceSpec;
    use crate::show::{FadeSpec, LoopMode, Routing};

    fn test_voice(id: u64) -> Voice {
        let clip = Arc::new(AudioClip::new(vec![1.0; 480], 1, 48_000, 48_000));
        Voice::new(
            VoiceSpec {
                playback_id: PlaybackId(id),
                matrix: Routing::default().matrix(1, 2),
                clip,
                gain: 1.0,
                fade_in: FadeSpec::instant(),
                fade_out: FadeSpec::instant(),
                fade_out_at_end: false,
                start_frame: 0,
                end_frame: 480,
                loop_mode: LoopMode::Off,
                pre_wait_frames: 0,
            },
            2,
        )
    }

    #[test]
    fn snapshot_reports_published_voices() {
        let shared = EngineShared::new(48_000, 2);
        assert!(shared.snapshot().voices.is_empty());

        let voice = test_voice(7);
        shared.publish_voice(0, &voice);
        shared.set_active_voices(1);

        let status = shared.snapshot();
        assert_eq!(status.sample_rate, 48_000);
        assert_eq!(status.channels, 2);
        assert_eq!(status.voices.len(), 1);
        assert_eq!(status.voices[0].playback_id, PlaybackId(7));
        assert_eq!(status.voices[0].end_frame, 480);
        assert_eq!(status.channel_peaks.len(), 2);

        shared.clear_voice(0);
        assert!(shared.snapshot().voices.is_empty());
    }

    #[test]
    fn snapshot_orders_voices_by_age() {
        let shared = EngineShared::new(48_000, 2);
        shared.publish_voice(0, &test_voice(30));
        shared.publish_voice(1, &test_voice(10));
        shared.publish_voice(2, &test_voice(20));
        let ids: Vec<u64> = shared
            .snapshot()
            .voices
            .iter()
            .map(|v| v.playback_id.0)
            .collect();
        assert_eq!(ids, vec![10, 20, 30]);
    }

    #[test]
    fn counters_and_meters_round_trip() {
        let shared = EngineShared::new(44_100, 4);
        shared.set_master_gain(0.5);
        shared.set_channel_peak(2, 0.75);
        shared.set_frames_rendered(9_999);
        shared.note_error();
        shared.note_error();
        shared.note_dropped_voice();

        let status = shared.snapshot();
        assert_eq!(status.master_gain, 0.5);
        assert_eq!(status.channel_peaks[2], 0.75);
        assert_eq!(status.frames_rendered, 9_999);
        assert_eq!(status.xruns, 2);
        assert_eq!(shared.dropped_voices(), 1);
        assert!((status.uptime() - 9_999.0 / 44_100.0).abs() < 1e-9);

        // Out-of-range channels are ignored rather than panicking.
        shared.set_channel_peak(99, 1.0);
        assert_eq!(shared.channel_peak(99), 0.0);
    }
}
