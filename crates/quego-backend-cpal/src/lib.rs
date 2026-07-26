//! A [`cpal`]-backed audio output for Quego.
//!
//! One implementation covers every desktop platform Quego targets: ALSA and optionally
//! JACK, PipeWire or PulseAudio on Linux, CoreAudio on macOS, WASAPI and optionally ASIO on
//! Windows. Which host is used is chosen at startup through
//! [`StreamRequest::host`](quego_core::backend::StreamRequest::host), so the same binary can
//! run against the system mixer for a rehearsal and a dedicated multi-output interface for
//! the show.
//!
//! # Features
//!
//! - `jack` — adds the JACK host. Needs libjack development headers to build and a running
//!   JACK or PipeWire-JACK server to open.
//! - `pipewire` — adds a native PipeWire host.
//! - `pulseaudio` — adds a native PulseAudio host.
//! - `realtime` — asks the OS to schedule the audio thread at realtime priority.

#![warn(missing_docs)]

use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{HostId, SampleFormat, StreamConfig, SupportedBufferSize, SupportedStreamConfig};
use quego_core::audio::Renderer;
use quego_core::backend::{
    AudioBackend, AudioStream, DeviceDescriptor, HostDescriptor, RendererFactory, StreamInfo,
    StreamRequest,
};
use quego_core::error::{Error, Result};

/// Sample rates offered when a device reports a continuous range.
const COMMON_RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];

/// Fallback scratch size, in frames, when the device does not report a buffer size.
const FALLBACK_BLOCK_FRAMES: usize = 8_192;

/// An audio output backed by cpal.
#[derive(Debug, Default, Clone, Copy)]
pub struct CpalBackend;

impl CpalBackend {
    /// Create the backend.
    pub fn new() -> Self {
        Self
    }
}

/// Turn a cpal error into a core error, keeping its message.
fn backend_error(context: &str, error: cpal::Error) -> Error {
    match error.message() {
        Some(message) => Error::Backend(format!("{context}: {message} ({:?})", error.kind())),
        None => Error::Backend(format!("{context}: {:?}", error.kind())),
    }
}

/// Preference order for sample formats. Lower is better; 255 means unusable.
///
/// We render in f32, so a device that accepts f32 needs no conversion at all. The DSD
/// formats cannot be produced from PCM samples and are rejected.
fn format_rank(format: SampleFormat) -> u8 {
    match format {
        SampleFormat::F32 => 0,
        SampleFormat::I32 => 1,
        SampleFormat::I24 => 2,
        SampleFormat::I16 => 3,
        SampleFormat::F64 => 4,
        SampleFormat::U32 => 5,
        SampleFormat::U24 => 6,
        SampleFormat::U16 => 7,
        SampleFormat::I8 => 8,
        SampleFormat::U8 => 9,
        _ => 255,
    }
}

/// Resolve a host name to a cpal host.
fn resolve_host(requested: Option<&str>) -> Result<cpal::Host> {
    let Some(name) = requested.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok(cpal::default_host());
    };
    let id: HostId = name.parse().map_err(|error: cpal::Error| {
        let available: Vec<String> = cpal::available_hosts()
            .iter()
            .map(|id| id.to_string())
            .collect();
        Error::Backend(format!(
            "unknown audio host {name:?} (available: {}){}",
            available.join(", "),
            match error.message() {
                Some(message) => format!(": {message}"),
                None => String::new(),
            }
        ))
    })?;
    cpal::host_from_id(id)
        .map_err(|error| backend_error(&format!("cannot open host {name}"), error))
}

/// Find an output device by name, falling back to the host default.
fn resolve_device(host: &cpal::Host, requested: Option<&str>) -> Result<cpal::Device> {
    let wanted = requested.map(str::trim).filter(|n| !n.is_empty());

    if let Some(wanted) = wanted {
        let devices = host
            .output_devices()
            .map_err(|error| backend_error("cannot list output devices", error))?;

        let mut fallback = None;
        for device in devices {
            let Ok(description) = device.description() else {
                continue;
            };
            let name = description.name();
            if name.eq_ignore_ascii_case(wanted) {
                return Ok(device);
            }
            if fallback.is_none() && name.to_lowercase().contains(&wanted.to_lowercase()) {
                fallback = Some(device);
            }
        }
        return fallback.ok_or_else(|| Error::DeviceNotFound {
            requested: wanted.to_string(),
        });
    }

    host.default_output_device()
        .ok_or_else(|| Error::DeviceNotFound {
            requested: "default output device".to_string(),
        })
}

/// Device name, or a placeholder when the backend will not say.
fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|description| description.name().to_string())
        .unwrap_or_else(|_| "unknown device".to_string())
}

