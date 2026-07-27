//! The show document: cues, their parameters, and on-disk persistence.
//!
//! A show is stored as JSON under the `.quego` extension. Every file carries a
//! [`SHOW_FORMAT`] marker and a [`SHOW_FORMAT_VERSION`] so that later versions can migrate
//! older documents instead of guessing at them. Nearly every field has a serde default, so
//! a show written by a newer build that adds fields still loads here, minus the new bits.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::units::{db_to_gain, lerp};

/// Marker written into every show file to identify it as a Quego document.
pub const SHOW_FORMAT: &str = "quego-show";

/// Highest show format version this build can read and write.
pub const SHOW_FORMAT_VERSION: u32 = 1;

/// Canonical file extension for show documents.
pub const SHOW_EXTENSION: &str = "quego";

/// Human-readable name of the document type, for file dialogs.
pub const SHOW_FILE_KIND: &str = "Quego show";

/// Stable identifier for a cue, unaffected by renumbering or reordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CueId(pub Uuid);

impl CueId {
    /// Generate a fresh, random cue id.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for CueId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for CueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Shape of a level change over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FadeCurve {
    /// Straight line in amplitude. Fast-sounding at the top, slow at the bottom.
    Linear,
    /// Straight line in the power domain. Complementary fades sum to constant power,
    /// which makes this the right default for crossfades.
    #[default]
    EqualPower,
    /// Smoothstep in amplitude: eased at both ends, useful for gentle unders.
    SCurve,
    /// Straight line in decibels, which is how the ear reads a fade. Feels the most
    /// "even" for long music fades.
    Logarithmic,
}

impl FadeCurve {
    /// Every curve, in menu order.
    pub const ALL: [FadeCurve; 4] = [
        FadeCurve::Linear,
        FadeCurve::EqualPower,
        FadeCurve::SCurve,
        FadeCurve::Logarithmic,
    ];

    /// Short label for menus.
    pub fn label(self) -> &'static str {
        match self {
            FadeCurve::Linear => "Linear",
            FadeCurve::EqualPower => "Equal power",
            FadeCurve::SCurve => "S-curve",
            FadeCurve::Logarithmic => "Logarithmic",
        }
    }

    /// Gain part-way through a fade from `from` to `to`, where `t` runs 0.0..=1.0.
    ///
    /// Both endpoints are linear amplitudes. The curve only decides the path taken
    /// between them, so this is equally valid for fading up, fading down, or fading
    /// between two non-zero levels.
    pub fn gain_at(self, from: f32, to: f32, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        if t <= 0.0 {
            return from;
        }
        if t >= 1.0 {
            return to;
        }
        match self {
            FadeCurve::Linear => lerp(from, to, t),
            FadeCurve::EqualPower => lerp(from * from, to * to, t).max(0.0).sqrt(),
            FadeCurve::SCurve => lerp(from, to, t * t * (3.0 - 2.0 * t)),
            FadeCurve::Logarithmic => {
                // Interpolate in decibels. Zero has no dB representation, so treat it as
                // a floor well below audibility; the t >= 1.0 short-circuit above still
                // lands exactly on `to`.
                const FLOOR_DB: f32 = -80.0;
                let to_db = |g: f32| {
                    if g <= 0.0 {
                        FLOOR_DB
                    } else {
                        (20.0 * g.log10()).max(FLOOR_DB)
                    }
                };
                let db = lerp(to_db(from), to_db(to), t);
                if db <= FLOOR_DB {
                    0.0
                } else {
                    10.0_f32.powf(db / 20.0)
                }
            }
        }
    }
}

/// A fade duration paired with the curve it follows.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FadeSpec {
    /// Fade length in seconds. Zero means an instant jump.
    #[serde(default)]
    pub seconds: f64,
    /// Shape the level follows over the fade.
    #[serde(default)]
    pub curve: FadeCurve,
}

impl FadeSpec {
    /// A fade with no duration: the level changes immediately.
    pub const fn instant() -> Self {
        Self {
            seconds: 0.0,
            curve: FadeCurve::EqualPower,
        }
    }

    /// A fade of `seconds` using the default curve.
    pub fn new(seconds: f64) -> Self {
        Self {
            seconds,
            curve: FadeCurve::default(),
        }
    }

    /// True when this fade should be applied as an immediate jump.
    ///
    /// A non-finite duration counts as instant: a fade of unknown or infinite length could
    /// never complete, and a hand-edited show file should not be able to wedge a voice.
    pub fn is_instant(&self) -> bool {
        !self.seconds.is_finite() || self.seconds <= 0.0
    }

    /// Fade length in frames at the given sample rate.
    pub fn frames(&self, sample_rate: u32) -> u64 {
        if self.is_instant() {
            0
        } else {
            (self.seconds * sample_rate as f64).round().max(0.0) as u64
        }
    }
}

impl Default for FadeSpec {
    fn default() -> Self {
        Self::instant()
    }
}

/// How a cue repeats once it reaches its end point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LoopMode {
    /// Play once and stop.
    #[default]
    Off,
    /// Repeat until stopped.
    Forever,
    /// Play a fixed number of times in total.
    Times(u32),
}

