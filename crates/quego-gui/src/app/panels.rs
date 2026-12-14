//! The always-visible panels: toolbar, cue list, transport and status bar.
//!
//! A child module of `app` so it can reach [`QuegoApp`]'s private state directly; splitting
//! it out keeps the state and actions in `mod.rs` readable on their own.

use egui::{Color32, RichText, Ui};
use egui_extras::{Column, TableBuilder};
use quego_core::controller::{Notice, NoticeLevel};
use quego_core::protocol::{PlaybackId, VoicePhase};
use quego_core::show::{ControlAction, CueId, FadeSpec, LoopMode};
use quego_core::units::{MAX_FADER_DB, MIN_FADER_DB, format_time, format_time_short};

use crate::glyph;
use crate::widgets::{self, Palette};

use super::*;

impl QuegoApp {
    pub(super) fn draw_toolbar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                let editable = self.editable();
                if ui
                    .add_enabled(editable, egui::Button::new("New show"))
                    .clicked()
                {
                    self.new_show();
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
                                self.add_control_cue(action);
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
                    self.duplicate_selected();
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
                    self.normalize_all_cues();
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
                    self.renumber_cues();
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
                    // Anything that needs loading reports back when it is done.
                    self.session.controller.load_audio_in_background();
                    if self.session.controller.audio_files_loading() == 0 {
                        self.session
                            .controller
                            .notify(NoticeLevel::Info, "All cue audio is already loaded");
                    }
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
                .button(RichText::new(glyph::GO).strong())
                .on_hover_text("Fire the cue at the playhead (Space)")
                .clicked()
            {
                self.go();
            }
            if ui
                .button(glyph::STOP_ALL)
                .on_hover_text(format!("Fade everything out over {STOP_ALL_FADE:.0} s"))
                .clicked()
            {
                self.session
                    .controller
                    .stop_all(FadeSpec::new(STOP_ALL_FADE));
            }
            if ui
                .button(RichText::new(glyph::PANIC).color(Palette::METER_HOT))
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
                            glyph::SHOW_MODE,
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

    pub(super) fn draw_cue_list(&mut self, ui: &mut Ui) {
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
                    // With no rows there is nothing to right-click, so the paste a cut of the
                    // last cue leaves waiting needs a way in of its own.
                    if self.clipboard.is_some() && ui.button("Paste cue").clicked() {
                        self.paste_below_selection();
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
                            LoopMode::Forever => glyph::FOREVER.to_string(),
                            LoopMode::Times(times) => format!("{}{times}", glyph::TIMES),
                        })
                        .unwrap_or_default(),
                    continue_marker: cue.continue_mode.marker(),
                    playing: self.session.controller.is_cue_playing(cue.id),
                    armed: cue.armed,
                    broken: self.session.controller.is_cue_broken(cue.id),
                    colour: cue.color.rgb().map(|[r, g, b]| Color32::from_rgb(r, g, b)),
                    is_playhead: index == playhead,
                    is_control: cue.control_params().is_some(),
                }
            })
            .collect();

        let mut clicked: Option<CueId> = None;
        let mut double_clicked: Option<CueId> = None;
        let mut menu_choice: Option<(CueId, CueMenuChoice)> = None;
        let can_paste = self.clipboard.is_some();

        // A cue can be dragged to a new place in the list, except in show mode, which locks
        // the order like every other edit.
        let editable = self.editable();
        let dragged: Option<CueId> = editable
            .then(|| egui::DragAndDrop::payload::<CueId>(&ctx).map(|id| *id))
            .flatten();
        let pointer = ctx.input(|input| input.pointer.latest_pos());
        // Where the dragged cue would land: the index of the cue it would sit above, or the
        // cue count to land below the last one.
        let mut drop_before: Option<usize> = None;
        let cue_count = rows.len();

        TableBuilder::new(ui)
            .striped(true)
            .sense(if editable {
                egui::Sense::click_and_drag()
            } else {
                egui::Sense::click()
            })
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
            .body(|mut body| {
                // Rows are picked up and moved, so pressing on a name must not start selecting
                // its text instead.
                body.ui_mut().style_mut().interaction.selectable_labels = false;
                let viewport = body.ui_mut().clip_rect();
                let painter = body.ui_mut().painter().clone();
                let row_gap = body.ui_mut().spacing().item_spacing.y;
                let pointer = dragged
                    .and(pointer)
                    .filter(|pointer| viewport.x_range().contains(pointer.x));

                // Holding a cue near the top or bottom edge scrolls the list, so it can be
                // carried past what is on screen.
                if let Some(pointer) = pointer {
                    let speed = if pointer.y < viewport.top() + row_height {
                        row_height / 2.0
                    } else if pointer.y > viewport.bottom() - row_height {
                        -row_height / 2.0
                    } else {
                        0.0
                    };
                    if speed != 0.0 {
                        body.ui_mut().scroll_with_delta_animation(
                            egui::vec2(0.0, speed),
                            egui::style::ScrollAnimation::none(),
                        );
                        ctx.request_repaint();
                    }
                }

                body.rows(row_height, rows.len(), |mut row| {
                    let index = row.index();
                    let data = &rows[index];
                    row.set_selected(self.selected == Some(data.id));
                    // The cue being carried stays lit, so it is clear what is moving.
                    if dragged == Some(data.id) {
                        row.set_hovered(true);
                    }

                    // Where the row really is. The row's response is not it: its area reaches
                    // into the next row.
                    let mut row_rect = egui::Rect::NOTHING;
                    row.col(|ui| {
                        row_rect = ui.max_rect();
                        if data.is_playhead {
                            ui.label(RichText::new(glyph::PLAYHEAD).color(Palette::HANDLE));
                        } else if data.playing {
                            ui.label(RichText::new(glyph::PLAYING).color(Palette::PLAYHEAD));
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
                    if editable {
                        response.dnd_set_drag_payload(data.id);
                    }
                    if let Some(pointer) = pointer {
                        // Each row owns the band from halfway into the gap above it to halfway
                        // into the gap below, and the last row also everything under it.
                        let top = row_rect.top() - row_gap / 2.0;
                        let bottom = row_rect.bottom() + row_gap / 2.0;
                        let is_last = index + 1 == cue_count;
                        let in_band = pointer.y >= top.max(viewport.top())
                            && (is_last || pointer.y < bottom.min(viewport.bottom()));
                        if in_band {
                            let below = pointer.y >= row_rect.center().y;
                            drop_before = Some(if below { index + 1 } else { index });
                            painter.hline(
                                viewport.x_range(),
                                if below { bottom } else { top },
                                egui::Stroke::new(2.0, Palette::HANDLE),
                            );
                        }
                    }
                    // A right-click selects the row as well, so it is clear which cue the
                    // menu is about.
                    if response.clicked() || response.secondary_clicked() {
                        clicked = Some(data.id);
                    }
                    if response.double_clicked() {
                        double_clicked = Some(data.id);
                    }
                    response.context_menu(|ui| {
                        let is_audio = !data.is_control;
                        if let Some(choice) = cue_context_menu(ui, editable, can_paste, is_audio) {
                            menu_choice = Some((data.id, choice));
                        }
                    });
                });
            });

        if let Some(id) = clicked {
            self.select_cue(id);
        }
        if let Some(before) = drop_before
            && ctx.input(|input| input.pointer.any_released())
            && let Some(id) = egui::DragAndDrop::take_payload::<CueId>(&ctx)
        {
            self.move_cue_before(*id, before);
        }
        if let Some(id) = double_clicked {
            // Double-click fires the cue, the way a sound operator expects from a list.
            self.fire_cue(id);
        }
        if let Some((id, choice)) = menu_choice {
            // The menu belongs to the row it was opened on, whatever is selected by now.
            self.select_cue(id);
            match choice {
                CueMenuChoice::Cut => self.cut_selected(&ctx),
                CueMenuChoice::Copy => self.copy_selected(&ctx),
                CueMenuChoice::Duplicate => self.duplicate_selected(),
                CueMenuChoice::Paste => self.paste_below_selection(),
                CueMenuChoice::Delete => self.delete_selected(),
                CueMenuChoice::ReplaceFile => self.pick_replacement_file(&ctx, id),
            }
        }
    }

    /// The show-mode control panel: everything needed to run the show, nothing else.
    ///
    /// Sized for a finger and a dark booth rather than for density — the whole point of the
    /// mode is that these are the controls you can hit without looking.
    pub(super) fn draw_show_controls(&mut self, ui: &mut Ui) {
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
                egui::Button::new(RichText::new(glyph::GO).size(30.0).strong()),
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
                    egui::Button::new(RichText::new(glyph::STOP_ALL).size(16.0)),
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
                    egui::Button::new(RichText::new(glyph::REWIND).size(16.0)),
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
                    RichText::new(glyph::PANIC)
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

    pub(super) fn draw_transport(&mut self, ui: &mut Ui) {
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
                            if ui.small_button(glyph::STOP).on_hover_text("Stop").clicked() {
                                to_stop.push(playback.playback_id);
                            }
                            let paused = status.phase == VoicePhase::Paused;
                            let label = if paused { glyph::RESUME } else { glyph::PAUSE };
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
                        format!(
                            "waiting {}",
                            format_time(status.pre_wait_remaining_seconds())
                        )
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

    pub(super) fn draw_status(&mut self, ui: &mut Ui) {
        ui.horizontal_centered(|ui| {
            match self.session.controller.last_notice().cloned() {
                Some(Notice { level, text }) => {
                    let (icon, colour) = match level {
                        NoticeLevel::Info => (glyph::INFO, Color32::from_gray(160)),
                        NoticeLevel::Warning => (glyph::WARNING, Palette::HANDLE),
                        NoticeLevel::Error => (glyph::ERROR, Palette::METER_HOT),
                    };
                    ui.label(RichText::new(icon).color(colour));
                    ui.label(RichText::new(text).color(colour).small());
                }
                None => {
                    ui.label(
                        RichText::new(
                            "Space fires the next cue · Esc panics · shortcuts are under Help",
                        )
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
                let loading = self.session.controller.audio_files_loading();
                if loading > 0 {
                    ui.label(
                        RichText::new(format!(
                            "decoding {loading} file{}",
                            if loading == 1 { "" } else { "s" }
                        ))
                        .small(),
                    );
                    ui.spinner();
                }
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
}

/// What was picked from the menu a right-click on a cue opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CueMenuChoice {
    Cut,
    Copy,
    Duplicate,
    Paste,
    Delete,
    ReplaceFile,
}

/// Draw the menu a right-click on a cue opens, returning what was picked.
///
/// Everything but Copy changes the show, so in show mode those entries are greyed out rather
/// than hidden: the menu keeps its shape, and says why they cannot be used.
fn cue_context_menu(
    ui: &mut Ui,
    editable: bool,
    can_paste: bool,
    is_audio: bool,
) -> Option<CueMenuChoice> {
    const LOCKED: &str = "Switch to edit mode to change the show";
    let mut choice = None;
    let mut item = |ui: &mut Ui,
                    label: &str,
                    key: Option<egui::KeyboardShortcut>,
                    picked: CueMenuChoice,
                    why_not: Option<&str>| {
        let mut button = egui::Button::new(label);
        if let Some(key) = key {
            button = button.shortcut_text(ui.ctx().format_shortcut(&key));
        }
        let button = ui.add_enabled(why_not.is_none(), button);
        if let Some(why_not) = why_not {
            button.on_disabled_hover_text(why_not);
        } else if button.clicked() {
            choice = Some(picked);
            ui.close();
        }
    };
    let locked = (!editable).then_some(LOCKED);
    let command = |key| Some(egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, key));

    item(ui, "Cut", command(egui::Key::X), CueMenuChoice::Cut, locked);
    item(ui, "Copy", command(egui::Key::C), CueMenuChoice::Copy, None);
    item(ui, "Duplicate", None, CueMenuChoice::Duplicate, locked);
    let paste_blocked = locked.or((!can_paste).then_some("Cut or copy a cue first"));
    item(
        ui,
        "Paste",
        command(egui::Key::V),
        CueMenuChoice::Paste,
        paste_blocked,
    );
    ui.separator();
    if is_audio {
        item(
            ui,
            "Replace audio file…",
            None,
            CueMenuChoice::ReplaceFile,
            locked,
        );
        ui.separator();
    }
    let delete = egui::KeyboardShortcut::new(egui::Modifiers::NONE, egui::Key::Delete);
    item(ui, "Delete", Some(delete), CueMenuChoice::Delete, locked);
    choice
}
