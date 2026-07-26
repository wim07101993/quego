//! Shared application layer for Quego's frontends.
//!
//! Command-line parsing, backend selection, logging setup and session bootstrap live here
//! so that the graphical and terminal frontends behave identically and differ only in how
//! they draw. A new frontend needs a `main` that calls [`Session::start`] and a render loop.

#![warn(missing_docs)]

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use quego_core::backend::{AudioBackend, DeviceDescriptor, StreamRequest, null::NullBackend};
use quego_core::controller::{Controller, NoticeLevel};
use quego_core::show::{OutputPreferences, Show};

/// Which audio backend to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum BackendKind {
    /// The real audio backend for this platform.
    #[default]
    Cpal,
    /// Render into nothing. Useful for editing a show on a machine with no audio, and for
    /// checking whether a problem is in the mixer or the driver.
    Null,
}

/// Audio device options, shared by every frontend.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct AudioArgs {
    /// Audio backend to use.
    #[arg(long, value_enum, default_value_t = BackendKind::Cpal)]
    pub backend: BackendKind,

    /// Audio host or driver API, e.g. alsa, jack, pipewire, coreaudio, wasapi.
    #[arg(long, value_name = "HOST")]
    pub host: Option<String>,

    /// Output device name. Matched case-insensitively, and as a substring if there is no
    /// exact match.
    #[arg(long, short = 'd', value_name = "NAME")]
    pub device: Option<String>,

    /// Sample rate in Hz.
    #[arg(long, short = 'r', value_name = "HZ")]
    pub sample_rate: Option<u32>,

    /// Number of output channels to open. Raise this to reach every output of a
    /// multi-output interface.
    #[arg(long, short = 'c', value_name = "COUNT")]
    pub channels: Option<u16>,

    /// Buffer size in frames. Lower means less latency and more risk of dropouts.
    #[arg(long, short = 'b', value_name = "FRAMES")]
    pub buffer_frames: Option<u32>,

    /// List the available hosts and output devices, then exit.
    #[arg(long)]
    pub list_devices: bool,

    /// Start without opening an audio device.
    #[arg(long)]
    pub no_audio: bool,
}

impl AudioArgs {
    /// Build the backend these options ask for.
    pub fn backend(&self) -> Box<dyn AudioBackend> {
        match self.backend {
            BackendKind::Null => Box::new(NullBackend::new()),
            #[cfg(feature = "cpal-backend")]
            BackendKind::Cpal => Box::new(quego_backend_cpal::CpalBackend::new()),
            #[cfg(not(feature = "cpal-backend"))]
            BackendKind::Cpal => Box::new(NullBackend::new()),
        }
    }

    /// Turn these options into a stream request, using `preferences` for anything the
    /// command line does not specify.
    ///
    /// The command line always wins, so a show that remembers a device can still be opened
    /// on a different rig without editing it.
    pub fn stream_request(&self, preferences: &OutputPreferences) -> StreamRequest {
        StreamRequest {
            host: self.host.clone().or_else(|| preferences.host.clone()),
            device: self.device.clone().or_else(|| preferences.device.clone()),
            sample_rate: self.sample_rate.or(preferences.sample_rate),
            channels: self.channels.or(preferences.channels),
            buffer_frames: self.buffer_frames.or(preferences.buffer_frames),
        }
    }
}

/// Options shared by every frontend.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct SessionArgs {
    /// Show file to open. A new empty show is created if this is omitted.
    #[arg(value_name = "SHOW.quego")]
    pub show: Option<PathBuf>,

    /// Audio device options.
    #[command(flatten)]
    pub audio: AudioArgs,

    /// Increase log verbosity. Repeat for more detail.
    #[arg(long, short = 'v', action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Write logs to this file instead of the terminal.
    #[arg(long, value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Set up logging.