/// What the cue list does after this cue is triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContinueMode {
    /// Nothing. The playhead simply moves to the next cue and waits for another GO.
    #[default]
    Stop,
    /// Fire the next cue as soon as this one has started, after its post-wait.
    AutoContinue,
    /// Fire the next cue when this one finishes, after its post-wait.
    AutoFollow,
}

impl ContinueMode {
    /// Every mode, in menu order.
    pub const ALL: [ContinueMode; 3] = [
        ContinueMode::Stop,
        ContinueMode::AutoContinue,
        ContinueMode::AutoFollow,
    ];

    /// Short label for menus.
    pub fn label(self) -> &'static str {
        match self {
            ContinueMode::Stop => "Stop",
            ContinueMode::AutoContinue => "Auto-continue",
            ContinueMode::AutoFollow => "Auto-follow",
        }
    }

    /// One-character marker for dense table views.
    pub fn marker(self) -> &'static str {
        match self {
            ContinueMode::Stop => " ",
            ContinueMode::AutoContinue => "»",
            ContinueMode::AutoFollow => "⏩",
        }
    }
}

/// Optional colour tag, used purely to make a long cue list scannable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CueColor {
    /// No tag; the cue uses the theme's normal colours.
    #[default]
    None,
    /// Red.
    Red,
    /// Orange.
    Orange,
    /// Yellow.
    Yellow,
    /// Green.
    Green,
    /// Blue.
    Blue,
    /// Purple.
    Purple,
    /// Gray.
    Gray,
}

impl CueColor {
    /// Every colour, in menu order.
    pub const ALL: [CueColor; 8] = [
        CueColor::None,
        CueColor::Red,
        CueColor::Orange,
        CueColor::Yellow,
        CueColor::Green,
        CueColor::Blue,
        CueColor::Purple,
        CueColor::Gray,
    ];

    /// Short label for menus.
    pub fn label(self) -> &'static str {
        match self {
            CueColor::None => "None",
            CueColor::Red => "Red",
            CueColor::Orange => "Orange",
            CueColor::Yellow => "Yellow",
            CueColor::Green => "Green",
            CueColor::Blue => "Blue",
            CueColor::Purple => "Purple",
            CueColor::Gray => "Gray",
        }
    }

    /// Display colour, or `None` for "inherit the theme".
    pub fn rgb(self) -> Option<[u8; 3]> {
        match self {
            CueColor::None => None,
            CueColor::Red => Some([0xd4, 0x54, 0x4f]),
            CueColor::Orange => Some([0xd8, 0x86, 0x3a]),
            CueColor::Yellow => Some([0xc9, 0xb8, 0x3c]),
            CueColor::Green => Some([0x5c, 0xa8, 0x5c]),
            CueColor::Blue => Some([0x4a, 0x8f, 0xc4]),
            CueColor::Purple => Some([0x99, 0x6b, 0xc4]),
            CueColor::Gray => Some([0x88, 0x8c, 0x92]),
        }
    }
}

/// One entry in a cue's output patch: send source channel `source` to device channel
/// `dest` at `gain_db`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RoutePoint {
    /// Channel index within the audio file, zero-based.
    pub source: u16,
    /// Output channel index on the device, zero-based.
    pub dest: u16,
    /// Gain applied to this connection.
    #[serde(default)]
    pub gain_db: f32,
}

impl RoutePoint {
    /// A unity-gain connection.
    pub fn unity(source: u16, dest: u16) -> Self {
        Self {
            source,
            dest,
            gain_db: 0.0,
        }
    }
}

/// A cue's output patch.
///
/// An empty patch means "use the sensible default for this file and device", which is what
/// almost every cue in a stereo rig wants. Populating it is how a cue is aimed at specific
/// outputs of a multi-output interface, which is the basis for spatial placement across a
/// stage.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Routing {
    /// Explicit source-to-destination connections. Empty means default routing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub points: Vec<RoutePoint>,
    /// Sum every channel of the file into one mono signal before routing.
    ///
    /// This is how a stereo recording gets placed on a single speaker: without it, patching
    /// only the left channel throws away half the recording, and patching both channels to
    /// one output is a fold-down at the wrong level. With it, the file becomes one signal
    /// that can be aimed anywhere, which is the normal way to build a spatial effect out of
    /// stereo source material.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mono: bool,
}

impl Routing {
    /// True when this cue follows the default patch.
    pub fn is_default(&self) -> bool {
        self.points.is_empty() && !self.mono
    }

    /// A patch that sums the file to mono and sends it to `dests`.
    pub fn mono_to(dests: impl IntoIterator<Item = u16>) -> Self {
        let mut routing = Self {
            mono: true,
            ..Default::default()
        };
        for dest in dests {
            routing.set(0, dest, 0.0);
        }
        routing
    }

    /// How many source channels the patch presents, given a file with `file_channels`.
    ///
    /// One when summing to mono, otherwise the file's own channel count. Frontends use this
    /// to decide how many rows their routing grid needs.
    pub fn source_channels(&self, file_channels: usize) -> usize {
        if self.mono { 1 } else { file_channels.max(1) }
    }

