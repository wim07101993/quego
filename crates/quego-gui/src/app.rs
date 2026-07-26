//! The graphical frontend.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use egui::{Color32, RichText, Ui};
use egui_extras::{Column, TableBuilder};
use quego_app::{Session, open_show_into};
use quego_core::controller::{Controller, NormalizeTarget, Notice, NoticeLevel};
use quego_core::protocol::{PlaybackId, VoicePhase};
use quego_core::show::{
    ContinueMode, ControlAction, Cue, CueColor, CueId, FadeCurve, FadeSpec, LoopMode, RoutePoint,
    SHOW_EXTENSION, SHOW_FILE_KIND,
};
use quego_core::units::{MAX_FADER_DB, MIN_FADER_DB, format_time, format_time_short, gain_to_db};

use crate::widgets::{self, Palette, TrimPoints, WaveformAction};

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

    fn draw_toolbar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                let editable = self.editable();
                if ui
                    .add_enabled(editable, egui::Button::new("New show"))
                    .clicked()
                {
                    self.session.controller.new_show();
                    self.selected = None;
                    ui.close();
                }
                if ui
                    .add_enabled(editable, egui::Button::new("Open show…"))
                    .clicked()
                {
                    self.open_show(&ctx);
                    ui.close();
                }
                ui.separator();
                if ui.button("Save").clicked() {
                    self.save(&ctx);
                    ui.close();
                }
                if ui.button("Save as…").clicked() {
                    self.save_as(&ctx);
                    ui.close();
                }
                ui.separator();
                if ui.button("Show notes…").clicked() {
                    self.modal = Some(Modal::ShowNotes);
                    ui.close();
                }
            });

            ui.menu_button("Cues", |ui| {
                // Show mode leaves the playhead and transport entries but takes away
                // everything that would change the show itself.
                let editable = self.editable();
                let has_selection = self.selected.is_some();
                let can_edit_selection = editable && has_selection;
                if ui
                    .add_enabled(editable, egui::Button::new("Add audio cues…"))
                    .clicked()
                {
                    self.add_cues(&ctx);
                    ui.close();
                }
                ui.add_enabled_ui(editable, |ui| {
                    ui.menu_button("Add control cue", |ui| {
                        // A new control cue aims at the selected cue, which is almost always the
                        // one the operator has just been looking at and wants to act on.
                        for action in ControlAction::ALL {
                            if ui.button(action.label()).clicked() {
                                let id = self
                                    .session
                                    .controller
                                    .add_cue(Cue::control(action, self.selected));
                                self.select_cue(id);
                                ui.close();
                            }
                        }
                    });
                });
                ui.separator();
                if ui
                    .add_enabled(can_edit_selection, egui::Button::new("Duplicate"))
                    .clicked()
                {
                    if let Some(id) = self.selected
                        && let Some(copy) = self.session.controller.duplicate_cue(id)
                    {
                        self.select_cue(copy);
                    }
                    ui.close();
                }
                if ui
                    .add_enabled(
                        can_edit_selection,
                        egui::Button::new("Delete                 Del"),
                    )
                    .clicked()
                {
                    self.delete_selected();
                    ui.close();
                }
                ui.separator();
                if ui
                    .add_enabled(has_selection, egui::Button::new("Stop this cue          S"))
                    .clicked()
                {
                    self.stop_selected();
                    ui.close();
                }
                ui.separator();
                if ui
                    .add_enabled(
                        can_edit_selection,
                        egui::Button::new("Move up            Ctrl+Up"),
                    )
                    .clicked()
                {
                    self.reorder_selection(-1);
                    ui.close();
                }
                if ui
                    .add_enabled(
                        can_edit_selection,
                        egui::Button::new("Move down      Ctrl+Down"),
                    )
                    .clicked()
                {
                    self.reorder_selection(1);
                    ui.close();
                }
                ui.separator();
                if ui
                    .add_enabled(editable, egui::Button::new("Normalise all cues"))
                    .on_hover_text(
                        "Set every cue's volume so they sit at a consistent level. Only the \
                         faders change; the audio files are untouched.",
                    )
                    .clicked()
                {
                    self.session.controller.normalize_all(self.normalize_target);
                    ui.close();
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new("target").small().weak());
                    self.normalize_target_picker(ui, "normalize-all");
                });
                ui.separator();
                if ui
                    .add_enabled(editable, egui::Button::new("Renumber all"))
                    .clicked()
                {
                    self.session.controller.show_mut().renumber();
                    ui.close();
                }
            });

            ui.menu_button("Audio", |ui| {
                if ui.button("Output device…").clicked() {
                    self.open_device_dialog();
                    ui.close();
                }
                ui.separator();
                if ui.button("Reload all cue audio").clicked() {
                    let report = self.session.controller.preload_all();
                    let message = format!(
                        "{} cue(s) loaded, {} failed",
                        report.loaded,
                        report.failed.len()
                    );
                    self.session.controller.notify(NoticeLevel::Info, message);
                    ui.close();
                }
            });

            ui.menu_button("Help", |ui| {
                if ui.button("Keyboard shortcuts").clicked() {
                    self.modal = Some(Modal::Shortcuts);
                    ui.close();
                }
            });

            ui.separator();

            // Transport buttons, sized so they are easy to hit under pressure. All three
            // carry an icon and a word: an icon alone is a guess for a new operator, and a
            // word alone reads as a menu entry rather than a control.
            //
            // Rewinding has no button here: selecting a cue moves the playhead to it, so
            // clicking the first cue rewinds, and Home does it without leaving the keyboard.
            if ui
                .button(RichText::new("▶ GO").strong())
                .on_hover_text("Fire the cue at the playhead (Space)")
                .clicked()
            {
                self.go();
            }
            if ui
                .button("■ Stop all")
                .on_hover_text(format!("Fade everything out over {STOP_ALL_FADE:.0} s"))
                .clicked()
            {
                self.session
                    .controller
                    .stop_all(FadeSpec::new(STOP_ALL_FADE));
            }
            if ui
                .button(RichText::new("⚠ PANIC").color(Palette::METER_HOT))
                .on_hover_text("Cut all output immediately (Esc)")
                .clicked()
            {
                self.session.controller.panic();
            }

            ui.separator();

            // A two-segment control rather than one button that flips: both modes are
            // visible, so it reads as a choice to be made rather than a status label, and a
            // new operator can see the other mode exists without clicking to find out.
            ui.label(RichText::new("Mode").small().weak());
            egui::Frame::group(ui.style())
                .inner_margin(egui::Margin::symmetric(3, 1))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for (mode, label, hint) in [
                        (
                            Mode::Edit,
                            "Edit",
                            "Build the show: inspector and all editing (Ctrl-M)",
                        ),
                        (
                            Mode::Show,
                            "▶ Show",
                            "Run the show: big transport controls, editing locked (Ctrl-M)",
                        ),
                    ] {
                        let selected = self.mode == mode;
                        let mut text = RichText::new(label);
                        if selected {
                            text = text.strong();
                        }
                        if ui
                            .selectable_label(selected, text)
                            .on_hover_text(hint)
                            .clicked()
                            && !selected
                        {
                            self.toggle_mode();
                        }
                    }
                });

            ui.separator();

            // Master fader.
            let mut master = self.session.controller.master_gain_db();
            ui.label("Master");
            if ui
                .add(
                    egui::Slider::new(&mut master, MIN_FADER_DB..=MAX_FADER_DB)
                        .suffix(" dB")
                        .fixed_decimals(1),
                )
                .changed()
            {
                self.session
                    .controller
                    .set_master_gain_db(master, FadeSpec::instant());
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let running = self.session.controller.is_running();
                let summary = self.session.audio_summary();
                let colour = if running {
                    Palette::METER_OK
                } else {
                    Palette::METER_HOT
                };
                if ui
                    .button(RichText::new(summary).color(colour))
                    .on_hover_text("Choose the output device")
                    .clicked()
                {
                    self.open_device_dialog();
                }
            });
        });
    }

    // -- cue list ----------------------------------------------------------------------

    fn draw_cue_list(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.heading("Cues");
            ui.label(RichText::new(format!("({})", self.session.controller.cues().len())).weak());
            if self.editable() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("+ Add cues…").clicked() {
                        self.add_cues(&ctx);
                    }
                });
            }
        });
        ui.separator();

        if self.session.controller.cues().is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.label(RichText::new("This show has no cues yet.").weak());
                ui.add_space(8.0);
                if self.editable() {
                    if ui.button("Add audio cues…").clicked() {
                        self.add_cues(&ctx);
                    }
                } else {
                    ui.label(
                        RichText::new("Switch to edit mode to build the show.")
                            .weak()
                            .small(),
                    );
                }
            });
            return;
        }

        let playhead = self.session.controller.playhead();
        let row_height = 22.0;

        // Collected up front so the table body does not borrow the controller.
        struct RowData {
            id: CueId,
            number: String,
            name: String,
            length: String,
            gain: String,
            fade_in: String,
            fade_out: String,
            looping: String,
            continue_marker: &'static str,
            playing: bool,
            armed: bool,
            broken: bool,
            colour: Option<Color32>,
            is_playhead: bool,
            is_control: bool,
        }

        let rows: Vec<RowData> = self
            .session
            .controller
            .cues()
            .iter()
            .enumerate()
            .map(|(index, cue)| {
                let audio = cue.audio_params();
                RowData {
                    id: cue.id,
                    number: cue.number.clone(),
                    // A control cue's target is the thing worth reading at a glance, so it
                    // goes in the name column rather than being buried in the inspector.
                    name: self
                        .session
                        .controller
                        .show()
                        .control_summary(cue)
                        .unwrap_or_else(|| cue.display_name()),
                    length: self
                        .session
                        .controller
                        .cue_duration(cue.id)
                        .map(format_time_short)
                        .unwrap_or_else(|| "--:--".to_string()),
                    gain: audio
                        .map(|a| format!("{:+.1}", a.gain_db))
                        .unwrap_or_default(),
                    fade_in: audio
                        .map(|a| fade_text(a.fade_in.seconds))
                        .unwrap_or_default(),
                    fade_out: audio
                        .map(|a| fade_text(a.fade_out.seconds))
                        .unwrap_or_default(),
                    looping: audio
                        .map(|a| match a.loop_mode {
                            LoopMode::Off => String::new(),
                            LoopMode::Forever => "∞".to_string(),
                            LoopMode::Times(times) => format!("×{times}"),
                        })
                        .unwrap_or_default(),
                    continue_marker: cue.continue_mode.marker(),
                    playing: self.session.controller.is_cue_playing(cue.id),
                    armed: cue.armed,
                    // A control cue aimed at a deleted cue is as broken as a missing file.
                    broken: self.session.controller.cue_error(cue.id).is_some()
                        || self.session.controller.show().has_missing_target(cue),
                    colour: cue.color.rgb().map(|[r, g, b]| Color32::from_rgb(r, g, b)),
                    is_playhead: index == playhead,
                    is_control: cue.control_params().is_some(),
                }
            })
            .collect();

        let mut clicked: Option<CueId> = None;
        let mut double_clicked: Option<CueId> = None;

        TableBuilder::new(ui)
            .striped(true)
            .sense(egui::Sense::click())
            .column(Column::exact(18.0)) // playhead
            .column(Column::exact(52.0)) // number
            .column(Column::remainder().at_least(120.0)) // name
            .column(Column::exact(56.0)) // length
            .column(Column::exact(52.0)) // gain
            .column(Column::exact(44.0)) // fade in
            .column(Column::exact(44.0)) // fade out
            .column(Column::exact(36.0)) // loop
            .column(Column::exact(24.0)) // continue
            .header(20.0, |mut header| {
                for label in ["", "#", "Name", "Length", "Vol", "In", "Out", "Loop", ""] {
                    header.col(|ui| {
                        ui.label(RichText::new(label).weak().small());
                    });
                }
            })
            .body(|body| {
                body.rows(row_height, rows.len(), |mut row| {
                    let data = &rows[row.index()];
                    row.set_selected(self.selected == Some(data.id));

                    row.col(|ui| {
                        if data.is_playhead {
                            ui.label(RichText::new("▶").color(Palette::HANDLE));
                        } else if data.playing {
                            ui.label(RichText::new("⏵").color(Palette::PLAYHEAD));
                        }
                    });

                    // One styling decision, applied to every text cell in the row.
                    let text = |content: &str| -> RichText {
                        let mut text = RichText::new(content);
                        if let Some(colour) = data.colour {
                            text = text.color(colour);
                        }
                        if data.broken {
                            text = text.color(Palette::METER_HOT);
                        }
                        if !data.armed {
                            text = text.weak().strikethrough();
                        }
                        if data.playing {
                            text = text.strong();
                        }
                        text
                    };

                    row.col(|ui| {
                        ui.label(text(&data.number));
                    });
                    row.col(|ui| {
                        // A control cue already names its missing target in the summary,
                        // so only an audio cue needs the file warning spelled out.
                        let label = if data.broken && !data.is_control {
                            format!("{}  (file missing)", data.name)
                        } else {
                            data.name.clone()
                        };
                        ui.label(text(&label));
                    });
                    row.col(|ui| {
                        ui.label(text(&data.length));
                    });
                    row.col(|ui| {
                        ui.label(text(&data.gain));
                    });
                    row.col(|ui| {
                        ui.label(text(&data.fade_in));
                    });
                    row.col(|ui| {
                        ui.label(text(&data.fade_out));
                    });
                    row.col(|ui| {
                        ui.label(text(&data.looping));
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(data.continue_marker).weak());
                    });

                    let response = row.response();
                    if response.clicked() {
                        clicked = Some(data.id);
                    }
                    if response.double_clicked() {
                        double_clicked = Some(data.id);
                    }
                });
            });

        if let Some(id) = clicked {
            self.select_cue(id);
        }
        if let Some(id) = double_clicked {
            // Double-click fires the cue, the way a sound operator expects from a list.
            if let Err(error) = self.session.controller.fire(id) {
                self.session
                    .controller
                    .notify(NoticeLevel::Warning, error.to_string());
            }
        }
    }

    // -- inspector ---------------------------------------------------------------------

    fn draw_inspector(&mut self, ui: &mut Ui) {
        ui.heading("Inspector");
        ui.separator();

        let Some(cue) = self.selected_cue().cloned() else {
            ui.label(RichText::new("Select a cue to edit it.").weak());
            return;
        };
        let id = cue.id;

        egui::ScrollArea::vertical().show(ui, |ui| {
            self.draw_inspector_identity(ui, id, &cue);
            ui.add_space(6.0);
            // A control cue has no audio, so the waveform, levels and routing panels have
            // nothing to show; what it needs instead is a target and an action.
            if cue.control_params().is_some() {
                self.draw_inspector_control(ui, id, &cue);
                ui.add_space(6.0);
                self.draw_inspector_timing(ui, id, &cue);
                return;
            }
            self.draw_inspector_waveform(ui, id, &cue);
            ui.add_space(6.0);
            self.draw_inspector_levels(ui, id, &cue);
            ui.add_space(6.0);
            self.draw_inspector_timing(ui, id, &cue);
            ui.add_space(6.0);
            self.draw_inspector_routing(ui, id, &cue);
        });
    }

    /// The action, target and fade of a control cue.
    fn draw_inspector_control(&mut self, ui: &mut Ui, id: CueId, cue: &Cue) {
        let Some(control) = cue.control_params().cloned() else {
            return;
        };
        ui.label(RichText::new("Control").strong());

        // Cue identities are collected up front so the closures below can edit the show.
        let targets: Vec<(CueId, String)> = self
            .session
            .controller
            .cues()
            .iter()
            .filter(|other| other.id != id)
            .map(|other| {
                let name = other.display_name();
                let label = if other.number.trim().is_empty() {
                    name
                } else {
                    format!("{} {}", other.number, name)
                };
                (other.id, label)
            })
            .collect();

        egui::Grid::new("control").num_columns(2).show(ui, |ui| {
            ui.label("Action");
            let mut action = control.action;
            egui::ComboBox::from_id_salt("control-action")
                .selected_text(action.label())
                .show_ui(ui, |ui| {
                    for option in ControlAction::ALL {
                        ui.selectable_value(&mut action, option, option.label());
                    }
                });
            if action != control.action {
                self.session.controller.edit_cue(id, |cue| {
                    if let Some(control) = cue.control_params_mut() {
                        control.action = action;
                    }
                });
            }
            ui.end_row();

            ui.label("Target");
            let current = self
                .session
                .controller
                .show()
                .control_target_label(&control);
            let mut target = control.target;
            egui::ComboBox::from_id_salt("control-target")
                .selected_text(current)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut target, None, "Everything playing");
                    for (other_id, label) in &targets {
                        ui.selectable_value(&mut target, Some(*other_id), label);
                    }
                });
            if target != control.target {
                self.session.controller.edit_cue(id, |cue| {
                    if let Some(control) = cue.control_params_mut() {
                        control.target = target;
                    }
                });
            }
            ui.end_row();

            // Only stopping happens over time; the rest take effect at once, so offering a
            // fade for them would promise something that does not happen.
            if control.action.uses_fade() {
                ui.label("Fade out");
                let mut seconds = control.fade.seconds;
                if ui
                    .add(
                        egui::DragValue::new(&mut seconds)
                            .speed(0.1)
                            .range(0.0..=60.0)
                            .suffix(" s"),
                    )
                    .changed()
                {
                    self.session.controller.edit_cue(id, |cue| {
                        if let Some(control) = cue.control_params_mut() {
                            control.fade.seconds = seconds.max(0.0);
                        }
                    });
                }
                ui.end_row();

                ui.label("Curve");
                let mut curve = control.fade.curve;
                egui::ComboBox::from_id_salt("control-fade-curve")
                    .selected_text(curve.label())
                    .show_ui(ui, |ui| {
                        for option in FadeCurve::ALL {
                            ui.selectable_value(&mut curve, option, option.label());
                        }
                    });
                if curve != control.fade.curve {
                    self.session.controller.edit_cue(id, |cue| {
                        if let Some(control) = cue.control_params_mut() {
                            control.fade.curve = curve;
                        }
                    });
                }
                ui.end_row();
            }
        });

        if self.session.controller.show().has_missing_target(cue) {
            ui.label(
                RichText::new("This cue points at a cue that no longer exists.")
                    .color(Palette::METER_HOT)
                    .small(),
            );
        }
    }

    fn draw_inspector_identity(&mut self, ui: &mut Ui, id: CueId, cue: &Cue) {
        egui::Grid::new("identity").num_columns(2).show(ui, |ui| {
            ui.label("Number");
            let mut number = cue.number.clone();
            if ui.text_edit_singleline(&mut number).changed() {
                self.session
                    .controller
                    .edit_cue(id, |cue| cue.number = number);
            }
            ui.end_row();

            ui.label("Name");
            let mut name = cue.name.clone();
            if ui.text_edit_singleline(&mut name).changed() {
                self.session.controller.edit_cue(id, |cue| cue.name = name);
            }
            ui.end_row();

            ui.label("Colour");
            let mut colour = cue.color;
            egui::ComboBox::from_id_salt("cue-colour")
                .selected_text(colour.label())
                .show_ui(ui, |ui| {
                    for option in CueColor::ALL {
                        ui.selectable_value(&mut colour, option, option.label());
                    }
                });
            if colour != cue.color {
                self.session
                    .controller
                    .edit_cue(id, |cue| cue.color = colour);
            }
            ui.end_row();

            ui.label("Armed");
            let mut armed = cue.armed;
            if ui.checkbox(&mut armed, "GO will fire this cue").changed() {
                self.session
                    .controller
                    .edit_cue(id, |cue| cue.armed = armed);
            }
            ui.end_row();
        });

        ui.label("Description");
        let mut description = cue.description.clone();
        if ui
            .add(
                egui::TextEdit::multiline(&mut description)
                    .desired_rows(2)
                    .hint_text("Notes for the operator: when to fire it, what to watch for"),
            )
            .changed()
        {
            self.session
                .controller
                .edit_cue(id, |cue| cue.description = description);
        }

        if let Some(error) = self.session.controller.cue_error(id) {
            ui.label(RichText::new(format!("⚠ {error}")).color(Palette::METER_HOT));
        }
    }

    fn draw_inspector_waveform(&mut self, ui: &mut Ui, id: CueId, cue: &Cue) {
        let Some(audio) = cue.audio_params() else {
            return;
        };
        ui.label(
            RichText::new(audio.path.display().to_string())
                .weak()
                .small(),
        );

        let Some(clip) = self.session.controller.cue_clip(id).cloned() else {
            ui.label(RichText::new("Audio not loaded.").weak());
            return;
        };

        // Playheads for every running instance, so overlapping fires are all visible.
        let playheads: Vec<f64> = self
            .session
            .controller
            .active_playbacks()
            .iter()
            .filter(|playback| playback.cue_id == id)
            .map(|playback| {
                playback.status.frame as f64 / playback.status.sample_rate.max(1) as f64
            })
            .collect();

        let trim = TrimPoints {
            start: audio.start,
            end: audio.end,
        };
        let (_, action) = widgets::waveform(ui, &clip, &trim, &playheads, 72.0);

        match action {
            WaveformAction::SetStart(seconds) => {
                self.session.controller.edit_cue(id, |cue| {
                    if let Some(audio) = cue.audio_params_mut() {
                        audio.start = seconds.max(0.0);
                    }
                });
            }
            WaveformAction::SetEnd(seconds) => {
                self.session.controller.edit_cue(id, |cue| {
                    if let Some(audio) = cue.audio_params_mut() {
                        audio.end = Some(seconds);
                    }
                });
            }
            WaveformAction::Seek(seconds) => {
                for playback in self
                    .session
                    .controller
                    .active_playbacks()
                    .iter()
                    .filter(|playback| playback.cue_id == id)
                    .map(|playback| playback.playback_id)
                    .collect::<Vec<_>>()
                {
                    self.session.controller.seek_playback(playback, seconds);
                }
            }
            WaveformAction::None => {}
        }

        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "file {}   ·   {} ch   ·   {} Hz",
                    format_time(clip.duration()),
                    clip.channels,
                    clip.source_sample_rate
                ))
                .weak()
                .small(),
            );
            if clip.was_resampled() {
                ui.label(
                    RichText::new(format!("» {} Hz", clip.sample_rate))
                        .weak()
                        .small(),
                );
            }
            // The waveform is scaled to fit, so state the real level here.
            ui.label(
                RichText::new(format!("· peak {:.1} dBFS", gain_to_db(clip.peak)))
                    .weak()
                    .small(),
            )
            .on_hover_text("The waveform is scaled to fill the box; this is the true level");
        });
    }

    fn draw_inspector_levels(&mut self, ui: &mut Ui, id: CueId, cue: &Cue) {
        let Some(audio) = cue.audio_params() else {
            return;
        };
        ui.group(|ui| {
            ui.label(RichText::new("Level and fades").strong());
            egui::Grid::new("levels").num_columns(2).show(ui, |ui| {
                ui.label("Volume");
                let mut gain = audio.gain_db;
                if ui
                    .add(
                        egui::Slider::new(&mut gain, MIN_FADER_DB..=MAX_FADER_DB)
                            .suffix(" dB")
                            .fixed_decimals(1),
                    )
                    .changed()
                {
                    // Goes through the controller so a playing instance follows the fader.
                    self.session.controller.set_cue_gain_db(id, gain);
                }
                ui.end_row();

                // Measured level of the region this cue plays, and the normaliser that
                // acts on it. Shown next to the fader because normalisation just moves the
                // fader: there is nothing hidden about it.
                if let Some(levels) = self.session.controller.cue_levels(id) {
                    ui.label("Measured");
                    if levels.is_silent() {
                        ui.label(RichText::new("silent").weak());
                    } else {
                        ui.label(
                            RichText::new(format!(
                                "peak {:.1} · rms {:.1} dBFS",
                                levels.peak_db(),
                                levels.rms_db()
                            ))
                            .small()
                            .weak(),
                        )
                        .on_hover_text(
                            "Level of the trimmed region, before this cue's volume is applied",
                        );
                    }
                    ui.end_row();

                    ui.label("Normalise");
                    ui.horizontal(|ui| {
                        let target = self.normalize_target;
                        let preview = self.session.controller.normalize_preview(id, target);
                        let hint = match preview {
                            Some(outcome) => format!(
                                "Set the volume to {:+.1} dB ({:+.1} dB from here)",
                                outcome.gain_db,
                                outcome.change_db()
                            ),
                            None => "This cue has no audible audio to normalise".to_string(),
                        };
                        if ui
                            .add_enabled(preview.is_some(), egui::Button::new("Apply"))
                            .on_hover_text(hint)
                            .clicked()
                        {
                            self.session.controller.normalize_cue(id, target);
                        }
                        self.normalize_target_picker(ui, "normalize-cue");
                    });
                    ui.end_row();
                }

                ui.label("Fade in");
                self.fade_controls(ui, id, "fade-in", audio.fade_in, true);
                ui.end_row();

                ui.label("Fade out");
                self.fade_controls(ui, id, "fade-out", audio.fade_out, false);
                ui.end_row();

                ui.label("At end");
                let mut at_end = audio.fade_out_at_end;
                if ui
                    .checkbox(&mut at_end, "fade out into the end point")
                    .on_hover_text(
                        "Start the fade-out early so it finishes exactly at the end point, \
                         instead of cutting off",
                    )
                    .changed()
                {
                    self.session.controller.edit_cue(id, |cue| {
                        if let Some(audio) = cue.audio_params_mut() {
                            audio.fade_out_at_end = at_end;
                        }
                    });
                }
                ui.end_row();
            });
        });
    }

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

    fn draw_inspector_timing(&mut self, ui: &mut Ui, id: CueId, cue: &Cue) {
        let file_duration = self.session.controller.cue_file_duration(id).unwrap_or(0.0);
        ui.group(|ui| {
            ui.label(RichText::new("Timing").strong());
            egui::Grid::new("timing").num_columns(2).show(ui, |ui| {
                if let Some(audio) = cue.audio_params() {
                    ui.label("Start");
                    let mut start = audio.start;
                    if ui
                        .add(
                            egui::DragValue::new(&mut start)
                                .speed(0.05)
                                .range(0.0..=file_duration.max(0.0))
                                .suffix(" s")
                                .fixed_decimals(3),
                        )
                        .changed()
                    {
                        self.session.controller.edit_cue(id, |cue| {
                            if let Some(audio) = cue.audio_params_mut() {
                                audio.start = start;
                            }
                        });
                    }
                    ui.end_row();

                    ui.label("End");
                    ui.horizontal(|ui| {
                        let mut has_end = audio.end.is_some();
                        if ui
                            .checkbox(&mut has_end, "")
                            .on_hover_text("Off plays to the end of the file")
                            .changed()
                        {
                            let value = if has_end { Some(file_duration) } else { None };
                            self.session.controller.edit_cue(id, |cue| {
                                if let Some(audio) = cue.audio_params_mut() {
                                    audio.end = value;
                                }
                            });
                        }
                        if let Some(end) = audio.end {
                            let mut end = end;
                            if ui
                                .add(
                                    egui::DragValue::new(&mut end)
                                        .speed(0.05)
                                        .range(0.0..=file_duration.max(0.0))
                                        .suffix(" s")
                                        .fixed_decimals(3),
                                )
                                .changed()
                            {
                                self.session.controller.edit_cue(id, |cue| {
                                    if let Some(audio) = cue.audio_params_mut() {
                                        audio.end = Some(end);
                                    }
                                });
                            }
                        } else {
                            ui.label(RichText::new("end of file").weak());
                        }
                    });
                    ui.end_row();

                    ui.label("Loop");
                    let mut mode = audio.loop_mode;
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("loop-mode")
                            .selected_text(match mode {
                                LoopMode::Off => "off".to_string(),
                                LoopMode::Forever => "forever".to_string(),
                                LoopMode::Times(times) => format!("{times} times"),
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut mode, LoopMode::Off, "off");
                                ui.selectable_value(&mut mode, LoopMode::Forever, "forever");
                                let times = match mode {
                                    LoopMode::Times(times) => times,
                                    _ => 2,
                                };
                                ui.selectable_value(
                                    &mut mode,
                                    LoopMode::Times(times),
                                    "a set number of times",
                                );
                            });
                        if let LoopMode::Times(times) = mode {
                            let mut times = times;
                            if ui
                                .add(egui::DragValue::new(&mut times).range(1..=999))
                                .changed()
                            {
                                mode = LoopMode::Times(times);
                            }
                        }
                    });
                    if mode != audio.loop_mode {
                        self.session.controller.edit_cue(id, |cue| {
                            if let Some(audio) = cue.audio_params_mut() {
                                audio.loop_mode = mode;
                            }
                        });
                    }
                    ui.end_row();
                }

                ui.label("Pre-wait");
                let mut pre_wait = cue.pre_wait;
                if ui
                    .add(
                        egui::DragValue::new(&mut pre_wait)
                            .speed(0.1)
                            .range(0.0..=3600.0)
                            .suffix(" s")
                            .fixed_decimals(2),
                    )
                    .on_hover_text("Delay between firing the cue and hearing it")
                    .changed()
                {
                    self.session
                        .controller
                        .edit_cue(id, |cue| cue.pre_wait = pre_wait);
                }
                ui.end_row();

                ui.label("Continue");
                let mut mode = cue.continue_mode;
                egui::ComboBox::from_id_salt("continue-mode")
                    .selected_text(mode.label())
                    .show_ui(ui, |ui| {
                        for option in ContinueMode::ALL {
                            ui.selectable_value(&mut mode, option, option.label());
                        }
                    });
                if mode != cue.continue_mode {
                    self.session
                        .controller
                        .edit_cue(id, |cue| cue.continue_mode = mode);
                }
                ui.end_row();

                if !matches!(cue.continue_mode, ContinueMode::Stop) {
                    ui.label("Post-wait");
                    let mut post_wait = cue.post_wait;
                    if ui
                        .add(
                            egui::DragValue::new(&mut post_wait)
                                .speed(0.1)
                                .range(0.0..=3600.0)
                                .suffix(" s")
                                .fixed_decimals(2),
                        )
                        .on_hover_text("Delay before the next cue is fired")
                        .changed()
                    {
                        self.session
                            .controller
                            .edit_cue(id, |cue| cue.post_wait = post_wait);
                    }
                    ui.end_row();
                }
            });
        });
    }

    fn draw_inspector_routing(&mut self, ui: &mut Ui, id: CueId, cue: &Cue) {
        let Some(audio) = cue.audio_params() else {
            return;
        };
        let file_channels = self
            .session
            .controller
            .cue_clip(id)
            .map(|clip| clip.channels as usize)
            .unwrap_or(2);
        // One row when the file is summed to mono, otherwise one per file channel.
        let source_channels = audio.routing.source_channels(file_channels);
        let dest_channels = self.session.controller.output_channels() as usize;

        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Output routing").strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if audio.routing.is_default() {
                        ui.label(RichText::new("default").weak().small());
                    } else if ui.small_button("reset").clicked() {
                        self.session.controller.edit_cue(id, |cue| {
                            if let Some(audio) = cue.audio_params_mut() {
                                audio.routing.points.clear();
                            }
                        });
                    }
                });
            });

            if dest_channels == 0 {
                ui.label(RichText::new("No output device is open.").weak());
                return;
            }

            // Summing to mono turns a stereo file into one signal that can be aimed at a
            // single speaker, which is how spatial placement is normally built.
            let mut mono = audio.routing.mono;
            if ui
                .checkbox(&mut mono, "Sum to mono")
                .on_hover_text(
                    "Mix every channel of the file into one signal before routing, so it can \
                     be placed on a single speaker without losing half the recording",
                )
                .changed()
            {
                self.session.controller.edit_cue(id, |cue| {
                    if let Some(audio) = cue.audio_params_mut() {
                        audio.routing.mono = mono;
                        // The rows mean something different now, so old picks would be
                        // misleading. Start the patch again.
                        audio.routing.points.clear();
                    }
                });
                return;
            }

            ui.label(
                RichText::new(if mono {
                    "Tick the outputs the mono mix should reach. Leave everything clear for \
                     the default patch."
                } else {
                    "Tick a cell to send a channel of this file to an output. Leave everything \
                     clear to use the default patch."
                })
                .weak()
                .small(),
            );

            // A grid of checkboxes: file channels down, device outputs across. This is what
            // makes placing a cue on specific stage speakers a two-click job.
            let mut changes: Vec<(u16, u16, bool)> = Vec::new();
            egui::ScrollArea::horizontal()
                .id_salt("routing-scroll")
                .show(ui, |ui| {
                    egui::Grid::new("routing-grid")
                        .spacing([2.0, 2.0])
                        .show(ui, |ui| {
                            ui.label("");
                            for dest in 0..dest_channels {
                                ui.label(RichText::new(format!("{}", dest + 1)).small().weak());
                            }
                            ui.end_row();

                            for source in 0..source_channels {
                                let label = if audio.routing.mono {
                                    "M∑".to_string()
                                } else {
                                    channel_name(source, source_channels)
                                };
                                ui.label(RichText::new(label).small());
                                for dest in 0..dest_channels {
                                    let patched =
                                        audio.routing.gain_db(source as u16, dest as u16).is_some();
                                    let mut checked = patched;
                                    if ui.checkbox(&mut checked, "").changed() {
                                        changes.push((source as u16, dest as u16, checked));
                                    }
                                }
                                ui.end_row();
                            }
                        });
                });

            if !changes.is_empty() {
                self.session.controller.edit_cue(id, |cue| {
                    if let Some(audio) = cue.audio_params_mut() {
                        for (source, dest, on) in changes {
                            if on {
                                audio.routing.set(source, dest, 0.0);
                            } else {
                                audio.routing.clear(source, dest);
                            }
                        }
                    }
                });
            }

            // Per-connection trims, for balancing a cue across the stage.
            if !audio.routing.is_default() {
                ui.add_space(4.0);
                let mut gain_changes: Vec<(u16, u16, f32)> = Vec::new();
                let mut points: Vec<RoutePoint> = audio.routing.points.clone();
                points.sort_by_key(|point| (point.source, point.dest));
                for point in points {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("{} » {}", point.source + 1, point.dest + 1))
                                .small(),
                        );
                        let mut gain = point.gain_db;
                        if ui
                            .add(
                                egui::DragValue::new(&mut gain)
                                    .speed(0.2)
                                    .range(MIN_FADER_DB..=MAX_FADER_DB)
                                    .suffix(" dB")
                                    .fixed_decimals(1),
                            )
                            .changed()
                        {
                            gain_changes.push((point.source, point.dest, gain));
                        }
                    });
                }
                if !gain_changes.is_empty() {
                    self.session.controller.edit_cue(id, |cue| {
                        if let Some(audio) = cue.audio_params_mut() {
                            for (source, dest, gain) in gain_changes {
                                audio.routing.set(source, dest, gain);
                            }
                        }
                    });
                }
            }
        });
    }

    // -- transport ---------------------------------------------------------------------

    /// The show-mode control panel: everything needed to run the show, nothing else.
    ///
    /// Sized for a finger and a dark booth rather than for density — the whole point of the
    /// mode is that these are the controls you can hit without looking.
    fn draw_show_controls(&mut self, ui: &mut Ui) {
        let full = ui.available_width();

        // What GO will fire next, so the operator can confirm before committing.
        let next = self
            .session
            .controller
            .playhead_cue()
            .map(|cue| {
                let summary = self.session.controller.show().control_summary(cue);
                let name = summary.unwrap_or_else(|| cue.display_name());
                if cue.number.trim().is_empty() {
                    name
                } else {
                    format!("{}  {}", cue.number, name)
                }
            })
            .unwrap_or_else(|| "— end of show —".to_string());

        ui.add_space(4.0);
        ui.label(RichText::new("NEXT").small().weak());
        ui.label(RichText::new(next).size(17.0).strong());
        ui.add_space(8.0);

        if ui
            .add_sized(
                [full, 72.0],
                egui::Button::new(RichText::new("▶ GO").size(30.0).strong()),
            )
            .on_hover_text("Fire the cue at the playhead (Space)")
            .clicked()
        {
            self.go();
        }

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let half = (full - 8.0) / 2.0;
            if ui
                .add_sized(
                    [half, 40.0],
                    egui::Button::new(RichText::new("■ Stop all").size(16.0)),
                )
                .on_hover_text(format!("Fade everything out over {STOP_ALL_FADE:.0} s"))
                .clicked()
            {
                self.session
                    .controller
                    .stop_all(FadeSpec::new(STOP_ALL_FADE));
            }
            if ui
                .add_sized(
                    [half, 40.0],
                    egui::Button::new(RichText::new("⏮ Rewind").size(16.0)),
                )
                .on_hover_text("Move the playhead back to the first cue (Home)")
                .clicked()
            {
                self.rewind();
            }
        });

        ui.add_space(8.0);
        if ui
            .add_sized(
                [full, 52.0],
                egui::Button::new(
                    RichText::new("⚠ PANIC")
                        .size(22.0)
                        .strong()
                        .color(Palette::METER_HOT),
                ),
            )
            .on_hover_text("Cut all output immediately (Esc)")
            .clicked()
        {
            self.session.controller.panic();
        }

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(6.0);

        ui.label(RichText::new("MASTER").small().weak());
        let mut master = self.session.controller.master_gain_db();
        if ui
            .add_sized(
                [full, 28.0],
                egui::Slider::new(&mut master, MIN_FADER_DB..=MAX_FADER_DB)
                    .suffix(" dB")
                    .fixed_decimals(1),
            )
            .changed()
        {
            self.session
                .controller
                .set_master_gain_db(master, FadeSpec::instant());
        }

        ui.add_space(8.0);
        ui.label(RichText::new("OUTPUT").small().weak());
        ui.allocate_ui(egui::Vec2::new(full, 36.0), |ui| {
            widgets::output_meters(ui, &self.meters, 34.0)
        });
    }

    fn draw_transport(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Playing").strong());
            let count = self.session.controller.active_count();
            ui.label(RichText::new(format!("({count})")).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let channels = self.meters.len();
                ui.allocate_ui(
                    egui::Vec2::new((channels.max(1) as f32 * 14.0).min(260.0), 22.0),
                    |ui| widgets::output_meters(ui, &self.meters, 20.0),
                );
            });
        });
        ui.separator();

        let playbacks = self.session.controller.active_playbacks();
        if playbacks.is_empty() {
            ui.label(RichText::new("Nothing is playing.").weak());
            return;
        }

        let mut to_stop: Vec<PlaybackId> = Vec::new();
        let mut to_toggle: Vec<PlaybackId> = Vec::new();
        let mut gain_changes: Vec<(CueId, f32)> = Vec::new();
        let show_mode = self.mode.is_show();

        egui::ScrollArea::vertical()
            .id_salt("transport-scroll")
            .show(ui, |ui| {
                for playback in &playbacks {
                    let status = &playback.status;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("{:<5}", playback.number))
                                .monospace()
                                .weak(),
                        );
                        ui.label(RichText::new(&playback.name).strong());

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("■").on_hover_text("Stop").clicked() {
                                to_stop.push(playback.playback_id);
                            }
                            let paused = status.phase == VoicePhase::Paused;
                            let label = if paused { "▶" } else { "⏸" };
                            if ui
                                .small_button(label)
                                .on_hover_text(if paused { "Resume" } else { "Pause" })
                                .clicked()
                            {
                                to_toggle.push(playback.playback_id);
                            }
                            ui.label(
                                RichText::new(format!(
                                    "{} / {}",
                                    format_time(status.elapsed()),
                                    format_time(status.duration())
                                ))
                                .monospace()
                                .small(),
                            );
                        });
                    });

                    if show_mode {
                        let cue_gain = self
                            .session
                            .controller
                            .cue(playback.cue_id)
                            .and_then(|cue| cue.audio_params())
                            .map(|audio| audio.gain_db);
                        if let Some(mut gain) = cue_gain {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("level").small().weak());
                                if ui
                                    .add(
                                        egui::Slider::new(&mut gain, MIN_FADER_DB..=MAX_FADER_DB)
                                            .suffix(" dB")
                                            .fixed_decimals(1),
                                    )
                                    .changed()
                                {
                                    gain_changes.push((playback.cue_id, gain));
                                }
                            });
                        }
                    }

                    let colour = match status.phase {
                        VoicePhase::PreWait => Palette::HANDLE,
                        VoicePhase::FadingIn => Palette::METER_OK,
                        VoicePhase::FadingOut => Palette::METER_HOT,
                        VoicePhase::Paused => Color32::from_gray(90),
                        _ => Palette::PLAYHEAD,
                    };
                    let label = if status.phase == VoicePhase::PreWait {
                        let remaining =
                            status.pre_wait_remaining as f64 / status.sample_rate.max(1) as f64;
                        format!("waiting {}", format_time(remaining))
                    } else {
                        status.phase.label().to_string()
                    };
                    widgets::progress_row(ui, status.progress(), colour, &label);
                    ui.add_space(2.0);
                }
            });

        for id in to_stop {
            self.session.controller.stop_playback(id);
        }
        for id in to_toggle {
            self.session.controller.toggle_pause(id);
        }
        for (cue, gain) in gain_changes {
            self.session.controller.set_cue_gain_db(cue, gain);
        }
    }

    // -- status ------------------------------------------------------------------------

    fn draw_status(&mut self, ui: &mut Ui) {
        ui.horizontal_centered(|ui| {
            match self.session.controller.last_notice().cloned() {
                Some(Notice { level, text }) => {
                    let (icon, colour) = match level {
                        NoticeLevel::Info => ("ℹ", Color32::from_gray(160)),
                        NoticeLevel::Warning => ("⚠", Palette::HANDLE),
                        NoticeLevel::Error => ("✖", Palette::METER_HOT),
                    };
                    ui.label(RichText::new(icon).color(colour));
                    ui.label(RichText::new(text).color(colour).small());
                }
                None => {
                    ui.label(
                        RichText::new("Space fires the next cue · Esc panics · ? for shortcuts")
                            .weak()
                            .small(),
                    );
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let memory = self.session.controller.memory_bytes() as f64 / (1024.0 * 1024.0);
                ui.label(
                    RichText::new(format!("{memory:.1} MB audio loaded"))
                        .weak()
                        .small(),
                );
                let dropouts = self.session.controller.status().xruns;
                if dropouts > 0 {
                    ui.label(
                        RichText::new(format!("{dropouts} dropout(s)"))
                            .color(Palette::METER_HOT)
                            .small(),
                    );
                }
            });
        });
    }

    // -- modals ------------------------------------------------------------------------

    fn draw_modals(&mut self, ctx: &egui::Context) {
        match self.modal {
            Some(Modal::AudioDevice) => self.draw_device_dialog(ctx),
            Some(Modal::ShowNotes) => self.draw_show_notes(ctx),
            Some(Modal::Shortcuts) => self.draw_shortcuts(ctx),
            Some(Modal::ConfirmQuit) => self.draw_confirm_quit(ctx),
            None => {}
        }
    }

    fn draw_device_dialog(&mut self, ctx: &egui::Context) {
        let mut open = true;
        let hosts = self.session.backend.hosts();
        let devices = self
            .session
            .backend
            .output_devices(self.device_form.host.as_deref())
            .unwrap_or_default();

        egui::Window::new("Output device")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(460.0)
            .show(ctx, |ui| {
                egui::Grid::new("device-form")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Host");
                        let current = self
                            .device_form
                            .host
                            .clone()
                            .unwrap_or_else(|| "(default)".to_string());
                        egui::ComboBox::from_id_salt("host")
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(self.device_form.host.is_none(), "(default)")
                                    .clicked()
                                {
                                    self.device_form.host = None;
                                    self.device_form.device = None;
                                }
                                for host in &hosts {
                                    let label = if host.available {
                                        host.name.clone()
                                    } else {
                                        format!("{} (unavailable)", host.name)
                                    };
                                    let selected =
                                        self.device_form.host.as_deref() == Some(&host.id);
                                    if ui
                                        .add_enabled(
                                            host.available,
                                            egui::Button::selectable(selected, label),
                                        )
                                        .clicked()
                                    {
                                        self.device_form.host = Some(host.id.clone());
                                        // The device list belongs to the host, so drop it.
                                        self.device_form.device = None;
                                    }
                                }
                            });
                        ui.end_row();

                        ui.label("Device");
                        let current = self
                            .device_form
                            .device
                            .clone()
                            .unwrap_or_else(|| "(default)".to_string());
                        egui::ComboBox::from_id_salt("device")
                            .selected_text(current)
                            .width(300.0)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(
                                        self.device_form.device.is_none(),
                                        "(default)",
                                    )
                                    .clicked()
                                {
                                    self.device_form.device = None;
                                }
                                for device in &devices {
                                    let selected =
                                        self.device_form.device.as_deref() == Some(&device.name);
                                    if ui
                                        .selectable_label(
                                            selected,
                                            format!(
                                                "{}  —  up to {} ch",
                                                device.name, device.max_channels
                                            ),
                                        )
                                        .clicked()
                                    {
                                        self.device_form.device = Some(device.name.clone());
                                        // Offer everything this device has: the multi-output case.
                                        self.device_form.channels =
                                            Some(device.max_channels.min(64));
                                        if device.default_sample_rate > 0 {
                                            self.device_form.sample_rate =
                                                Some(device.default_sample_rate);
                                        }
                                    }
                                }
                            });
                        ui.end_row();

                        let selected_device = devices
                            .iter()
                            .find(|d| Some(d.name.as_str()) == self.device_form.device.as_deref());

                        ui.label("Channels");
                        let max_channels =
                            selected_device.map(|d| d.max_channels).unwrap_or(64).max(1);
                        let mut channels = self
                            .device_form
                            .channels
                            .unwrap_or(2)
                            .clamp(1, max_channels);
                        if ui
                            .add(egui::DragValue::new(&mut channels).range(1..=max_channels))
                            .on_hover_text(
                                "Open this many outputs. Raise it to reach every output of a \
                             multi-output interface.",
                            )
                            .changed()
                        {
                            self.device_form.channels = Some(channels);
                        }
                        ui.end_row();

                        ui.label("Sample rate");
                        let rates: Vec<u32> = selected_device
                            .map(|d| d.sample_rates.clone())
                            .unwrap_or_else(|| vec![44_100, 48_000, 96_000]);
                        let current = self
                            .device_form
                            .sample_rate
                            .map(|rate| format!("{rate} Hz"))
                            .unwrap_or_else(|| "(default)".to_string());
                        egui::ComboBox::from_id_salt("rate")
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(
                                        self.device_form.sample_rate.is_none(),
                                        "(default)",
                                    )
                                    .clicked()
                                {
                                    self.device_form.sample_rate = None;
                                }
                                for rate in rates {
                                    if ui
                                        .selectable_label(
                                            self.device_form.sample_rate == Some(rate),
                                            format!("{rate} Hz"),
                                        )
                                        .clicked()
                                    {
                                        self.device_form.sample_rate = Some(rate);
                                    }
                                }
                            });
                        ui.end_row();

                        ui.label("Buffer");
                        ui.horizontal(|ui| {
                            let mut fixed = self.device_form.buffer_frames.is_some();
                            if ui.checkbox(&mut fixed, "").changed() {
                                self.device_form.buffer_frames =
                                    if fixed { Some(512) } else { None };
                            }
                            match self.device_form.buffer_frames {
                                Some(frames) => {
                                    let mut frames = frames;
                                    if ui
                                        .add(
                                            egui::DragValue::new(&mut frames)
                                                .range(32..=8192)
                                                .suffix(" frames"),
                                        )
                                        .on_hover_text("Smaller is lower latency and riskier")
                                        .changed()
                                    {
                                        self.device_form.buffer_frames = Some(frames);
                                    }
                                }
                                None => {
                                    ui.label(RichText::new("device default").weak());
                                }
                            }
                        });
                        ui.end_row();
                    });

                if let Some(error) = &self.device_form.error {
                    ui.add_space(4.0);
                    ui.label(RichText::new(format!("⚠ {error}")).color(Palette::METER_HOT));
                }

                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Changing the device stops playback. Cue audio is re-decoded if the \
                         sample rate differs.",
                    )
                    .weak()
                    .small(),
                );

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Open device").clicked() {
                        self.apply_device_form();
                    }
                    if ui.button("Cancel").clicked() {
                        self.modal = None;
                    }
                });
            });

        if !open {
            self.modal = None;
        }
    }

    fn draw_show_notes(&mut self, ctx: &egui::Context) {
        let mut open = true;
        egui::Window::new("Show notes")
            .open(&mut open)
            .collapsible(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                // Production notes are worth reading during a show — "start as the house
                // opens" is exactly the kind of thing you check mid-performance — so show
                // mode makes them read-only rather than putting them out of reach.
                let editable = self.editable();
                ui.label("Title");
                let mut title = self.session.controller.show().title.clone();
                if ui
                    .add_enabled(editable, egui::TextEdit::singleline(&mut title))
                    .changed()
                {
                    self.session.controller.show_mut().title = title;
                }
                ui.add_space(6.0);
                ui.label("Notes");
                let mut notes = self.session.controller.show().notes.clone();
                if ui
                    .add_enabled(
                        editable,
                        egui::TextEdit::multiline(&mut notes).desired_rows(8),
                    )
                    .changed()
                {
                    self.session.controller.show_mut().notes = notes;
                }
                if !editable {
                    ui.label(
                        RichText::new("Read-only while the show is running.")
                            .weak()
                            .small(),
                    );
                }
                ui.add_space(6.0);
                if let Some(path) = self.session.controller.show_path() {
                    ui.label(RichText::new(path.display().to_string()).weak().small());
                }
                if ui.button("Close").clicked() {
                    self.modal = None;
                }
            });
        if !open {
            self.modal = None;
        }
    }

    fn draw_shortcuts(&mut self, ctx: &egui::Context) {
        let mut open = true;
        egui::Window::new("Keyboard shortcuts")
            .open(&mut open)
            .collapsible(false)
            .default_width(380.0)
            .show(ctx, |ui| {
                egui::Grid::new("shortcuts").num_columns(2).show(ui, |ui| {
                    for (keys, description) in [
                        ("Space", "GO — fire the cue at the playhead"),
                        ("Enter", "fire the selected cue"),
                        ("S", "stop the selected cue, using its fade-out"),
                        ("Esc", "panic — cut all output at once"),
                        ("Home", "rewind to the first cue"),
                        ("Delete", "delete the selected cue (edit mode only)"),
                        ("Up / Down", "move the selection"),
                        (
                            "Ctrl-Up / Down",
                            "move the selected cue up or down the list",
                        ),
                        ("Double-click", "fire a cue from the list"),
                        ("Ctrl-S", "save"),
                        ("Ctrl-O", "open a show"),
                    ] {
                        ui.label(RichText::new(keys).monospace().strong());
                        ui.label(description);
                        ui.end_row();
                    }
                });
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Drag the handles on the waveform to set the start and end points; \
                         click it to move a playing cue.",
                    )
                    .weak()
                    .small(),
                );
                ui.add_space(6.0);
                if ui.button("Close").clicked() {
                    self.modal = None;
                }
            });
        if !open {
            self.modal = None;
        }
    }

    fn draw_confirm_quit(&mut self, ctx: &egui::Context) {
        egui::Window::new("Unsaved changes")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label("This show has changes that have not been saved.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Save and quit").clicked() {
                        // An unnamed show needs a save dialog, which no longer finishes
                        // within this frame, so the quit waits for the path to come back.
                        self.quit_when_saved = self.session.controller.show_path().is_none();
                        self.save(ctx);
                        if !self.quit_when_saved && !self.session.controller.is_dirty() {
                            self.allow_close = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        self.modal = None;
                    }
                    if ui.button("Discard and quit").clicked() {
                        self.allow_close = true;
                        self.modal = None;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if ui.button("Keep working").clicked() {
                        self.modal = None;
                    }
                });
            });
    }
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

    /// Write a short WAV so a cue has something real to load.
    fn write_wav(path: &std::path::Path) {
        write_wav_seconds(path, 0.1);
    }

    fn write_wav_seconds(path: &std::path::Path, seconds: f64) {
        use std::io::Write;
        let rate = 48_000u32;
        let frames = (seconds * rate as f64) as usize;
        let data_len = (frames * 2) as u32;
        let mut file = std::fs::File::create(path).unwrap();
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
        for _ in 0..frames {
            file.write_all(&1_000i16.to_le_bytes()).unwrap();
        }
    }

    #[test]
    fn adding_cues_from_a_dialog_selects_the_last_one() {
        let dir = workspace("dialog-add");
        let ctx = egui::Context::default();
        let mut app = app();

        let paths: Vec<PathBuf> = (0..3)
            .map(|index| {
                let path = dir.join(format!("cue{index}.wav"));
                write_wav(&path);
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
            write_wav(&path);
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
            write_wav_seconds(&path, 30.0);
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
            write_wav(&path);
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
        write_wav_seconds(&path, 30.0);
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
        write_wav_seconds(&path, 30.0);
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
        write_wav(&path);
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
        write_wav(&path);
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
