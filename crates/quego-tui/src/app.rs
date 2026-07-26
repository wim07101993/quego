//! Terminal frontend state and key handling.

use std::path::PathBuf;

use quego_app::{Session, open_show_into};
use quego_core::controller::{NormalizeTarget, NoticeLevel};
use quego_core::protocol::PlaybackId;
use quego_core::show::{ControlAction, Cue, CueId, FadeSpec};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::field::Field;

/// How quickly the meters fall back, per redraw. Chosen so a peak stays readable for a
/// moment without lagging behind the audio.
const METER_DECAY: f32 = 0.82;

/// Step size for the volume keys, in decibels.
const GAIN_STEP: f32 = 1.0;

/// Whether the operator is building the show or running it.
///
/// Purely a frontend distinction, mirroring the graphical frontend: the controller neither
/// knows nor cares. Show mode puts the transport centre stage and takes the editing keys
/// away, so a mistyped key during a performance cannot alter the show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Building the show: the inspector and every editing key are available.
    Edit,
    /// Running the show: a wide transport, no editing.
    Show,
}

impl Mode {
    /// True while the show is being run rather than built.
    pub fn is_show(self) -> bool {
        matches!(self, Mode::Show)
    }
}

/// Which pane has the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// The cue list.
    Cues,
    /// The list of things currently playing.
    Transport,
    /// The cue inspector.
    Inspector,
}

/// What a prompt is collecting.
#[derive(Debug, Clone, PartialEq)]
pub enum PromptKind {
    /// A filename to save the show as.
    SaveAs,
    /// A show file to open.
    OpenShow,
    /// An audio file to add as a cue.
    AddCue,
    /// A new value for one field of the selected cue.
    EditField(Field),
    /// Confirmation before discarding unsaved changes.
    ConfirmQuit,
    /// Confirmation before deleting a cue.
    ConfirmDelete(CueId),
}

/// A modal line at the bottom of the screen collecting one value.
#[derive(Debug, Clone)]
pub struct Prompt {
    /// What is being collected.
    pub kind: PromptKind,
    /// Question shown to the operator.
    pub title: String,
    /// Extra guidance, e.g. the accepted format.
    pub hint: String,
    /// What has been typed so far.
    pub input: String,
    /// Why the last attempt was rejected.
    pub error: Option<String>,
}

impl Prompt {
    /// A prompt that collects text.
    fn text(kind: PromptKind, title: impl Into<String>, input: String, hint: &str) -> Self {
        Self {
            kind,
            title: title.into(),
            hint: hint.to_string(),
            input,
            error: None,
        }
    }

    /// A prompt that only accepts yes or no.
    fn confirm(kind: PromptKind, title: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            hint: "y to confirm, n or Esc to cancel".to_string(),
            input: String::new(),
            error: None,
        }
    }

    /// True when this prompt wants a yes/no answer rather than text.
    pub fn is_confirm(&self) -> bool {
        matches!(
            self.kind,
            PromptKind::ConfirmQuit | PromptKind::ConfirmDelete(_)
        )
    }
}

/// The terminal frontend.
pub struct App {
    /// Controller, backend and audio status.
    pub session: Session,
    /// Selected row in the cue list.
    pub cursor: usize,
    /// Selected row in the transport list.
    pub transport_cursor: usize,
    /// Which pane has the keyboard.
    pub focus: Focus,
    /// Whether the inspector pane is shown.
    pub inspector: bool,
    /// Selected field within the inspector.
    pub inspector_field: usize,
    /// The active prompt, if any.
    pub prompt: Option<Prompt>,
    /// Whether the help overlay is shown.
    pub help: bool,
    /// Set when the operator has asked to leave.
    pub should_quit: bool,
    /// Smoothed output meters, one per channel.
    pub meters: Vec<f32>,
    /// What normalisation aims at, remembered for the session.
    pub normalize_target: NormalizeTarget,
    /// Whether the show is being built or run.
    pub mode: Mode,
}

impl App {
    /// Wrap a session in frontend state.
    pub fn new(session: Session) -> Self {
        Self {
            session,
            cursor: 0,
            transport_cursor: 0,
            focus: Focus::Cues,
            inspector: false,
            inspector_field: 0,
            prompt: None,
            help: false,
            should_quit: false,
            meters: Vec::new(),
            normalize_target: NormalizeTarget::loudness(),
            mode: Mode::Edit,
        }
    }

    /// Whether editing is currently offered.
    ///
    /// Checked by every editing key, so show mode cannot be worked around by muscle memory.
    pub fn editable(&self) -> bool {
        !self.mode.is_show()
    }