    /// Gain of one connection, or `None` if it is not patched.
    pub fn gain_db(&self, source: u16, dest: u16) -> Option<f32> {
        self.points
            .iter()
            .find(|p| p.source == source && p.dest == dest)
            .map(|p| p.gain_db)
    }

    /// Patch a connection, replacing any existing gain for the same pair.
    pub fn set(&mut self, source: u16, dest: u16, gain_db: f32) {
        match self
            .points
            .iter_mut()
            .find(|p| p.source == source && p.dest == dest)
        {
            Some(point) => point.gain_db = gain_db,
            None => self.points.push(RoutePoint {
                source,
                dest,
                gain_db,
            }),
        }
    }

    /// Remove a connection.
    pub fn clear(&mut self, source: u16, dest: u16) {
        self.points
            .retain(|p| !(p.source == source && p.dest == dest));
    }

    /// Flatten into a row-major `file_channels * dest_channels` matrix of linear gains.
    ///
    /// The matrix always has one row per channel of the file, because that is what the mixer
    /// reads. Summing to mono is folded into the coefficients rather than handled separately
    /// in the realtime path.
    ///
    /// With no points patched this derives a default: channel-for-channel where the counts
    /// line up, mono spread across the first pair, a fold-down for a single-output device,
    /// and a wrap-around for anything else, so no audio is ever silently dropped.
    pub fn matrix(&self, file_channels: usize, dest_channels: usize) -> Vec<f32> {
        let mut matrix = vec![0.0; file_channels * dest_channels];
        if file_channels == 0 || dest_channels == 0 {
            return matrix;
        }
        let index = |src: usize, dst: usize| src * dest_channels + dst;

        if self.mono {
            // Work out where the single mono signal goes, then give every channel of the
            // file that same destination row. Averaging rather than summing means the level
            // holds for correlated material and can never clip.
            let share = 1.0 / file_channels as f32;
            let mono_row = self.mono_row(dest_channels);
            for src in 0..file_channels {
                for dst in 0..dest_channels {
                    matrix[index(src, dst)] = mono_row[dst] * share;
                }
            }
            return matrix;
        }

        if self.points.is_empty() {
            match (file_channels, dest_channels) {
                (1, d) if d >= 2 => {
                    // Mono to the first pair, so a mono cue is audible on a stereo rig.
                    matrix[index(0, 0)] = 1.0;
                    matrix[index(0, 1)] = 1.0;
                }
                (n, 1) if n >= 2 => {
                    // Everything into the one output, averaged so it cannot clip.
                    let share = 1.0 / n as f32;
                    for src in 0..n {
                        matrix[index(src, 0)] = share;
                    }
                }
                _ => {
                    for src in 0..file_channels {
                        matrix[index(src, src % dest_channels)] = 1.0;
                    }
                }
            }
            return matrix;
        }

        for point in &self.points {
            let (src, dst) = (point.source as usize, point.dest as usize);
            if src < file_channels && dst < dest_channels {
                matrix[index(src, dst)] += db_to_gain(point.gain_db);
            }
        }
        matrix
    }

    /// Destination gains for the single mono signal, one entry per output channel.
    fn mono_row(&self, dest_channels: usize) -> Vec<f32> {
        let mut row = vec![0.0; dest_channels];
        if self.points.is_empty() {
            // No explicit patch: behave like a mono file, i.e. the first pair on a stereo
            // rig, or the only output on a mono one.
            row[0] = 1.0;
            if dest_channels >= 2 {
                row[1] = 1.0;
            }
            return row;
        }
        // In mono the only meaningful source is channel 0; anything patched from a higher
        // channel is treated as another destination for the same mono signal, which is what
        // an operator means when they tick a second cell.
        for point in &self.points {
            let dst = point.dest as usize;
            if dst < dest_channels {
                row[dst] = row[dst].max(db_to_gain(point.gain_db));
            }
        }
        row
    }
}

/// Parameters specific to an audio-playing cue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioCue {
    /// Path to the audio file. Relative paths resolve against the show file's directory,
    /// which keeps a show folder portable across machines and platforms.
    pub path: PathBuf,
    /// Playback gain.
    #[serde(default)]
    pub gain_db: f32,
    /// Fade applied when the cue starts.
    #[serde(default)]
    pub fade_in: FadeSpec,
    /// Fade applied when the cue is stopped, and at its end point when
    /// [`AudioCue::fade_out_at_end`] is set.
    #[serde(default)]
    pub fade_out: FadeSpec,
    /// Start point in seconds from the beginning of the file.
    #[serde(default)]
    pub start: f64,
    /// End point in seconds, or `None` to play to the end of the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<f64>,
    /// Whether and how the trimmed region repeats.
    #[serde(default)]
    pub loop_mode: LoopMode,
    /// Run the fade-out so that it lands on the end point, rather than cutting abruptly.
    #[serde(default = "default_true")]
    pub fade_out_at_end: bool,
    /// Output patch. Empty means default routing.
    #[serde(default)]
    pub routing: Routing,
}

fn default_true() -> bool {
    true
}