///
/// `default_log_file` is used when the user did not name one; pass `Some` for terminal
/// frontends, where log lines written to stderr would scribble over the interface.
pub fn init_logging(
    args: &SessionArgs,
    default_log_file: Option<PathBuf>,
) -> Result<Option<PathBuf>> {
    let level = match args.verbose {
        0 => log::LevelFilter::Warn,
        1 => log::LevelFilter::Info,
        2 => log::LevelFilter::Debug,
        _ => log::LevelFilter::Trace,
    };

    let mut builder = env_logger::Builder::new();
    builder.filter_level(level);
    // RUST_LOG still wins, so a user can ask for detail from one module.
    builder.parse_default_env();

    let path = args.log_file.clone().or(default_log_file);
    match &path {
        Some(path) => {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("cannot open log file {}", path.display()))?;
            builder.target(env_logger::Target::Pipe(Box::new(file)));
        }
        None => {
            builder.target(env_logger::Target::Stderr);
        }
    }

    // A second frontend in the same process would fail here; ignore that rather than abort.
    let _ = builder.try_init();
    Ok(path)
}

/// Print the available hosts and output devices to stdout.
pub fn print_devices(backend: &dyn AudioBackend) -> Result<()> {
    println!("Backend: {}", backend.name());

    println!("\nHosts:");
    let hosts = backend.hosts();
    if hosts.is_empty() {
        println!("  (none)");
    }
    for host in &hosts {
        let mut tags = Vec::new();
        if host.is_default {
            tags.push("default");
        }
        tags.push(if host.available {
            "available"
        } else {
            "unavailable"
        });
        println!("  {:<12} {}  [{}]", host.id, host.name, tags.join(", "));
    }

    println!("\nOutput devices:");
    let devices = backend
        .output_devices(None)
        .context("cannot enumerate output devices")?;
    if devices.is_empty() {
        println!("  (none found)");
        return Ok(());
    }
    for device in &devices {
        print_device(device);
    }
    println!(
        "\nSelect one with --host <HOST> --device <NAME>, and open more than the device's\n\
         default channel count with --channels <COUNT>."
    );
    Ok(())
}

/// Print one device's capabilities.
fn print_device(device: &DeviceDescriptor) {
    let marker = if device.is_default { "*" } else { " " };
    println!("{marker} [{}] {}", device.host, device.name);
    println!("      channels: up to {}", device.max_channels);
    if device.default_sample_rate > 0 {
        println!("      default rate: {} Hz", device.default_sample_rate);
    }
    if !device.sample_rates.is_empty() {
        let rates: Vec<String> = device.sample_rates.iter().map(|r| r.to_string()).collect();
        println!("      rates: {} Hz", rates.join(", "));
    }
}

/// A ready-to-run session: a controller with its show loaded and its device open.
pub struct Session {
    /// The controller every frontend drives.
    pub controller: Controller,
    /// The backend in use, kept so a frontend can re-open a different device.
    pub backend: Box<dyn AudioBackend>,
    /// Where logs are being written, if not the terminal.
    pub log_path: Option<PathBuf>,
    /// True when the audio device could not be opened and the session is running silent.
    pub audio_failed: bool,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("controller", &self.controller)
            .field("backend", &self.backend.name())
            .field("log_path", &self.log_path)
            .field("audio_failed", &self.audio_failed)
            .finish()
    }
}

impl Session {
    /// Load the show, open the audio device and preload cue audio.
    ///
    /// A device that cannot be opened is reported but not fatal: the session still runs so
    /// that the show can be edited and a different device chosen. That matters in a
    /// theatre, where discovering the interface is unplugged should not also mean losing
    /// access to the cue list.
    pub fn start(args: &SessionArgs, default_log_file: Option<PathBuf>) -> Result<Self> {
        let log_path = init_logging(args, default_log_file)?;
        let backend = args.audio.backend();

        let mut controller = match &args.show {
            Some(path) => Controller::open(path)
                .with_context(|| format!("cannot open show {}", path.display()))?,
            None => Controller::new(),
        };

        let mut audio_failed = false;
        if args.audio.no_audio {
            controller.notify(
                NoticeLevel::Warning,
                "Started with --no-audio; nothing will be heard until a device is opened",
            );
        } else {
            let request = args.audio.stream_request(&controller.show().output);
            if let Err(error) = controller.attach_engine(backend.as_ref(), &request) {
                audio_failed = true;
                controller.notify(
                    NoticeLevel::Error,
                    format!("Cannot open the audio device: {error}"),
                );
                controller.notify(
                    NoticeLevel::Info,
                    "Run with --list-devices to see what is available",
                );
            }
        }

        // Decode everything now rather than mid-show.
        let report = controller.preload_all();
        if report.loaded > 0 {
            controller.notify(
                NoticeLevel::Info,
                format!(
                    "Loaded {} cue{} ({:.1} MB of audio)",
                    report.loaded,
                    if report.loaded == 1 { "" } else { "s" },
                    report.memory_bytes as f64 / (1024.0 * 1024.0)
                ),
            );
        }
        if !report.is_complete() {
            controller.notify(
                NoticeLevel::Warning,
                format!(
                    "{} cue{} could not be loaded",
                    report.failed.len(),
                    if report.failed.len() == 1 { "" } else { "s" }
                ),
            );
        }

        Ok(Self {
            controller,
            backend,
            log_path,
            audio_failed,
        })
    }

