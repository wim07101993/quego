//! Terminal frontend state and key handling.

use std::path::PathBuf;

use quego_app::{Session, open_show_into};
use quego_core::controller::{NormalizeTarget, NoticeLevel};
use quego_core::protocol::PlaybackId;
use quego_core::show::{Cue, CueId, FadeSpec};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::field::Field;

mod actions;
mod prompts;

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
                KeyCode::Char('o') => self.begin_open(),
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
            KeyCode::Char('i') => self.toggle_inspector(),
            KeyCode::Char('a') => self.toggle_arm(),
            KeyCode::Char('N') => self.normalize_selected(),
            KeyCode::Char('M') => self.normalize_all(),
            KeyCode::Char('t') => self.cycle_normalize_target(),
            KeyCode::Char('d') => self.duplicate(),
            KeyCode::Char('D') => self.begin_delete(),
            KeyCode::Char('n') => self.begin_add_cue(),
            KeyCode::Char('c') => self.add_control_cue(),
            KeyCode::Char('J') => self.reorder(1),
            KeyCode::Char('K') => self.reorder(-1),
            KeyCode::Char('h') | KeyCode::Left => self.adjust(-1),
            KeyCode::Char('l') | KeyCode::Right => self.adjust(1),
            KeyCode::Char('-') | KeyCode::Char('_') => self.nudge_gain(-GAIN_STEP),
            KeyCode::Char('=') | KeyCode::Char('+') => self.nudge_gain(GAIN_STEP),
            KeyCode::Char('[') => self.nudge_master(-GAIN_STEP),
            KeyCode::Char(']') => self.nudge_master(GAIN_STEP),

            // -- session ------------------------------------------------------------
            KeyCode::Char('w') => self.save(),
            KeyCode::Char('W') => self.begin_save_as(),
            KeyCode::Char('o') => self.begin_open(),
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('q') => self.begin_quit(),
            KeyCode::Esc if self.inspector => {
                self.inspector = false;
                self.focus = Focus::Cues;
            }
            _ => {}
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
    use quego_core::show::ControlAction;
    use quego_test_support::{write_cue_wav, write_square};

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
            write_cue_wav(&path, 1.0);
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
        write_square(&silent, 0.3, 48_000, 0);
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

    /// Every editing action, checked in one place.
    ///
    /// The graphical frontend's lock leaked once because a button called an action directly
    /// and walked past a greyed-out menu entry. The guards live in the actions here for the
    /// same reason, and listing them means a new one has to be added to this test.
    #[test]
    fn show_mode_locks_every_editing_action() {
        let (mut app, dir) = app("tui-lock-all", 3);
        let before: Vec<Cue> = app.session.controller.cues().to_vec();
        app.cursor = 1;
        app.mode = Mode::Show;

        app.toggle_inspector();
        app.toggle_arm();
        app.normalize_selected();
        app.normalize_all();
        app.cycle_normalize_target();
        app.duplicate();
        app.reorder(1);
        app.add_control_cue();
        app.begin_add_cue();
        app.begin_delete();
        app.begin_open();

        assert_eq!(
            app.session.controller.cues(),
            before.as_slice(),
            "no editing action may change the show while it is running"
        );
        assert!(!app.inspector, "the inspector is an editing tool");
        assert!(app.prompt.is_none(), "and no editing prompt may open");

        // Non-vacuity: the same calls do bite in edit mode.
        app.mode = Mode::Edit;
        app.duplicate();
        assert_eq!(
            app.session.controller.cues().len(),
            4,
            "editing should work again, or this test proves nothing"
        );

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
        write_cue_wav(&extra, 0.5);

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