impl AudioCue {
    /// A cue pointing at `path` with everything else left at its default.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            gain_db: 0.0,
            fade_in: FadeSpec::instant(),
            fade_out: FadeSpec::instant(),
            start: 0.0,
            end: None,
            loop_mode: LoopMode::Off,
            fade_out_at_end: true,
            routing: Routing::default(),
        }
    }

    /// Length of the trimmed region in seconds, given the file's full duration.
    pub fn trimmed_duration(&self, file_duration: f64) -> f64 {
        let end = self.end.unwrap_or(file_duration).min(file_duration);
        (end - self.start).max(0.0)
    }
}

/// What a control cue does to its target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ControlAction {
    /// Stop the target, using the control cue's fade.
    #[default]
    Stop,
    /// Fire the target, as though GO had landed on it.
    Start,
    /// Hold the target where it is.
    Pause,
    /// Let a held target run on.
    Resume,
    /// Pause a running target, or resume a held one.
    TogglePause,
}

impl ControlAction {
    /// Every action, in the order frontends offer them.
    pub const ALL: [ControlAction; 5] = [
        ControlAction::Stop,
        ControlAction::Start,
        ControlAction::Pause,
        ControlAction::Resume,
        ControlAction::TogglePause,
    ];

    /// Operator-facing name.
    pub fn label(self) -> &'static str {
        match self {
            ControlAction::Stop => "Stop",
            ControlAction::Start => "Start",
            ControlAction::Pause => "Pause",
            ControlAction::Resume => "Resume",
            ControlAction::TogglePause => "Toggle pause",
        }
    }

    /// Whether the action's effect depends on the cue's fade.
    ///
    /// Only stopping is gradual; the rest take effect at once.
    pub fn uses_fade(self) -> bool {
        matches!(self, ControlAction::Stop)
    }
}

/// Parameters specific to a cue that acts on other cues.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ControlCue {
    /// What to do to the target.
    #[serde(default)]
    pub action: ControlAction,
    /// The cue to act on, or `None` for everything that is playing.
    ///
    /// Stored by id rather than by number so that renumbering the show cannot silently
    /// repoint a control cue at the wrong target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<CueId>,
    /// Fade used when the action is [`ControlAction::Stop`].
    #[serde(default)]
    pub fade: FadeSpec,
}

impl ControlCue {
    /// A control cue with `action` aimed at `target`.
    pub fn new(action: ControlAction, target: Option<CueId>) -> Self {
        Self {
            action,
            target,
            fade: FadeSpec::instant(),
        }
    }
}

/// The type-specific payload of a cue.
///
/// The tag keeps the door open for MIDI and group cues without invalidating shows written
/// by this version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum CuePayload {
    /// Play an audio file.
    Audio(AudioCue),
    /// Act on another cue.
    Control(ControlCue),
}

impl CuePayload {
    /// Short label describing the cue type.
    pub fn kind_label(&self) -> &'static str {
        match self {
            CuePayload::Audio(_) => "Audio",
            CuePayload::Control(_) => "Control",
        }
    }
}

/// A single cue in the show.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cue {
    /// Stable identity, independent of position and number.
    #[serde(default)]
    pub id: CueId,
    /// Operator-facing cue number. Free-form so that `12.5` and `7A` both work.
    #[serde(default)]
    pub number: String,
    /// Short name shown in the cue list.
    #[serde(default)]
    pub name: String,
    /// Longer notes for the operator: what this cue is for, when to fire it, warnings.
    #[serde(default)]
    pub description: String,
    /// Colour tag for scanning a long list.
    #[serde(default)]
    pub color: CueColor,
    /// Wait after the cue is triggered before it starts producing sound.
    #[serde(default)]
    pub pre_wait: f64,
    /// Wait counted before the follow action defined by [`Cue::continue_mode`].
    #[serde(default)]
    pub post_wait: f64,
    /// What the cue list does after this cue is triggered.
    #[serde(default)]
    pub continue_mode: ContinueMode,
    /// Disarmed cues are skipped by GO and cannot be fired, without being deleted.
    #[serde(default = "default_true")]
    pub armed: bool,
    /// Type-specific parameters.
    #[serde(flatten)]
    pub payload: CuePayload,
}

impl Cue {
    /// A new audio cue for `path`, named after the file stem.
    pub fn audio(path: impl Into<PathBuf>) -> Self {
        let path: PathBuf = path.into();
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Audio cue".to_string());
        Self {
            id: CueId::new(),
            number: String::new(),
            name,
            description: String::new(),
            color: CueColor::None,
            pre_wait: 0.0,
            post_wait: 0.0,
            continue_mode: ContinueMode::Stop,
            armed: true,
            payload: CuePayload::Audio(AudioCue::new(path)),
        }
    }

    /// A new control cue applying `action` to `target`.
    pub fn control(action: ControlAction, target: Option<CueId>) -> Self {
        Self {
            id: CueId::new(),
            number: String::new(),
            // Named after the action so a fresh control cue reads sensibly in the list
            // before the operator gets around to naming it.
            name: action.label().to_string(),
            description: String::new(),
            color: CueColor::None,
            pre_wait: 0.0,
            post_wait: 0.0,
            continue_mode: ContinueMode::Stop,
            armed: true,
            payload: CuePayload::Control(ControlCue::new(action, target)),
        }
    }

