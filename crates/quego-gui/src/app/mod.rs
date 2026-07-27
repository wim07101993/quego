//! The graphical frontend.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use egui::{RichText, Ui};
use quego_app::{Session, open_show_into};
use quego_core::controller::{Controller, NormalizeTarget, NoticeLevel};
use quego_core::show::{
    ControlAction, Cue, CueId, FadeCurve, FadeSpec, SHOW_EXTENSION, SHOW_FILE_KIND,
};

mod inspector;
mod modals;
mod panels;

/// How often to redraw. Enough for meters to look continuous.
const FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// Meter fall-back per frame.
const METER_DECAY: f32 = 0.82;

/// Fade used by the "stop all" button, in seconds.
const STOP_ALL_FADE: f64 = 2.0;

/// Which modal window is open, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Modal {
    /// Choosing an audio device.
    AudioDevice,
    /// Show notes and production information.
    ShowNotes,
    /// The keyboard shortcut list.
    Shortcuts,
    /// Confirming that unsaved changes may be discarded.
    ConfirmQuit,
}

/// The keys read in one frame, gathered in a single `input` call.
struct Keys {
    command: bool,
    space: bool,
    enter: bool,
    escape: bool,
    up: bool,
    down: bool,
    s: bool,
    o: bool,
    home: bool,
    m: bool,
    delete: bool,
}

/// A pending device change being assembled in the audio dialog.
#[derive(Debug, Clone, Default)]
struct DeviceForm {
    host: Option<String>,
    device: Option<String>,
    sample_rate: Option<u32>,
    channels: Option<u16>,
    buffer_frames: Option<u32>,
    error: Option<String>,
}

/// Whether the operator is building the show or running it.
///
/// Purely a frontend distinction: the controller neither knows nor cares. Show mode puts the
/// transport within easy reach and takes the editing controls off screen, so that a stray
/// click during a performance cannot reorder or delete anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Building the show: the inspector and every editing action are available.
    Edit,
    /// Running the show: big transport controls, no editing.
    Show,
}

impl Mode {
    /// True while the show is being run rather than built.
    fn is_show(self) -> bool {
        matches!(self, Mode::Show)
    }
}

/// What a file dialog came back with, handed from the dialog thread to the next frame.
enum DialogOutcome {
    SaveAs(PathBuf),
    OpenShow(PathBuf),
    AddCues(Vec<PathBuf>),
}

/// The graphical frontend.
pub struct QuegoApp {
    session: Session,
    selected: Option<CueId>,
    modal: Option<Modal>,
    device_form: DeviceForm,
    meters: Vec<f32>,
    /// What normalisation aims at, remembered for the session.
    normalize_target: NormalizeTarget,
    /// Set once the operator has confirmed they want to leave with unsaved work.
    allow_close: bool,
    /// The file dialog currently on screen, if any. See [`QuegoApp::spawn_dialog`].
    dialog: Option<mpsc::Receiver<DialogOutcome>>,
    /// Set when "Save and quit" is waiting on a save dialog to name the file.
    quit_when_saved: bool,
    /// Whether the show is being built or run.
    mode: Mode,
}

impl QuegoApp {
    /// Wrap a session in frontend state.
    pub fn new(session: Session) -> Self {
        let selected = session.controller.cues().first().map(|cue| cue.id);
        Self {
            session,
            selected,
            modal: None,
            device_form: DeviceForm::default(),
            meters: Vec::new(),
            normalize_target: NormalizeTarget::loudness(),
            allow_close: false,
            dialog: None,
            quit_when_saved: false,
            mode: Mode::Edit,
        }
    }

    /// Whether editing is currently offered.
    ///
    /// Every editing action checks this, so a key binding cannot reach round the hidden
    /// menus and change the show mid-performance.
    fn editable(&self) -> bool {
        !self.mode.is_show()
    }

