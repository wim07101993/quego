//! The seam between the engine and whatever actually moves samples to hardware.
//!
//! The core knows nothing about ALSA, JACK, CoreAudio or WASAPI. It hands a [`Renderer`] to
//! an [`AudioBackend`] and gets back an [`AudioStream`]. Adding a platform, or swapping one
//! out, means implementing these two traits and nothing else.

use crate::audio::render::Renderer;
use crate::error::Result;

pub mod null;

/// What the application asks for when opening an output stream.
///
/// Every field is a preference, not a demand: a backend picks the closest thing the
/// hardware supports and reports what it actually opened in [`StreamInfo`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamRequest {
    /// Host or driver API to use, e.g. `alsa`, `jack`, `coreaudio`, `wasapi`.
    pub host: Option<String>,
    /// Device name, matched case-insensitively as a substring.
    pub device: Option<String>,
    /// Preferred sample rate in Hz.
    pub sample_rate: Option<u32>,
    /// Preferred output channel count. Defaults to everything the device offers, which is
    /// what a multi-output card needs for spatial work.
    pub channels: Option<u16>,
    /// Preferred buffer size in frames. Smaller means lower latency and more risk of
    /// dropouts.
    pub buffer_frames: Option<u32>,
}

impl StreamRequest {
    /// A request with no preferences at all.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the host.
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = Some(host.into());
        self
    }

    /// Set the device.
    pub fn with_device(mut self, device: impl Into<String>) -> Self {
        self.device = Some(device.into());
        self
    }

    /// Set the sample rate.
    pub fn with_sample_rate(mut self, rate: u32) -> Self {
        self.sample_rate = Some(rate);
        self
    }

    /// Set the channel count.
    pub fn with_channels(mut self, channels: u16) -> Self {
        self.channels = Some(channels);
        self
    }

    /// Set the buffer size in frames.
    pub fn with_buffer_frames(mut self, frames: u32) -> Self {
        self.buffer_frames = Some(frames);
        self
    }
}

/// What a backend actually opened.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamInfo {
    /// Name of the backend implementation, e.g. `cpal` or `null`.
    pub backend: String,
    /// Host or driver API in use.
    pub host: String,
    /// Device name.
    pub device: String,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Output channel count.
    pub channels: u16,
    /// Buffer size in frames, when the backend reports one.
    pub buffer_frames: Option<u32>,
    /// Native sample format the backend converts to, for display.
    pub sample_format: String,
}

impl std::fmt::Display for StreamInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} via {}: {} ch @ {} Hz",
            self.device, self.host, self.channels, self.sample_rate
        )?;
        if let Some(frames) = self.buffer_frames {
            write!(f, ", {frames} frame buffer")?;
        }
        Ok(())
    }
}

/// A host or driver API offered by a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostDescriptor {
    /// Identifier to pass back in [`StreamRequest::host`].
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// Whether the host is usable right now. A JACK host, for instance, needs a running
    /// server.
    pub available: bool,
    /// Whether this is the host used when none is requested.
    pub is_default: bool,
}

/// An output device offered by a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceDescriptor {
    /// Host this device belongs to.
    pub host: String,
    /// Human-readable device name, matched by [`StreamRequest::device`].
    pub name: String,
    /// Highest output channel count the device supports.
    pub max_channels: u16,
    /// Default sample rate in Hz.
    pub default_sample_rate: u32,
    /// Sample rates known to work, when the backend can enumerate them.
    pub sample_rates: Vec<u32>,
    /// Whether this is the device used when none is requested.
    pub is_default: bool,
}

/// Builds the renderer once the stream's format is known.
///
/// The final sample rate and channel count are only settled while the stream is being
/// opened, and the renderer needs both, so construction has to happen inside
/// [`AudioBackend::open_output`].
pub type RendererFactory = Box<dyn FnOnce(&StreamInfo) -> Renderer + Send>;

/// An audio output implementation.
pub trait AudioBackend: Send + Sync {
    /// Short name of this backend, for display and logs.
    fn name(&self) -> &str;

    /// Hosts this backend can reach on the current system.
    fn hosts(&self) -> Vec<HostDescriptor>;

    /// Output devices, optionally limited to one host.
    fn output_devices(&self, host: Option<&str>) -> Result<Vec<DeviceDescriptor>>;

    /// Open an output stream and start feeding it from the renderer built by `factory`.
    ///
    /// The returned stream is not necessarily running; call [`AudioStream::play`].
    fn open_output(
        &self,
        request: &StreamRequest,
        factory: RendererFactory,
    ) -> Result<Box<dyn AudioStream>>;
}

/// A live output stream. Dropping it closes the device and stops the audio thread.
pub trait AudioStream: Send {
    /// What was opened.
    fn info(&self) -> &StreamInfo;

    /// Start or resume the stream.
    fn play(&self) -> Result<()>;

    /// Pause the stream without closing the device.
    fn pause(&self) -> Result<()>;
}