    /// Re-open the audio device with a new request, remembering it in the show.
    pub fn reopen_audio(&mut self, request: &StreamRequest) -> Result<()> {
        self.controller
            .attach_engine(self.backend.as_ref(), request)
            .context("cannot open the audio device")?;
        self.audio_failed = false;
        self.remember_output();
        Ok(())
    }

    /// Store the open device in the show's output preferences, so it comes back next time.
    pub fn remember_output(&mut self) {
        let Some(info) = self.controller.stream_info().cloned() else {
            return;
        };
        let preferences = OutputPreferences {
            host: Some(info.host),
            device: Some(info.device),
            sample_rate: Some(info.sample_rate),
            channels: Some(info.channels),
            buffer_frames: info.buffer_frames,
        };
        if self.controller.show().output != preferences {
            self.controller.show_mut().output = preferences;
        }
    }

    /// A one-line summary of the audio status, for a status bar.
    pub fn audio_summary(&self) -> String {
        match self.controller.stream_info() {
            Some(info) => format!(
                "{} · {} · {} ch · {} Hz",
                info.host, info.device, info.channels, info.sample_rate
            ),
            None => "no audio device".to_string(),
        }
    }
}

/// Suggested log file location for terminal frontends.
pub fn default_log_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{name}.log"))
}

