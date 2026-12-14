//! The session controller: one object a frontend drives to run a show.
//!
//! It owns the show document, the decoded clip cache, the playhead and the audio engine,
//! and it is the only thing a user interface needs to talk to.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::audio::clip::AudioClip;
use crate::audio::decode::{load_clip, supported_extensions};
use crate::audio::loader::{ClipLoader, LoadedFile};
use crate::audio::render::{MAX_VOICES, Retired};
use crate::backend::{AudioBackend, StreamInfo, StreamRequest};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::protocol::{EngineCommand, EngineStatus, PlaybackId, VoiceStatus};
use crate::show::{ContinueMode, ControlAction, ControlCue, Cue, CueId, FadeSpec, LoopMode, Show};
use crate::units::{MAX_FADER_DB, MIN_FADER_DB, db_to_gain};

/// How many notices to keep for display.
const NOTICE_HISTORY: usize = 200;

/// Severity of a message meant for the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    /// Something happened that is worth knowing about.
    Info,
    /// Something is not right but the show can continue.
    Warning,
    /// Something failed.
    Error,
}

/// A message for the operator, e.g. a cue that could not be loaded.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    /// Severity.
    pub level: NoticeLevel,
    /// What to show.
    pub text: String,
}

/// One playing instance of a cue, joined with its live status.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivePlayback {
    /// Identity of this playback.
    pub playback_id: PlaybackId,
    /// The cue that produced it.
    pub cue_id: CueId,
    /// The cue's number at the time it fired.
    pub number: String,
    /// The cue's name at the time it fired.
    pub name: String,
    /// Live transport state.
    pub status: VoiceStatus,
}

/// Bookkeeping for a playback the controller started.
#[derive(Debug, Clone)]
struct Playback {
    playback_id: PlaybackId,
    cue_id: CueId,
    number: String,
    name: String,
    /// Whether the engine has ever reported this playback. Until it has, its absence from
    /// a status snapshot means "not started yet", not "finished".
    seen: bool,
}

/// A queued follow-on triggered by a cue's continue mode.
#[derive(Debug, Clone)]
struct PendingFollow {
    /// Cue to fire when the trigger comes due.
    cue_id: CueId,
    /// Wait after the trigger before firing, in frames.
    post_wait_frames: u64,
    /// For auto-follow: the playback whose end starts the wait.
    waiting_on: Option<PlaybackId>,
    /// Frame at which to fire, once known.
    due_frame: Option<u64>,
}

/// A control cue waiting out its pre-wait before it acts.
#[derive(Debug)]
struct PendingControl {
    /// The control cue itself, re-read when it comes due so edits in between are honoured.
    cue_id: CueId,
    /// Frame at which to act.
    due_frame: u64,
    /// Depth this control cue was fired at, carried through so a delayed chain is still
    /// caught by the recursion guard.
    depth: usize,
}

/// How many control cues may fire one another before the chain is cut.
///
/// A show with a genuine eight-deep chain does not exist; a show where cue A starts cue B
/// which starts cue A does, and it must not lock up the control thread.
const MAX_CONTROL_DEPTH: usize = 8;

/// What a normalisation pass aims for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NormalizeTarget {
    /// Put the loudest sample of the played region at this level, in dBFS.
    ///
    /// Predictable and lossless-sounding, but two cues normalised to the same peak can still
    /// differ wildly in perceived loudness.
    Peak(f32),
    /// Put the average level of the played region at this level, in dBFS RMS.
    ///
    /// Much closer to matching what the ear hears, which is what makes a stack of cues sit
    /// together. The gain is held back if it would push peaks above
    /// [`PEAK_CEILING_DB`](crate::units::PEAK_CEILING_DB), so this never clips.
    Rms(f32),
}

impl NormalizeTarget {
    /// Peak normalisation at the usual target.
    pub fn peak() -> Self {
        Self::Peak(crate::units::DEFAULT_PEAK_TARGET_DB)
    }

    /// Loudness normalisation at the usual target.
    pub fn loudness() -> Self {
        Self::Rms(crate::units::DEFAULT_RMS_TARGET_DB)
    }

    /// Short label for menus.
    pub fn label(self) -> &'static str {
        match self {
            NormalizeTarget::Peak(_) => "Peak",
            NormalizeTarget::Rms(_) => "Loudness (RMS)",
        }
    }

    /// The target level in dBFS.
    pub fn level_db(self) -> f32 {
        match self {
            NormalizeTarget::Peak(db) | NormalizeTarget::Rms(db) => db,
        }
    }
}

/// What normalising one cue did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizeOutcome {
    /// The cue's gain before.
    pub previous_gain_db: f32,
    /// The cue's gain after.
    pub gain_db: f32,
    /// What was measured over the played region.
    pub measured: crate::audio::clip::LevelMeasurement,
    /// True when the gain was held back to keep peaks under the ceiling.
    pub limited_by_peak: bool,
    /// True when the gain was clipped by the fader's range rather than the audio.
    pub limited_by_fader: bool,
}

impl NormalizeOutcome {
    /// How much the level moved, in decibels.
    pub fn change_db(&self) -> f32 {
        self.gain_db - self.previous_gain_db
    }
}

/// Owns a show and the engine that plays it.
pub struct Controller {
    show: Show,
    show_path: Option<PathBuf>,
    dirty: bool,
    engine: Option<Engine>,
    /// Decoded audio, keyed by resolved path, shared with the audio thread.
    clips: HashMap<PathBuf, Arc<AudioClip>>,
    /// Decodes cue audio away from the thread driving the controller.
    loader: ClipLoader,
    /// Files handed to the loader that have not come back yet.
    loading: HashSet<PathBuf>,
    /// Why a cue's audio could not be loaded.
    load_errors: HashMap<CueId, String>,
    playhead: usize,
    playbacks: Vec<Playback>,
    pending: Vec<PendingFollow>,
    /// Control cues waiting out a pre-wait.
    pending_controls: Vec<PendingControl>,
    next_playback_id: u64,
    status: EngineStatus,
    notices: Vec<Notice>,
}

impl Default for Controller {
    fn default() -> Self {
        Self::new()
    }
}

impl Controller {
    /// A controller holding an empty show and no engine.
    pub fn new() -> Self {
        Self::with_show(Show::new(), None)
    }

    /// A controller holding `show`, optionally with the path it came from.
    pub fn with_show(show: Show, path: Option<PathBuf>) -> Self {
        Self {
            show,
            show_path: path,
            dirty: false,
            engine: None,
            clips: HashMap::new(),
            loader: ClipLoader::new(),
            loading: HashSet::new(),
            load_errors: HashMap::new(),
            playhead: 0,
            playbacks: Vec::new(),
            pending: Vec::new(),
            pending_controls: Vec::new(),
            next_playback_id: 1,
            status: EngineStatus::default(),
            notices: Vec::new(),
        }
    }

