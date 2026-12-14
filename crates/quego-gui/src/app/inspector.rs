//! The inspector: every editable property of the selected cue.
//!
//! Only drawn in edit mode. Show mode puts the transport controls in this panel instead.

use egui::{RichText, Ui};
use quego_core::show::{
    ContinueMode, ControlAction, Cue, CueColor, CueId, FadeCurve, LoopMode, RoutePoint,
};
use quego_core::units::{MAX_FADER_DB, MIN_FADER_DB, format_time, gain_to_db};

use crate::glyph;
use crate::widgets::{self, Palette, TrimPoints, WaveformAction};

use super::*;

impl QuegoApp {
    pub(super) fn draw_inspector(&mut self, ui: &mut Ui) {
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
            .map(|other| (other.id, other.numbered_name()))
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
            ui.label(
                RichText::new(format!("{} {error}", glyph::WARNING)).color(Palette::METER_HOT),
            );
        }
    }

    fn draw_inspector_waveform(&mut self, ui: &mut Ui, id: CueId, cue: &Cue) {
        let Some(audio) = cue.audio_params() else {
            return;
        };
        let replace = ui
            .horizontal(|ui| {
                let clicked = ui
                    .small_button("Replace file…")
                    .on_hover_text(
                        "Point this cue at another audio file, or pick the same one again to \
                         reload it after it changed. Its other settings stay.",
                    )
                    .clicked();
                ui.label(
                    RichText::new(audio.path.display().to_string())
                        .weak()
                        .small(),
                );
                clicked
            })
            .inner;
        if replace {
            self.pick_replacement_file(&ui.ctx().clone(), id);
        }

        let Some(clip) = self.session.controller.cue_clip(id).cloned() else {
            let text = if self.session.controller.is_audio_loading(id) {
                "Decoding audio."
            } else {
                "Audio not loaded."
            };
            ui.label(RichText::new(text).weak());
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
        let action = widgets::waveform(ui, &clip, &trim, &playheads, 72.0);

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
                    "file {}   {dot}   {} ch   {dot}   {} Hz",
                    format_time(clip.duration()),
                    clip.channels,
                    clip.source_sample_rate,
                    dot = glyph::DOT
                ))
                .weak()
                .small(),
            );
            if clip.was_resampled() {
                ui.label(
                    RichText::new(format!("{} {} Hz", glyph::TO, clip.sample_rate))
                        .weak()
                        .small(),
                );
            }
            // The waveform is scaled to fit, so state the real level here.
            ui.label(
                RichText::new(format!(
                    "{} peak {:.1} dBFS",
                    glyph::DOT,
                    gain_to_db(clip.peak)
                ))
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
                                "peak {:.1} {dot} rms {:.1} dBFS",
                                levels.peak_db(),
                                levels.rms_db(),
                                dot = glyph::DOT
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
                            .selected_text(mode.label())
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
                            RichText::new(format!(
                                "{} {} {}",
                                point.source + 1,
                                glyph::TO,
                                point.dest + 1
                            ))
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
}