/// Pick the stream configuration that best matches the request.
fn choose_config(device: &cpal::Device, request: &StreamRequest) -> Result<SupportedStreamConfig> {
    let default = device
        .default_output_config()
        .map_err(|error| backend_error("cannot query the device's default output format", error))?;

    let ranges: Vec<_> = device
        .supported_output_configs()
        .map_err(|error| backend_error("cannot query supported output formats", error))?
        .filter(|range| format_rank(range.sample_format()) != 255)
        .collect();

    if ranges.is_empty() {
        return Ok(default);
    }

    // Default to the channel count the device itself prefers. Opening more than that is an
    // explicit request, which is how a multi-output interface gets all of its outputs.
    let wanted_channels = request
        .channels
        .unwrap_or_else(|| default.channels())
        .max(1);
    let wanted_rate = request.sample_rate.unwrap_or_else(|| default.sample_rate());

    let mut matching: Vec<_> = ranges
        .iter()
        .filter(|range| range.channels() == wanted_channels)
        .collect();

    if matching.is_empty() {
        // No exact match: take the smallest count that still covers what was asked for, so
        // requesting six outputs on an eight-output card works.
        let widest = ranges.iter().map(|r| r.channels()).max().unwrap_or(0);
        let target = ranges
            .iter()
            .map(|r| r.channels())
            .filter(|channels| *channels >= wanted_channels)
            .min()
            .unwrap_or(widest);

        if request.channels.is_some() {
            log::warn!(
                "device {} does not offer {wanted_channels} output channels; using {target}",
                device_name(device)
            );
        }
        matching = ranges
            .iter()
            .filter(|range| range.channels() == target)
            .collect();
    }

    if matching.is_empty() {
        return Ok(default);
    }

    // Prefer a format we can hand over without conversion, then one that covers the rate.
    matching.sort_by_key(|range| {
        let covers_rate =
            range.min_sample_rate() <= wanted_rate && wanted_rate <= range.max_sample_rate();
        (!covers_rate, format_rank(range.sample_format()))
    });
    let chosen = matching[0];

    let rate = wanted_rate.clamp(chosen.min_sample_rate(), chosen.max_sample_rate());
    if rate != wanted_rate && request.sample_rate.is_some() {
        log::warn!(
            "device {} does not support {wanted_rate} Hz; using {rate} Hz",
            device_name(device)
        );
    }
    Ok((*chosen).with_sample_rate(rate))
}

/// Translate a requested buffer size into something the device accepts.
fn choose_buffer_size(
    supported: &SupportedBufferSize,
    requested: Option<u32>,
) -> (cpal::BufferSize, Option<u32>) {
    let Some(requested) = requested.filter(|frames| *frames > 0) else {
        return (cpal::BufferSize::Default, None);
    };
    match supported {
        SupportedBufferSize::Range { min, max } => {
            let frames = requested.clamp(*min, *max);
            if frames != requested {
                log::warn!(
                    "buffer size {requested} is outside the device's {min}..={max} frames; \
                     using {frames}"
                );
            }
            (cpal::BufferSize::Fixed(frames), Some(frames))
        }
        // The device will not say what it supports, so take the request at face value.
        _ => (cpal::BufferSize::Fixed(requested), Some(requested)),
    }
}

/// Build a stream whose native format is f32, rendering straight into the device buffer.
fn build_f32_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    mut renderer: Renderer,
) -> Result<cpal::Stream> {
    let shared = renderer.shared();
    device
        .build_output_stream::<f32, _, _>(
            *config,
            move |data, _| renderer.process(data),
            move |error| {
                shared.note_error();
                log::error!("audio output error: {error}");
            },
            None,
        )
        .map_err(|error| backend_error("cannot open the output stream", error))
}

/// Build a stream in any other PCM format, converting from our f32 mix.
fn build_converting_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut renderer: Renderer,
    block_frames: usize,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let shared = renderer.shared();
    // Size the scratch buffer up front so the callback never has to allocate. If a host
    // ever hands over a larger block we grow once and carry on.
    let mut scratch = vec![0.0_f32; block_frames.max(1) * config.channels as usize];

    device
        .build_output_stream::<T, _, _>(
            *config,
            move |data, _| {
                if scratch.len() < data.len() {
                    scratch.resize(data.len(), 0.0);
                }
                let block = &mut scratch[..data.len()];
                renderer.process(block);
                for (out, sample) in data.iter_mut().zip(block.iter()) {
                    *out = T::from_sample(*sample);
                }
            },
            move |error| {
                shared.note_error();
                log::error!("audio output error: {error}");
            },
            None,
        )
        .map_err(|error| backend_error("cannot open the output stream", error))
}

impl AudioBackend for CpalBackend {
    fn name(&self) -> &str {
        "cpal"
    }

