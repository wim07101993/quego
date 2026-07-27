//! The modal prompt line: collecting a filename, a field value or a confirmation.
//!
//! A child module of `app` so it can reach [`App`]'s private state directly; splitting it out
//! keeps the state and key handling in `mod.rs` readable on their own.

use quego_core::show::{ControlAction, Cue, CueId};
use ratatui::crossterm::event::{KeyCode, KeyEvent};

use crate::field::Field;

use super::*;

impl App {
    // -- prompts -----------------------------------------------------------------------

    /// Ask for a filename and save.
    pub(super) fn begin_save_as(&mut self) {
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
    pub(super) fn begin_open(&mut self) {
        if !self.editable() {
            return;
        }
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
    pub(super) fn resolve_target(&self, input: &str) -> Result<Option<CueId>, String> {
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
    pub(super) fn add_control_cue(&mut self) {
        if !self.editable() {
            return;
        }
        let target = self.selected_cue_id();
        let id = self
            .session
            .controller
            .add_cue(Cue::control(ControlAction::Stop, target));
        if let Some(index) = self.session.controller.show().index_of(id) {
            self.cursor = index;
        }
    }

    pub(super) fn begin_add_cue(&mut self) {
        if !self.editable() {
            return;
        }
        self.prompt = Some(Prompt::text(
            PromptKind::AddCue,
            "Add audio cue",
            String::new(),
            "path to an audio file",
        ));
    }

    /// Confirm before deleting.
    pub(super) fn begin_delete(&mut self) {
        if !self.editable() {
            return;
        }
        let Some(cue) = self.selected_cue() else {
            return;
        };
        let title = format!("Delete cue {} \"{}\"?", cue.number, cue.display_name());
        let id = cue.id;
        self.prompt = Some(Prompt::confirm(PromptKind::ConfirmDelete(id), title));
    }

    /// Leave, asking first if there is unsaved work.
    pub(super) fn begin_quit(&mut self) {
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
    pub(super) fn save(&mut self) {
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
    pub(super) fn prompt_key(&mut self, key: KeyEvent) {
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