    /// Open a show file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let show = Show::load(path)?;
        Ok(Self::with_show(show, Some(path.to_path_buf())))
    }

    // -- document ---------------------------------------------------------------------

    /// The show document.
    pub fn show(&self) -> &Show {
        &self.show
    }

    /// The show document, for editing. Marks the session dirty.
    pub fn show_mut(&mut self) -> &mut Show {
        self.dirty = true;
        &mut self.show
    }

    /// Path the show was loaded from or last saved to.
    pub fn show_path(&self) -> Option<&Path> {
        self.show_path.as_deref()
    }

    /// True when there are unsaved changes.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// A short label for the window or status bar.
    pub fn display_title(&self) -> String {
        let name = self
            .show_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                if self.show.title.trim().is_empty() {
                    "Untitled show".to_string()
                } else {
                    self.show.title.clone()
                }
            });
        if self.dirty {
            format!("{name} •")
        } else {
            name
        }
    }

    /// Replace the session with an empty show.
    pub fn new_show(&mut self) {
        self.load_show(Show::new(), None);
    }

    /// Replace the session with `show`.
    pub fn load_show(&mut self, show: Show, path: Option<PathBuf>) {
        self.stop_all(FadeSpec::instant());
        self.show = show;
        self.show_path = path;
        self.dirty = false;
        self.clips.clear();
        // Whatever the last show was still decoding is of no use to this one.
        self.loader.cancel_all();
        self.loading.clear();
        self.load_errors.clear();
        self.playhead = 0;
        self.apply_master_gain();
    }

    /// Open a show from disk into this session.
    pub fn open_show(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let show = Show::load(path)?;
        self.load_show(show, Some(path.to_path_buf()));
        self.notify(NoticeLevel::Info, format!("Opened {}", path.display()));
        Ok(())
    }

    /// Save to the current path.
    pub fn save(&mut self) -> Result<()> {
        let Some(path) = self.show_path.clone() else {
            return Err(Error::Io {
                path: PathBuf::new(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "this show has never been saved; choose a filename first",
                ),
            });
        };
        self.save_as(path)
    }

    /// Save to `path`, appending the `.quego` extension if it is missing.
    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let path = Show::with_extension(path);
        // Store media paths relative to wherever the show is landing, so a show folder stays
        // portable and "Save as" elsewhere does not quietly repoint the cues.
        self.show.rebase_paths(self.show_path.as_deref(), &path);
        self.show.save(&path)?;
        self.show_path = Some(path.clone());
        self.dirty = false;
        self.notify(NoticeLevel::Info, format!("Saved {}", path.display()));
        Ok(())
    }

    /// The audio file extensions a cue can be built from, for file dialogs.
    ///
    /// Only a hint for the picker: the decoder sniffs the file's contents, so a file whose
    /// suffix is missing or wrong still loads.
    pub fn audio_extensions() -> &'static [&'static str] {
        supported_extensions()
    }

    // -- cues -------------------------------------------------------------------------

    /// The cue list.
    pub fn cues(&self) -> &[Cue] {
        &self.show.cues
    }

    /// Look up a cue.
    pub fn cue(&self, id: CueId) -> Option<&Cue> {
        self.show.cue(id)
    }

    /// Add a cue to the end of the list.
    pub fn add_cue(&mut self, cue: Cue) -> CueId {
        self.dirty = true;
        let id = self.show.push_cue(cue);
        self.start_loading_audio(id);
        id
    }

    /// Add an audio cue for `path`, storing the path relative to the show when possible so
    /// that the show folder stays portable.
    pub fn add_audio_cue(&mut self, path: impl AsRef<Path>) -> CueId {
        let stored = Show::relativize_path(self.show_path.as_deref(), path.as_ref());
        self.add_cue(Cue::audio(stored))
    }

    /// Point an audio cue at another file, or at the same file after it changed on disk, and
    /// load it afresh.
    ///
    /// Everything set on the cue stays, its trim points included. Its name follows the file
    /// only while it is still the name the old file gave it; a name the operator typed is
    /// kept. Returns false for a cue that is not an audio cue.
    pub fn replace_audio_file(&mut self, id: CueId, path: impl AsRef<Path>) -> bool {
        let stored = Show::relativize_path(self.show_path.as_deref(), path.as_ref());
        let Some(index) = self.show.index_of(id) else {
            return false;
        };
        let cue = &mut self.show.cues[index];
        let Some(old_path) = cue.path().map(Path::to_path_buf) else {
            return false;
        };
        let file_name = |path: &Path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        };
        if file_name(&old_path).is_some_and(|old| cue.name == old)
            && let Some(new) = file_name(&stored)
        {
            cue.name = new;
        }
        if let Some(audio) = cue.audio_params_mut() {
            audio.path = stored;
        }
        self.dirty = true;

        // The file is read again even when the path has not changed: then it is the file
        // itself that changed, and the decoded copy is out of date for every cue using it.
        if let Some(resolved) = self.resolved_path(id) {
            self.clips.remove(&resolved);
            for user in self.cues_using(&resolved) {
                self.load_errors.remove(&user);
            }
        }
        self.start_loading_audio(id);
        self.prune_clips();
        true
    }

    /// Insert a cue at `index`.
    pub fn insert_cue(&mut self, index: usize, cue: Cue) -> CueId {
        self.dirty = true;
        let id = self.show.insert_cue(index, cue);
        self.start_loading_audio(id);
        id
    }

    /// Duplicate a cue, placing the copy directly after the original.
    pub fn duplicate_cue(&mut self, id: CueId) -> Option<CueId> {
        let index = self.show.index_of(id)?;
        let mut copy = self.show.cues[index].clone();
        copy.id = CueId::new();
        copy.number = String::new();
        Some(self.insert_cue(index + 1, copy))
    }

    /// A copy of a cue, to paste later into this show or another one.
    ///
    /// Its audio path is made absolute, because the show it is pasted into may be saved in a
    /// different folder.
    pub fn copy_cue(&self, id: CueId) -> Option<Cue> {
        let mut copy = self.show.cue(id)?.clone();
        if let Some(path) = self.resolved_path(id)
            && let Some(audio) = copy.audio_params_mut()
        {
            audio.path = path;
        }
        Some(copy)
    }

    /// Insert a cue from [`Controller::copy_cue`] at `index`.
    ///
    /// The cue keeps its identity when nothing in the show has it any more, so cutting and
    /// pasting moves a cue without breaking the control cues aimed at it. It keeps its number
    /// unless another cue has taken it. A paste whose original is still in the show is a new
    /// cue with the next free number, like a duplicate.
    pub fn paste_cue(&mut self, index: usize, mut cue: Cue) -> CueId {
        if self.show.cue(cue.id).is_some() {
            cue.id = CueId::new();
        }
        if self
            .show
            .cues
            .iter()
            .any(|other| other.number == cue.number)
        {
            cue.number = String::new();
        }
        if let Some(audio) = cue.audio_params_mut() {
            audio.path = Show::relativize_path(self.show_path.as_deref(), &audio.path);
        }
        self.insert_cue(index.min(self.show.cues.len()), cue)
    }

    /// Remove a cue, stopping anything it is currently playing.
    pub fn remove_cue(&mut self, id: CueId) -> Option<Cue> {
        self.stop_cue(id, FadeSpec::instant());
        self.dirty = true;
        self.load_errors.remove(&id);
        self.pending.retain(|p| p.cue_id != id);
        self.pending_controls.retain(|p| p.cue_id != id);
        let removed = self.show.remove_cue(id);
        self.playhead = self.playhead.min(self.show.cues.len());
        removed
    }

    /// Move a cue within the list.
    pub fn move_cue(&mut self, from: usize, to: usize) -> bool {
        let moved = self.show.move_cue(from, to);
        if moved {
            self.dirty = true;
        }
        moved
    }

    /// Edit a cue in place. The closure's return value is passed through.
    ///
    /// Marks the session dirty and refreshes the cue's audio if its file changed.
    pub fn edit_cue<T>(&mut self, id: CueId, edit: impl FnOnce(&mut Cue) -> T) -> Option<T> {
        let index = self.show.index_of(id)?;
        let previous_path = self.show.cues[index].path().map(|p| p.to_path_buf());
        let result = edit(&mut self.show.cues[index]);
        self.dirty = true;

        let current_path = self.show.cues[index].path().map(|p| p.to_path_buf());
        if previous_path != current_path {
            self.load_errors.remove(&id);
            self.start_loading_audio(id);
        }
        Some(result)
    }

    /// Set a cue's gain, and push the change to anything it is already playing so that the
    /// operator hears the fader move.
    pub fn set_cue_gain_db(&mut self, id: CueId, gain_db: f32) {
        self.edit_cue(id, |cue| {
            if let Some(audio) = cue.audio_params_mut() {
                audio.gain_db = gain_db;
            }
        });
        let gain = db_to_gain(gain_db);
        for playback in self
            .playbacks
            .iter()
            .filter(|p| p.cue_id == id)
            .map(|p| p.playback_id)
            .collect::<Vec<_>>()
        {
            self.send(EngineCommand::SetGain {
                id: playback,
                gain,
                fade: FadeSpec::instant(),
            });
        }
    }

    /// Why a cue's audio failed to load, if it did.
    pub fn cue_error(&self, id: CueId) -> Option<&str> {
        self.load_errors.get(&id).map(String::as_str)
    }

    /// True when a cue cannot do its job: its audio failed to load, or it is a control cue
    /// aimed at a cue that no longer exists.
    pub fn is_cue_broken(&self, id: CueId) -> bool {
        self.cue_error(id).is_some()
            || self
                .cue(id)
                .is_some_and(|cue| self.show.has_missing_target(cue))
    }

    /// The fade a cue's playbacks stop with: its own fade-out, or instant for a control cue.
    pub fn cue_fade_out(&self, id: CueId) -> FadeSpec {
        self.cue(id)
            .and_then(|cue| cue.audio_params())
            .map(|audio| audio.fade_out)
            .unwrap_or_else(FadeSpec::instant)
    }

    /// The decoded audio for a cue, if it is loaded. Frontends use this to draw waveforms.
    pub fn cue_clip(&self, id: CueId) -> Option<&Arc<AudioClip>> {
        let path = self.resolved_path(id)?;
        self.clips.get(&path)
    }

    /// True while a cue's audio is being decoded in the background.
    pub fn is_audio_loading(&self, id: CueId) -> bool {
        self.resolved_path(id)
            .is_some_and(|path| self.loading.contains(&path))
    }

    /// Length of a cue's file in seconds, if its audio is loaded.
    pub fn cue_file_duration(&self, id: CueId) -> Option<f64> {
        self.cue_clip(id).map(|clip| clip.duration())
    }

    /// Length of a cue's trimmed region in seconds, if its audio is loaded.
    pub fn cue_duration(&self, id: CueId) -> Option<f64> {
        let clip = self.cue_clip(id)?;
        let audio = self.show.cue(id)?.audio_params()?;
        Some(audio.trimmed_duration(clip.duration()))
    }

    /// Resolve a cue's path against the show's directory.
    pub fn resolved_path(&self, id: CueId) -> Option<PathBuf> {
        let cue = self.show.cue(id)?;
        let path = cue.path()?;
        Some(Show::resolve_path(self.show_path.as_deref(), path))
    }

    // -- levels and normalisation -----------------------------------------------------

    /// The frame range a cue actually plays, given its trim points.
    fn cue_frame_range(&self, id: CueId) -> Option<(usize, usize)> {
        let clip = self.cue_clip(id)?;
        let audio = self.show.cue(id)?.audio_params()?;
        let start = clip.frame_at(audio.start);
        let end = match audio.end {
            Some(end) => clip.frame_at(end),
            None => clip.frames,
        };
        Some((start, end.max(start)))
    }

    /// Measure the level of the region a cue plays, ignoring its gain.
    ///
    /// Frontends show this next to the fader so that a normalised waveform cannot mislead
    /// anyone about how loud the file really is.
    pub fn cue_levels(&self, id: CueId) -> Option<crate::audio::clip::LevelMeasurement> {
        let clip = self.cue_clip(id)?;
        let (start, end) = self.cue_frame_range(id)?;
        Some(clip.measure(start, end))
    }

    /// What gain a cue would need to hit `target`, without applying it.
    ///
    /// Returns `None` when the cue's audio is missing or its played region is silent.
    pub fn normalize_preview(
        &self,
        id: CueId,
        target: NormalizeTarget,
    ) -> Option<NormalizeOutcome> {
        let measured = self.cue_levels(id)?;
        if measured.is_silent() {
            return None;
        }
        let previous_gain_db = self.show.cue(id)?.audio_params()?.gain_db;

        // How much headroom there is before the loudest sample reaches the ceiling.
        let peak_headroom_db = crate::units::PEAK_CEILING_DB - measured.peak_db();

        let (wanted_db, limited_by_peak) = match target {
            NormalizeTarget::Peak(target_db) => (target_db - measured.peak_db(), false),
            NormalizeTarget::Rms(target_db) => {
                let wanted = target_db - measured.rms_db();
                // Loudness matching can easily ask for more than the peaks allow. Hold the
                // gain back rather than clipping the output, and say so.
                if wanted > peak_headroom_db {
                    (peak_headroom_db, true)
                } else {
                    (wanted, false)
                }
            }
        };

        let gain_db = wanted_db.clamp(MIN_FADER_DB, MAX_FADER_DB);
        Some(NormalizeOutcome {
            previous_gain_db,
            gain_db,
            measured,
            limited_by_peak,
            limited_by_fader: (gain_db - wanted_db).abs() > 0.01,
        })
    }

    /// Normalise one cue by setting its gain, non-destructively.
    ///
    /// The audio itself is never rewritten: the change lands on the cue's fader, so it is
    /// visible, adjustable afterwards, and shared clips stay untouched.
    pub fn normalize_cue(
        &mut self,
        id: CueId,
        target: NormalizeTarget,
    ) -> Option<NormalizeOutcome> {
        let outcome = self.normalize_preview(id, target)?;
        self.set_cue_gain_db(id, outcome.gain_db);

        if outcome.limited_by_peak {
            let number = self
                .show
                .cue(id)
                .map(|cue| cue.number.clone())
                .unwrap_or_default();
            self.notify(
                NoticeLevel::Warning,
                format!(
                    "Cue {number} could not reach {:.0} dB RMS without clipping; held at \
                     {:+.1} dB",
                    target.level_db(),
                    outcome.gain_db
                ),
            );
        }
        Some(outcome)
    }

    /// Normalise every cue whose audio is loaded.
    ///
    /// This is the point of loudness normalisation: run it over a show and the cues stop
    /// jumping in level between one another.
    pub fn normalize_all(&mut self, target: NormalizeTarget) -> Vec<(CueId, NormalizeOutcome)> {
        let ids: Vec<CueId> = self.show.cues.iter().map(|cue| cue.id).collect();
        let mut outcomes = Vec::new();
        let mut skipped = 0;
        for id in ids {
            match self.normalize_cue(id, target) {
                Some(outcome) => outcomes.push((id, outcome)),
                None => skipped += 1,
            }
        }
        self.notify(
            NoticeLevel::Info,
            format!(
                "Normalised {} cue{} to {} {:.0} dB{}",
                outcomes.len(),
                if outcomes.len() == 1 { "" } else { "s" },
                target.label().to_lowercase(),
                target.level_db(),
                if skipped > 0 {
                    format!(" ({skipped} skipped: silent or not loaded)")
                } else {
                    String::new()
                }
            ),
        );
        outcomes
    }

    // -- clip cache -------------------------------------------------------------------

    /// Start decoding every cue's audio that is not loaded yet, on background threads.
    ///
    /// Returns at once. [`Controller::tick`] caches each clip as it finishes, and
    /// [`Controller::audio_files_loading`] says how many files are still to come.
    pub fn load_audio_in_background(&mut self) {
        let ids: Vec<CueId> = self.show.cues.iter().map(|cue| cue.id).collect();
        for id in ids {
            self.start_loading_audio(id);
        }
    }

    /// Number of audio files still being decoded.
    pub fn audio_files_loading(&self) -> usize {
        self.loading.len()
    }

    /// Block until every audio file being decoded has finished and been cached.
    ///
    /// For callers that need the audio before they can go on, such as tests. A user
    /// interface should leave this to [`Controller::tick`] and keep drawing.
    pub fn wait_for_audio(&mut self) {
        while !self.loading.is_empty() {
            let Some(file) = self.loader.wait_finished() else {
                break;
            };
            self.take_loaded_file(file);
        }
    }

    /// Hand a cue's file to the background decoder, unless it is decoded or on its way.
    fn start_loading_audio(&mut self, id: CueId) {
        let Some(path) = self.resolved_path(id) else {
            return;
        };
        if self.clips.contains_key(&path) || self.loading.contains(&path) {
            return;
        }
        self.loader.request(path.clone(), self.target_rate());
        self.loading.insert(path);
    }

    /// Take a file back from the background decoder.
    fn take_loaded_file(&mut self, file: LoadedFile) {
        self.loading.remove(&file.path);
        // Every cue using it may have been removed meanwhile, or a GO may have needed it
        // before it was done and decoded it itself.
        if !self.cues_using(&file.path).is_empty() && !self.clips.contains_key(&file.path) {
            let rate = self.target_rate();
            if file.rate == rate {
                let _ = self.store_decode_result(&file.path, file.result);
            } else {
                // The device changed rate while this was decoding, and the clip would play
                // at the wrong speed.
                self.loader.request(file.path.clone(), rate);
                self.loading.insert(file.path);
            }
        }
        if self.loading.is_empty() {
            self.report_loaded_audio();
        }
    }

    /// Cache a decoded clip for every cue using `path`, or mark those cues broken with the
    /// reason it would not decode.
    fn store_decode_result(&mut self, path: &Path, result: Result<AudioClip>) -> Result<()> {
        let users = self.cues_using(path);
        match result {
            Ok(clip) => {
                if clip.was_resampled() {
                    self.notify(
                        NoticeLevel::Info,
                        format!(
                            "{}: converted {} Hz to {} Hz",
                            path.display(),
                            clip.source_sample_rate,
                            clip.sample_rate
                        ),
                    );
                }
                self.clips.insert(path.to_path_buf(), Arc::new(clip));
                for id in users {
                    self.load_errors.remove(&id);
                }
                Ok(())
            }
            Err(error) => {
                let message = error.to_string();
                for id in users {
                    self.load_errors.insert(id, message.clone());
                }
                self.notify(NoticeLevel::Error, message);
                Err(error)
            }
        }
    }

    /// The cues whose audio file is `path`.
    fn cues_using(&self, path: &Path) -> Vec<CueId> {
        self.show
            .cues
            .iter()
            .filter(|cue| {
                cue.path()
                    .is_some_and(|own| Show::resolve_path(self.show_path.as_deref(), own) == path)
            })
            .map(|cue| cue.id)
            .collect()
    }

    /// Tell the operator where the show's audio stands, now the decoder has caught up.
    fn report_loaded_audio(&mut self) {
        let ready = self
            .show
            .cues
            .iter()
            .filter(|cue| self.cue_clip(cue.id).is_some())
            .count();
        if ready > 0 {
            self.notify(
                NoticeLevel::Info,
                format!(
                    "Audio ready for {ready} cue{} ({:.1} MB)",
                    if ready == 1 { "" } else { "s" },
                    self.memory_bytes() as f64 / (1024.0 * 1024.0)
                ),
            );
        }
        let failed = self.load_errors.len();
        if failed > 0 {
            self.notify(
                NoticeLevel::Warning,
                format!(
                    "{failed} cue{} could not be loaded",
                    if failed == 1 { "" } else { "s" }
                ),
            );
        }
    }

    /// Drop cached audio no cue refers to any more.
    pub fn prune_clips(&mut self) {
        let live: std::collections::HashSet<PathBuf> = self
            .show
            .cues
            .iter()
            .map(|c| c.id)
            .filter_map(|id| self.resolved_path(id))
            .collect();
        self.clips.retain(|path, _| live.contains(path));
    }

    /// Total decoded audio held in memory, in bytes.
    pub fn memory_bytes(&self) -> usize {
        self.clips.values().map(|clip| clip.memory_bytes()).sum()
    }

    /// Sample rate clips should be decoded to.
    fn target_rate(&self) -> u32 {
        match self.engine.as_ref() {
            Some(engine) => engine.sample_rate(),
            // With no engine yet, decode at 48 kHz and re-decode later if the device
            // turns out to disagree.
            None => 48_000,
        }
    }

    // -- engine -----------------------------------------------------------------------

    /// Open an audio device and start the engine, replacing any engine already running.
    ///
    /// Cached audio is re-decoded if the new device runs at a different sample rate.
    pub fn attach_engine(
        &mut self,
        backend: &dyn AudioBackend,
        request: &StreamRequest,
    ) -> Result<()> {
        // Drop the old stream before opening the new one, so exclusive devices are free.
        self.detach_engine();

        let engine = Engine::start(backend, request)?;
        let rate = engine.sample_rate();
        let info = engine.info().clone();
        self.engine = Some(engine);

        // Each clip is checked on its own: some may have been decoded while no device was
        // open, at the fallback rate, and others for an earlier device.
        let cached = self.clips.len();
        self.clips.retain(|_, clip| clip.sample_rate == rate);
        if self.clips.len() < cached {
            self.notify(
                NoticeLevel::Info,
                format!("Device runs at {rate} Hz; re-decoding cue audio"),
            );
        }
        self.load_audio_in_background();
        self.apply_master_gain();
        self.notify(NoticeLevel::Info, format!("Audio output: {info}"));
        Ok(())
    }

    /// Stop the engine and release the device.
    pub fn detach_engine(&mut self) {
        self.stop_all(FadeSpec::instant());
        self.engine = None;
        self.playbacks.clear();
        // The old snapshot describes voices that no longer exist.
        self.status = EngineStatus::default();
    }

    /// True when an engine is running.
    pub fn is_running(&self) -> bool {
        self.engine.is_some()
    }

    /// Details of the open output stream.
    pub fn stream_info(&self) -> Option<&StreamInfo> {
        self.engine.as_ref().map(|e| e.info())
    }

    /// The most recent status snapshot. Refreshed by [`Controller::tick`].
    pub fn status(&self) -> &EngineStatus {
        &self.status
    }

    /// Output channel count, or zero with no engine.
    pub fn output_channels(&self) -> u16 {
        self.engine.as_ref().map(|e| e.channels()).unwrap_or(0)
    }

    /// Engine sample rate, or zero with no engine.
    pub fn sample_rate(&self) -> u32 {
        self.engine.as_ref().map(|e| e.sample_rate()).unwrap_or(0)
    }

    /// Advance the session: refresh status, retire finished playbacks and run follow-ons.
    ///
    /// Frontends call this once per redraw.
    pub fn tick(&mut self) {
        while let Some(file) = self.loader.try_finished() {
            self.take_loaded_file(file);
        }

        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let retired = engine.collect_retired();
        self.status = engine.status();

        let mut rejected: Vec<PlaybackId> = Vec::new();
        let mut retired_ids: Vec<PlaybackId> = Vec::with_capacity(retired.len());
        for item in &retired {
            retired_ids.push(item.playback_id());
            if let Retired::Rejected(spec) = item {
                rejected.push(spec.playback_id);
            }
        }
        // Freed here, on the control thread, rather than in the audio callback.
        drop(retired);

        // Reconcile our bookkeeping against what the engine reports. A playback we have
        // never seen may simply not have started yet, so it is only retired once it has
        // appeared and vanished, or the engine has handed it back: one that starts and ends
        // between two ticks, or that never got a voice at all, is never seen.
        let mut finished: Vec<PlaybackId> = Vec::new();
        for playback in &mut self.playbacks {
            let present = self.status.voice(playback.playback_id).is_some();
            if present {
                playback.seen = true;
            } else if playback.seen || retired_ids.contains(&playback.playback_id) {
                finished.push(playback.playback_id);
            }
        }
        for id in rejected {
            if let Some(playback) = self.playbacks.iter().find(|p| p.playback_id == id) {
                let message = format!(
                    "Cue {} {} did not play: all {MAX_VOICES} voices are busy",
                    playback.number, playback.name
                );
                self.notify(NoticeLevel::Warning, message);
            }
        }
        if !finished.is_empty() {
            self.playbacks
                .retain(|p| !finished.contains(&p.playback_id));
        }

        self.run_pending_controls();
        self.run_pending(&finished);
    }

    /// Act on control cues whose pre-wait has elapsed.
    fn run_pending_controls(&mut self) {
        if self.pending_controls.is_empty() {
            return;
        }
        let now = self.status.frames_rendered;
        let due: Vec<PendingControl> = self
            .pending_controls
            .extract_if(.., |entry| entry.due_frame <= now)
            .collect();

        for entry in due {
            // Re-read the cue rather than caching its parameters: the operator may have
            // retargeted it during the wait, and the later intent is the right one.
            let Some(control) = self
                .show
                .cue(entry.cue_id)
                .and_then(|cue| cue.control_params())
                .cloned()
            else {
                continue;
            };
            self.run_control(entry.cue_id, &control, entry.depth);
        }
    }

    /// Fire follow-on cues whose triggers have come due.
    fn run_pending(&mut self, finished: &[PlaybackId]) {
        if self.pending.is_empty() {
            return;
        }
        let now = self.status.frames_rendered;

        // An auto-follow starts counting its post-wait when its cue finishes.
        for entry in &mut self.pending {
            if let Some(waiting_on) = entry.waiting_on
                && finished.contains(&waiting_on)
            {
                entry.waiting_on = None;
                entry.due_frame = Some(now + entry.post_wait_frames);
            }
        }

        // `due_frame` stays unset for as long as an auto-follow is still waiting on its cue.
        let due: Vec<CueId> = self
            .pending
            .extract_if(.., |entry| entry.due_frame.is_some_and(|f| f <= now))
            .map(|entry| entry.cue_id)
            .collect();

        for cue_id in due {
            if let Some(index) = self.show.index_of(cue_id) {
                // Follow the chain: the playhead tracks where the show has got to.
                self.playhead = index + 1;
                if let Err(error) = self.fire(cue_id) {
                    self.notify(NoticeLevel::Error, error.to_string());
                }
            }
        }
    }

    /// Send a command, turning a failure into a notice rather than a panic.
    fn send(&mut self, command: EngineCommand) {
        let result = match self.engine.as_ref() {
            Some(engine) => engine.send(command),
            None => Err(Error::EngineNotRunning),
        };
        if let Err(error) = result {
            self.notify(NoticeLevel::Error, error.to_string());
        }
    }

    // -- playhead ---------------------------------------------------------------------

    /// Index of the cue the playhead is on.
    ///
    /// Equals the cue count when the show has been played to the end, which is what stops
    /// a stray extra GO from re-firing the last cue.
    pub fn playhead(&self) -> usize {
        self.playhead.min(self.show.cues.len())
    }

    /// The cue the playhead is on, or `None` when it has run past the last cue.
    pub fn playhead_cue(&self) -> Option<&Cue> {
        self.show.cues.get(self.playhead())
    }

    /// True when the playhead has passed the last cue and GO has nothing left to fire.
    pub fn is_at_end(&self) -> bool {
        self.playhead() >= self.show.cues.len()
    }

    /// Move the playhead to `index`.
    pub fn set_playhead(&mut self, index: usize) {
        self.playhead = index.min(self.show.cues.len());
    }

    /// Move the playhead to a cue.
    pub fn set_playhead_to(&mut self, id: CueId) {
        if let Some(index) = self.show.index_of(id) {
            self.playhead = index;
        }
    }

    /// Move the playhead back to the first cue.
    pub fn rewind(&mut self) {
        self.playhead = 0;
    }

    /// Move the playhead down one cue.
    pub fn playhead_next(&mut self) {
        self.playhead = (self.playhead() + 1).min(self.show.cues.len());
    }

    /// Move the playhead up one cue.
    pub fn playhead_previous(&mut self) {
        self.playhead = self.playhead.saturating_sub(1);
    }

    // -- transport --------------------------------------------------------------------

    /// Fire the cue at the playhead and advance to the next one.
    ///
    /// Disarmed cues are skipped, so GO always lands on something playable. GO never wraps:
    /// running off the end is reported so that a stray press cannot restart the show.
    pub fn go(&mut self) -> Result<Option<PlaybackId>> {
        let start = self.playhead();
        // Reaching the end is the ordinary way a show finishes, so say so plainly and point
        // at the way out; "nothing is armed" is a different problem with a different fix.
        let at_end = self.is_at_end();
        let index = self.show.cues[start..]
            .iter()
            .position(|cue| cue.armed)
            .map(|offset| start + offset)
            .ok_or_else(|| {
                Error::NothingToGo(if at_end {
                    "the playhead is past the last cue; rewind to play the show again".to_string()
                } else {
                    "no armed cue at or after the playhead".to_string()
                })
            })?;

        let cue_id = self.show.cues[index].id;
        self.playhead = index + 1;
        self.fire(cue_id)
    }

    /// Fire a specific cue, regardless of the playhead.
    ///
    /// Returns the new playback for an audio cue. Control cues act on other cues and produce
    /// no sound of their own, so they return `Ok(None)`.
    pub fn fire(&mut self, id: CueId) -> Result<Option<PlaybackId>> {
        self.fire_at_depth(id, 0)
    }

    /// Fire `id`, tracking how deep a chain of control cues has already gone.
    fn fire_at_depth(&mut self, id: CueId, depth: usize) -> Result<Option<PlaybackId>> {
        let cue = self.show.cue(id).ok_or(Error::UnknownCue(id))?;
        let number = cue.number.clone();
        let name = cue.display_name();

        if !cue.armed {
            return Err(Error::CueNotPlayable {
                number,
                message: "cue is disarmed".to_string(),
            });
        }

        let not_playable = |message: String| Error::CueNotPlayable {
            number: number.clone(),
            message,
        };
        let continue_mode = cue.continue_mode;
        let pre_wait = cue.pre_wait.max(0.0);
        let post_wait = cue.post_wait.max(0.0);

        // Control cues never reach the engine, so they are handled before anything asks
        // about sample rates or audio files.
        if let Some(control) = cue.control_params() {
            let control = control.clone();
            return self
                .fire_control(id, control, continue_mode, pre_wait, post_wait, depth)
                .map(|()| None);
        }

        let audio = cue
            .audio_params()
            .ok_or_else(|| not_playable("cue has no audio".to_string()))?
            .clone();

        let rate = self.sample_rate();
        if rate == 0 {
            return Err(Error::EngineNotRunning);
        }
        let dest_channels = self.output_channels() as usize;

        // A cue fired before the background decoder has got to it is decoded here and now.
        // That holds up the caller for as long as the decode takes, which is why audio is
        // loaded as soon as a cue is added or a show is opened.
        let path = self
            .resolved_path(id)
            .ok_or_else(|| not_playable("cue has no file".to_string()))?;
        if !self.clips.contains_key(&path) {
            let decoded = load_clip(&path, rate);
            self.store_decode_result(&path, decoded)?;
        }
        let clip = Arc::clone(
            self.clips
                .get(&path)
                .ok_or_else(|| not_playable("audio is not loaded".to_string()))?,
        );

        let (start_frame, end_frame) = self
            .cue_frame_range(id)
            .ok_or_else(|| not_playable("audio is not loaded".to_string()))?;
        if start_frame >= end_frame {
            return Err(not_playable(
                "the start point is at or after the end point".to_string(),
            ));
        }

        let playback_id = PlaybackId(self.next_playback_id);
        self.next_playback_id += 1;

        let spec = crate::protocol::VoiceSpec {
            playback_id,
            matrix: audio.routing.matrix(clip.channels as usize, dest_channels),
            clip,
            gain: db_to_gain(audio.gain_db),
            fade_in: audio.fade_in,
            fade_out: audio.fade_out,
            fade_out_at_end: audio.fade_out_at_end,
            start_frame,
            end_frame,
            loop_mode: audio.loop_mode,
            pre_wait_frames: (pre_wait * rate as f64).round() as u64,
        };

        self.send(EngineCommand::Start(Box::new(spec)));
        self.playbacks.push(Playback {
            playback_id,
            cue_id: id,
            number,
            name,
            seen: false,
        });

        self.schedule_follow(id, continue_mode, Some(playback_id), post_wait, rate);
        Ok(Some(playback_id))
    }

    /// Run a control cue: act on its target, then follow on like any other cue.
    ///
    /// A pre-wait defers the action but not the follow-on, matching an audio cue, where the
    /// follow is scheduled from the moment the cue is triggered rather than from the moment
    /// sound starts.
    fn fire_control(
        &mut self,
        id: CueId,
        control: ControlCue,
        continue_mode: ContinueMode,
        pre_wait: f64,
        post_wait: f64,
        depth: usize,
    ) -> Result<()> {
        let rate = self.sample_rate();

        if pre_wait > 0.0 && rate > 0 {
            let due = self.status.frames_rendered + (pre_wait * rate as f64).round() as u64;
            self.pending_controls.push(PendingControl {
                cue_id: id,
                due_frame: due,
                depth,
            });
        } else {
            self.run_control(id, &control, depth);
        }

        self.schedule_follow(id, continue_mode, None, post_wait, rate);
        Ok(())
    }

    /// Apply a control cue's action to its target.
    fn run_control(&mut self, id: CueId, control: &ControlCue, depth: usize) {
        // A control cue that starts another control cue could otherwise chase its own tail
        // and wedge the control thread mid-show.
        if depth >= MAX_CONTROL_DEPTH {
            self.notify(
                NoticeLevel::Error,
                "control cues are nested too deeply; stopping the chain".to_string(),
            );
            return;
        }

        match control.target {
            // No target means everything, which only makes sense for the actions that can
            // apply to the whole rig at once.
            None => match control.action {
                ControlAction::Stop => self.stop_all(control.fade),
                ControlAction::Pause => {
                    for playback in self.active_playback_ids() {
                        self.pause_playback(playback);
                    }
                }
                ControlAction::Resume => {
                    for playback in self.active_playback_ids() {
                        self.resume_playback(playback);
                    }
                }
                ControlAction::TogglePause => {
                    for playback in self.active_playback_ids() {
                        self.toggle_pause(playback);
                    }
                }
                ControlAction::Start => self.notify(
                    NoticeLevel::Warning,
                    "a Start control cue needs a target cue".to_string(),
                ),
            },
            Some(target) => {
                if self.show.cue(target).is_none() {
                    self.notify(
                        NoticeLevel::Error,
                        "control cue points at a cue that no longer exists".to_string(),
                    );
                    return;
                }
                if target == id {
                    self.notify(
                        NoticeLevel::Warning,
                        "control cue points at itself; ignoring".to_string(),
                    );
                    return;
                }
                match control.action {
                    ControlAction::Stop => self.stop_cue(target, control.fade),
                    ControlAction::Start => {
                        if let Err(error) = self.fire_at_depth(target, depth + 1) {
                            self.notify(NoticeLevel::Warning, error.to_string());
                        }
                    }
                    ControlAction::Pause => {
                        for playback in self.playbacks_of(target) {
                            self.pause_playback(playback);
                        }
                    }
                    ControlAction::Resume => {
                        for playback in self.playbacks_of(target) {
                            self.resume_playback(playback);
                        }
                    }
                    ControlAction::TogglePause => {
                        for playback in self.playbacks_of(target) {
                            self.toggle_pause(playback);
                        }
                    }
                }
            }
        }
    }

    /// Playback ids currently running for `cue`.
    fn playbacks_of(&self, cue: CueId) -> Vec<PlaybackId> {
        self.active_playbacks()
            .into_iter()
            .filter(|playback| playback.cue_id == cue)
            .map(|playback| playback.playback_id)
            .collect()
    }

    /// Every playback currently running.
    fn active_playback_ids(&self) -> Vec<PlaybackId> {
        self.active_playbacks()
            .into_iter()
            .map(|playback| playback.playback_id)
            .collect()
    }

    /// Queue the follow-on for a cue that has just fired.
    ///
    /// `playback` is what an auto-follow waits on. A control cue has none: it finishes the
    /// instant it runs, so for it "follow when it ends" and "continue straight away" mean the
    /// same thing.
    fn schedule_follow(
        &mut self,
        cue_id: CueId,
        mode: ContinueMode,
        playback: Option<PlaybackId>,
        post_wait: f64,
        rate: u32,
    ) {
        if mode == ContinueMode::Stop {
            return;
        }
        let Some(index) = self.show.index_of(cue_id) else {
            return;
        };
        // Follow on to the next armed cue, so a disarmed cue does not break the chain.
        let Some(next) = self.show.cues[index + 1..].iter().find(|cue| cue.armed) else {
            return;
        };
        let post_wait_frames = (post_wait * rate as f64).round() as u64;
        let waiting_on = match mode {
            ContinueMode::AutoFollow => playback,
            _ => None,
        };
        self.pending.push(PendingFollow {
            cue_id: next.id,
            post_wait_frames,
            waiting_on,
            due_frame: waiting_on
                .is_none()
                .then(|| self.status.frames_rendered + post_wait_frames),
        });
    }

    /// Everything currently playing, oldest first.
    pub fn active_playbacks(&self) -> Vec<ActivePlayback> {
        let mut active: Vec<ActivePlayback> = self
            .playbacks
            .iter()
            .filter_map(|playback| {
                let status = self.status.voice(playback.playback_id)?;
                Some(ActivePlayback {
                    playback_id: playback.playback_id,
                    cue_id: playback.cue_id,
                    number: playback.number.clone(),
                    name: playback.name.clone(),
                    status: *status,
                })
            })
            .collect();
        active.sort_by_key(|a| a.playback_id.0);
        active
    }

    /// Number of playbacks currently running.
    pub fn active_count(&self) -> usize {
        self.status.voices.len()
    }

    /// True when the cue has at least one playback running.
    pub fn is_cue_playing(&self, id: CueId) -> bool {
        self.playbacks.iter().any(|playback| {
            playback.cue_id == id && self.status.voice(playback.playback_id).is_some()
        })
    }

    /// Stop one playback, using the cue's own fade-out time.
    pub fn stop_playback(&mut self, id: PlaybackId) {
        let fade = self
            .playbacks
            .iter()
            .find(|p| p.playback_id == id)
            .map_or_else(FadeSpec::instant, |p| self.cue_fade_out(p.cue_id));
        self.send(EngineCommand::Stop { id, fade });
    }

    /// Stop one playback with an explicit fade.
    pub fn stop_playback_with(&mut self, id: PlaybackId, fade: FadeSpec) {
        self.send(EngineCommand::Stop { id, fade });
    }

    /// Stop every playback of a cue.
    pub fn stop_cue(&mut self, id: CueId, fade: FadeSpec) {
        let ids: Vec<PlaybackId> = self
            .playbacks
            .iter()
            .filter(|p| p.cue_id == id)
            .map(|p| p.playback_id)
            .collect();
        for playback in ids {
            self.send(EngineCommand::Stop { id: playback, fade });
        }
    }

    /// Stop everything, and cancel any queued follow-ons.
    pub fn stop_all(&mut self, fade: FadeSpec) {
        self.pending.clear();
        self.pending_controls.clear();
        if self.engine.is_some() {
            self.send(EngineCommand::StopAll { fade });
        }
    }

    /// Cut all output immediately, ignoring every fade.
    pub fn panic(&mut self) {
        self.pending.clear();
        self.pending_controls.clear();
        if self.engine.is_some() {
            self.send(EngineCommand::Panic);
            self.notify(NoticeLevel::Warning, "Panic: all output cut".to_string());
        }
    }

    /// Hold a playback at its position.
    pub fn pause_playback(&mut self, id: PlaybackId) {
        self.send(EngineCommand::Pause(id));
    }

    /// Resume a held playback.
    pub fn resume_playback(&mut self, id: PlaybackId) {
        self.send(EngineCommand::Resume(id));
    }

    /// Toggle between paused and playing.
    pub fn toggle_pause(&mut self, id: PlaybackId) {
        let paused = self
            .status
            .voice(id)
            .is_some_and(|voice| voice.phase == crate::protocol::VoicePhase::Paused);
        if paused {
            self.resume_playback(id);
        } else {
            self.pause_playback(id);
        }
    }

    /// Jump a playback to a time in seconds, measured from the start of the file.
    pub fn seek_playback(&mut self, id: PlaybackId, seconds: f64) {
        let rate = self.sample_rate();
        if rate == 0 {
            return;
        }
        let frame = (seconds.max(0.0) * rate as f64).round() as usize;
        self.send(EngineCommand::Seek { id, frame });
    }

    /// Change one playback's level without touching the cue.
    pub fn set_playback_gain_db(&mut self, id: PlaybackId, gain_db: f32, fade: FadeSpec) {
        self.send(EngineCommand::SetGain {
            id,
            gain: db_to_gain(gain_db),
            fade,
        });
    }

    /// Change a playback's looping behaviour live.
    pub fn set_playback_loop_mode(&mut self, id: PlaybackId, loop_mode: LoopMode) {
        self.send(EngineCommand::SetLoopMode { id, loop_mode });
    }

    // -- master -----------------------------------------------------------------------

    /// Master gain from the show document.
    pub fn master_gain_db(&self) -> f32 {
        self.show.master_gain_db
    }

    /// Set the master gain, optionally fading to it.
    pub fn set_master_gain_db(&mut self, gain_db: f32, fade: FadeSpec) {
        self.show.master_gain_db = gain_db;
        self.dirty = true;
        self.send(EngineCommand::SetMasterGain {
            gain: db_to_gain(gain_db),
            fade,
        });
    }

    /// Push the show's master gain to the engine, e.g. after opening a device.
    fn apply_master_gain(&mut self) {
        if self.engine.is_some() {
            let gain = db_to_gain(self.show.master_gain_db);
            self.send(EngineCommand::SetMasterGain {
                gain,
                fade: FadeSpec::instant(),
            });
        }
    }

    // -- notices ----------------------------------------------------------------------

    /// Messages for the operator, oldest first.
    pub fn notices(&self) -> &[Notice] {
        &self.notices
    }

    /// The most recent notice.
    pub fn last_notice(&self) -> Option<&Notice> {
        self.notices.last()
    }

    /// Discard the notice history.
    pub fn clear_notices(&mut self) {
        self.notices.clear();
    }

    /// Record a message for the operator.
    pub fn notify(&mut self, level: NoticeLevel, text: impl Into<String>) {
        let text = text.into();
        match level {
            NoticeLevel::Info => log::info!("{text}"),
            NoticeLevel::Warning => log::warn!("{text}"),
            NoticeLevel::Error => log::error!("{text}"),
        }
        self.notices.push(Notice { level, text });
        if self.notices.len() > NOTICE_HISTORY {
            let excess = self.notices.len() - NOTICE_HISTORY;
            self.notices.drain(..excess);
        }
    }
}