    fn hosts(&self) -> Vec<HostDescriptor> {
        let available = cpal::available_hosts();
        let default = cpal::default_host().id();
        cpal::ALL_HOSTS
            .iter()
            .map(|id| HostDescriptor {
                id: id.to_string(),
                name: id.name().to_string(),
                available: available.contains(id),
                is_default: *id == default,
            })
            .collect()
    }

    fn output_devices(&self, host: Option<&str>) -> Result<Vec<DeviceDescriptor>> {
        let host_ids: Vec<HostId> = match host.map(str::trim).filter(|h| !h.is_empty()) {
            Some(name) => vec![
                name.parse()
                    .map_err(|_| Error::Backend(format!("unknown audio host {name:?}")))?,
            ],
            None => cpal::available_hosts(),
        };

        let mut devices = Vec::new();
        for host_id in host_ids {
            let Ok(host) = cpal::host_from_id(host_id) else {
                // A host that cannot be opened, e.g. JACK with no server, is simply not
                // listed rather than failing the whole enumeration.
                continue;
            };
            let default_name = host.default_output_device().map(|d| device_name(&d));
            let Ok(list) = host.output_devices() else {
                continue;
            };

            for device in list {
                let name = device_name(&device);
                let default_config = device.default_output_config().ok();
                let ranges: Vec<_> = device
                    .supported_output_configs()
                    .map(|configs| configs.collect())
                    .unwrap_or_default();

                let max_channels = ranges
                    .iter()
                    .map(|range| range.channels())
                    .max()
                    .or_else(|| default_config.as_ref().map(|c| c.channels()))
                    .unwrap_or(0);

                let mut sample_rates: Vec<u32> = COMMON_RATES
                    .iter()
                    .copied()
                    .filter(|rate| {
                        ranges.iter().any(|range| {
                            range.min_sample_rate() <= *rate && *rate <= range.max_sample_rate()
                        })
                    })
                    .collect();
                if let Some(config) = &default_config
                    && !sample_rates.contains(&config.sample_rate())
                {
                    sample_rates.push(config.sample_rate());
                }
                sample_rates.sort_unstable();

                devices.push(DeviceDescriptor {
                    host: host_id.to_string(),
                    is_default: default_name.as_deref() == Some(name.as_str()),
                    name,
                    max_channels,
                    default_sample_rate: default_config
                        .as_ref()
                        .map(|c| c.sample_rate())
                        .unwrap_or(0),
                    sample_rates,
                });
            }
        }
        Ok(devices)
    }

    fn open_output(
        &self,
        request: &StreamRequest,
        factory: RendererFactory,
    ) -> Result<Box<dyn AudioStream>> {
        let host = resolve_host(request.host.as_deref())?;
        let host_id = host.id();
        let device = resolve_device(&host, request.device.as_deref())?;
        let supported = choose_config(&device, request)?;

        let sample_format = supported.sample_format();
        let (buffer_size, buffer_frames) =
            choose_buffer_size(supported.buffer_size(), request.buffer_frames);

        let config = StreamConfig {
            channels: supported.channels(),
            sample_rate: supported.sample_rate(),
            buffer_size,
        };

        let info = StreamInfo {
            backend: "cpal".to_string(),
            host: host_id.to_string(),
            device: device_name(&device),
            sample_rate: config.sample_rate,
            channels: config.channels,
            buffer_frames,
            sample_format: format!("{sample_format:?}").to_lowercase(),
        };

        let renderer = factory(&info);
        let block_frames = buffer_frames
            .map(|frames| frames as usize)
            .unwrap_or(FALLBACK_BLOCK_FRAMES);

        log::info!(
            "opening {} on the {} host: {} ch @ {} Hz, {} format",
            info.device,
            info.host,
            info.channels,
            info.sample_rate,
            info.sample_format
        );

        let stream = match sample_format {
            SampleFormat::F32 => build_f32_stream(&device, &config, renderer)?,
            SampleFormat::F64 => {
                build_converting_stream::<f64>(&device, &config, renderer, block_frames)?
            }
            SampleFormat::I32 => {
                build_converting_stream::<i32>(&device, &config, renderer, block_frames)?
            }
            SampleFormat::I16 => {
                build_converting_stream::<i16>(&device, &config, renderer, block_frames)?
            }
            SampleFormat::I8 => {
                build_converting_stream::<i8>(&device, &config, renderer, block_frames)?
            }
            SampleFormat::U32 => {
                build_converting_stream::<u32>(&device, &config, renderer, block_frames)?
            }
            SampleFormat::U16 => {
                build_converting_stream::<u16>(&device, &config, renderer, block_frames)?
            }
            SampleFormat::U8 => {
                build_converting_stream::<u8>(&device, &config, renderer, block_frames)?
            }
            SampleFormat::I24 => {
                build_converting_stream::<cpal::I24>(&device, &config, renderer, block_frames)?
            }
            SampleFormat::U24 => {
                build_converting_stream::<cpal::U24>(&device, &config, renderer, block_frames)?
            }
            other => {
                return Err(Error::Backend(format!(
                    "device {} uses the unsupported sample format {other:?}",
                    info.device
                )));
            }
        };

        Ok(Box::new(CpalStream {
            info,
            stream: Arc::new(stream),
        }))
    }
}