    /// Swap between building the show and running it.
    fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            Mode::Edit => Mode::Show,
            Mode::Show => Mode::Edit,
        };
    }

    /// The cue currently shown in the inspector.
    fn selected_cue(&self) -> Option<&Cue> {
        self.selected.and_then(|id| self.session.controller.cue(id))
    }

    /// Select a cue and park the playhead on it.
    ///
    /// Selection and the playhead used to move independently, which let the playhead strand
    /// itself past the last cue while the operator looked at a highlighted, armed cue that GO
    /// refused to fire. Moving them together means the highlighted cue is always the one GO
    /// will fire, and picking a cue is all it takes to say where the show resumes.
    fn select_cue(&mut self, id: CueId) {
        self.selected = Some(id);
        self.session.controller.set_playhead_to(id);
    }

    /// Start a fresh, empty show.
    fn new_show(&mut self) {
        if !self.editable() {
            return;
        }
        self.session.controller.new_show();
        self.selected = None;
    }

    /// Add a control cue applying `action` to the selected cue.
    fn add_control_cue(&mut self, action: ControlAction) {
        if !self.editable() {
            return;
        }
        let id = self
            .session
            .controller
            .add_cue(Cue::control(action, self.selected));
        self.select_cue(id);
    }

    /// Copy the selected cue, selecting the copy.
    fn duplicate_selected(&mut self) {
        if !self.editable() {
            return;
        }
        if let Some(id) = self.selected
            && let Some(copy) = self.session.controller.duplicate_cue(id)
        {
            self.select_cue(copy);
        }
    }

    /// Set every cue's level to the current normalisation target.
    fn normalize_all_cues(&mut self) {
        if !self.editable() {
            return;
        }
        self.session.controller.normalize_all(self.normalize_target);
    }

    /// Renumber the whole cue list.
    fn renumber_cues(&mut self) {
        if !self.editable() {
            return;
        }
        self.session.controller.show_mut().renumber();
    }

    /// Delete the selected cue, landing the highlight somewhere sensible.
    ///
    /// Guarded here rather than at the call sites, so the menu entry and the Delete key
    /// cannot drift apart, and neither can reach round show mode.
    fn delete_selected(&mut self) {
        if !self.editable() {
            return;
        }
        let Some(id) = self.selected else { return };
        let Some(index) = self.session.controller.show().index_of(id) else {
            return;
        };
        self.session.controller.remove_cue(id);
        self.session.controller.prune_clips();

        // Land on whatever slid up into the gap, or on the new last cue when the deleted one
        // was at the end. Falling back to the top of the list would lose the operator's place.
        let next = self
            .session
            .controller
            .cues()
            .get(index)
            .or_else(|| self.session.controller.cues().last())
            .map(|cue| cue.id);
        match next {
            Some(next) => self.select_cue(next),
            None => self.selected = None,
        }
    }

    /// Send the show back to its first cue.
    ///
    /// Moves the highlight as well as the playhead. Moving only the playhead would put the
    /// two out of step, which is the exact confusion selecting-moves-the-playhead exists to
    /// prevent: the operator would be looking at one cue while GO was aimed at another.
    fn rewind(&mut self) {
        match self.session.controller.cues().first().map(|cue| cue.id) {
            Some(first) => self.select_cue(first),
            None => self.session.controller.rewind(),
        }
    }

    /// Select whatever the playhead landed on, so the highlight follows the show.
    ///
    /// At the end of the show there is no cue to move to; the highlight stays where it is so
    /// that the last cue is still there to be clicked.
    fn follow_playhead(&mut self) {
        if let Some(cue) = self.session.controller.playhead_cue() {
            self.selected = Some(cue.id);
        }
    }

    /// Refresh status and decay the meters.
    fn tick(&mut self) {
        self.session.controller.tick();

        let peaks = &self.session.controller.status().channel_peaks;
        if self.meters.len() != peaks.len() {
            self.meters = peaks.clone();
        } else {
            for (meter, peak) in self.meters.iter_mut().zip(peaks) {
                *meter = (*meter * METER_DECAY).max(*peak);
            }
        }

        // Keep the selection pointing at a cue that still exists.
        if self
            .selected
            .is_some_and(|id| self.session.controller.cue(id).is_none())
        {
            match self.session.controller.cues().first().map(|cue| cue.id) {
                Some(first) => self.select_cue(first),
                // The last cue is gone; there is nothing left to point at.
                None => self.selected = None,
            }
        }
    }

    // -- actions -----------------------------------------------------------------------

    /// Report a failure to the operator rather than swallowing it.
    fn report(&mut self, result: quego_core::Result<()>) {
        if let Err(error) = result {
            self.session
                .controller
                .notify(NoticeLevel::Error, error.to_string());
        }
    }

    fn go(&mut self) {
        // The show has run past its last cue and fallen silent: pick up from the highlighted
        // cue rather than making the operator rewind first. Selection already drives the
        // playhead, so this fires the cue they are looking at, not a surprise jump. Anything
        // still playing means the show is mid-flight, and GO says so instead of restarting.
        if self.session.controller.is_at_end()
            && self.session.controller.active_count() == 0
            && let Some(id) = self.selected
        {
            self.session.controller.set_playhead_to(id);
        }

        if let Err(error) = self.session.controller.go() {
            self.session
                .controller
                .notify(NoticeLevel::Warning, error.to_string());
            return;
        }
        self.follow_playhead();
    }

    fn fire_selected(&mut self) {
        if let Some(id) = self.selected
            && let Err(error) = self.session.controller.fire(id)
        {
            self.session
                .controller
                .notify(NoticeLevel::Warning, error.to_string());
        }
    }

    fn stop_selected(&mut self) {
        if let Some(id) = self.selected {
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

    /// Run a file dialog on its own thread, delivering the operator's choice to a later frame.
    ///
    /// rfd's blocking calls would sit on the event loop until the dialog was dismissed, and a
    /// window that stops drawing is one the compositor reports as hung — Wayland expects a
    /// reply to its pings. Off-thread, the frontend keeps painting and the meters keep moving
    /// behind the dialog.
    ///
    /// Only one dialog runs at a time; a second would race the first to apply its result.
    fn spawn_dialog(
        &mut self,
        ctx: &egui::Context,
        open: impl FnOnce() -> Option<DialogOutcome> + Send + 'static,
    ) {
        if self.dialog.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.dialog = Some(receiver);

        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(outcome) = open() {
                let _ = sender.send(outcome);
            }
            // A cancelled dialog sends nothing and drops the sender, which is the signal to
            // clear the slot. Either way the loop has to run a frame to notice.
            ctx.request_repaint();
        });
    }

    /// Apply a finished dialog's result, if one has arrived.
    fn poll_dialog(&mut self, ctx: &egui::Context) {
        let Some(receiver) = self.dialog.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok(outcome) => {
                self.dialog = None;
                self.apply_dialog(ctx, outcome);
            }
            // The operator cancelled: the thread dropped the sender without sending.
            Err(mpsc::TryRecvError::Disconnected) => {
                self.dialog = None;
                self.quit_when_saved = false;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn apply_dialog(&mut self, ctx: &egui::Context, outcome: DialogOutcome) {
        match outcome {
            DialogOutcome::SaveAs(path) => {
                self.session.remember_output();
                let result = self.session.controller.save_as(path);
                self.report(result);
                // "Save and quit" could not close the window while the dialog was still up,
                // so the quit it was waiting on happens here instead.
                if self.quit_when_saved {
                    self.quit_when_saved = false;
                    if !self.session.controller.is_dirty() {
                        self.allow_close = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
            DialogOutcome::OpenShow(path) => {
                if open_show_into(&mut self.session.controller, &path)
                    && let Some(first) = self.session.controller.cues().first().map(|cue| cue.id)
                {
                    self.select_cue(first);
                }
            }
            DialogOutcome::AddCues(paths) => {
                let mut last = None;
                for path in paths {
                    last = Some(self.session.controller.add_audio_cue(path));
                }
                if let Some(id) = last {
                    self.select_cue(id);
                }
            }
        }
    }

    fn save(&mut self, ctx: &egui::Context) {
        if self.session.controller.show_path().is_none() {
            self.save_as(ctx);
            return;
        }
        self.session.remember_output();
        let result = self.session.controller.save();
        self.report(result);
    }

    fn save_as(&mut self, ctx: &egui::Context) {
        self.spawn_dialog(ctx, || {
            rfd::FileDialog::new()
                .add_filter(SHOW_FILE_KIND, &[SHOW_EXTENSION])
                .set_file_name(format!("show.{SHOW_EXTENSION}"))
                .save_file()
                .map(DialogOutcome::SaveAs)
        });
    }

    fn open_show(&mut self, ctx: &egui::Context) {
        if !self.editable() {
            return;
        }
        self.spawn_dialog(ctx, || {
            rfd::FileDialog::new()
                .add_filter(SHOW_FILE_KIND, &[SHOW_EXTENSION])
                .pick_file()
                .map(DialogOutcome::OpenShow)
        });
    }

    fn add_cues(&mut self, ctx: &egui::Context) {
        if !self.editable() {
            return;
        }
        self.spawn_dialog(ctx, || {
            rfd::FileDialog::new()
                .add_filter("Audio files", Controller::audio_extensions())
                // The decoder sniffs the file's contents, so the extension list is a
                // convenience, not a rule. Without this the dialog turned it into one, and a
                // file with an odd suffix — or a format this build was not compiled with —
                // could not even be attempted.
                .add_filter("All files", &["*"])
                .pick_files()
                .map(DialogOutcome::AddCues)
        });
    }

    /// Move the selection up or down the cue list.
    fn move_selection(&mut self, delta: i32) {
        let cues = self.session.controller.cues();
        if cues.is_empty() {
            return;
        }
        let current = self
            .selected
            .and_then(|id| self.session.controller.show().index_of(id))
            .unwrap_or(0) as i32;
        let next = (current + delta).clamp(0, cues.len() as i32 - 1) as usize;
        let id = self.session.controller.cues()[next].id;
        self.select_cue(id);
    }

    /// Reorder the selected cue.
    ///
    /// Guarded here rather than only at the call sites, so that a menu item or key binding
    /// added later cannot reach round the show-mode lock.
    fn reorder_selection(&mut self, delta: i32) {
        if !self.editable() {
            return;
        }
        let Some(id) = self.selected else { return };
        let Some(index) = self.session.controller.show().index_of(id) else {
            return;
        };
        let target = index as i32 + delta;
        if target < 0 || target >= self.session.controller.cues().len() as i32 {
            return;
        }
        self.session.controller.move_cue(index, target as usize);
    }

    /// Open the audio device dialog, pre-filled with what is currently open.
    fn open_device_dialog(&mut self) {
        let info = self.session.controller.stream_info();
        self.device_form = DeviceForm {
            host: info.map(|i| i.host.clone()),
            device: info.map(|i| i.device.clone()),
            sample_rate: info.map(|i| i.sample_rate),
            channels: info.map(|i| i.channels),
            buffer_frames: info.and_then(|i| i.buffer_frames),
            error: None,
        };
        self.modal = Some(Modal::AudioDevice);
    }

    /// Apply the device dialog.
    fn apply_device_form(&mut self) {
        let request = quego_core::backend::StreamRequest {
            host: self.device_form.host.clone(),
            device: self.device_form.device.clone(),
            sample_rate: self.device_form.sample_rate,
            channels: self.device_form.channels,
            buffer_frames: self.device_form.buffer_frames,
        };
        match self.session.reopen_audio(&request) {
            Ok(()) => {
                self.modal = None;
                self.device_form.error = None;
            }
            Err(error) => {
                // Stay in the dialog so another device can be tried straight away.
                self.device_form.error = Some(format!("{error:#}"));
            }
        }
    }

    // -- keyboard ----------------------------------------------------------------------

    /// Handle shortcuts, but only when no text field has the keyboard and no modal is up.
    ///
    /// Everything here is also reachable from a menu; the keys exist because during a show
    /// there is no time to go looking.
    fn handle_keys(&mut self, ctx: &egui::Context) {
        let typing = ctx.memory(|memory| memory.focused().is_some());
        if typing || self.modal.is_some() {
            return;
        }

        let keys = ctx.input(|input| Keys {
            command: input.modifiers.command,
            space: input.key_pressed(egui::Key::Space),
            enter: input.key_pressed(egui::Key::Enter),
            escape: input.key_pressed(egui::Key::Escape),
            up: input.key_pressed(egui::Key::ArrowUp),
            down: input.key_pressed(egui::Key::ArrowDown),
            s: input.key_pressed(egui::Key::S),
            o: input.key_pressed(egui::Key::O),
            home: input.key_pressed(egui::Key::Home),
            m: input.key_pressed(egui::Key::M),
            delete: input.key_pressed(egui::Key::Delete),
        });

        if keys.command {
            if keys.m {
                self.toggle_mode();
                return;
            }
            if keys.s {
                self.save(ctx);
            }
            if keys.o && self.editable() {
                self.open_show(ctx);
            }
            // Ctrl with the arrows reorders the selected cue rather than moving between them.
            if self.editable() {
                if keys.up {
                    self.reorder_selection(-1);
                }
                if keys.down {
                    self.reorder_selection(1);
                }
            }
            return;
        }

        if keys.space {
            self.go();
        }
        if keys.enter {
            self.fire_selected();
        }
        if keys.escape {
            // Escape is the panic key, as it is in every other cue player.
            self.session.controller.panic();
        }
        if keys.s {
            self.stop_selected();
        }
        if keys.home {
            self.rewind();
        }
        // Edit-mode only, and `handle_keys` has already bailed out if a text field has focus,
        // so Delete while typing a cue name still means "delete a character".
        if keys.delete {
            self.delete_selected();
        }
        if keys.down {
            self.move_selection(1);
        }
        if keys.up {
            self.move_selection(-1);
        }
    }
}

impl eframe::App for QuegoApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        self.tick();
        self.poll_dialog(&ctx);
        self.handle_keys(&ctx);

        // Keep the meters and clocks moving even when there is no input.
        ctx.request_repaint_after(FRAME_INTERVAL);

        // Panels are added outermost first, and the central panel must come last.
        egui::Panel::top("toolbar").show(ui, |ui| self.draw_toolbar(ui));
        egui::Panel::bottom("status")
            .exact_size(26.0)
            .show(ui, |ui| self.draw_status(ui));
        egui::Panel::bottom("transport")
            .resizable(true)
            .default_size(160.0)
            .size_range(60.0..=420.0)
            .show(ui, |ui| self.draw_transport(ui));
        // The right-hand panel is the inspector while building and the transport controls
        // while running: same place on screen, so the operator's hand goes to the same spot.
        if self.mode.is_show() {
            egui::Panel::right("show-controls")
                .resizable(true)
                .default_size(300.0)
                .size_range(240.0..=520.0)
                .show(ui, |ui| self.draw_show_controls(ui));
        } else {
            egui::Panel::right("inspector")
                .resizable(true)
                .default_size(360.0)
                .size_range(280.0..=620.0)
                .show(ui, |ui| self.draw_inspector(ui));
        }
        egui::CentralPanel::default().show(ui, |ui| self.draw_cue_list(ui));

        self.draw_modals(&ctx);

        // Intercept the window close button when there is unsaved work.
        if ctx.input(|input| input.viewport().close_requested())
            && self.session.controller.is_dirty()
            && !self.allow_close
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.modal = Some(Modal::ConfirmQuit);
        }
    }
}

impl QuegoApp {
    // -- toolbar -----------------------------------------------------------------------

    // -- cue list ----------------------------------------------------------------------

    // -- inspector ---------------------------------------------------------------------

    /// A picker for what normalisation should aim at.
    ///
    /// The choice is remembered for the session, since a whole show is normally normalised
    /// the same way.
    fn normalize_target_picker(&mut self, ui: &mut Ui, salt: &str) {
        let mut target = self.normalize_target;
        let label = match target {
            NormalizeTarget::Peak(db) => format!("peak {db:.0} dB"),
            NormalizeTarget::Rms(db) => format!("loudness {db:.0} dB"),
        };
        egui::ComboBox::from_id_salt(salt)
            .selected_text(label)
            .width(130.0)
            .show_ui(ui, |ui| {
                ui.label(RichText::new("Loudness (RMS)").small().weak());
                for db in [-24.0, -20.0, -18.0, -14.0] {
                    ui.selectable_value(
                        &mut target,
                        NormalizeTarget::Rms(db),
                        format!("{db:.0} dB RMS"),
                    );
                }
                ui.separator();
                ui.label(RichText::new("Peak").small().weak());
                for db in [-6.0, -3.0, -1.0] {
                    ui.selectable_value(
                        &mut target,
                        NormalizeTarget::Peak(db),
                        format!("{db:.0} dBFS peak"),
                    );
                }
            })
            .response
            .on_hover_text(
                "Loudness matches how loud cues sound to each other; peak just puts the \
                 loudest sample at a fixed level",
            );
        self.normalize_target = target;
    }

    /// A duration box and a curve picker for one fade.
    fn fade_controls(
        &mut self,
        ui: &mut Ui,
        id: CueId,
        salt: &str,
        fade: FadeSpec,
        is_fade_in: bool,
    ) {
        ui.horizontal(|ui| {
            let mut seconds = fade.seconds;
            let changed_time = ui
                .add(
                    egui::DragValue::new(&mut seconds)
                        .speed(0.1)
                        .range(0.0..=600.0)
                        .suffix(" s")
                        .fixed_decimals(2),
                )
                .changed();

            let mut curve = fade.curve;
            egui::ComboBox::from_id_salt(salt)
                .selected_text(curve.label())
                .show_ui(ui, |ui| {
                    for option in FadeCurve::ALL {
                        ui.selectable_value(&mut curve, option, option.label());
                    }
                });

            if changed_time || curve != fade.curve {
                self.session.controller.edit_cue(id, |cue| {
                    if let Some(audio) = cue.audio_params_mut() {
                        let target = if is_fade_in {
                            &mut audio.fade_in
                        } else {
                            &mut audio.fade_out
                        };
                        target.seconds = seconds;
                        target.curve = curve;
                    }
                });
            }
        });
    }

    // -- transport ---------------------------------------------------------------------

    // -- status ------------------------------------------------------------------------

    // -- modals ------------------------------------------------------------------------
}

/// Format a fade time for the cue list's narrow columns.
fn fade_text(seconds: f64) -> String {
    if seconds <= 0.0 {
        String::new()
    } else if seconds < 10.0 {
        format!("{seconds:.1}")
    } else {
        format!("{seconds:.0}")
    }
}

/// Name a source channel, using the usual labels for mono and stereo.
fn channel_name(index: usize, total: usize) -> String {
    match (total, index) {
        (1, 0) => "M".to_string(),
        (2, 0) => "L".to_string(),
        (2, 1) => "R".to_string(),
        _ => format!("{}", index + 1),
    }
}

/// Suggested initial window size.
pub fn default_window_size() -> [f32; 2] {
    [1280.0, 820.0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use quego_test_support::write_cue_wav;

    #[test]
    fn fade_text_stays_short() {
        assert_eq!(fade_text(0.0), "");
        assert_eq!(fade_text(2.5), "2.5");
        assert_eq!(fade_text(45.0), "45");
        assert!(fade_text(600.0).len() <= 4);
    }

    #[test]
    fn channel_names_match_the_layout() {
        assert_eq!(channel_name(0, 1), "M");
        assert_eq!(channel_name(0, 2), "L");
        assert_eq!(channel_name(1, 2), "R");
        assert_eq!(channel_name(4, 8), "5", "wider layouts are numbered");
    }

    #[test]
    fn a_window_size_is_suggested() {
        let [width, height] = default_window_size();
        assert!(width >= 800.0 && height >= 600.0);
    }

    fn workspace(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("quego-gui-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An app on a silent engine, so no audio device is needed.
    fn app() -> QuegoApp {
        let mut args = quego_app::SessionArgs::default();
        args.audio.backend = quego_app::BackendKind::Null;
        QuegoApp::new(Session::start(&args, None).unwrap())
    }

    #[test]
    fn adding_cues_from_a_dialog_selects_the_last_one() {
        let dir = workspace("dialog-add");
        let ctx = egui::Context::default();
        let mut app = app();

        let paths: Vec<PathBuf> = (0..3)
            .map(|index| {
                let path = dir.join(format!("cue{index}.wav"));
                write_cue_wav(&path, 0.1);
                path
            })
            .collect();

        app.apply_dialog(&ctx, DialogOutcome::AddCues(paths));

        assert_eq!(app.session.controller.cues().len(), 3);
        assert_eq!(
            app.selected,
            app.session.controller.cues().last().map(|cue| cue.id),
            "the newest cue should be selected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The save dialog outstays the frame that opened it, so "Save and quit" has to finish
    /// the quit when the path finally arrives rather than when the button was pressed.
    #[test]
    fn a_deferred_save_completes_the_quit_it_was_waiting_on() {
        let dir = workspace("dialog-save-quit");
        let ctx = egui::Context::default();
        let mut app = app();
        app.session.controller.add_cue(Cue::audio("nowhere.wav"));
        assert!(app.session.controller.is_dirty());

        app.quit_when_saved = true;
        app.apply_dialog(&ctx, DialogOutcome::SaveAs(dir.join("show")));

        assert!(
            !app.session.controller.is_dirty(),
            "the show should be saved"
        );
        assert!(
            app.allow_close,
            "the pending quit should have been released"
        );
        assert!(!app.quit_when_saved, "the pending quit should be consumed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cancelling drops the sender without sending, which must clear the slot so the next
    /// dialog can open — and must not leave a quit armed.
    #[test]
    fn cancelling_a_dialog_clears_it() {
        let ctx = egui::Context::default();
        let mut app = app();

        let (sender, receiver) = mpsc::channel::<DialogOutcome>();
        app.dialog = Some(receiver);
        app.quit_when_saved = true;

        app.poll_dialog(&ctx);
        assert!(app.dialog.is_some(), "still waiting while the dialog is up");

        drop(sender);
        app.poll_dialog(&ctx);
        assert!(app.dialog.is_none(), "a cancelled dialog should be cleared");
        assert!(!app.quit_when_saved, "a cancelled save must not still quit");
        assert!(!app.allow_close);
    }

    /// Build an app with `count` playable cues.
    fn app_with_cues(name: &str, count: usize) -> (QuegoApp, std::path::PathBuf) {
        let dir = workspace(name);
        let mut app = app();
        for index in 0..count {
            let path = dir.join(format!("cue{index}.wav"));
            write_cue_wav(&path, 0.1);
            let id = app.session.controller.add_audio_cue(&path);
            app.select_cue(id);
        }
        (app, dir)
    }

    /// The reported bug: a one-cue show could be played exactly once, because GO left the
    /// playhead past the end and the GUI offered no way back.
    #[test]
    fn a_one_cue_show_can_be_played_again_without_rewinding() {
        let (mut app, dir) = app_with_cues("replay", 1);

        app.go();
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_count()
            == 1));
        assert!(app.session.controller.is_at_end());

        app.session.controller.panic();
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_count()
            == 0));

        // No rewind, no click: GO alone starts the highlighted cue again.
        app.go();
        assert!(
            wait_until(&mut app, |a| a.session.controller.active_count() == 1),
            "GO should restart the selected cue once the show has fallen silent"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The lock has to live in the actions, not only in whether a button is drawn. An
    /// "Add cues" button in the cue-list header reached straight past a greyed-out menu
    /// entry, so this checks the action itself refuses.
    #[test]
    fn show_mode_blocks_adding_cues() {
        let dir = workspace("gui-mode-add");
        let ctx = egui::Context::default();
        let mut app = app();
        app.toggle_mode();

        app.add_cues(&ctx);
        assert!(
            app.dialog.is_none(),
            "show mode must not even open the add-cues dialog"
        );

        app.open_show(&ctx);
        assert!(app.dialog.is_none(), "nor the open-show dialog");

        // Non-vacuity, without going near rfd: the same slot does fill when a dialog is
        // genuinely started, so the assertions above are about the lock and not about
        // `dialog` simply never being set. Calling `add_cues` here instead would spawn a
        // real file dialog on whoever is running the tests.
        app.toggle_mode();
        app.spawn_dialog(&ctx, || None);
        assert!(
            app.dialog.is_some(),
            "editing should still open a dialog, or the test proves nothing"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_removes_the_selected_cue_and_keeps_the_operators_place() {
        let (mut app, dir) = app_with_cues("delete", 3);
        let ids: Vec<CueId> = app.session.controller.cues().iter().map(|c| c.id).collect();

        app.select_cue(ids[1]);
        app.delete_selected();

        assert_eq!(app.session.controller.cues().len(), 2);
        assert!(app.session.controller.cue(ids[1]).is_none());
        assert_eq!(
            app.selected,
            Some(ids[2]),
            "the highlight should land on the cue that slid up, not jump to the top"
        );
        assert_eq!(
            app.session.controller.playhead(),
            1,
            "and the playhead should still follow the highlight"
        );

        // Deleting the last cue falls back to the new last one.
        app.select_cue(ids[2]);
        app.delete_selected();
        assert_eq!(app.selected, Some(ids[0]));

        app.delete_selected();
        assert_eq!(app.selected, None, "nothing left to select");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every editing action, checked in one place.
    ///
    /// The lock leaked once already: a cue-list button called `add_cues` directly and walked
    /// straight past a greyed-out menu entry. Listing the actions here means a new one has to
    /// be added to this test to be considered done.
    #[test]
    fn show_mode_locks_every_editing_action() {
        let (mut app, dir) = app_with_cues("mode-lock-all", 3);
        let ctx = egui::Context::default();
        let before = app.session.controller.show().clone();
        app.select_cue(app.session.controller.cues()[1].id);
        app.toggle_mode();

        app.new_show();
        app.add_control_cue(ControlAction::Stop);
        app.duplicate_selected();
        app.delete_selected();
        app.reorder_selection(-1);
        app.normalize_all_cues();
        app.renumber_cues();
        app.add_cues(&ctx);
        app.open_show(&ctx);

        assert_eq!(
            app.session.controller.show().cues,
            before.cues,
            "no editing action may change the show while it is running"
        );
        assert!(app.dialog.is_none(), "and none may open a file dialog");

        // Non-vacuity: the same calls do bite in edit mode.
        app.toggle_mode();
        app.duplicate_selected();
        assert_eq!(
            app.session.controller.cues().len(),
            4,
            "editing should work again, or this test proves nothing"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Delete is an editing action, so the show-mode lock has to cover it.
    #[test]
    fn show_mode_blocks_delete() {
        let (mut app, dir) = app_with_cues("delete-locked", 2);
        let ids: Vec<CueId> = app.session.controller.cues().iter().map(|c| c.id).collect();
        app.select_cue(ids[0]);

        app.toggle_mode();
        app.delete_selected();
        assert_eq!(
            app.session.controller.cues().len(),
            2,
            "show mode must not let a cue be deleted"
        );

        app.toggle_mode();
        app.delete_selected();
        assert_eq!(
            app.session.controller.cues().len(),
            1,
            "editing should delete again, or the test proves nothing"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Rewinding must carry the highlight with it. Moving only the playhead would leave the
    /// operator looking at one cue while GO was aimed at another — the very split that
    /// selecting-moves-the-playhead exists to remove.
    #[test]
    fn rewinding_moves_the_highlight_too() {
        let (mut app, dir) = app_with_cues("rewind-sync", 3);

        let last = app.session.controller.cues()[2].id;
        app.select_cue(last);
        assert_eq!(app.session.controller.playhead(), 2);

        app.rewind();

        let first = app.session.controller.cues()[0].id;
        assert_eq!(app.session.controller.playhead(), 0);
        assert_eq!(
            app.selected,
            Some(first),
            "the highlight should follow the playhead back to the top"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Selecting a cue is how the operator says where the show resumes.
    #[test]
    fn selecting_a_cue_moves_the_playhead_to_it() {
        let (mut app, dir) = app_with_cues("select-moves", 3);

        let second = app.session.controller.cues()[1].id;
        app.select_cue(second);
        assert_eq!(app.session.controller.playhead(), 1);

        // Arrow-key navigation carries the playhead along too, not just clicking.
        app.move_selection(1);
        assert_eq!(app.session.controller.playhead(), 2);
        assert_eq!(app.selected, Some(app.session.controller.cues()[2].id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// After GO the highlight tracks the show rather than staying on the cue that just fired.
    #[test]
    fn the_highlight_follows_the_playhead_through_a_show() {
        let (mut app, dir) = app_with_cues("follow", 3);
        app.rewind();

        app.go();
        assert_eq!(app.session.controller.playhead(), 1);
        assert_eq!(
            app.selected,
            Some(app.session.controller.cues()[1].id),
            "the highlight should move to the next cue"
        );

        app.go();
        assert_eq!(app.selected, Some(app.session.controller.cues()[2].id));

        // Firing the last cue leaves the highlight on it, so it can be clicked again.
        app.go();
        assert!(app.session.controller.is_at_end());
        assert_eq!(
            app.selected,
            Some(app.session.controller.cues()[2].id),
            "the highlight should not vanish at the end of the show"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The fallback is for a finished, silent show. A cue still running means the show is
    /// mid-flight, and GO must not quietly restart it from the selection.
    #[test]
    fn go_does_not_restart_the_show_while_a_cue_is_still_playing() {
        let dir = workspace("still-playing");
        let mut app = app();
        // Long cues, so nothing finishes on its own while the assertion is being made.
        for index in 0..2 {
            let path = dir.join(format!("cue{index}.wav"));
            write_cue_wav(&path, 30.0);
            let id = app.session.controller.add_audio_cue(&path);
            app.select_cue(id);
        }
        app.rewind();

        app.go();
        app.go();
        assert!(app.session.controller.is_at_end());
        assert!(
            wait_until(&mut app, |a| a.session.controller.active_count() == 2),
            "both cues should be running"
        );

        // GO with the show run out and cues still going must add nothing. The count only
        // settles after the engine has been pumped, so give it every chance to rise.
        app.go();
        for _ in 0..40 {
            app.session.controller.tick();
            assert_eq!(
                app.session.controller.active_count(),
                2,
                "GO must not fire anything more once the show has run out"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        app.session.controller.panic();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pump the app until `predicate` holds, or give up.
    fn wait_until(app: &mut QuegoApp, predicate: impl Fn(&QuegoApp) -> bool) -> bool {
        for _ in 0..400 {
            app.session.controller.tick();
            if predicate(app) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        predicate(app)
    }

    #[test]
    fn the_mode_toggles_between_editing_and_running() {
        let mut app = app();
        assert_eq!(app.mode, Mode::Edit);
        assert!(app.editable());

        app.toggle_mode();
        assert_eq!(app.mode, Mode::Show);
        assert!(!app.editable(), "show mode locks editing");

        app.toggle_mode();
        assert_eq!(app.mode, Mode::Edit);
        assert!(app.editable());
    }

    /// Reordering is reachable from the keyboard as well as the menu, so the lock lives in
    /// the action itself rather than only in the greyed-out menu item.
    #[test]
    fn show_mode_blocks_reordering() {
        let dir = workspace("gui-mode-reorder");
        let mut app = app();
        for index in 0..3 {
            let path = dir.join(format!("cue{index}.wav"));
            write_cue_wav(&path, 0.1);
            let id = app.session.controller.add_audio_cue(&path);
            app.select_cue(id);
        }
        let order: Vec<CueId> = app.session.controller.cues().iter().map(|c| c.id).collect();

        app.toggle_mode();
        app.reorder_selection(-1);
        let locked: Vec<CueId> = app.session.controller.cues().iter().map(|c| c.id).collect();
        assert_eq!(
            locked, order,
            "show mode must not let the list be reordered"
        );

        // Back in edit mode the same call works, so the test is about the lock and not
        // about reordering being broken.
        app.toggle_mode();
        app.reorder_selection(-1);
        let edited: Vec<CueId> = app.session.controller.cues().iter().map(|c| c.id).collect();
        assert_ne!(edited, order, "editing should reorder again");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Show mode is a lock on editing, not on running.
    #[test]
    fn show_mode_still_fires_cues() {
        let dir = workspace("gui-mode-transport");
        let mut app = app();
        let path = dir.join("cue.wav");
        write_cue_wav(&path, 30.0);
        let id = app.session.controller.add_audio_cue(&path);
        app.select_cue(id);

        app.toggle_mode();
        app.go();
        assert!(
            wait_until(&mut app, |a| a.session.controller.active_count() == 1),
            "GO must still work in show mode"
        );

        app.session.controller.panic();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The headline case, driven the way the operator would: a cue that stops another cue.
    #[test]
    fn a_control_cue_stops_the_cue_it_targets() {
        let dir = workspace("gui-control-stop");
        let mut app = app();
        let path = dir.join("cue.wav");
        write_cue_wav(&path, 30.0);
        let target = app.session.controller.add_audio_cue(&path);
        let stopper = app
            .session
            .controller
            .add_cue(Cue::control(ControlAction::Stop, Some(target)));

        app.session.controller.fire(target).unwrap();
        assert!(wait_until(&mut app, |a| a
            .session
            .controller
            .active_count()
            == 1));

        app.session.controller.fire(stopper).unwrap();
        assert!(
            wait_until(&mut app, |a| a.session.controller.active_count() == 0),
            "the control cue should have stopped its target"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The cue list has to say what a control cue acts on; a bare "Stop" is not enough to
    /// run a show from.
    #[test]
    fn a_control_cue_reads_as_its_action_and_target() {
        let dir = workspace("gui-control-summary");
        let mut app = app();
        let path = dir.join("cue.wav");
        write_cue_wav(&path, 0.1);
        let target = app.session.controller.add_audio_cue(&path);
        app.session
            .controller
            .edit_cue(target, |cue| cue.number = "12".to_string());
        let stopper = app
            .session
            .controller
            .add_cue(Cue::control(ControlAction::Stop, Some(target)));

        let show = app.session.controller.show();
        let summary = show
            .control_summary(show.cue(stopper).unwrap())
            .expect("control cues summarise");
        assert!(summary.starts_with("Stop » 12"), "got {summary:?}");

        // An untargeted cue says so rather than looking unconfigured.
        let all = app
            .session
            .controller
            .add_cue(Cue::control(ControlAction::Stop, None));
        let show = app.session.controller.show();
        let summary = show.control_summary(show.cue(all).unwrap()).unwrap();
        assert!(summary.contains("everything playing"), "got {summary:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Deleting a cue leaves anything aimed at it dangling, which the operator must be able
    /// to see before the show rather than discover during it.
    #[test]
    fn a_control_cue_whose_target_is_deleted_is_flagged() {
        let dir = workspace("gui-control-dangling");
        let mut app = app();
        let path = dir.join("cue.wav");
        write_cue_wav(&path, 0.1);
        let target = app.session.controller.add_audio_cue(&path);
        let stopper = app
            .session
            .controller
            .add_cue(Cue::control(ControlAction::Stop, Some(target)));

        assert!(
            !app.session
                .controller
                .show()
                .has_missing_target(app.session.controller.cue(stopper).unwrap())
        );

        app.session.controller.remove_cue(target);

        let show = app.session.controller.show();
        let cue = show.cue(stopper).unwrap();
        assert!(
            show.has_missing_target(cue),
            "the dangling target should show"
        );
        assert!(
            show.control_summary(cue).unwrap().contains("missing"),
            "and it should say so in the list"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A second dialog while one is open would race it to apply its result.
    #[test]
    fn only_one_dialog_opens_at_a_time() {
        let ctx = egui::Context::default();
        let mut app = app();

        let (sender, receiver) = mpsc::channel::<DialogOutcome>();
        app.dialog = Some(receiver);

        let opened = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = opened.clone();
        app.spawn_dialog(&ctx, move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            None
        });
        assert!(
            !opened.load(std::sync::atomic::Ordering::SeqCst),
            "the second dialog should not have been opened"
        );

        drop(sender);
    }
}