    /// Swap between building the show and running it.
    fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            Mode::Edit => Mode::Show,
            Mode::Show => Mode::Edit,
        };
        // The inspector is an editing tool; running the show is not the time for it.
        if self.mode.is_show() && self.inspector {
            self.inspector = false;
            self.focus = Focus::Cues;
        }
    }

    /// Refresh status and decay the meters. Called once per redraw.
    pub fn tick(&mut self) {
        self.session.controller.tick();

        let peaks = &self.session.controller.status().channel_peaks;
        if self.meters.len() != peaks.len() {
            self.meters = peaks.clone();
        } else {
            for (meter, peak) in self.meters.iter_mut().zip(peaks) {
                *meter = (*meter * METER_DECAY).max(*peak);
            }
        }

        let cue_count = self.session.controller.cues().len();
        self.cursor = self.cursor.min(cue_count.saturating_sub(1));
        let active = self.session.controller.active_count();
        self.transport_cursor = self.transport_cursor.min(active.saturating_sub(1));
        if self.inspector && cue_count == 0 {
            self.inspector = false;
            self.focus = Focus::Cues;
        }

        // Control cues show fewer fields than audio cues. Without this, moving from an audio
        // cue to a control cue would leave the cursor past the end of the list: nothing
        // would look selected, but typing would still edit the last field.
        let field_count = self.inspector_fields().len();
        self.inspector_field = self.inspector_field.min(field_count.saturating_sub(1));
    }

    /// The cue under the cursor.
    pub fn selected_cue(&self) -> Option<&Cue> {
        self.session.controller.cues().get(self.cursor)
    }

    /// The id of the cue under the cursor.
    pub fn selected_cue_id(&self) -> Option<CueId> {
        self.selected_cue().map(|cue| cue.id)
    }

    /// The playback selected in the transport list.
    pub fn selected_playback(&self) -> Option<PlaybackId> {
        self.session
            .controller
            .active_playbacks()
            .get(self.transport_cursor)
            .map(|playback| playback.playback_id)
    }

    /// The fields the inspector is showing, which depend on the selected cue's kind.
    pub fn inspector_fields(&self) -> &'static [Field] {
        match self.selected_cue() {
            Some(cue) => Field::for_cue(cue),
            None => &[],
        }
    }

    /// The inspector field under the cursor.
    pub fn selected_field(&self) -> Field {
        let fields = self.inspector_fields();
        if fields.is_empty() {
            return Field::Number;
        }
        fields[self.inspector_field.min(fields.len() - 1)]
    }

    /// Handle one key press.
    pub fn on_key(&mut self, key: KeyEvent) {
        // A prompt is modal: nothing else sees the key.
        if self.prompt.is_some() {
            self.prompt_key(key);
            return;
        }
        if self.help {
            // Any key dismisses help, so it never gets in the way mid-show.
            self.help = false;
            if matches!(key.code, KeyCode::Char('?') | KeyCode::Esc) {
                return;
            }
        }

        // Ctrl chords first, so Ctrl-S does not also type an 's'.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('s') => self.save(),
                KeyCode::Char('o') if self.editable() => self.begin_open(),
                KeyCode::Char('q') | KeyCode::Char('c') => self.begin_quit(),
                _ => {}
            }
            return;
        }

        match key.code {
            // -- transport ----------------------------------------------------------
            KeyCode::Char(' ') => self.go(),
            KeyCode::Char('f') => self.fire_selected(),
            KeyCode::Char('s') => self.stop_selected(),
            KeyCode::Char('S') => {
                self.session.controller.stop_all(FadeSpec::new(2.0));
            }
            KeyCode::Char('X') | KeyCode::Char('x') => self.session.controller.panic(),
            KeyCode::Char('p') => {
                if let Some(id) = self.selected_cue_id() {
                    self.session.controller.set_playhead_to(id);
                }
            }
            KeyCode::Char('r') => self.session.controller.rewind(),

            // -- navigation ---------------------------------------------------------
            KeyCode::Char('j') | KeyCode::Down => self.move_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_cursor(-1),
            KeyCode::PageDown => self.move_cursor(10),
            KeyCode::PageUp => self.move_cursor(-10),
            KeyCode::Char('g') | KeyCode::Home => self.jump_cursor(true),
            KeyCode::Char('G') | KeyCode::End => self.jump_cursor(false),
            KeyCode::Tab => self.cycle_focus(),

            // -- editing ------------------------------------------------------------
            KeyCode::Enter => self.activate(),
            KeyCode::Char('m') => self.toggle_mode(),

            // -- editing, all of it off limits while the show is running ------------
            KeyCode::Char('i') if self.editable() => self.toggle_inspector(),
            KeyCode::Char('a') if self.editable() => self.toggle_arm(),
            KeyCode::Char('N') if self.editable() => self.normalize_selected(),
            KeyCode::Char('M') if self.editable() => self.normalize_all(),
            KeyCode::Char('t') if self.editable() => self.cycle_normalize_target(),
            KeyCode::Char('d') if self.editable() => self.duplicate(),
            KeyCode::Char('D') if self.editable() => self.begin_delete(),
            KeyCode::Char('n') if self.editable() => self.begin_add_cue(),
            KeyCode::Char('c') if self.editable() => self.add_control_cue(),
            KeyCode::Char('J') if self.editable() => self.reorder(1),
            KeyCode::Char('K') if self.editable() => self.reorder(-1),
            KeyCode::Char('h') | KeyCode::Left => self.adjust(-1),
            KeyCode::Char('l') | KeyCode::Right => self.adjust(1),
            KeyCode::Char('-') | KeyCode::Char('_') => self.nudge_gain(-GAIN_STEP),
            KeyCode::Char('=') | KeyCode::Char('+') => self.nudge_gain(GAIN_STEP),
            KeyCode::Char('[') => self.nudge_master(-GAIN_STEP),
            KeyCode::Char(']') => self.nudge_master(GAIN_STEP),

            // -- session ------------------------------------------------------------
            KeyCode::Char('w') => self.save(),
            KeyCode::Char('W') => self.begin_save_as(),
            KeyCode::Char('o') if self.editable() => self.begin_open(),
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('q') => self.begin_quit(),
            KeyCode::Esc if self.inspector => {
                self.inspector = false;
                self.focus = Focus::Cues;
            }
            _ => {}
        }
    }

    // -- transport ---------------------------------------------------------------------

    /// Fire the cue at the playhead.
    fn go(&mut self) {
        if let Err(error) = self.session.controller.go() {
            self.session
                .controller
                .notify(NoticeLevel::Warning, error.to_string());
        }
    }

    /// Fire the cue under the cursor without moving the playhead.
    fn fire_selected(&mut self) {
        let Some(id) = self.selected_cue_id() else {
            return;
        };
        if let Err(error) = self.session.controller.fire(id) {
            self.session
                .controller
                .notify(NoticeLevel::Warning, error.to_string());
        }
    }

    /// Stop whatever the focused pane points at.
    fn stop_selected(&mut self) {
        match self.focus {
            Focus::Transport => {
                if let Some(playback) = self.selected_playback() {
                    self.session.controller.stop_playback(playback);
                }
            }
            _ => {
                if let Some(id) = self.selected_cue_id() {
                    let fade = self
                        .session
                        .controller
                        .cue(id)
                        .and_then(|cue| cue.audio_params())
                        .map(|audio| audio.fade_out)
                        .unwrap_or_else(FadeSpec::instant);
                    self.session.controller.stop_cue(id, fade);
                }
            }
        }
    }

    // -- navigation --------------------------------------------------------------------

    /// Move the cursor in the focused list.
    fn move_cursor(&mut self, delta: i32) {
        match self.focus {
            Focus::Cues => {
                let len = self.session.controller.cues().len();
                self.cursor = shift(self.cursor, delta, len);
            }
            Focus::Transport => {
                let len = self.session.controller.active_count();
                self.transport_cursor = shift(self.transport_cursor, delta, len);
            }
            Focus::Inspector => {
                let len = self.inspector_fields().len();
                self.inspector_field = shift(self.inspector_field, delta, len);
            }
        }
    }

    /// Jump to the start or end of the focused list.
    fn jump_cursor(&mut self, to_start: bool) {
        match self.focus {
            Focus::Cues => {
                let len = self.session.controller.cues().len();
                self.cursor = if to_start { 0 } else { len.saturating_sub(1) };
            }
            Focus::Transport => {
                let len = self.session.controller.active_count();
                self.transport_cursor = if to_start { 0 } else { len.saturating_sub(1) };
            }
            Focus::Inspector => {
                let len = self.inspector_fields().len();
                self.inspector_field = if to_start { 0 } else { len.saturating_sub(1) };
            }
        }
    }

    /// Move the keyboard to the next visible pane.
    fn cycle_focus(&mut self) {
        let has_transport = self.session.controller.active_count() > 0;
        self.focus = match self.focus {
            Focus::Cues if has_transport => Focus::Transport,
            Focus::Cues if self.inspector => Focus::Inspector,
            Focus::Cues => Focus::Cues,
            Focus::Transport if self.inspector => Focus::Inspector,
            Focus::Transport => Focus::Cues,
            Focus::Inspector => Focus::Cues,
        };
    }

    /// Show or hide the inspector.
    fn toggle_inspector(&mut self) {
        if self.session.controller.cues().is_empty() {
            return;
        }
        self.inspector = !self.inspector;
        self.focus = if self.inspector {
            Focus::Inspector
        } else {
            Focus::Cues
        };
    }

    // -- editing -----------------------------------------------------------------------

    /// Enter, in whichever pane has the keyboard.
    fn activate(&mut self) {
        match self.focus {
            Focus::Cues => self.toggle_inspector(),
            Focus::Transport => {
                if let Some(playback) = self.selected_playback() {
                    self.session.controller.toggle_pause(playback);
                }
            }
            Focus::Inspector => self.edit_field(),
        }
    }

    /// Edit or step the selected inspector field.
    fn edit_field(&mut self) {
        let field = self.selected_field();
        let Some(cue) = self.selected_cue() else {
            return;
        };
        match field.kind() {
            crate::field::FieldKind::Text => {
                let current = field.edit_value(cue);
                self.prompt = Some(Prompt::text(
                    PromptKind::EditField(field),
                    field.label(),
                    current,
                    field.hint(),
                ));
            }
            // Toggles and cycles change in place; typing at them would be busywork.
            _ => self.adjust(1),
        }
    }

    /// Left/right, in whichever pane has the keyboard.
    fn adjust(&mut self, delta: i32) {
        match self.focus {
            Focus::Inspector => {
                let field = self.selected_field();
                let Some(id) = self.selected_cue_id() else {
                    return;
                };
                // Volume is the one field where the arrows nudge rather than cycle, since
                // that is what an operator reaches for during a level check.
                if field == Field::Gain {
                    self.nudge_gain(delta as f32 * GAIN_STEP);
                    return;
                }
                self.session.controller.edit_cue(id, |cue| {
                    field.cycle(cue, delta);
                });
                self.push_live_gain(id);
            }
            Focus::Transport => {
                if let Some(playback) = self.selected_playback() {
                    self.session
                        .controller
                        .seek_relative(playback, delta as f64 * 5.0);
                }
            }
            Focus::Cues => self.nudge_gain(delta as f32 * GAIN_STEP),
        }
    }

    /// Change the selected cue's level, and anything it is already playing.
    fn nudge_gain(&mut self, delta: f32) {
        let Some(id) = self.selected_cue_id() else {
            return;
        };
        let current = self
            .session
            .controller
            .cue(id)
            .and_then(|cue| cue.audio_params())
            .map(|audio| audio.gain_db)
            .unwrap_or(0.0);
        let next = (current + delta).clamp(-60.0, 12.0);
        self.session.controller.set_cue_gain_db(id, next);
    }

    /// Push a cue's stored gain to its live playbacks, after an edit that may have changed it.
    fn push_live_gain(&mut self, id: CueId) {
        let gain = self
            .session
            .controller
            .cue(id)
            .and_then(|cue| cue.audio_params())
            .map(|audio| audio.gain_db);
        if let Some(gain) = gain {
            self.session.controller.set_cue_gain_db(id, gain);
        }
    }

    /// Change the master level.
    fn nudge_master(&mut self, delta: f32) {
        let next = (self.session.controller.master_gain_db() + delta).clamp(-60.0, 12.0);
        self.session
            .controller
            .set_master_gain_db(next, FadeSpec::instant());
    }

    /// Normalise the selected cue's volume to the current target.
    fn normalize_selected(&mut self) {
        let Some(id) = self.selected_cue_id() else {
            return;
        };
        let target = self.normalize_target;
        match self.session.controller.normalize_cue(id, target) {
            Some(outcome) => {
                let number = self
                    .session
                    .controller
                    .cue(id)
                    .map(|cue| cue.number.clone())
                    .unwrap_or_default();
                self.session.controller.notify(
                    NoticeLevel::Info,
                    format!(
                        "Cue {number} normalised to {:+.1} dB ({:+.1} dB)",
                        outcome.gain_db,
                        outcome.change_db()
                    ),
                );
            }
            None => self.session.controller.notify(
                NoticeLevel::Warning,
                "Nothing to normalise: the cue is silent or its audio is not loaded",
            ),
        }
    }

    /// Normalise every cue in the show.
    fn normalize_all(&mut self) {
        let target = self.normalize_target;
        self.session.controller.normalize_all(target);
    }

    /// Step through the normalisation targets.
    fn cycle_normalize_target(&mut self) {
        const TARGETS: [NormalizeTarget; 5] = [
            NormalizeTarget::Rms(-24.0),
            NormalizeTarget::Rms(-20.0),
            NormalizeTarget::Rms(-18.0),
            NormalizeTarget::Rms(-14.0),
            NormalizeTarget::Peak(-1.0),
        ];
        let index = TARGETS
            .iter()
            .position(|t| *t == self.normalize_target)
            .unwrap_or(0);
        self.normalize_target = TARGETS[(index + 1) % TARGETS.len()];
        let label = self.normalize_target_label();
        self.session
            .controller
            .notify(NoticeLevel::Info, format!("Normalise target: {label}"));
    }

    /// How the current normalisation target reads in the interface.
    pub fn normalize_target_label(&self) -> String {
        match self.normalize_target {
            NormalizeTarget::Peak(db) => format!("peak {db:.0} dBFS"),
            NormalizeTarget::Rms(db) => format!("loudness {db:.0} dB"),
        }
    }

    /// Arm or disarm the selected cue.
    fn toggle_arm(&mut self) {
        if let Some(id) = self.selected_cue_id() {
            self.session.controller.edit_cue(id, |cue| {
                cue.armed = !cue.armed;
            });
        }
    }

    /// Copy the selected cue.
    fn duplicate(&mut self) {
        if let Some(id) = self.selected_cue_id()
            && self.session.controller.duplicate_cue(id).is_some()
        {
            self.cursor += 1;
        }
    }

    /// Move the selected cue up or down the list.
    fn reorder(&mut self, delta: i32) {
        let len = self.session.controller.cues().len();
        if len < 2 {
            return;
        }
        let target = self.cursor as i32 + delta;
        if target < 0 || target >= len as i32 {
            return;
        }
        if self
            .session
            .controller
            .move_cue(self.cursor, target as usize)
        {
            self.cursor = target as usize;
        }
    }

    // -- prompts -----------------------------------------------------------------------

    /// Ask for a filename and save.
    fn begin_save_as(&mut self) {
        let current = self
            .session
            .controller
            .show_path()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        self.prompt = Some(Prompt::text(
            PromptKind::SaveAs,
            "Save show as",
            current,
            "the .quego extension is added if you leave it off",
        ));
    }

    /// Ask for a show to open.
    fn begin_open(&mut self) {
        self.prompt = Some(Prompt::text(
            PromptKind::OpenShow,
            "Open show",
            String::new(),
            "path to a .quego file",
        ));
    }

    /// Ask for an audio file to add.
    /// Find the cue a typed target refers to.
    ///
    /// Blank means "everything playing". Otherwise the input is a cue number, matched
    /// case-insensitively so that `7a` finds `7A`.
    fn resolve_target(&self, input: &str) -> Result<Option<CueId>, String> {
        let input = input.trim();
        if input.is_empty() {
            return Ok(None);
        }
        let selected = self.selected_cue_id();
        self.session
            .controller
            .cues()
            .iter()
            .find(|cue| cue.number.trim().eq_ignore_ascii_case(input))
            .map(|cue| Some(cue.id))
            .ok_or_else(|| format!("no cue is numbered {input:?}"))
            .and_then(|target| {
                if target == selected {
                    Err("a control cue cannot target itself".to_string())
                } else {
                    Ok(target)
                }
            })
    }

    /// Add a Stop cue aimed at the cue under the cursor.
    ///
    /// Stop is the action a control cue is wanted for most often; the action and target are
    /// then cycled in the inspector like any other field.
    fn add_control_cue(&mut self) {
        let target = self.selected_cue_id();
        let id = self
            .session
            .controller
            .add_cue(Cue::control(ControlAction::Stop, target));
        if let Some(index) = self.session.controller.show().index_of(id) {
            self.cursor = index;
        }
    }

    fn begin_add_cue(&mut self) {
        self.prompt = Some(Prompt::text(
            PromptKind::AddCue,
            "Add audio cue",
            String::new(),
            "path to an audio file",
        ));
    }

    /// Confirm before deleting.
    fn begin_delete(&mut self) {
        let Some(cue) = self.selected_cue() else {
            return;
        };
        let title = format!("Delete cue {} \"{}\"?", cue.number, cue.display_name());
        let id = cue.id;
        self.prompt = Some(Prompt::confirm(PromptKind::ConfirmDelete(id), title));
    }

    /// Leave, asking first if there is unsaved work.
    fn begin_quit(&mut self) {
        if self.session.controller.is_dirty() {
            self.prompt = Some(Prompt::confirm(
                PromptKind::ConfirmQuit,
                "Quit without saving? Changes will be lost.",
            ));
        } else {
            self.should_quit = true;
        }
    }

    /// Save, asking for a filename if the show has never been saved.
    fn save(&mut self) {
        if self.session.controller.show_path().is_none() {
            self.begin_save_as();
            return;
        }
        // Record the open device so the show comes back on the same rig.
        self.session.remember_output();
        if let Err(error) = self.session.controller.save() {
            self.session
                .controller
                .notify(NoticeLevel::Error, error.to_string());
        }
    }

    /// Handle a key while a prompt is up.
    fn prompt_key(&mut self, key: KeyEvent) {
        let Some(prompt) = self.prompt.as_mut() else {
            return;
        };

        if prompt.is_confirm() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let kind = prompt.kind.clone();
                    self.prompt = None;
                    self.confirm(kind);
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => self.prompt = None,
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Esc => self.prompt = None,
            KeyCode::Enter => {
                let kind = prompt.kind.clone();
                let input = prompt.input.clone();
                match self.submit(kind, &input) {
                    Ok(()) => self.prompt = None,
                    // Keep the prompt up with the reason, so a typo can be corrected
                    // rather than retyped.
                    Err(message) => {
                        if let Some(prompt) = self.prompt.as_mut() {
                            prompt.error = Some(message);
                        }
                    }
                }
            }
            KeyCode::Backspace => {
                prompt.input.pop();
                prompt.error = None;
            }
            KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Ctrl-U clears the line, as in a shell.
                if c == 'u' {
                    prompt.input.clear();
                    prompt.error = None;
                }
            }
            KeyCode::Char(c) => {
                prompt.input.push(c);
                prompt.error = None;
            }
            _ => {}
        }
    }

    /// Act on a confirmed yes/no prompt.
    fn confirm(&mut self, kind: PromptKind) {
        match kind {
            PromptKind::ConfirmQuit => self.should_quit = true,
            PromptKind::ConfirmDelete(id) => {
                self.session.controller.remove_cue(id);
                self.session.controller.prune_clips();
                let len = self.session.controller.cues().len();
                self.cursor = self.cursor.min(len.saturating_sub(1));
                if len == 0 {
                    self.inspector = false;
                    self.focus = Focus::Cues;
                }
            }
            _ => {}
        }
    }

    /// Act on a submitted text prompt, returning a message if the input will not do.
    fn submit(&mut self, kind: PromptKind, input: &str) -> Result<(), String> {
        match kind {
            PromptKind::SaveAs => {
                let path = PathBuf::from(input.trim());
                if path.as_os_str().is_empty() {
                    return Err("a filename is needed".to_string());
                }
                self.session.remember_output();
                self.session
                    .controller
                    .save_as(path)
                    .map_err(|error| error.to_string())
            }
            PromptKind::OpenShow => {
                let path = PathBuf::from(input.trim());
                if path.as_os_str().is_empty() {
                    return Err("a filename is needed".to_string());
                }
                if !open_show_into(&mut self.session.controller, &path) {
                    return Err(format!("cannot open {}", path.display()));
                }
                self.cursor = 0;
                self.inspector = false;
                self.focus = Focus::Cues;
                Ok(())
            }
            PromptKind::AddCue => {
                let path = PathBuf::from(input.trim());
                if path.as_os_str().is_empty() {
                    return Err("a filename is needed".to_string());
                }
                if !path.exists() {
                    return Err(format!("{} does not exist", path.display()));
                }
                let id = self.session.controller.add_audio_cue(&path);
                if let Some(error) = self.session.controller.cue_error(id) {
                    // The cue is kept so the path can be corrected in the inspector.
                    return Err(error.to_string());
                }
                self.cursor = self.session.controller.cues().len().saturating_sub(1);
                Ok(())
            }
            PromptKind::EditField(Field::ControlTarget) => {
                let Some(id) = self.selected_cue_id() else {
                    return Err("no cue is selected".to_string());
                };
                let target = self.resolve_target(input)?;
                self.session.controller.edit_cue(id, |cue| {
                    if let Some(control) = cue.control_params_mut() {
                        control.target = target;
                    }
                });
                Ok(())
            }
            PromptKind::EditField(field) => {
                let Some(id) = self.selected_cue_id() else {
                    return Err("no cue is selected".to_string());
                };
                let result = self
                    .session
                    .controller
                    .edit_cue(id, |cue| field.apply(cue, input))
                    .unwrap_or_else(|| Err("no cue is selected".to_string()));
                if result.is_ok() {
                    self.push_live_gain(id);
                }
                result
            }
            PromptKind::ConfirmQuit | PromptKind::ConfirmDelete(_) => Ok(()),
        }
    }

    /// A one-line hint for the status bar, describing what the focused pane does.
    pub fn focus_hint(&self) -> &'static str {
        match self.focus {
            Focus::Cues => "space GO · f fire · s stop · i inspect · ? help",
            Focus::Transport => "Enter pause · s stop · ←/→ seek · Tab back to cues",
            Focus::Inspector => "j/k field · Enter edit · h/l change · Esc close",
        }
    }
}