/// Load a show for a frontend's "open" action, reporting failure through the controller.
pub fn open_show_into(controller: &mut Controller, path: &Path) -> bool {
    match Show::load(path) {
        Ok(show) => {
            controller.load_show(show, Some(path.to_path_buf()));
            let report = controller.preload_all();
            if !report.is_complete() {
                controller.notify(
                    NoticeLevel::Warning,
                    format!("{} cue(s) could not be loaded", report.failed.len()),
                );
            }
            controller.notify(NoticeLevel::Info, format!("Opened {}", path.display()));
            true
        }
        Err(error) => {
            controller.notify(NoticeLevel::Error, format!("{}: {error}", path.display()));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        session: SessionArgs,
    }

    fn parse(args: &[&str]) -> SessionArgs {
        TestCli::parse_from(std::iter::once("quego").chain(args.iter().copied())).session
    }

    #[test]
    fn defaults_are_sensible() {
        let args = parse(&[]);
        assert!(args.show.is_none());
        assert_eq!(args.audio.backend, BackendKind::Cpal);
        assert!(!args.audio.no_audio);
        assert!(!args.audio.list_devices);
        assert_eq!(args.verbose, 0);
    }

    #[test]
    fn parses_device_options() {
        let args = parse(&[
            "show.quego",
            "--host",
            "jack",
            "--device",
            "Scarlett 18i20",
            "--sample-rate",
            "96000",
            "--channels",
            "8",
            "--buffer-frames",
            "256",
            "-vv",
        ]);
        assert_eq!(args.show, Some(PathBuf::from("show.quego")));
        assert_eq!(args.audio.host.as_deref(), Some("jack"));
        assert_eq!(args.audio.device.as_deref(), Some("Scarlett 18i20"));
        assert_eq!(args.audio.sample_rate, Some(96_000));
        assert_eq!(args.audio.channels, Some(8));
        assert_eq!(args.audio.buffer_frames, Some(256));
        assert_eq!(args.verbose, 2);
    }

    #[test]
    fn short_flags_work() {
        let args = parse(&["-d", "USB Audio", "-r", "48000", "-c", "4", "-b", "512"]);
        assert_eq!(args.audio.device.as_deref(), Some("USB Audio"));
        assert_eq!(args.audio.sample_rate, Some(48_000));
        assert_eq!(args.audio.channels, Some(4));
        assert_eq!(args.audio.buffer_frames, Some(512));
    }

    #[test]
    fn the_command_line_overrides_the_show() {
        let preferences = OutputPreferences {
            host: Some("alsa".to_string()),
            device: Some("Built-in".to_string()),
            sample_rate: Some(44_100),
            channels: Some(2),
            buffer_frames: Some(1024),
        };

        // Nothing on the command line: the show's rig is used.
        let request = parse(&[]).audio.stream_request(&preferences);
        assert_eq!(request.host.as_deref(), Some("alsa"));
        assert_eq!(request.device.as_deref(), Some("Built-in"));
        assert_eq!(request.sample_rate, Some(44_100));
        assert_eq!(request.channels, Some(2));

        // Explicit flags win, field by field.
        let args = parse(&["--host", "jack", "--channels", "8"]);
        let request = args.audio.stream_request(&preferences);
        assert_eq!(request.host.as_deref(), Some("jack"));
        assert_eq!(request.channels, Some(8));
        assert_eq!(
            request.device.as_deref(),
            Some("Built-in"),
            "unspecified fields still come from the show"
        );
        assert_eq!(request.sample_rate, Some(44_100));
    }

    #[test]
    fn an_empty_show_contributes_nothing() {
        let request = parse(&[])
            .audio
            .stream_request(&OutputPreferences::default());
        assert_eq!(request, StreamRequest::default());
    }

    #[test]
    fn the_null_backend_can_be_selected() {
        let args = parse(&["--backend", "null"]);
        assert_eq!(args.audio.backend, BackendKind::Null);
        assert_eq!(args.audio.backend().name(), "null");
    }

    #[test]
    fn a_session_starts_silently_with_no_audio() {
        let args = parse(&["--backend", "null", "--no-audio"]);
        let session = Session::start(&args, None).unwrap();
        assert!(!session.controller.is_running());
        assert_eq!(session.audio_summary(), "no audio device");
        assert!(
            session
                .controller
                .notices()
                .iter()
                .any(|n| n.level == NoticeLevel::Warning)
        );
    }

    #[test]
    fn a_session_opens_the_null_device_and_remembers_it() {
        let args = parse(&[
            "--backend",
            "null",
            "--channels",
            "6",
            "--sample-rate",
            "44100",
        ]);
        let mut session = Session::start(&args, None).unwrap();
        assert!(session.controller.is_running());
        assert!(!session.audio_failed);
        assert_eq!(session.controller.output_channels(), 6);
        assert_eq!(session.controller.sample_rate(), 44_100);
        assert!(session.audio_summary().contains("6 ch"));

        session.remember_output();
        let output = &session.controller.show().output;
        assert_eq!(output.channels, Some(6));
        assert_eq!(output.sample_rate, Some(44_100));
        assert_eq!(output.host.as_deref(), Some("null"));
    }

    #[test]
    fn a_missing_show_file_is_an_error_with_context() {
        let args = parse(&["/nonexistent/quego/nope.quego", "--backend", "null"]);
        let error = Session::start(&args, None).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("nope.quego"),
            "the message should name the file: {message}"
        );
    }

    #[test]
    fn opening_a_show_into_a_running_session_reports_failure() {
        let mut controller = Controller::new();
        assert!(!open_show_into(
            &mut controller,
            Path::new("/nonexistent/quego/nope.quego")
        ));
        assert!(
            controller
                .notices()
                .iter()
                .any(|n| n.level == NoticeLevel::Error)
        );
    }

    #[test]
    fn default_log_path_is_named_after_the_frontend() {
        let path = default_log_path("quego-tui");
        assert!(path.to_string_lossy().ends_with("quego-tui.log"));
    }
}
