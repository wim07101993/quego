//! A backend that renders into nothing.
//!
//! Useful in three places: running the TUI on a machine with no working audio device,
//! integration tests that need a real engine without real hardware, and diagnosing whether
//! a problem is in the mixer or the driver.
//!
//! It paces itself with a sleeping thread, so the frame clock advances at roughly realtime
//! and cue timing behaves as it would on a device.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::backend::{
    AudioBackend, AudioStream, DeviceDescriptor, HostDescriptor, RendererFactory, StreamInfo,
    StreamRequest,
};
use crate::error::Result;

/// Sample rate used when the request does not name one.
const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// Channel count used when the request does not name one.
const DEFAULT_CHANNELS: u16 = 2;

/// Block size used when the request does not name one.
const DEFAULT_BUFFER_FRAMES: u32 = 512;

/// An output backend that discards audio.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullBackend;

impl NullBackend {
    /// Create the backend.
    pub fn new() -> Self {
        Self
    }
}

impl AudioBackend for NullBackend {
    fn name(&self) -> &str {
        "null"
    }

    fn hosts(&self) -> Vec<HostDescriptor> {
        vec![HostDescriptor {
            id: "null".to_string(),
            name: "Null (no audio output)".to_string(),
            available: true,
            is_default: true,
        }]
    }

    fn output_devices(&self, host: Option<&str>) -> Result<Vec<DeviceDescriptor>> {
        if let Some(host) = host
            && !host.eq_ignore_ascii_case("null")
        {
            return Ok(Vec::new());
        }
        Ok(vec![DeviceDescriptor {
            host: "null".to_string(),
            name: "Null output".to_string(),
            max_channels: 64,
            default_sample_rate: DEFAULT_SAMPLE_RATE,
            sample_rates: vec![44_100, 48_000, 88_200, 96_000],
            is_default: true,
        }])
    }

    fn open_output(
        &self,
        request: &StreamRequest,
        factory: RendererFactory,
    ) -> Result<Box<dyn AudioStream>> {
        let info = StreamInfo {
            backend: "null".to_string(),
            host: "null".to_string(),
            device: "Null output".to_string(),
            sample_rate: request.sample_rate.unwrap_or(DEFAULT_SAMPLE_RATE),
            channels: request.channels.unwrap_or(DEFAULT_CHANNELS).max(1),
            buffer_frames: Some(request.buffer_frames.unwrap_or(DEFAULT_BUFFER_FRAMES)),
            sample_format: "f32".to_string(),
        };

        let mut renderer = factory(&info);
        let running = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));

        let block_frames = info.buffer_frames.unwrap_or(DEFAULT_BUFFER_FRAMES) as usize;
        let channels = info.channels as usize;
        let sample_rate = info.sample_rate.max(1);
        let block_duration = Duration::from_secs_f64(block_frames as f64 / sample_rate as f64);

        let thread = {
            let running = Arc::clone(&running);
            let shutdown = Arc::clone(&shutdown);
            std::thread::Builder::new()
                .name("quego-null-output".to_string())
                .spawn(move || {
                    let mut buffer = vec![0.0_f32; block_frames * channels];
                    let mut next = Instant::now();
                    while !shutdown.load(Ordering::Relaxed) {
                        if running.load(Ordering::Relaxed) {
                            renderer.process(&mut buffer);
                        }
                        next += block_duration;
                        match next.checked_duration_since(Instant::now()) {
                            Some(wait) => std::thread::sleep(wait),
                            // We fell behind; catch up from now rather than spinning.
                            None => next = Instant::now(),
                        }
                    }
                })
                .map_err(|e| {
                    crate::error::Error::Backend(format!("cannot start null output thread: {e}"))
                })?
        };

        Ok(Box::new(NullStream {
            info,
            running,
            shutdown,
            thread: Some(thread),
        }))
    }
}

/// A stream that discards everything rendered into it.
struct NullStream {
    info: StreamInfo,
    running: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AudioStream for NullStream {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn play(&self) -> Result<()> {
        self.running.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn pause(&self) -> Result<()> {
        self.running.store(false, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for NullStream {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::protocol::EngineCommand;
    use crate::show::FadeSpec;

    #[test]
    fn enumerates_itself() {
        let backend = NullBackend::new();
        assert_eq!(backend.name(), "null");
        let hosts = backend.hosts();
        assert_eq!(hosts.len(), 1);
        assert!(hosts[0].available);

        let devices = backend.output_devices(None).unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].max_channels >= 8);
        assert!(backend.output_devices(Some("jack")).unwrap().is_empty());
    }

    #[test]
    fn honours_the_requested_format() {
        let backend = NullBackend::new();
        let request = StreamRequest::new()
            .with_sample_rate(96_000)
            .with_channels(8)
            .with_buffer_frames(256);
        let engine = Engine::start(&backend, &request).unwrap();
        assert_eq!(engine.sample_rate(), 96_000);
        assert_eq!(engine.channels(), 8);
        assert_eq!(engine.info().buffer_frames, Some(256));
        assert_eq!(engine.status().channel_peaks.len(), 8);
    }

    #[test]
    fn drives_the_engine_clock() {
        let backend = NullBackend::new();
        let engine = Engine::start(&backend, &StreamRequest::new()).unwrap();
        // The pacing thread should render several blocks in this window.
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            engine.shared().frames_rendered() > 0,
            "the null backend should advance the frame clock"
        );

        // And commands reach the renderer.
        engine
            .send(EngineCommand::SetMasterGain {
                gain: 0.5,
                fade: FadeSpec::instant(),
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!((engine.shared().master_gain() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn stops_cleanly_when_dropped() {
        let backend = NullBackend::new();
        let engine = Engine::start(&backend, &StreamRequest::new()).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        drop(engine);
        // Dropping joins the pacing thread; reaching here without hanging is the assertion.
    }
}