impl std::fmt::Debug for Controller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Controller")
            .field("show", &self.display_title())
            .field("cues", &self.show.cues.len())
            .field("playhead", &self.playhead)
            .field("running", &self.is_running())
            .field("active", &self.playbacks.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quego_test_support::{write_cue_wav, write_square};

    /// A constant-amplitude cue, so its peak and RMS are both exactly `amplitude`.
    fn write_level(path: &Path, seconds: f64, amplitude: f32) {
        let value = (amplitude.clamp(0.0, 1.0) * 32_767.0) as i16;
        write_square(path, seconds, 48_000, value);
    }
    use crate::backend::null::NullBackend;
    use crate::show::{AudioCue, CuePayload};
    use std::io::Write;
    use std::time::Duration;

    fn workspace(name: &str) -> PathBuf {
        quego_test_support::empty_temp_dir(&format!("quego-controller-{name}"))
    }

    /// A controller with a running null engine and `count` one-second cues.
    fn session(name: &str, count: usize) -> (Controller, PathBuf) {
        let dir = workspace(name);
        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        for index in 0..count {
            let path = dir.join(format!("cue{index}.wav"));
            write_cue_wav(&path, 1.0);
            controller.add_audio_cue(&path);
        }
        controller.wait_for_audio();
        (controller, dir)
    }

    /// Pump the controller until `predicate` holds, or give up.
    fn wait_until(controller: &mut Controller, predicate: impl Fn(&Controller) -> bool) -> bool {
        for _ in 0..200 {
            controller.tick();
            if predicate(controller) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn starts_empty_and_clean() {
        let controller = Controller::new();
        assert!(controller.cues().is_empty());
        assert!(!controller.is_dirty());
        assert!(!controller.is_running());
        assert_eq!(controller.active_count(), 0);
        assert_eq!(controller.display_title(), "Untitled show");
    }

    #[test]
    fn adding_a_cue_marks_the_show_dirty() {
        let mut controller = Controller::new();
        controller.add_cue(Cue::audio("nowhere.wav"));
        assert!(controller.is_dirty());
        assert_eq!(controller.cues().len(), 1);
        assert_eq!(controller.cues()[0].number, "1", "cues get numbered");
    }

    #[test]
    fn go_fires_the_playhead_cue_and_advances() {
        let (mut controller, dir) = session("go", 3);
        assert_eq!(controller.playhead(), 0);

        let id = controller
            .go()
            .unwrap()
            .expect("an audio cue starts a playback");
        assert_eq!(controller.playhead(), 1, "playhead advances past the cue");
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));
        assert_eq!(controller.active_playbacks()[0].playback_id, id);
        assert_eq!(
            controller.active_playbacks()[0].cue_id,
            controller.cues()[0].id
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A one-cue show is the case that exposed this: GO leaves the playhead past the end,
    /// and without a rewind the show can never be run a second time.
    #[test]
    fn a_show_can_be_run_again_after_it_reaches_the_end() {
        let (mut controller, dir) = session("replay", 1);

        controller.go().unwrap();
        assert!(
            controller.is_at_end(),
            "the playhead runs past the last cue"
        );

        let error = controller.go().unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("rewind"),
            "the error should say how to recover, got {message:?}"
        );

        // Panic is an emergency stop, not a reset: it must not quietly move the playhead.
        controller.panic();
        assert!(controller.is_at_end(), "panic leaves the playhead alone");

        controller.rewind();
        assert_eq!(controller.playhead(), 0);
        controller.go().expect("GO works again after a rewind");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reaching the end and having nothing armed are different problems, so they must not
    /// report the same thing.
    #[test]
    fn running_out_of_cues_reads_differently_from_nothing_being_armed() {
        let (mut controller, dir) = session("go-errors", 2);

        let id = controller.cues()[0].id;
        let second = controller.cues()[1].id;
        controller.edit_cue(id, |cue| cue.armed = false);
        controller.edit_cue(second, |cue| cue.armed = false);

        let disarmed = controller.go().unwrap_err().to_string();
        assert!(
            disarmed.contains("no armed cue"),
            "expected an arming message, got {disarmed:?}"
        );

        controller.set_playhead(2);
        let ended = controller.go().unwrap_err().to_string();
        assert!(
            ended.contains("rewind"),
            "expected an end-of-show message, got {ended:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The case the operator sees: cues added before the show has a name still end up stored
    /// relative to it once it is saved beside them.
    #[test]
    fn saving_stores_media_beside_the_show_as_a_relative_path() {
        let dir = workspace("rebase-new");
        let audio_dir = dir.join("audio");
        std::fs::create_dir_all(&audio_dir).unwrap();
        let media = audio_dir.join("rain.wav");
        write_cue_wav(&media, 0.1);

        // No filename yet, so the cue can only be stored absolute at this point.
        let mut controller = Controller::new();
        let id = controller.add_audio_cue(&media);
        assert!(controller.cue(id).unwrap().path().unwrap().is_absolute());

        controller.save_as(dir.join("show.quego")).unwrap();

        assert_eq!(
            controller.cue(id).unwrap().path().unwrap(),
            Path::new("audio/rain.wav"),
            "saving should re-express the path relative to the show"
        );
        // And it must still point at the same file afterwards.
        assert_eq!(controller.resolved_path(id).unwrap(), media);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Media outside the show's folder cannot be expressed relatively without `..`, so it
    /// stays absolute rather than being mangled.
    #[test]
    fn media_outside_the_show_folder_stays_absolute() {
        let dir = workspace("rebase-outside");
        let shows = dir.join("shows");
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&shows).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let media = elsewhere.join("rain.wav");
        write_cue_wav(&media, 0.1);

        let mut controller = Controller::new();
        let id = controller.add_audio_cue(&media);
        controller.save_as(shows.join("show.quego")).unwrap();

        let stored = controller.cue(id).unwrap().path().unwrap().to_path_buf();
        assert!(
            stored.is_absolute(),
            "a sibling directory should stay absolute, got {stored:?}"
        );
        assert_eq!(controller.resolved_path(id).unwrap(), media);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// "Save as" into another folder must not leave a relative path pointing at whatever
    /// happens to sit beside the new file.
    #[test]
    fn saving_elsewhere_repoints_paths_at_the_original_media() {
        let dir = workspace("rebase-moved");
        let first = dir.join("first");
        let second = dir.join("second");
        let audio_dir = first.join("audio");
        std::fs::create_dir_all(&audio_dir).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let media = audio_dir.join("rain.wav");
        write_cue_wav(&media, 0.1);

        let mut controller = Controller::new();
        let id = controller.add_audio_cue(&media);
        controller.save_as(first.join("show.quego")).unwrap();
        assert_eq!(
            controller.cue(id).unwrap().path().unwrap(),
            Path::new("audio/rain.wav")
        );

        // The media does not move, so the stored path has to become absolute to keep up.
        controller.save_as(second.join("show.quego")).unwrap();
        assert_eq!(
            controller.resolved_path(id).unwrap(),
            media,
            "the cue must still resolve to the file it always meant"
        );
        assert!(controller.cue(id).unwrap().path().unwrap().is_absolute());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- control cues -------------------------------------------------------------------

    /// The headline case: a cue that stops another cue.
    #[test]
    fn a_control_cue_stops_its_target() {
        let (mut controller, dir) = session("control-stop", 1);
        let target = controller.cues()[0].id;
        let stopper = controller.add_cue(Cue::control(ControlAction::Stop, Some(target)));

        controller.fire(target).unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));

        assert_eq!(
            controller.fire(stopper).unwrap(),
            None,
            "a control cue produces no playback of its own"
        );
        assert!(
            wait_until(&mut controller, |c| c.active_count() == 0),
            "the target should have been stopped"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An untargeted stop is the "stop everything" cue.
    #[test]
    fn a_control_cue_with_no_target_stops_everything() {
        let (mut controller, dir) = session("control-stop-all", 3);
        let ids: Vec<CueId> = controller.cues().iter().map(|cue| cue.id).collect();
        let stopper = controller.add_cue(Cue::control(ControlAction::Stop, None));
        for id in &ids {
            controller.fire(*id).unwrap();
        }
        assert!(wait_until(&mut controller, |c| c.active_count() == 3));

        controller.fire(stopper).unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A control cue can also start one, which is how a single GO fires several cues.
    #[test]
    fn a_control_cue_starts_its_target() {
        let (mut controller, dir) = session("control-start", 1);
        let target = controller.cues()[0].id;
        let starter = controller.add_cue(Cue::control(ControlAction::Start, Some(target)));

        controller.fire(starter).unwrap();
        assert!(
            wait_until(&mut controller, |c| c.active_count() == 1),
            "the target should have been started"
        );
        assert_eq!(controller.active_playbacks()[0].cue_id, target);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two control cues pointing at each other must not wedge the control thread.
    #[test]
    fn a_control_cue_loop_is_cut_rather_than_hanging() {
        let (mut controller, dir) = session("control-loop", 0);
        let first = controller.add_cue(Cue::control(ControlAction::Start, None));
        let second = controller.add_cue(Cue::control(ControlAction::Start, Some(first)));
        controller.edit_cue(first, |cue| {
            cue.control_params_mut().unwrap().target = Some(second);
        });

        // The guard has to stop this; if it does not, the test hangs rather than fails.
        controller.fire(first).unwrap();

        assert!(
            controller
                .notices()
                .iter()
                .any(|notice| notice.text.contains("nested too deeply")),
            "the operator should be told the chain was cut"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pointing a control cue at itself is a mistake worth reporting, not obeying.
    #[test]
    fn a_control_cue_targeting_itself_is_refused() {
        let (mut controller, dir) = session("control-self", 0);
        let id = controller.add_cue(Cue::control(ControlAction::Start, None));
        controller.edit_cue(id, |cue| {
            cue.control_params_mut().unwrap().target = Some(id);
        });

        controller.fire(id).unwrap();
        assert!(
            controller
                .notices()
                .iter()
                .any(|notice| notice.text.contains("itself")),
            "self-targeting should be reported"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A deleted target must be reported rather than silently doing nothing.
    #[test]
    fn a_control_cue_with_a_deleted_target_reports_it() {
        let (mut controller, dir) = session("control-missing", 1);
        let target = controller.cues()[0].id;
        let stopper = controller.add_cue(Cue::control(ControlAction::Stop, Some(target)));
        controller.remove_cue(target);

        assert!(
            controller
                .show()
                .has_missing_target(controller.cue(stopper).unwrap()),
            "the dangling target should be visible to frontends"
        );
        controller.fire(stopper).unwrap();
        assert!(
            controller
                .notices()
                .iter()
                .any(|notice| notice.text.contains("no longer exists"))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pre-wait defers the action, so "stop that in five seconds" works.
    #[test]
    fn a_control_cue_honours_its_pre_wait() {
        let (mut controller, dir) = session("control-prewait", 1);
        let target = controller.cues()[0].id;
        let stopper = controller.add_cue(Cue::control(ControlAction::Stop, Some(target)));
        controller.edit_cue(stopper, |cue| cue.pre_wait = 0.3);

        controller.fire(target).unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));

        controller.fire(stopper).unwrap();
        controller.tick();
        assert_eq!(
            controller.active_count(),
            1,
            "the target should still be running during the pre-wait"
        );

        assert!(
            wait_until(&mut controller, |c| c.active_count() == 0),
            "the stop should land once the pre-wait elapses"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Control cues are ordinary cues to GO, so a show can be built out of them.
    #[test]
    fn go_fires_a_control_cue_and_moves_on() {
        let (mut controller, dir) = session("control-go", 1);
        let target = controller.cues()[0].id;
        controller.add_cue(Cue::control(ControlAction::Start, Some(target)));
        controller.set_playhead(1);

        assert_eq!(controller.go().unwrap(), None, "no playback of its own");
        assert_eq!(controller.playhead(), 2, "the playhead still advances");
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Control cues round-trip through the show file like any other cue.
    #[test]
    fn control_cues_survive_a_save_and_reload() {
        let (mut controller, dir) = session("control-save", 1);
        let target = controller.cues()[0].id;
        let stopper = controller.add_cue(Cue::control(ControlAction::Stop, Some(target)));
        controller.edit_cue(stopper, |cue| {
            cue.control_params_mut().unwrap().fade = FadeSpec::new(2.5);
        });

        let path = dir.join("show.quego");
        controller.save_as(&path).unwrap();
        let reopened = Show::load(&path).unwrap();

        let reloaded = reopened
            .cue(stopper)
            .expect("the control cue should be back");
        let control = reloaded.control_params().expect("still a control cue");
        assert_eq!(control.action, ControlAction::Stop);
        assert_eq!(control.target, Some(target));
        assert_eq!(control.fade.seconds, 2.5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cues_play_simultaneously() {
        let (mut controller, dir) = session("simultaneous", 3);
        controller.go().unwrap();
        controller.go().unwrap();
        controller.go().unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 3));
        assert_eq!(controller.active_playbacks().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_same_cue_can_be_fired_repeatedly() {
        let (mut controller, dir) = session("overlap", 1);
        let cue = controller.cues()[0].id;
        let first = controller.fire(cue).unwrap();
        let second = controller.fire(cue).unwrap();
        assert_ne!(first, second, "each firing is its own playback");
        assert!(wait_until(&mut controller, |c| c.active_count() == 2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn go_skips_disarmed_cues() {
        let (mut controller, dir) = session("disarmed", 3);
        let first = controller.cues()[0].id;
        let second = controller.cues()[1].id;
        controller.edit_cue(first, |cue| cue.armed = false);

        controller.go().unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));
        assert_eq!(controller.active_playbacks()[0].cue_id, second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn firing_a_disarmed_cue_is_refused() {
        let (mut controller, dir) = session("refuse", 1);
        let cue = controller.cues()[0].id;
        controller.edit_cue(cue, |c| c.armed = false);
        assert!(matches!(
            controller.fire(cue),
            Err(Error::CueNotPlayable { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn go_with_no_armed_cues_reports_why() {
        let (mut controller, dir) = session("nothing", 1);
        let cue = controller.cues()[0].id;
        controller.edit_cue(cue, |c| c.armed = false);
        assert!(matches!(controller.go(), Err(Error::NothingToGo(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn firing_without_an_engine_reports_why() {
        let mut controller = Controller::new();
        let id = controller.add_cue(Cue::audio("nowhere.wav"));
        assert!(matches!(controller.fire(id), Err(Error::EngineNotRunning)));
    }

    #[test]
    fn a_missing_file_is_reported_not_fatal() {
        let (mut controller, dir) = session("missing", 1);
        let id = controller.add_cue(Cue::audio(dir.join("does-not-exist.wav")));
        assert!(controller.fire(id).is_err());
        assert!(controller.cue_error(id).is_some(), "the reason is recorded");
        assert!(
            controller
                .notices()
                .iter()
                .any(|n| n.level == NoticeLevel::Error),
            "and surfaced to the operator"
        );
        // The rest of the show still works.
        let good = controller.cues()[0].id;
        assert!(controller.fire(good).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_inverted_trim_is_refused() {
        let (mut controller, dir) = session("inverted", 1);
        let cue = controller.cues()[0].id;
        controller.edit_cue(cue, |c| {
            let audio = c.audio_params_mut().unwrap();
            audio.start = 0.9;
            audio.end = Some(0.1);
        });
        assert!(matches!(
            controller.fire(cue),
            Err(Error::CueNotPlayable { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stopping_a_cue_ends_its_playbacks() {
        let (mut controller, dir) = session("stop", 1);
        let cue = controller.cues()[0].id;
        controller.fire(cue).unwrap();
        controller.fire(cue).unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 2));

        controller.stop_cue(cue, FadeSpec::instant());
        assert!(wait_until(&mut controller, |c| c.active_count() == 0));
        assert!(controller.active_playbacks().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn panic_cuts_everything_and_cancels_follows() {
        let (mut controller, dir) = session("panic", 3);
        let first = controller.cues()[0].id;
        controller.edit_cue(first, |c| c.continue_mode = ContinueMode::AutoFollow);
        controller.go().unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));

        controller.panic();
        assert!(wait_until(&mut controller, |c| c.active_count() == 0));
        // The queued follow-on was cancelled, so nothing starts afterwards.
        for _ in 0..40 {
            controller.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(controller.active_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_continue_fires_the_next_cue_immediately() {
        let (mut controller, dir) = session("auto-continue", 2);
        let first = controller.cues()[0].id;
        controller.edit_cue(first, |c| c.continue_mode = ContinueMode::AutoContinue);

        controller.go().unwrap();
        assert!(
            wait_until(&mut controller, |c| c.active_count() == 2),
            "both cues should be running together"
        );
        assert_eq!(controller.playhead(), 2, "the playhead follows the chain");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_follow_waits_for_the_cue_to_finish() {
        let (mut controller, dir) = session("auto-follow", 2);
        let first = controller.cues()[0].id;
        let second = controller.cues()[1].id;
        // Trim the first cue short so the test does not wait a whole second.
        controller.edit_cue(first, |c| {
            c.continue_mode = ContinueMode::AutoFollow;
            c.audio_params_mut().unwrap().end = Some(0.1);
        });

        controller.go().unwrap();
        assert!(wait_until(&mut controller, |c| c
            .active_playbacks()
            .iter()
            .any(|p| p.cue_id == second)));
        // The first cue has ended by the time the second starts.
        assert!(
            !controller
                .active_playbacks()
                .iter()
                .any(|p| p.cue_id == first)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_continue_skips_disarmed_cues_in_the_chain() {
        let (mut controller, dir) = session("chain-skip", 3);
        let first = controller.cues()[0].id;
        let second = controller.cues()[1].id;
        let third = controller.cues()[2].id;
        controller.edit_cue(first, |c| c.continue_mode = ContinueMode::AutoContinue);
        controller.edit_cue(second, |c| c.armed = false);

        controller.go().unwrap();
        assert!(wait_until(&mut controller, |c| c
            .active_playbacks()
            .iter()
            .any(|p| p.cue_id == third)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_wait_delays_the_start() {
        let (mut controller, dir) = session("prewait", 1);
        let cue = controller.cues()[0].id;
        controller.edit_cue(cue, |c| c.pre_wait = 0.2);
        controller.fire(cue).unwrap();

        assert!(wait_until(&mut controller, |c| c.active_count() == 1));
        let status = controller.active_playbacks()[0].status;
        assert_eq!(status.phase, crate::protocol::VoicePhase::PreWait);
        assert!(status.pre_wait_remaining > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pause_and_resume_round_trip() {
        let (mut controller, dir) = session("pause", 1);
        let cue = controller.cues()[0].id;
        let playback = controller.fire(cue).unwrap().expect("audio cue plays");
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));

        controller.pause_playback(playback);
        assert!(wait_until(&mut controller, |c| {
            c.status()
                .voice(playback)
                .is_some_and(|v| v.phase == crate::protocol::VoicePhase::Paused)
        }));

        controller.resume_playback(playback);
        assert!(wait_until(&mut controller, |c| {
            c.status()
                .voice(playback)
                .is_some_and(|v| v.phase != crate::protocol::VoicePhase::Paused)
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cue_gain_reaches_a_running_playback() {
        let (mut controller, dir) = session("live-gain", 1);
        let cue = controller.cues()[0].id;
        controller.fire(cue).unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));

        controller.set_cue_gain_db(cue, -12.0);
        assert_eq!(
            controller.cue(cue).unwrap().audio_params().unwrap().gain_db,
            -12.0
        );
        assert!(wait_until(&mut controller, |c| {
            c.active_playbacks()
                .first()
                .is_some_and(|p| (p.status.gain - db_to_gain(-12.0)).abs() < 1e-4)
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn master_gain_is_stored_and_applied() {
        let (mut controller, dir) = session("master", 1);
        controller.set_master_gain_db(-6.0, FadeSpec::instant());
        assert_eq!(controller.master_gain_db(), -6.0);
        assert_eq!(controller.show().master_gain_db, -6.0);
        assert!(wait_until(&mut controller, |c| {
            (c.status().master_gain - db_to_gain(-6.0)).abs() < 1e-4
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playhead_navigation_stays_in_range() {
        let (mut controller, dir) = session("playhead", 3);
        assert_eq!(controller.playhead(), 0);
        controller.playhead_previous();
        assert_eq!(controller.playhead(), 0, "cannot go above the first cue");

        controller.playhead_next();
        controller.playhead_next();
        assert_eq!(controller.playhead(), 2);
        assert!(!controller.is_at_end());

        // One past the last cue means "the show has finished", and it stops there.
        controller.playhead_next();
        controller.playhead_next();
        assert_eq!(controller.playhead(), 3);
        assert!(controller.is_at_end());
        assert!(controller.playhead_cue().is_none());
        assert!(
            matches!(controller.go(), Err(Error::NothingToGo(_))),
            "GO at the end must not re-fire the last cue"
        );

        controller.set_playhead(99);
        assert_eq!(controller.playhead(), 3);

        let first = controller.cues()[0].id;
        controller.set_playhead_to(first);
        assert_eq!(controller.playhead(), 0);
        controller.playhead_next();
        controller.rewind();
        assert_eq!(controller.playhead(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_a_cue_stops_it_and_keeps_the_playhead_valid() {
        let (mut controller, dir) = session("remove", 2);
        let second = controller.cues()[1].id;
        controller.fire(second).unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));

        controller.set_playhead(1);
        controller.remove_cue(second);
        assert_eq!(controller.cues().len(), 1);
        assert_eq!(controller.playhead(), 1, "clamped to the shorter list");
        assert!(wait_until(&mut controller, |c| c.active_count() == 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicating_a_cue_copies_its_settings_with_a_new_identity() {
        let (mut controller, dir) = session("duplicate", 1);
        let original = controller.cues()[0].id;
        controller.edit_cue(original, |c| {
            c.description = "thunder on the flash".to_string();
            c.audio_params_mut().unwrap().gain_db = -4.5;
        });

        let copy = controller.duplicate_cue(original).unwrap();
        assert_ne!(copy, original);
        assert_eq!(controller.cues().len(), 2);
        assert_eq!(
            controller.cues()[1].id,
            copy,
            "the copy sits after the original"
        );
        let copied = controller.cue(copy).unwrap();
        assert_eq!(copied.description, "thunder on the flash");
        assert_eq!(copied.audio_params().unwrap().gain_db, -4.5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_and_reopen_preserves_the_show() {
        let (mut controller, dir) = session("persist", 2);
        let cue = controller.cues()[0].id;
        controller.edit_cue(cue, |c| {
            c.name = "Preshow".to_string();
            c.description = "Start as the house opens".to_string();
            let audio = c.audio_params_mut().unwrap();
            audio.gain_db = -8.0;
            audio.fade_in = FadeSpec::new(3.0);
            audio.start = 0.25;
            audio.routing.set(0, 2, -3.0);
        });
        controller.show_mut().title = "Act One".to_string();

        let path = dir.join("act1");
        controller.save_as(&path).unwrap();
        assert!(!controller.is_dirty());
        let saved = dir.join("act1.quego");
        assert!(saved.exists(), "the .quego extension is added");

        let reopened = Controller::open(&saved).unwrap();
        assert_eq!(reopened.show().title, "Act One");
        assert_eq!(reopened.cues().len(), 2);
        let restored = &reopened.cues()[0];
        assert_eq!(restored.name, "Preshow");
        assert_eq!(restored.description, "Start as the house opens");
        let audio = restored.audio_params().unwrap();
        assert_eq!(audio.gain_db, -8.0);
        assert_eq!(audio.fade_in.seconds, 3.0);
        assert_eq!(audio.start, 0.25);
        assert_eq!(audio.routing.gain_db(0, 2), Some(-3.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_an_unnamed_show_needs_a_path() {
        let mut controller = Controller::new();
        assert!(controller.save().is_err());
    }

    #[test]
    fn media_paths_are_stored_relative_to_the_show() {
        let dir = workspace("relative");
        let audio_dir = dir.join("audio");
        std::fs::create_dir_all(&audio_dir).unwrap();
        let media = audio_dir.join("rain.wav");
        write_cue_wav(&media, 0.1);

        let mut controller = Controller::new();
        controller.save_as(dir.join("show")).unwrap();
        let id = controller.add_audio_cue(&media);

        assert_eq!(
            controller.cue(id).unwrap().path().unwrap(),
            Path::new("audio/rain.wav"),
            "the stored path should be portable"
        );
        assert_eq!(controller.resolved_path(id).unwrap(), media);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finished_loading_reports_successes_and_failures() {
        let (mut controller, dir) = session("load-report", 2);
        let ghost = controller.add_cue(Cue::audio(dir.join("ghost.wav")));
        controller.clear_notices();

        controller.wait_for_audio();
        assert!(controller.cue_error(ghost).is_some());
        assert!(controller.memory_bytes() > 0);
        let texts: Vec<&str> = controller
            .notices()
            .iter()
            .map(|n| n.text.as_str())
            .collect();
        assert!(
            texts
                .iter()
                .any(|t| t.starts_with("Audio ready for 2 cues")),
            "{texts:?}"
        );
        assert_eq!(
            controller.last_notice().map(|n| (n.level, n.text.as_str())),
            Some((NoticeLevel::Warning, "1 cue could not be loaded"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adding_a_cue_queues_its_audio_instead_of_decoding_it() {
        let (mut controller, dir) = session("queued", 0);
        let path = dir.join("cue.wav");
        write_cue_wav(&path, 0.2);

        let id = controller.add_audio_cue(&path);
        assert!(controller.cue_clip(id).is_none(), "nothing decoded yet");
        assert!(controller.is_audio_loading(id));
        assert_eq!(controller.audio_files_loading(), 1);

        // The frontend's regular tick picks the clip up once it is ready.
        assert!(wait_until(&mut controller, |c| c.cue_clip(id).is_some()));
        assert!(!controller.is_audio_loading(id));
        assert_eq!(controller.audio_files_loading(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cue_fired_before_its_audio_is_decoded_still_plays() {
        let (mut controller, dir) = session("fire-early", 0);
        let path = dir.join("cue.wav");
        write_cue_wav(&path, 1.0);

        let id = controller.add_audio_cue(&path);
        controller.fire(id).unwrap();
        let decoded = Arc::clone(controller.cue_clip(id).expect("decoded to fire it"));
        assert!(wait_until(&mut controller, |c| c.is_cue_playing(id)));

        // The background copy arriving later must not replace the one that is playing.
        controller.wait_for_audio();
        assert!(Arc::ptr_eq(controller.cue_clip(id).unwrap(), &decoded));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opening_another_show_abandons_the_audio_still_loading() {
        let (mut controller, dir) = session("abandon", 0);
        for index in 0..4 {
            let path = dir.join(format!("cue{index}.wav"));
            write_cue_wav(&path, 0.5);
            controller.add_audio_cue(&path);
        }
        assert_eq!(controller.audio_files_loading(), 4);

        controller.new_show();
        assert_eq!(controller.audio_files_loading(), 0);
        std::thread::sleep(Duration::from_millis(200));
        controller.tick();
        assert_eq!(
            controller.memory_bytes(),
            0,
            "the old show's audio is not cached"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_still_decoding_when_the_device_rate_changes_is_decoded_again() {
        let dir = workspace("rate-mid-decode");
        let path = dir.join("cue.wav");
        write_cue_wav(&path, 0.5);

        // No device: the file is sent off to be decoded at the 48 kHz fallback.
        let mut controller = Controller::new();
        let id = controller.add_audio_cue(&path);
        controller
            .attach_engine(
                &NullBackend::new(),
                &StreamRequest::new().with_sample_rate(44_100),
            )
            .unwrap();

        controller.wait_for_audio();
        assert_eq!(controller.cue_clip(id).unwrap().sample_rate, 44_100);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cut_and_pasted_cue_keeps_its_identity_and_its_control_cues() {
        let (mut controller, dir) = session("cut-paste", 3);
        let moved = controller.cues()[0].id;
        let stopper = controller.add_cue(Cue::control(ControlAction::Stop, Some(moved)));

        let clipboard = controller.copy_cue(moved).unwrap();
        controller.remove_cue(moved);
        assert!(
            controller.is_cue_broken(stopper),
            "its target is gone for now"
        );

        let pasted = controller.paste_cue(2, clipboard);
        assert_eq!(pasted, moved, "a moved cue is still the same cue");
        assert_eq!(controller.show().index_of(moved), Some(2));
        assert_eq!(controller.cue(moved).unwrap().number, "1");
        assert!(
            !controller.is_cue_broken(stopper),
            "the stop cue finds it again"
        );
        controller.wait_for_audio();
        assert!(controller.cue_clip(moved).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_copy_pasted_next_to_its_original_is_a_new_cue() {
        let (mut controller, dir) = session("copy-paste", 2);
        let original = controller.cues()[0].id;

        let clipboard = controller.copy_cue(original).unwrap();
        let first = controller.paste_cue(1, clipboard.clone());
        let second = controller.paste_cue(99, clipboard);

        assert_ne!(first, original);
        assert_ne!(second, first, "every paste of a copy is its own cue");
        assert_eq!(controller.show().index_of(first), Some(1));
        assert_eq!(
            controller.show().index_of(second),
            Some(3),
            "clamped to the end"
        );
        let numbers: Vec<&str> = controller
            .cues()
            .iter()
            .map(|c| c.number.as_str())
            .collect();
        assert_eq!(
            numbers,
            ["1", "3", "2", "4"],
            "copies take the next free numbers"
        );
        assert_eq!(
            controller.resolved_path(first),
            controller.resolved_path(original)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cue_pasted_into_a_show_in_another_folder_still_finds_its_audio() {
        let (mut source, dir) = session("paste-across", 1);
        source.save_as(dir.join("show")).unwrap();
        let id = source.cues()[0].id;
        assert!(source.cue(id).unwrap().path().unwrap().is_relative());
        let clipboard = source.copy_cue(id).unwrap();
        assert!(clipboard.path().unwrap().is_absolute());

        let elsewhere = workspace("paste-across-target");
        let mut target = Controller::new();
        target.save_as(elsewhere.join("other")).unwrap();
        let pasted = target.paste_cue(0, clipboard);

        assert_eq!(target.resolved_path(pasted), source.resolved_path(id));
        target.wait_for_audio();
        assert!(target.cue_error(pasted).is_none());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    #[test]
    fn clips_are_shared_between_cues_using_the_same_file() {
        let dir = workspace("shared-clip");
        let media = dir.join("shared.wav");
        write_cue_wav(&media, 0.2);

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        let first = controller.add_audio_cue(&media);
        let second = controller.add_audio_cue(&media);
        controller.wait_for_audio();

        let before = controller.memory_bytes();
        assert!(before > 0);
        // Two cues, one decoded copy.
        assert!(
            std::ptr::eq(
                Arc::as_ptr(controller.cue_clip(first).unwrap()),
                Arc::as_ptr(controller.cue_clip(second).unwrap())
            ),
            "the same file should decode once"
        );

        controller.remove_cue(second);
        controller.prune_clips();
        assert_eq!(
            controller.memory_bytes(),
            before,
            "still needed by the first cue"
        );

        controller.remove_cue(first);
        controller.prune_clips();
        assert_eq!(controller.memory_bytes(), 0, "now nothing refers to it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn changing_a_cues_file_reloads_its_audio() {
        let dir = workspace("swap-file");
        let short = dir.join("short.wav");
        let long = dir.join("long.wav");
        write_cue_wav(&short, 0.2);
        write_cue_wav(&long, 0.8);

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        let id = controller.add_audio_cue(&short);
        controller.wait_for_audio();
        assert!((controller.cue_file_duration(id).unwrap() - 0.2).abs() < 0.01);

        controller.edit_cue(id, |cue| {
            cue.audio_params_mut().unwrap().path = long.clone();
        });
        controller.wait_for_audio();
        assert!(
            (controller.cue_file_duration(id).unwrap() - 0.8).abs() < 0.01,
            "the new file should be loaded"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacing_a_cues_file_loads_the_new_one_and_keeps_its_settings() {
        let (mut controller, dir) = session("replace-file", 0);
        controller.save_as(dir.join("show")).unwrap();
        let old = dir.join("take1.wav");
        let new = dir.join("take2.wav");
        write_cue_wav(&old, 0.2);
        write_cue_wav(&new, 0.8);
        let id = controller.add_audio_cue(&old);
        controller.edit_cue(id, |cue| {
            cue.audio_params_mut().unwrap().gain_db = -6.0;
            cue.continue_mode = ContinueMode::AutoFollow;
        });
        controller.wait_for_audio();

        assert!(controller.replace_audio_file(id, &new));
        controller.wait_for_audio();

        let cue = controller.cue(id).unwrap();
        assert_eq!(
            cue.name, "take2",
            "a name taken from the file follows the file"
        );
        assert_eq!(
            cue.path().unwrap(),
            Path::new("take2.wav"),
            "stored relative"
        );
        assert_eq!(cue.audio_params().unwrap().gain_db, -6.0);
        assert_eq!(cue.continue_mode, ContinueMode::AutoFollow);
        assert!((controller.cue_file_duration(id).unwrap() - 0.8).abs() < 0.01);
        assert!(controller.is_dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_the_operator_typed_survives_a_file_change() {
        let (mut controller, dir) = session("replace-named", 1);
        let id = controller.cues()[0].id;
        controller.edit_cue(id, |cue| cue.name = "Thunder".to_string());
        let new = dir.join("thunder-v2.wav");
        write_cue_wav(&new, 0.3);

        controller.replace_audio_file(id, &new);
        assert_eq!(controller.cue(id).unwrap().name, "Thunder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The case the cache hid: a file overwritten with a new version under the same name
    /// went on playing the old audio until the program was restarted.
    #[test]
    fn picking_the_same_file_again_reads_its_new_contents() {
        let (mut controller, dir) = session("replace-same", 0);
        let path = dir.join("song.wav");
        write_cue_wav(&path, 0.2);
        let first = controller.add_audio_cue(&path);
        let second = controller.add_audio_cue(&path);
        controller.wait_for_audio();

        write_cue_wav(&path, 0.6);
        controller.load_audio_in_background();
        controller.wait_for_audio();
        assert!(
            (controller.cue_file_duration(first).unwrap() - 0.2).abs() < 0.01,
            "still the old audio"
        );

        controller.replace_audio_file(first, &path);
        controller.wait_for_audio();
        for id in [first, second] {
            assert!(
                (controller.cue_file_duration(id).unwrap() - 0.6).abs() < 0.01,
                "every cue using the file hears the new version"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cue_whose_file_went_missing_can_be_pointed_at_a_new_one() {
        let (mut controller, dir) = session("replace-missing", 0);
        let id = controller.add_cue(Cue::audio(dir.join("moved-away.wav")));
        controller.wait_for_audio();
        assert!(controller.is_cue_broken(id));

        let found = dir.join("found.wav");
        write_cue_wav(&found, 0.2);
        controller.replace_audio_file(id, &found);
        controller.wait_for_audio();
        assert!(!controller.is_cue_broken(id));
        assert!(controller.cue_clip(id).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_audio_cues_have_a_file_to_replace() {
        let (mut controller, dir) = session("replace-control", 0);
        let id = controller.add_cue(Cue::control(ControlAction::Stop, None));
        assert!(!controller.replace_audio_file(id, dir.join("any.wav")));
        assert!(controller.cue(id).unwrap().path().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trimmed_duration_reflects_the_cue_points() {
        let (mut controller, dir) = session("trim", 1);
        let id = controller.cues()[0].id;
        assert!((controller.cue_duration(id).unwrap() - 1.0).abs() < 0.01);

        controller.edit_cue(id, |cue| {
            let audio = cue.audio_params_mut().unwrap();
            audio.start = 0.25;
            audio.end = Some(0.75);
        });
        assert!((controller.cue_duration(id).unwrap() - 0.5).abs() < 0.01);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cue_that_ends_between_ticks_still_triggers_its_follow_on() {
        let dir = workspace("between-ticks");
        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        // Far shorter than one 512-frame block, so it starts and ends inside one callback.
        let blip = dir.join("blip.wav");
        write_cue_wav(&blip, 0.002);
        let first = controller.add_audio_cue(&blip);
        let long = dir.join("long.wav");
        write_cue_wav(&long, 5.0);
        let second = controller.add_audio_cue(&long);
        controller.edit_cue(first, |cue| cue.continue_mode = ContinueMode::AutoFollow);

        controller.fire(first).unwrap();
        // No ticks while it plays: the status never shows the first playback.
        std::thread::sleep(Duration::from_millis(200));
        assert!(wait_until(&mut controller, |c| c.is_cue_playing(second)));
        assert!(
            controller.playbacks.iter().all(|p| p.cue_id != first),
            "the finished playback is retired"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cue_refused_for_lack_of_voices_is_retired_and_reported() {
        let (mut controller, dir) = session("voices-busy", 1);
        let id = controller.cues()[0].id;
        for _ in 0..=MAX_VOICES {
            controller.fire(id).unwrap();
        }
        assert!(wait_until(&mut controller, |c| {
            c.notices()
                .iter()
                .any(|notice| notice.text.contains("voices are busy"))
        }));
        assert_eq!(controller.playbacks.len(), MAX_VOICES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_decoded_with_no_device_is_redecoded_for_the_next_one() {
        let dir = workspace("rate-detached");
        let mut controller = Controller::new();
        let at_44k = StreamRequest::new().with_sample_rate(44_100);
        controller
            .attach_engine(&NullBackend::new(), &at_44k)
            .unwrap();
        controller.detach_engine();

        // With no device open, a new cue decodes at the fallback rate.
        let path = dir.join("cue.wav");
        write_cue_wav(&path, 0.5);
        let id = controller.add_audio_cue(&path);
        controller.wait_for_audio();
        assert_eq!(controller.cue_clip(id).unwrap().sample_rate, 48_000);

        // Back on a 44.1 kHz device, a 48 kHz clip would play at the wrong speed. It is
        // re-decoded as soon as the device opens, rather than at the next GO.
        controller
            .attach_engine(&NullBackend::new(), &at_44k)
            .unwrap();
        assert!(
            controller.cue_clip(id).is_none(),
            "the 48 kHz clip is dropped"
        );
        controller.wait_for_audio();
        assert_eq!(controller.cue_clip(id).unwrap().sample_rate, 44_100);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attaching_at_the_rate_audio_was_decoded_at_keeps_it() {
        let dir = workspace("rate-matching");
        let mut controller = Controller::new();
        let path = dir.join("cue.wav");
        write_cue_wav(&path, 0.5);
        let id = controller.add_audio_cue(&path);
        controller.wait_for_audio();
        let decoded = Arc::clone(controller.cue_clip(id).unwrap());

        controller
            .attach_engine(
                &NullBackend::new(),
                &StreamRequest::new().with_sample_rate(48_000),
            )
            .unwrap();
        assert!(Arc::ptr_eq(controller.cue_clip(id).unwrap(), &decoded));
        assert!(
            !controller
                .notices()
                .iter()
                .any(|notice| notice.text.contains("re-decoding")),
            "nothing needed re-decoding"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reattaching_the_engine_keeps_the_show() {
        let (mut controller, dir) = session("reattach", 2);
        controller.go().unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));

        // A device with a different rate forces a re-decode but keeps the document.
        controller
            .attach_engine(
                &NullBackend::new(),
                &StreamRequest::new()
                    .with_sample_rate(44_100)
                    .with_channels(8),
            )
            .unwrap();
        assert_eq!(controller.sample_rate(), 44_100);
        assert_eq!(controller.output_channels(), 8);
        assert_eq!(controller.cues().len(), 2);
        assert_eq!(
            controller.active_count(),
            0,
            "playback stops with the device"
        );

        // And the show still plays on the new device.
        controller.set_playhead(0);
        controller.go().unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detaching_the_engine_leaves_a_usable_session() {
        let (mut controller, dir) = session("detach", 1);
        controller.detach_engine();
        assert!(!controller.is_running());
        assert_eq!(controller.sample_rate(), 0);
        assert_eq!(controller.active_count(), 0);
        // Editing still works with no device.
        let id = controller.cues()[0].id;
        controller.set_cue_gain_db(id, -3.0);
        assert_eq!(
            controller.cue(id).unwrap().audio_params().unwrap().gain_db,
            -3.0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn routing_survives_a_channel_count_change() {
        let dir = workspace("routing-channels");
        let media = dir.join("mono.wav");
        write_cue_wav(&media, 0.2);

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new().with_channels(8))
            .unwrap();
        let id = controller.add_audio_cue(&media);
        controller.edit_cue(id, |cue| {
            cue.audio_params_mut().unwrap().routing.set(0, 6, 0.0);
        });

        // Fires happily into an eight-channel device.
        assert!(controller.fire(id).is_ok());

        // On a two-channel device the out-of-range send is dropped rather than crashing.
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new().with_channels(2))
            .unwrap();
        assert!(controller.fire(id).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn measures_the_level_of_the_played_region() {
        let dir = workspace("levels");
        let path = dir.join("quiet.wav");
        // -20 dBFS square wave: peak and RMS are both -20 dB.
        write_level(&path, 0.5, db_to_gain(-20.0));

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        let id = controller.add_audio_cue(&path);
        controller.wait_for_audio();

        let levels = controller
            .cue_levels(id)
            .expect("levels should be measurable");
        assert!(
            (levels.peak_db() - -20.0).abs() < 0.2,
            "peak measured {} dB",
            levels.peak_db()
        );
        assert!(
            (levels.rms_db() - -20.0).abs() < 0.2,
            "rms measured {} dB",
            levels.rms_db()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peak_normalisation_lands_on_its_target() {
        let dir = workspace("normalize-peak");
        let path = dir.join("quiet.wav");
        write_level(&path, 0.5, db_to_gain(-24.0));

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        let id = controller.add_audio_cue(&path);
        controller.wait_for_audio();

        let outcome = controller
            .normalize_cue(id, NormalizeTarget::Peak(-3.0))
            .expect("should normalise");

        // -24 dB peak needs +21 dB to reach -3 dB.
        assert!(
            (outcome.gain_db - 21.0).abs() < 0.3 || outcome.limited_by_fader,
            "gain became {:+.2} dB",
            outcome.gain_db
        );
        // The fader tops out at +12 dB, so this one is fader-limited, and says so.
        assert!(outcome.limited_by_fader);
        assert_eq!(
            controller.cue(id).unwrap().audio_params().unwrap().gain_db,
            MAX_FADER_DB
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalisation_is_applied_to_the_fader_not_the_audio() {
        let dir = workspace("normalize-nondestructive");
        let path = dir.join("tone.wav");
        write_level(&path, 0.5, db_to_gain(-12.0));

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        let id = controller.add_audio_cue(&path);
        controller.wait_for_audio();
        let before = controller.cue_clip(id).unwrap().peak;

        controller
            .normalize_cue(id, NormalizeTarget::Peak(-1.0))
            .expect("should normalise");

        // The cue's fader moved; the decoded audio did not.
        assert!(controller.cue(id).unwrap().audio_params().unwrap().gain_db > 10.0);
        assert_eq!(
            controller.cue_clip(id).unwrap().peak,
            before,
            "normalisation must not rewrite the samples"
        );
        // And measuring again gives the same answer, since measurement ignores the fader.
        assert!((controller.cue_levels(id).unwrap().peak_db() - -12.0).abs() < 0.2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loudness_normalisation_never_pushes_peaks_into_clipping() {
        let dir = workspace("normalize-rms");
        let path = dir.join("loud.wav");
        // A square wave at -6 dB: RMS is also -6 dB, so a -3 dB RMS target would ask for
        // +3 dB, which would put peaks at -3 dB. Asking for 0 dB RMS must be held back.
        write_level(&path, 0.5, db_to_gain(-6.0));

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        let id = controller.add_audio_cue(&path);
        controller.wait_for_audio();

        let outcome = controller
            .normalize_cue(id, NormalizeTarget::Rms(0.0))
            .expect("should normalise");

        assert!(outcome.limited_by_peak, "should report that it held back");
        let resulting_peak_db = outcome.measured.peak_db() + outcome.gain_db;
        assert!(
            resulting_peak_db <= crate::units::PEAK_CEILING_DB + 0.01,
            "peaks would reach {resulting_peak_db} dBFS"
        );
        assert!(
            controller
                .notices()
                .iter()
                .any(|notice| notice.level == NoticeLevel::Warning),
            "the operator should be told"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalisation_measures_only_the_trimmed_region() {
        let dir = workspace("normalize-trim");
        let path = dir.join("mixed.wav");

        // Loud for the first half, quiet for the second.
        let rate = 48_000u32;
        let half = rate as usize / 4;
        let mut file = std::fs::File::create(&path).unwrap();
        let data_len = ((half * 2) * 2) as u32;
        file.write_all(b"RIFF").unwrap();
        file.write_all(&(36 + data_len).to_le_bytes()).unwrap();
        file.write_all(b"WAVEfmt ").unwrap();
        file.write_all(&16u32.to_le_bytes()).unwrap();
        file.write_all(&1u16.to_le_bytes()).unwrap();
        file.write_all(&1u16.to_le_bytes()).unwrap();
        file.write_all(&rate.to_le_bytes()).unwrap();
        file.write_all(&(rate * 2).to_le_bytes()).unwrap();
        file.write_all(&2u16.to_le_bytes()).unwrap();
        file.write_all(&16u16.to_le_bytes()).unwrap();
        file.write_all(b"data").unwrap();
        file.write_all(&data_len.to_le_bytes()).unwrap();
        for section in 0..2 {
            let amplitude = if section == 0 {
                db_to_gain(-6.0)
            } else {
                db_to_gain(-30.0)
            };
            let value = (amplitude * 32_767.0) as i16;
            for frame in 0..half {
                let sample = if frame % 2 == 0 { value } else { -value };
                file.write_all(&sample.to_le_bytes()).unwrap();
            }
        }
        drop(file);

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        let id = controller.add_audio_cue(&path);
        controller.wait_for_audio();

        // The whole file peaks at -6 dB.
        assert!((controller.cue_levels(id).unwrap().peak_db() - -6.0).abs() < 0.3);

        // Trimmed to the quiet half, it peaks at -30 dB, and normalisation reacts to that.
        controller.edit_cue(id, |cue| {
            cue.audio_params_mut().unwrap().start = 0.26;
        });
        let quiet = controller.cue_levels(id).unwrap();
        assert!(
            (quiet.peak_db() - -30.0).abs() < 0.5,
            "trimmed region peaked at {} dB",
            quiet.peak_db()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalising_a_show_evens_the_cues_out() {
        let dir = workspace("normalize-all");
        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();

        // Three cues, twelve decibels apart.
        for (index, level) in [-30.0_f32, -18.0, -6.0].iter().enumerate() {
            let path = dir.join(format!("cue{index}.wav"));
            write_level(&path, 0.3, db_to_gain(*level));
            controller.add_audio_cue(&path);
        }
        controller.wait_for_audio();

        let outcomes = controller.normalize_all(NormalizeTarget::Rms(-20.0));
        assert_eq!(outcomes.len(), 3);

        // After normalising, every cue's played level lands on the target.
        for cue in controller.cues() {
            let levels = controller.cue_levels(cue.id).unwrap();
            let gain = cue.audio_params().unwrap().gain_db;
            let resulting = levels.rms_db() + gain;
            assert!(
                (resulting - -20.0).abs() < 0.5,
                "cue {} ended at {resulting} dB",
                cue.number
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn silent_and_unloaded_cues_are_skipped_by_normalisation() {
        let dir = workspace("normalize-silent");
        let silent = dir.join("silence.wav");
        write_level(&silent, 0.2, 0.0);

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        let silent_id = controller.add_audio_cue(&silent);
        let missing_id = controller.add_cue(Cue::audio(dir.join("ghost.wav")));
        controller.wait_for_audio();

        assert!(
            controller
                .normalize_cue(silent_id, NormalizeTarget::peak())
                .is_none()
        );
        assert!(
            controller
                .normalize_cue(missing_id, NormalizeTarget::peak())
                .is_none()
        );
        // Neither cue's gain was touched.
        assert_eq!(
            controller
                .cue(silent_id)
                .unwrap()
                .audio_params()
                .unwrap()
                .gain_db,
            0.0
        );

        let outcomes = controller.normalize_all(NormalizeTarget::loudness());
        assert!(outcomes.is_empty(), "nothing was normalisable");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_preview_does_not_change_anything() {
        let dir = workspace("normalize-preview");
        let path = dir.join("tone.wav");
        write_level(&path, 0.3, db_to_gain(-20.0));

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        let id = controller.add_audio_cue(&path);
        controller.wait_for_audio();

        let preview = controller
            .normalize_preview(id, NormalizeTarget::Peak(-10.0))
            .unwrap();
        assert!((preview.gain_db - 10.0).abs() < 0.3);
        assert_eq!(preview.previous_gain_db, 0.0);
        assert!((preview.change_db() - 10.0).abs() < 0.3);
        assert_eq!(
            controller.cue(id).unwrap().audio_params().unwrap().gain_db,
            0.0,
            "a preview must not apply itself"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalisation_reaches_a_playing_cue() {
        let dir = workspace("normalize-live");
        let path = dir.join("tone.wav");
        write_level(&path, 2.0, db_to_gain(-24.0));

        let mut controller = Controller::new();
        controller
            .attach_engine(&NullBackend::new(), &StreamRequest::new())
            .unwrap();
        let id = controller.add_audio_cue(&path);
        controller.fire(id).unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));

        controller
            .normalize_cue(id, NormalizeTarget::Peak(-6.0))
            .unwrap();
        let expected = db_to_gain(controller.cue(id).unwrap().audio_params().unwrap().gain_db);
        assert!(
            wait_until(&mut controller, |c| {
                c.active_playbacks()
                    .first()
                    .is_some_and(|p| (p.status.gain - expected).abs() < 1e-3)
            }),
            "the running playback should follow the new level"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notices_are_capped() {
        let mut controller = Controller::new();
        for index in 0..(NOTICE_HISTORY + 50) {
            controller.notify(NoticeLevel::Info, format!("message {index}"));
        }
        assert_eq!(controller.notices().len(), NOTICE_HISTORY);
        assert_eq!(
            controller.last_notice().unwrap().text,
            format!("message {}", NOTICE_HISTORY + 49)
        );
        controller.clear_notices();
        assert!(controller.notices().is_empty());
    }

    #[test]
    fn new_show_resets_the_session() {
        let (mut controller, dir) = session("reset", 2);
        controller.go().unwrap();
        assert!(wait_until(&mut controller, |c| c.active_count() == 1));

        controller.new_show();
        assert!(controller.cues().is_empty());
        assert!(!controller.is_dirty());
        assert_eq!(controller.playhead(), 0);
        assert!(wait_until(&mut controller, |c| c.active_count() == 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_non_audio_payload_would_not_be_playable() {
        // Guards the shape of the payload enum: adding a MIDI variant must not silently
        // become playable as audio.
        let cue = Cue::audio("x.wav");
        assert!(matches!(cue.payload, CuePayload::Audio(_)));
        assert!(cue.audio_params().is_some());
        let audio: &AudioCue = cue.audio_params().unwrap();
        assert_eq!(audio.path, PathBuf::from("x.wav"));
    }
}