    /// The audio parameters, if this is an audio cue.
    pub fn audio_params(&self) -> Option<&AudioCue> {
        match &self.payload {
            CuePayload::Audio(audio) => Some(audio),
            CuePayload::Control(_) => None,
        }
    }

    /// Mutable audio parameters, if this is an audio cue.
    pub fn audio_params_mut(&mut self) -> Option<&mut AudioCue> {
        match &mut self.payload {
            CuePayload::Audio(audio) => Some(audio),
            CuePayload::Control(_) => None,
        }
    }

    /// The control parameters, if this is a control cue.
    pub fn control_params(&self) -> Option<&ControlCue> {
        match &self.payload {
            CuePayload::Control(control) => Some(control),
            CuePayload::Audio(_) => None,
        }
    }

    /// Mutable control parameters, if this is a control cue.
    pub fn control_params_mut(&mut self) -> Option<&mut ControlCue> {
        match &mut self.payload {
            CuePayload::Control(control) => Some(control),
            CuePayload::Audio(_) => None,
        }
    }

    /// The cue's file path, if it has one.
    pub fn path(&self) -> Option<&Path> {
        self.audio_params().map(|a| a.path.as_path())
    }

    /// Name for display, falling back to the number and then a placeholder.
    pub fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.clone();
        }
        if !self.number.trim().is_empty() {
            return format!("Cue {}", self.number);
        }
        "(untitled cue)".to_string()
    }
}

/// Audio device preferences remembered with the show, so a rig comes back as it was left.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OutputPreferences {
    /// Backend host name, e.g. `alsa`, `jack`, `coreaudio`, `wasapi`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Device name as reported by the backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Requested sample rate in Hz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    /// Requested output channel count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    /// Requested buffer size in frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer_frames: Option<u32>,
}

/// A complete show document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Show {
    /// Format marker; always [`SHOW_FORMAT`].
    #[serde(default = "default_format")]
    pub format: String,
    /// Format version; see [`SHOW_FORMAT_VERSION`].
    #[serde(default)]
    pub version: u32,
    /// Show title, shown in the window title bar.
    #[serde(default)]
    pub title: String,
    /// Free-form production notes.
    #[serde(default)]
    pub notes: String,
    /// Master output gain.
    #[serde(default)]
    pub master_gain_db: f32,
    /// Remembered device preferences.
    #[serde(default)]
    pub output: OutputPreferences,
    /// The cue list, in playback order.
    #[serde(default)]
    pub cues: Vec<Cue>,
}

fn default_format() -> String {
    SHOW_FORMAT.to_string()
}

impl Default for Show {
    fn default() -> Self {
        Self::new()
    }
}

impl Show {
    /// How a control cue reads in a cue list, e.g. `Stop » 12 Thunder`.
    ///
    /// Returns `None` for cues that are not control cues. A target that no longer exists is
    /// called out rather than hidden, because a control cue pointing at a deleted cue is a
    /// problem the operator wants to see before the show, not during it.
    pub fn control_summary(&self, cue: &Cue) -> Option<String> {
        let control = cue.control_params()?;
        Some(format!(
            "{} » {}",
            cue.display_name(),
            self.control_target_label(control)
        ))
    }

    /// How a control cue's target reads on its own, e.g. `12 Thunder`.
    ///
    /// A target that no longer exists is called out rather than hidden, because a control
    /// cue pointing at a deleted cue is a problem the operator wants to see before the show.
    pub fn control_target_label(&self, control: &ControlCue) -> String {
        match control.target {
            None => "everything playing".to_string(),
            Some(id) => match self.cue(id) {
                Some(target) => {
                    let name = target.display_name();
                    if target.number.trim().is_empty() {
                        name
                    } else {
                        format!("{} {}", target.number, name)
                    }
                }
                None => "(missing cue)".to_string(),
            },
        }
    }

    /// True when the cue is a control cue whose target no longer exists.
    pub fn has_missing_target(&self, cue: &Cue) -> bool {
        cue.control_params()
            .and_then(|control| control.target)
            .is_some_and(|id| self.cue(id).is_none())
    }

    /// An empty show.
    pub fn new() -> Self {
        Self {
            format: SHOW_FORMAT.to_string(),
            version: SHOW_FORMAT_VERSION,
            title: "Untitled show".to_string(),
            notes: String::new(),
            master_gain_db: 0.0,
            output: OutputPreferences::default(),
            cues: Vec::new(),
        }
    }

    /// Parse a show from JSON text, validating the format marker and version.
    pub fn from_json(text: &str) -> Result<Self> {
        let show: Show = serde_json::from_str(text)?;
        if show.format != SHOW_FORMAT {
            return Err(Error::NotAShowFile { found: show.format });
        }
        if show.version > SHOW_FORMAT_VERSION {
            return Err(Error::ShowVersion {
                found: show.version,
                supported: SHOW_FORMAT_VERSION,
            });
        }
        Ok(show)
    }