/// Move an index by `delta`, clamped to `len`.
fn shift(index: usize, delta: i32, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let next = index as i64 + delta as i64;
    next.clamp(0, len as i64 - 1) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use quego_app::{BackendKind, SessionArgs};
    use quego_core::protocol::VoicePhase;
    use std::io::Write;

    fn write_wav(path: &std::path::Path, seconds: f64) {
        write_wav_amplitude(path, seconds, 12_000);
    }

    /// Write a square wave at an exact amplitude, so levels are known.
    fn write_wav_amplitude(path: &std::path::Path, seconds: f64, amplitude: i16) {
        let rate = 48_000u32;
        let frames = (seconds * rate as f64) as usize;
        let mut file = std::fs::File::create(path).unwrap();
        let data_len = (frames * 2) as u32;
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
        for _frame in 0..frames {
            let sample = if _frame % 2 == 0 {
                amplitude
            } else {
                -amplitude
            };
            file.write_all(&sample.to_le_bytes()).unwrap();
        }
    }

    fn workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("quego-tui-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An app with a silent engine and `count` one-second cues.
    fn app(name: &str, count: usize) -> (App, PathBuf) {
        let dir = workspace(name);
        let mut args = SessionArgs::default();
        args.audio.backend = BackendKind::Null;
        let session = Session::start(&args, None).unwrap();
        let mut app = App::new(session);
        for index in 0..count {
            let path = dir.join(format!("cue{index}.wav"));
            write_wav(&path, 1.0);
            app.session.controller.add_audio_cue(&path);
        }
        (app, dir)
    }

    fn press(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn press_char(app: &mut App, c: char) {
        press(app, KeyCode::Char(c));
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press_char(app, c);
        }
    }

    /// Pump until `predicate` holds.
    fn wait_until(app: &mut App, predicate: impl Fn(&App) -> bool) -> bool {
        for _ in 0..200 {
            app.tick();
            if predicate(app) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn cursor_movement_stays_in_range() {
        let (mut app, dir) = app("cursor", 3);
        assert_eq!(app.cursor, 0);
        press_char(&mut app, 'k');
        assert_eq!(app.cursor, 0, "cannot go above the first cue");

        press_char(&mut app, 'j');
        press_char(&mut app, 'j');
        press_char(&mut app, 'j');
        press_char(&mut app, 'j');
        assert_eq!(app.cursor, 2, "cannot go past the last cue");

        press_char(&mut app, 'g');
        assert_eq!(app.cursor, 0);
        press_char(&mut app, 'G');
        assert_eq!(app.cursor, 2);
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.cursor, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn space_fires_the_playhead_cue() {
        let (mut app, dir) = app("go", 2);
        press_char(&mut app, ' ');
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_count()
            == 1));
        assert_eq!(app.session.controller.playhead(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn f_fires_the_selected_cue_without_moving_the_playhead() {
        let (mut app, dir) = app("fire", 3);
        press_char(&mut app, 'j');
        press_char(&mut app, 'j');
        press_char(&mut app, 'f');
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_count()
            == 1));
        assert_eq!(app.session.controller.playhead(), 0, "playhead unmoved");
        assert_eq!(
            app.session.controller.active_playbacks()[0].cue_id,
            app.session.controller.cues()[2].id
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn s_stops_the_selected_cue_and_capital_s_stops_everything() {
        let (mut app, dir) = app("stop", 2);
        press_char(&mut app, ' ');
        press_char(&mut app, ' ');
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_count()
            == 2));

        press_char(&mut app, 's');
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_count()
            == 1));

        press_char(&mut app, 'X');
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_count()
            == 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn volume_keys_change_the_selected_cue() {
        let (mut app, dir) = app("volume", 1);
        let id = app.session.controller.cues()[0].id;
        press_char(&mut app, '-');
        press_char(&mut app, '-');
        assert_eq!(
            app.session
                .controller
                .cue(id)
                .unwrap()
                .audio_params()
                .unwrap()
                .gain_db,
            -2.0
        );
        press_char(&mut app, '=');
        assert_eq!(
            app.session
                .controller
                .cue(id)
                .unwrap()
                .audio_params()
                .unwrap()
                .gain_db,
            -1.0
        );

        // And they stop at the ends of the fader.
        for _ in 0..100 {
            press_char(&mut app, '-');
        }
        assert_eq!(
            app.session
                .controller
                .cue(id)
                .unwrap()
                .audio_params()
                .unwrap()
                .gain_db,
            -60.0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bracket_keys_change_the_master() {
        let (mut app, dir) = app("master", 1);
        press_char(&mut app, '[');
        press_char(&mut app, '[');
        assert_eq!(app.session.controller.master_gain_db(), -2.0);
        press_char(&mut app, ']');
        assert_eq!(app.session.controller.master_gain_db(), -1.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn n_normalises_the_selected_cue() {
        let (mut app, dir) = app("normalize", 2);
        let id = app.session.controller.cues()[0].id;
        // The test tone is well below full scale, so normalising must raise it.
        assert_eq!(
            app.session
                .controller
                .cue(id)
                .unwrap()
                .audio_params()
                .unwrap()
                .gain_db,
            0.0
        );

        press_char(&mut app, 'N');
        let gain = app
            .session
            .controller
            .cue(id)
            .unwrap()
            .audio_params()
            .unwrap()
            .gain_db;
        assert_ne!(gain, 0.0, "the level should have moved");

        // The real invariant: the played level now sits on the target.
        let levels = app.session.controller.cue_levels(id).unwrap();
        let target = app.normalize_target.level_db();
        assert!(
            (levels.rms_db() + gain - target).abs() < 0.5,
            "ended at {} dB, wanted {target} dB",
            levels.rms_db() + gain
        );

        // Only the selected cue moved.
        let other = app.session.controller.cues()[1].id;
        assert_eq!(
            app.session
                .controller
                .cue(other)
                .unwrap()
                .audio_params()
                .unwrap()
                .gain_db,
            0.0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m_normalises_every_cue() {
        let (mut app, dir) = app("normalize-all-key", 3);
        press_char(&mut app, 'M');
        for cue in app.session.controller.cues() {
            assert_ne!(
                cue.audio_params().unwrap().gain_db,
                0.0,
                "cue {} was not normalised",
                cue.number
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn t_cycles_the_normalisation_target() {
        let (mut app, dir) = app("normalize-target", 1);
        let first = app.normalize_target;
        press_char(&mut app, 't');
        assert_ne!(app.normalize_target, first);

        // It comes back around rather than running off the end.
        for _ in 0..10 {
            press_char(&mut app, 't');
        }
        assert!(!app.normalize_target_label().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalising_a_silent_cue_says_so_rather_than_failing() {
        let (mut app, dir) = app("normalize-silent-key", 1);
        // Replace the cue's file with silence.
        let silent = dir.join("silent.wav");
        write_wav_amplitude(&silent, 0.3, 0);
        let id = app.session.controller.cues()[0].id;
        app.session.controller.edit_cue(id, |cue| {
            cue.audio_params_mut().unwrap().path = silent.clone();
        });

        press_char(&mut app, 'N');
        assert_eq!(
            app.session
                .controller
                .cue(id)
                .unwrap()
                .audio_params()
                .unwrap()
                .gain_db,
            0.0,
            "a silent cue's level must be left alone"
        );
        assert!(
            app.session
                .controller
                .notices()
                .iter()
                .any(|n| n.level == NoticeLevel::Warning),
            "and the operator should be told"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m_switches_between_edit_and_show_mode() {
        let (mut app, dir) = app("mode-toggle", 1);
        assert_eq!(app.mode, Mode::Edit);
        press_char(&mut app, 'm');
        assert_eq!(app.mode, Mode::Show);
        press_char(&mut app, 'm');
        assert_eq!(app.mode, Mode::Edit);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The inspector is an editing tool, so switching to show mode puts it away.
    #[test]
    fn show_mode_closes_the_inspector() {
        let (mut app, dir) = app("mode-inspector", 1);
        press_char(&mut app, 'i');
        assert!(app.inspector);

        press_char(&mut app, 'm');
        assert!(!app.inspector, "show mode should close the inspector");
        assert_eq!(app.focus, Focus::Cues);

        // And it must stay closed while the show is running.
        press_char(&mut app, 'i');
        assert!(
            !app.inspector,
            "the inspector should not reopen in show mode"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole point of the separation: a stray key cannot alter the show mid-performance.
    #[test]
    fn show_mode_refuses_structural_edits() {
        let (mut app, dir) = app("mode-locked", 2);
        let before: Vec<CueId> = app.session.controller.cues().iter().map(|c| c.id).collect();
        let armed = app.session.controller.cues()[0].armed;
        press_char(&mut app, 'm');

        for key in ['n', 'c', 'd', 'D', 'J', 'K', 'a', 'N', 'M'] {
            press_char(&mut app, key);
        }

        let after: Vec<CueId> = app.session.controller.cues().iter().map(|c| c.id).collect();
        assert_eq!(after, before, "the cue list must be untouched in show mode");
        assert_eq!(
            app.session.controller.cues()[0].armed,
            armed,
            "arming is an edit too"
        );
        assert!(app.prompt.is_none(), "no editing prompt should have opened");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Show mode is a lock on editing, not on running: the transport has to keep working.
    #[test]
    fn show_mode_still_runs_the_show() {
        let (mut app, dir) = app("mode-transport", 2);
        press_char(&mut app, 'm');

        press_char(&mut app, ' ');
        assert!(
            wait_until(&mut app, |a| a.session.controller.active_count() == 1),
            "GO must still fire in show mode"
        );

        // Riding a level is a performance action, not an edit.
        let id = app.session.controller.cues()[0].id;
        let before = app
            .session
            .controller
            .cue(id)
            .unwrap()
            .audio_params()
            .unwrap()
            .gain_db;
        press_char(&mut app, '-');
        let after = app
            .session
            .controller
            .cue(id)
            .unwrap()
            .audio_params()
            .unwrap()
            .gain_db;
        assert!(after < before, "the per-cue fader should still move");

        press_char(&mut app, 'x');
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_count()
            == 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn c_adds_a_control_cue_aimed_at_the_selected_cue() {
        let (mut app, dir) = app("control-add", 1);
        let target = app.session.controller.cues()[0].id;

        press_char(&mut app, 'c');

        assert_eq!(app.session.controller.cues().len(), 2);
        let control = app.session.controller.cues()[1]
            .control_params()
            .expect("the new cue should be a control cue");
        assert_eq!(control.action, ControlAction::Stop);
        assert_eq!(control.target, Some(target), "it should aim at the cursor");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A control cue has no file, level or patch, so those fields must not be offered.
    #[test]
    fn the_inspector_shows_different_fields_for_a_control_cue() {
        let (mut app, dir) = app("control-fields", 1);
        press_char(&mut app, 'c');
        app.cursor = 1;

        let fields = app.inspector_fields();
        assert!(fields.contains(&Field::ControlAction));
        assert!(fields.contains(&Field::ControlTarget));
        assert!(
            !fields.contains(&Field::Path),
            "a control cue has no audio file"
        );
        assert!(!fields.contains(&Field::Routing));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Moving from an audio cue to a shorter control cue must not leave the cursor past the
    /// end, where the highlight and the field being edited would disagree.
    #[test]
    fn the_inspector_cursor_is_clamped_when_the_cue_kind_changes() {
        let (mut app, dir) = app("control-clamp", 1);
        press_char(&mut app, 'c');

        app.cursor = 0;
        app.inspector_field = Field::ALL.len() - 1;
        app.tick();
        assert_eq!(app.selected_field(), *Field::ALL.last().unwrap());

        app.cursor = 1;
        app.tick();
        let fields = app.inspector_fields();
        assert!(
            app.inspector_field < fields.len(),
            "cursor should be pulled in"
        );
        assert_eq!(app.selected_field(), fields[app.inspector_field]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_control_action_cycles_in_place() {
        let (mut app, dir) = app("control-cycle", 1);
        press_char(&mut app, 'c');
        app.cursor = 1;
        let id = app.session.controller.cues()[1].id;

        let position = app
            .inspector_fields()
            .iter()
            .position(|f| *f == Field::ControlAction)
            .unwrap();
        app.inspector_field = position;
        app.focus = Focus::Inspector;
        app.inspector = true;

        press_char(&mut app, 'l');
        let action = app
            .session
            .controller
            .cue(id)
            .unwrap()
            .control_params()
            .unwrap()
            .action;
        assert_ne!(action, ControlAction::Stop, "the action should have moved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The target is typed as a cue number, because a uuid means nothing to an operator.
    #[test]
    fn the_control_target_is_set_by_cue_number() {
        let (mut app, dir) = app("control-target", 2);
        let first = app.session.controller.cues()[0].id;
        app.session
            .controller
            .edit_cue(first, |cue| cue.number = "7A".to_string());

        app.cursor = 1;
        press_char(&mut app, 'c');
        app.cursor = 2;
        let control_id = app.session.controller.cues()[2].id;

        assert_eq!(
            app.resolve_target("7a").unwrap(),
            Some(first),
            "matched loosely"
        );
        assert!(
            app.resolve_target("nope").is_err(),
            "unknown numbers rejected"
        );

        app.session.controller.edit_cue(control_id, |cue| {
            cue.control_params_mut().unwrap().target = Some(first);
        });
        assert_eq!(
            app.session
                .controller
                .cue(control_id)
                .unwrap()
                .control_params()
                .unwrap()
                .target,
            Some(first)
        );

        // Blank means everything that is playing.
        assert_eq!(app.resolve_target("  ").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_control_cue_cannot_be_pointed_at_itself() {
        let (mut app, dir) = app("control-self", 1);
        press_char(&mut app, 'c');
        app.cursor = 1;
        app.session
            .controller
            .edit_cue(app.session.controller.cues()[1].id, |cue| {
                cue.number = "9".to_string()
            });

        assert!(
            app.resolve_target("9").is_err(),
            "self-targeting should be refused at the prompt"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_toggles_arming() {
        let (mut app, dir) = app("arm", 1);
        let id = app.session.controller.cues()[0].id;
        assert!(app.session.controller.cue(id).unwrap().armed);
        press_char(&mut app, 'a');
        assert!(!app.session.controller.cue(id).unwrap().armed);
        press_char(&mut app, 'a');
        assert!(app.session.controller.cue(id).unwrap().armed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cues_can_be_reordered() {
        let (mut app, dir) = app("reorder", 3);
        let first = app.session.controller.cues()[0].id;
        press_char(&mut app, 'J');
        assert_eq!(app.cursor, 1);
        assert_eq!(app.session.controller.cues()[1].id, first);
        press_char(&mut app, 'K');
        assert_eq!(app.cursor, 0);
        assert_eq!(app.session.controller.cues()[0].id, first);

        // And it stops at the ends.
        press_char(&mut app, 'K');
        assert_eq!(app.cursor, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicating_moves_the_cursor_to_the_copy() {
        let (mut app, dir) = app("duplicate", 1);
        press_char(&mut app, 'd');
        assert_eq!(app.session.controller.cues().len(), 2);
        assert_eq!(app.cursor, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_asks_first() {
        let (mut app, dir) = app("delete", 2);
        press_char(&mut app, 'D');
        assert!(app.prompt.is_some(), "should ask before deleting");
        assert!(app.prompt.as_ref().unwrap().is_confirm());

        // Declining leaves the cue alone.
        press_char(&mut app, 'n');
        assert!(app.prompt.is_none());
        assert_eq!(app.session.controller.cues().len(), 2);

        // Confirming removes it.
        press_char(&mut app, 'D');
        press_char(&mut app, 'y');
        assert!(app.prompt.is_none());
        assert_eq!(app.session.controller.cues().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_inspector_edits_a_text_field() {
        let (mut app, dir) = app("inspect", 1);
        let id = app.session.controller.cues()[0].id;

        press_char(&mut app, 'i');
        assert!(app.inspector);
        assert_eq!(app.focus, Focus::Inspector);

        // Walk to the name field and retype it.
        while app.selected_field() != Field::Name {
            press_char(&mut app, 'j');
        }
        press(&mut app, KeyCode::Enter);
        assert!(app.prompt.is_some(), "a text field opens a prompt");

        // Clear the pre-filled value and type a new one.
        for _ in 0..40 {
            press(&mut app, KeyCode::Backspace);
        }
        type_text(&mut app, "Thunder");
        press(&mut app, KeyCode::Enter);

        assert!(app.prompt.is_none());
        assert_eq!(app.session.controller.cue(id).unwrap().name, "Thunder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rejected_edit_keeps_the_prompt_open_with_a_reason() {
        let (mut app, dir) = app("reject", 1);
        press_char(&mut app, 'i');
        while app.selected_field() != Field::Gain {
            press_char(&mut app, 'j');
        }
        press(&mut app, KeyCode::Enter);
        for _ in 0..20 {
            press(&mut app, KeyCode::Backspace);
        }
        type_text(&mut app, "loud");
        press(&mut app, KeyCode::Enter);

        let prompt = app.prompt.as_ref().expect("prompt should stay open");
        assert!(prompt.error.is_some(), "and say why");
        assert_eq!(prompt.input, "loud", "so the typo can be corrected");

        // Fixing it commits.
        for _ in 0..8 {
            press(&mut app, KeyCode::Backspace);
        }
        type_text(&mut app, "-6");
        press(&mut app, KeyCode::Enter);
        assert!(app.prompt.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_cancels_a_prompt() {
        let (mut app, dir) = app("cancel", 1);
        let id = app.session.controller.cues()[0].id;
        let before = app.session.controller.cue(id).unwrap().name.clone();

        press_char(&mut app, 'i');
        while app.selected_field() != Field::Name {
            press_char(&mut app, 'j');
        }
        press(&mut app, KeyCode::Enter);
        type_text(&mut app, "nonsense");
        press(&mut app, KeyCode::Esc);

        assert!(app.prompt.is_none());
        assert_eq!(app.session.controller.cue(id).unwrap().name, before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_inspector_cycles_a_choice_field_in_place() {
        let (mut app, dir) = app("cycle", 1);
        let id = app.session.controller.cues()[0].id;
        press_char(&mut app, 'i');
        while app.selected_field() != Field::Continue {
            press_char(&mut app, 'j');
        }
        let before = app.session.controller.cue(id).unwrap().continue_mode;
        press(&mut app, KeyCode::Enter);
        assert!(
            app.prompt.is_none(),
            "a choice field must not open a prompt"
        );
        assert_ne!(
            app.session.controller.cue(id).unwrap().continue_mode,
            before
        );

        // h and l step it both ways.
        press_char(&mut app, 'h');
        assert_eq!(
            app.session.controller.cue(id).unwrap().continue_mode,
            before
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_closes_the_inspector() {
        let (mut app, dir) = app("close", 1);
        press_char(&mut app, 'i');
        assert!(app.inspector);
        press(&mut app, KeyCode::Esc);
        assert!(!app.inspector);
        assert_eq!(app.focus, Focus::Cues);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn focus_moves_to_the_transport_and_back() {
        let (mut app, dir) = app("focus", 2);
        assert_eq!(app.focus, Focus::Cues);
        // With nothing playing there is nowhere to go.
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Cues);

        press_char(&mut app, ' ');
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_count()
            == 1));
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Transport);

        // Enter pauses the selected playback.
        press(&mut app, KeyCode::Enter);
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_playbacks()
            .first()
            .is_some_and(|p| p.status.phase == VoicePhase::Paused)));

        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Cues);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quitting_a_dirty_show_asks_first() {
        let (mut app, dir) = app("quit", 1);
        assert!(app.session.controller.is_dirty(), "adding a cue dirtied it");

        press_char(&mut app, 'q');
        assert!(!app.should_quit);
        assert!(app.prompt.is_some());

        press_char(&mut app, 'n');
        assert!(!app.should_quit);

        press_char(&mut app, 'q');
        press_char(&mut app, 'y');
        assert!(app.should_quit);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quitting_a_clean_show_leaves_at_once() {
        let mut args = SessionArgs::default();
        args.audio.backend = BackendKind::Null;
        let session = Session::start(&args, None).unwrap();
        let mut app = App::new(session);
        assert!(!app.session.controller.is_dirty());
        press_char(&mut app, 'q');
        assert!(app.should_quit);
    }

    #[test]
    fn saving_and_reopening_works_through_the_prompts() {
        let (mut app, dir) = app("save", 2);
        let target = dir.join("act1");

        press_char(&mut app, 'W');
        type_text(&mut app, &target.display().to_string());
        press(&mut app, KeyCode::Enter);

        assert!(app.prompt.is_none(), "the save should have been accepted");
        assert!(!app.session.controller.is_dirty());
        assert!(dir.join("act1.quego").exists());

        // Reopening restores the cues.
        press_char(&mut app, 'o');
        type_text(&mut app, &dir.join("act1.quego").display().to_string());
        press(&mut app, KeyCode::Enter);
        assert!(app.prompt.is_none());
        assert_eq!(app.session.controller.cues().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unsaved_show_asks_for_a_name_when_saving() {
        let (mut app, dir) = app("unsaved", 1);
        press_char(&mut app, 'w');
        assert!(
            matches!(
                app.prompt.as_ref().map(|p| &p.kind),
                Some(PromptKind::SaveAs)
            ),
            "should ask for a filename"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adding_a_cue_rejects_a_missing_file() {
        let (mut app, dir) = app("add", 1);
        press_char(&mut app, 'n');
        type_text(&mut app, "/nonexistent/quego/ghost.wav");
        press(&mut app, KeyCode::Enter);

        let prompt = app.prompt.as_ref().expect("prompt should stay open");
        assert!(prompt.error.is_some());
        assert_eq!(app.session.controller.cues().len(), 1, "no cue was added");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adding_a_real_file_selects_the_new_cue() {
        let (mut app, dir) = app("add-real", 1);
        let extra = dir.join("extra.wav");
        write_wav(&extra, 0.5);

        press_char(&mut app, 'n');
        type_text(&mut app, &extra.display().to_string());
        press(&mut app, KeyCode::Enter);

        assert!(app.prompt.is_none());
        assert_eq!(app.session.controller.cues().len(), 2);
        assert_eq!(app.cursor, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn help_opens_and_any_key_dismisses_it() {
        let (mut app, dir) = app("help", 1);
        press_char(&mut app, '?');
        assert!(app.help);
        press_char(&mut app, '?');
        assert!(!app.help);

        press_char(&mut app, '?');
        // A key that would otherwise do something only dismisses the overlay.
        press_char(&mut app, 'j');
        assert!(!app.help);
        assert_eq!(app.cursor, 0, "the dismissing key should not also act");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn meters_decay_between_frames() {
        let (mut app, dir) = app("meters", 1);
        app.tick();
        let channels = app.session.controller.output_channels() as usize;
        assert_eq!(app.meters.len(), channels);

        // Force a peak, then confirm it falls back rather than sticking.
        app.meters = vec![1.0; channels];
        for _ in 0..10 {
            app.tick();
        }
        assert!(
            app.meters.iter().all(|m| *m < 0.5),
            "meters should decay: {:?}",
            app.meters
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_show_takes_keys_without_panicking() {
        let mut args = SessionArgs::default();
        args.audio.backend = BackendKind::Null;
        let session = Session::start(&args, None).unwrap();
        let mut app = App::new(session);

        for code in [
            KeyCode::Char(' '),
            KeyCode::Char('f'),
            KeyCode::Char('s'),
            KeyCode::Char('i'),
            KeyCode::Char('a'),
            KeyCode::Char('d'),
            KeyCode::Char('D'),
            KeyCode::Char('J'),
            KeyCode::Char('-'),
            KeyCode::Char('='),
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::Down,
            KeyCode::Up,
        ] {
            press(&mut app, code);
            app.tick();
        }
        assert!(app.session.controller.cues().is_empty());
        assert!(!app.inspector, "there is nothing to inspect");
    }
}
