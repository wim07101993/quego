//! Modal windows: the audio device dialog, show notes, shortcuts and quit confirmation.

use egui::RichText;

use crate::glyph;
use crate::widgets::Palette;

use super::*;

impl QuegoApp {
    pub(super) fn draw_modals(&mut self, ctx: &egui::Context) {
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
                    ui.label(
                        RichText::new(format!("{} {error}", glyph::WARNING))
                            .color(Palette::METER_HOT),
                    );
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
                        ("Drag", "move a cue to a new place in the list"),
                        (
                            "Right-click",
                            "cut, copy, duplicate, paste or delete a cue, or replace its file",
                        ),
                        ("Double-click", "fire a cue from the list"),
                        (
                            "Ctrl-X / C / V",
                            "cut, copy or paste a cue; paste lands below the selection",
                        ),
                        ("Ctrl-S", "save"),
                        ("Ctrl-O", "open a show"),
                        ("Ctrl-M", "switch between edit and show mode"),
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