    /// Serialise to pretty-printed JSON.
    pub fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Read a show from disk.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_json(&text)
    }

    /// Write a show to disk, stamping the current format and version.
    pub fn save(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        self.format = SHOW_FORMAT.to_string();
        self.version = SHOW_FORMAT_VERSION;
        let text = self.to_json()?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        std::fs::write(path, text).map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Append `.quego` unless `path` already carries it.
    pub fn with_extension(path: impl AsRef<Path>) -> PathBuf {
        let path = path.as_ref();
        match path.extension() {
            Some(ext) if ext.eq_ignore_ascii_case(SHOW_EXTENSION) => path.to_path_buf(),
            _ => {
                let mut name = path
                    .file_name()
                    .map(|n| n.to_os_string())
                    .unwrap_or_default();
                name.push(".");
                name.push(SHOW_EXTENSION);
                path.with_file_name(name)
            }
        }
    }

    /// Look up a cue by id.
    pub fn cue(&self, id: CueId) -> Option<&Cue> {
        self.cues.iter().find(|c| c.id == id)
    }

    /// Look up a cue by id for mutation.
    pub fn cue_mut(&mut self, id: CueId) -> Option<&mut Cue> {
        self.cues.iter_mut().find(|c| c.id == id)
    }

    /// Position of a cue in the list.
    pub fn index_of(&self, id: CueId) -> Option<usize> {
        self.cues.iter().position(|c| c.id == id)
    }

    /// Append a cue, giving it a number if it does not have one.
    pub fn push_cue(&mut self, mut cue: Cue) -> CueId {
        if cue.number.trim().is_empty() {
            cue.number = self.next_number();
        }
        let id = cue.id;
        self.cues.push(cue);
        id
    }

    /// Insert a cue at `index`, giving it a number if it does not have one.
    pub fn insert_cue(&mut self, index: usize, mut cue: Cue) -> CueId {
        if cue.number.trim().is_empty() {
            cue.number = self.next_number();
        }
        let id = cue.id;
        self.cues.insert(index.min(self.cues.len()), cue);
        id
    }

    /// Remove a cue, returning it.
    pub fn remove_cue(&mut self, id: CueId) -> Option<Cue> {
        let index = self.index_of(id)?;
        Some(self.cues.remove(index))
    }

    /// Move the cue at `from` to `to`, shifting the rest.
    pub fn move_cue(&mut self, from: usize, to: usize) -> bool {
        if from >= self.cues.len() || to >= self.cues.len() || from == to {
            return false;
        }
        let cue = self.cues.remove(from);
        self.cues.insert(to, cue);
        true
    }

    /// The next whole cue number above the highest numeric one in use.
    pub fn next_number(&self) -> String {
        let highest = self
            .cues
            .iter()
            .filter_map(|c| c.number.trim().parse::<f64>().ok())
            .fold(0.0_f64, f64::max);
        format!("{}", highest.floor() as i64 + 1)
    }

    /// Renumber every cue sequentially from 1.
    pub fn renumber(&mut self) {
        for (index, cue) in self.cues.iter_mut().enumerate() {
            cue.number = (index + 1).to_string();
        }
    }

    /// Resolve a cue's possibly-relative path against the show's own directory.
    pub fn resolve_path(show_path: Option<&Path>, cue_path: &Path) -> PathBuf {
        if cue_path.is_absolute() {
            return cue_path.to_path_buf();
        }
        match show_path.and_then(|p| p.parent()) {
            Some(dir) if !dir.as_os_str().is_empty() => dir.join(cue_path),
            _ => cue_path.to_path_buf(),
        }
    }

    /// Rewrite every media path for a show that is about to be written to `new_path`.
    ///
    /// Each path is resolved against where the show currently lives, then stored relative to
    /// where it is going if it sits inside that directory, and absolute if it does not.
    ///
    /// Doing this at save time rather than when a cue is added is what makes the rule hold:
    /// a cue added before the show had a filename has nothing to be relative *to*, and "Save
    /// as" into another folder would otherwise leave relative paths pointing at whatever
    /// happens to sit beside the new file.
    pub fn rebase_paths(&mut self, old_path: Option<&Path>, new_path: &Path) {
        for cue in &mut self.cues {
            let Some(audio) = cue.audio_params_mut() else {
                continue;
            };
            let absolute = Self::resolve_path(old_path, &audio.path);
            audio.path = Self::relativize_path(Some(new_path), &absolute);
        }
    }

    /// Express `media_path` relative to the show's directory when it lives alongside it,
    /// so that moving the show folder does not break its cues.
    ///
    /// Anything outside that directory is left absolute: reaching upwards with `..` would
    /// only be portable if the whole tree above the show moved with it, which is not what
    /// copying a show folder does.
    pub fn relativize_path(show_path: Option<&Path>, media_path: &Path) -> PathBuf {
        let Some(dir) = show_path.and_then(|p| p.parent()) else {
            return media_path.to_path_buf();
        };
        if dir.as_os_str().is_empty() {
            return media_path.to_path_buf();
        }
        match media_path.strip_prefix(dir) {
            Ok(relative) => relative.to_path_buf(),
            Err(_) => media_path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_json() {
        let mut show = Show::new();
        show.title = "Macbeth".to_string();
        let mut cue = Cue::audio("audio/thunder.wav");
        cue.description = "Fire on the first flash".to_string();
        cue.continue_mode = ContinueMode::AutoFollow;
        let audio = cue.audio_params_mut().unwrap();
        audio.gain_db = -6.0;
        audio.fade_in = FadeSpec::new(2.5);
        audio.start = 1.25;
        audio.end = Some(8.0);
        audio.routing.set(0, 3, -3.0);
        show.push_cue(cue);

        let text = show.to_json().unwrap();
        let parsed = Show::from_json(&text).unwrap();
        assert_eq!(parsed, show);
        assert_eq!(parsed.cues[0].number, "1");
    }

    #[test]
    fn rejects_foreign_and_future_files() {
        let foreign = r#"{"format":"some-other-tool","version":1}"#;
        assert!(matches!(
            Show::from_json(foreign),
            Err(Error::NotAShowFile { .. })
        ));

        let future = format!(r#"{{"format":"{SHOW_FORMAT}","version":9999}}"#);
        assert!(matches!(
            Show::from_json(&future),
            Err(Error::ShowVersion { .. })
        ));
    }

    #[test]
    fn extension_is_added_once() {
        assert_eq!(
            Show::with_extension("shows/act1"),
            PathBuf::from("shows/act1.quego")
        );
        assert_eq!(
            Show::with_extension("shows/act1.quego"),
            PathBuf::from("shows/act1.quego")
        );
        assert_eq!(
            Show::with_extension("shows/act1.QUEGO"),
            PathBuf::from("shows/act1.QUEGO")
        );
    }

    #[test]
    fn fade_curves_hit_their_endpoints() {
        for curve in FadeCurve::ALL {
            assert_eq!(curve.gain_at(0.0, 1.0, 0.0), 0.0, "{curve:?} at t=0");
            assert_eq!(curve.gain_at(0.0, 1.0, 1.0), 1.0, "{curve:?} at t=1");
            assert_eq!(curve.gain_at(1.0, 0.0, 1.0), 0.0, "{curve:?} down at t=1");
            // Monotonic in between.
            let mut previous = 0.0;
            for step in 0..=20 {
                let g = curve.gain_at(0.0, 1.0, step as f32 / 20.0);
                assert!(g >= previous - 1e-6, "{curve:?} not monotonic at {step}");
                previous = g;
            }
        }
    }

    #[test]
    fn equal_power_fades_sum_to_constant_power() {
        for step in 0..=10 {
            let t = step as f32 / 10.0;
            let up = FadeCurve::EqualPower.gain_at(0.0, 1.0, t);
            let down = FadeCurve::EqualPower.gain_at(1.0, 0.0, t);
            let power = up * up + down * down;
            assert!((power - 1.0).abs() < 1e-5, "power {power} at t={t}");
        }
    }

    #[test]
    fn default_routing_covers_common_rigs() {
        let routing = Routing::default();

        // Mono into a stereo rig reaches both outputs.
        let mono = routing.matrix(1, 2);
        assert_eq!(mono, vec![1.0, 1.0]);

        // Stereo into stereo is channel-for-channel.
        let stereo = routing.matrix(2, 2);
        assert_eq!(stereo, vec![1.0, 0.0, 0.0, 1.0]);

        // Stereo folded into a single output is averaged, so it cannot clip.
        let fold = routing.matrix(2, 1);
        assert_eq!(fold, vec![0.5, 0.5]);

        // Stereo into an eight-output card lands on the first pair only.
        let wide = routing.matrix(2, 8);
        assert_eq!(wide[0], 1.0);
        assert_eq!(wide[8 + 1], 1.0);
        assert_eq!(wide.iter().filter(|g| **g > 0.0).count(), 2);
    }

    #[test]
    fn explicit_routing_places_channels() {
        let mut routing = Routing::default();
        routing.set(0, 4, 0.0);
        routing.set(1, 5, -6.0);
        let matrix = routing.matrix(2, 8);
        assert_eq!(matrix[4], 1.0);
        assert!((matrix[8 + 5] - db_to_gain(-6.0)).abs() < 1e-6);
        assert_eq!(matrix.iter().filter(|g| **g > 0.0).count(), 2);

        // Out-of-range destinations are dropped rather than panicking.
        routing.set(0, 99, 0.0);
        let narrow = routing.matrix(2, 2);
        assert!(narrow.iter().all(|g| *g == 0.0));
    }

    #[test]
    fn summing_to_mono_puts_a_stereo_file_on_one_output() {
        // The spatial case: a stereo recording aimed at output 6 alone.
        let routing = Routing::mono_to([5]);
        assert!(routing.mono);
        assert_eq!(routing.source_channels(2), 1, "one row to patch, not two");

        let matrix = routing.matrix(2, 8);
        assert_eq!(
            matrix.len(),
            2 * 8,
            "one row per file channel, as the mixer needs"
        );

        // Both file channels feed output 6, each at half, so the sum is unity.
        assert!((matrix[5] - 0.5).abs() < 1e-6, "left into output 6");
        assert!((matrix[8 + 5] - 0.5).abs() < 1e-6, "right into output 6");
        // And nothing reaches anywhere else.
        for (index, gain) in matrix.iter().enumerate() {
            if index != 5 && index != 8 + 5 {
                assert_eq!(*gain, 0.0, "index {index} should be silent");
            }
        }
    }

    #[test]
    fn a_mono_sum_holds_its_level_and_cannot_clip() {
        // Identical content in both channels is the common case for a "stereo" file that is
        // really mono. Summing must not make it louder.
        let matrix = Routing::mono_to([0]).matrix(2, 2);
        let contribution: f32 = matrix[0] + matrix[2];
        assert!(
            (contribution - 1.0).abs() < 1e-6,
            "correlated content should keep unity level, got {contribution}"
        );

        // Even a six-channel file cannot exceed unity.
        let matrix = Routing::mono_to([0]).matrix(6, 2);
        let total: f32 = (0..6).map(|src| matrix[src * 2]).sum();
        assert!((total - 1.0).abs() < 1e-6, "six channels summed to {total}");
    }

    #[test]
    fn a_mono_sum_can_go_to_several_outputs() {
        let routing = Routing::mono_to([2, 3, 6]);
        let matrix = routing.matrix(2, 8);
        for dest in [2, 3, 6] {
            assert!((matrix[dest] - 0.5).abs() < 1e-6, "output {dest}");
            assert!((matrix[8 + dest] - 0.5).abs() < 1e-6, "output {dest}");
        }
        assert_eq!(matrix.iter().filter(|g| **g > 0.0).count(), 6);
    }

    #[test]
    fn mono_with_a_gain_trim_scales_the_sum() {
        let mut routing = Routing {
            mono: true,
            ..Default::default()
        };
        routing.set(0, 4, -6.0);
        let matrix = routing.matrix(2, 8);
        let sum = matrix[4] + matrix[8 + 4];
        assert!(
            (sum - db_to_gain(-6.0)).abs() < 1e-5,
            "the mono sum should land at -6 dB, got {sum}"
        );
    }

    #[test]
    fn mono_defaults_to_the_first_pair_like_a_mono_file() {
        let routing = Routing {
            mono: true,
            ..Default::default()
        };
        assert!(
            !routing.is_default(),
            "summing to mono is not the default patch"
        );

        // With no explicit destinations, behave like a mono file on a stereo rig.
        let matrix = routing.matrix(2, 2);
        assert!((matrix[0] - 0.5).abs() < 1e-6);
        assert!((matrix[1] - 0.5).abs() < 1e-6);
        assert!((matrix[2] - 0.5).abs() < 1e-6);
        assert!((matrix[3] - 0.5).abs() < 1e-6);

        // On a one-output device it lands on that output at unity.
        let matrix = routing.matrix(2, 1);
        assert!((matrix[0] + matrix[1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn mono_on_an_already_mono_file_is_a_no_op_in_level() {
        let matrix = Routing::mono_to([3]).matrix(1, 4);
        assert_eq!(matrix.len(), 4);
        assert!(
            (matrix[3] - 1.0).abs() < 1e-6,
            "no attenuation for one channel"
        );
    }

    #[test]
    fn mono_routing_survives_a_json_round_trip() {
        let mut show = Show::new();
        let mut cue = Cue::audio("crowd.wav");
        cue.audio_params_mut().unwrap().routing = Routing::mono_to([4, 5]);
        show.push_cue(cue);

        let parsed = Show::from_json(&show.to_json().unwrap()).unwrap();
        let routing = &parsed.cues[0].audio_params().unwrap().routing;
        assert!(routing.mono);
        assert_eq!(routing.gain_db(0, 4), Some(0.0));
        assert_eq!(routing.gain_db(0, 5), Some(0.0));

        // And a file written before mono existed still loads, with mono off.
        let older = r#"{"format":"quego-show","version":1,"cues":[
            {"kind":"audio","path":"x.wav","routing":{"points":[{"source":0,"dest":1}]}}]}"#;
        let parsed = Show::from_json(older).unwrap();
        assert!(!parsed.cues[0].audio_params().unwrap().routing.mono);
    }

    #[test]
    fn paths_resolve_relative_to_the_show() {
        let show = Path::new("/srv/shows/act1.quego");
        assert_eq!(
            Show::resolve_path(Some(show), Path::new("audio/rain.wav")),
            PathBuf::from("/srv/shows/audio/rain.wav")
        );
        assert_eq!(
            Show::resolve_path(Some(show), Path::new("/tmp/rain.wav")),
            PathBuf::from("/tmp/rain.wav")
        );
        assert_eq!(
            Show::relativize_path(Some(show), Path::new("/srv/shows/audio/rain.wav")),
            PathBuf::from("audio/rain.wav")
        );
        assert_eq!(
            Show::relativize_path(Some(show), Path::new("/elsewhere/rain.wav")),
            PathBuf::from("/elsewhere/rain.wav")
        );
    }
}