/// A live cpal output stream.
struct CpalStream {
    info: StreamInfo,
    /// Held behind an `Arc` so the struct has a stable layout regardless of how the host
    /// represents its stream; only this struct ever touches it.
    stream: Arc<cpal::Stream>,
}

// SAFETY: cpal streams are not `Send` on every platform, because some hosts pin a stream to
// the thread that created it. Quego only ever creates, plays, pauses and drops a stream from
// the control thread that called `open_output`, which satisfies that requirement. The audio
// callback runs on a thread the host owns and never touches this struct.
unsafe impl Send for CpalStream {}

impl AudioStream for CpalStream {
    fn info(&self) -> &StreamInfo {
        &self.info
    }

    fn play(&self) -> Result<()> {
        self.stream
            .play()
            .map_err(|error| backend_error("cannot start the output stream", error))
    }

    fn pause(&self) -> Result<()> {
        self.stream
            .pause()
            .map_err(|error| backend_error("cannot pause the output stream", error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_ranked_with_f32_first() {
        assert_eq!(format_rank(SampleFormat::F32), 0);
        assert!(format_rank(SampleFormat::I16) < format_rank(SampleFormat::U8));
        assert_eq!(
            format_rank(SampleFormat::DsdU8),
            255,
            "DSD cannot be produced from a PCM mix"
        );
    }

    #[test]
    fn buffer_size_is_clamped_to_what_the_device_allows() {
        let supported = SupportedBufferSize::Range { min: 64, max: 2048 };

        let (size, frames) = choose_buffer_size(&supported, Some(512));
        assert!(matches!(size, cpal::BufferSize::Fixed(512)));
        assert_eq!(frames, Some(512));

        let (size, frames) = choose_buffer_size(&supported, Some(16));
        assert!(matches!(size, cpal::BufferSize::Fixed(64)), "clamped up");
        assert_eq!(frames, Some(64));

        let (size, frames) = choose_buffer_size(&supported, Some(99_999));
        assert!(
            matches!(size, cpal::BufferSize::Fixed(2048)),
            "clamped down"
        );
        assert_eq!(frames, Some(2048));

        let (size, frames) = choose_buffer_size(&supported, None);
        assert!(matches!(size, cpal::BufferSize::Default));
        assert_eq!(frames, None);

        let (size, _) = choose_buffer_size(&supported, Some(0));
        assert!(
            matches!(size, cpal::BufferSize::Default),
            "zero means default"
        );
    }

    #[test]
    fn unknown_hosts_are_reported_clearly() {
        // `cpal::Host` is not `Debug`, so unwrap the error side by hand.
        let message = match resolve_host(Some("definitely-not-a-host")) {
            Ok(_) => panic!("a nonsense host name should not resolve"),
            Err(error) => error.to_string(),
        };
        assert!(
            message.contains("definitely-not-a-host") && message.contains("available"),
            "the message should say what was asked for and what exists: {message}"
        );
    }

    #[test]
    fn blank_host_means_the_default() {
        // An empty string from a CLI flag should not be treated as a host name.
        assert!(resolve_host(Some("   ")).is_ok());
        assert!(resolve_host(None).is_ok());
    }

    #[test]
    fn lists_the_hosts_this_build_supports() {
        let backend = CpalBackend::new();
        let hosts = backend.hosts();
        assert!(!hosts.is_empty(), "at least one host should be compiled in");
        assert_eq!(
            hosts.iter().filter(|h| h.is_default).count(),
            1,
            "exactly one host is the default"
        );
        assert!(
            hosts.iter().any(|h| h.available),
            "the default host should be available"
        );

        #[cfg(all(target_os = "linux", not(feature = "jack")))]
        assert!(
            !hosts.iter().any(|h| h.id == "jack"),
            "JACK should only appear when the feature is on"
        );
        #[cfg(all(target_os = "linux", feature = "jack"))]
        assert!(hosts.iter().any(|h| h.id == "jack"));
    }

    #[test]
    fn enumerating_devices_does_not_fail_without_hardware() {
        // CI machines often have no sound card. Enumeration must degrade to an empty list
        // rather than an error, and unknown hosts must still be reported.
        let backend = CpalBackend::new();
        let devices = backend
            .output_devices(None)
            .expect("enumeration should not fail");
        for device in &devices {
            assert!(!device.name.is_empty());
            assert!(!device.host.is_empty());
        }
        assert!(backend.output_devices(Some("nope")).is_err());
    }
}
