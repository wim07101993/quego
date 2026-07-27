//! Transport, navigation and editing: everything a key press does to the show.
//!
//! A child module of `app` so it can reach [`App`]'s private state directly; splitting it out
//! keeps the state and key handling in `mod.rs` readable on their own.

use quego_core::show::{CueId, FadeSpec};

use crate::field::Field;

use super::*;

impl App {
    // -- transport ---------------------------------------------------------------------

    /// Fire the cue at the playhead.
    pub(super) fn go(&mut self) {
        if let Err(error) = self.session.controller.go() {
            self.session
                .controller
                .notify(NoticeLevel::Warning, error.to_string());
        }
    }

    /// Fire the cue under the cursor without moving the playhead.
    pub(super) fn fire_selected(&mut self) {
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
    pub(super) fn stop_selected(&mut self) {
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
    pub(super) fn move_cursor(&mut self, delta: i32) {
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
    pub(super) fn jump_cursor(&mut self, to_start: bool) {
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
    pub(super) fn cycle_focus(&mut self) {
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
    pub(super) fn toggle_inspector(&mut self) {
        if !self.editable() {
            return;
        }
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
    pub(super) fn activate(&mut self) {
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
                let current = field.edit_value(cue, self.session.controller.show());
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
    pub(super) fn adjust(&mut self, delta: i32) {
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
    pub(super) fn nudge_gain(&mut self, delta: f32) {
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
    pub(super) fn push_live_gain(&mut self, id: CueId) {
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
    pub(super) fn nudge_master(&mut self, delta: f32) {
        let next = (self.session.controller.master_gain_db() + delta).clamp(-60.0, 12.0);
        self.session
            .controller
            .set_master_gain_db(next, FadeSpec::instant());
    }

    /// Normalise the selected cue's volume to the current target.
    pub(super) fn normalize_selected(&mut self) {
        if !self.editable() {
            return;
        }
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
    pub(super) fn normalize_all(&mut self) {
        if !self.editable() {
            return;
        }
        let target = self.normalize_target;
        self.session.controller.normalize_all(target);
    }

    /// Step through the normalisation targets.
    pub(super) fn cycle_normalize_target(&mut self) {
        if !self.editable() {
            return;
        }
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
    pub(super) fn toggle_arm(&mut self) {
        if !self.editable() {
            return;
        }
        if let Some(id) = self.selected_cue_id() {
            self.session.controller.edit_cue(id, |cue| {
                cue.armed = !cue.armed;
            });
        }
    }

    /// Copy the selected cue.
    pub(super) fn duplicate(&mut self) {
        if !self.editable() {
            return;
        }
        if let Some(id) = self.selected_cue_id()
            && self.session.controller.duplicate_cue(id).is_some()
        {
            self.cursor += 1;
        }
    }

    /// Move the selected cue up or down the list.
    pub(super) fn reorder(&mut self, delta: i32) {
        if !self.editable() {
            return;
        }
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
}
