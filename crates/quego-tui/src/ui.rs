//! Drawing the terminal frontend.

use quego_core::controller::{Controller, NoticeLevel};
use quego_core::protocol::VoicePhase;
use quego_core::show::{Cue, LoopMode};
use quego_core::units::{format_time, format_time_short, gain_to_db};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, Gauge, Paragraph, Row, Table, TableState, Wrap,
};

use crate::app::{App, Focus};
use crate::field::Field;

/// Accent colour for focused borders, labels and the prompt.
///
/// Deliberately one of the sixteen named colours rather than an RGB value, so the interface
/// follows the operator's terminal theme and stays legible over SSH and on a basic console.
const ACCENT: Color = Color::LightBlue;

/// Accent colour used behind selected rows.
const ACCENT_BG: Color = Color::Blue;

/// Draw the whole interface.
pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();

    // Running the show gives the transport far more room, and keeps the pane on screen even
    // with nothing playing so the layout does not jump as cues come and go.
    let show_mode = app.mode.is_show();
    let cap = if show_mode { 14 } else { 6 };
    let transport_rows = app.session.controller.active_count().min(cap) as u16;
    let transport_height = if show_mode {
        transport_rows.max(6) + 2
    } else if transport_rows == 0 {
        0
    } else {
        transport_rows + 2
    };
    let meter_height = if app.session.controller.output_channels() == 0 {
        0
    } else {
        3
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),                // header
            Constraint::Min(5),                   // cue list (and inspector)
            Constraint::Length(transport_height), // what is playing
            Constraint::Length(meter_height),     // output meters
            Constraint::Length(1),                // status
        ])
        .split(area);

    draw_header(frame, chunks[0], app);

    if app.inspector {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(chunks[1]);
        draw_cue_list(frame, split[0], app);
        draw_inspector(frame, split[1], app);
    } else {
        draw_cue_list(frame, chunks[1], app);
    }

    if transport_height > 0 {
        draw_transport(frame, chunks[2], app);
    }
    if meter_height > 0 {
        draw_meters(frame, chunks[3], app);
    }
    draw_status(frame, chunks[4], app);

    if let Some(prompt) = app.prompt.clone() {
        draw_prompt(frame, area, &prompt);
    }
    if app.help {
        draw_help(frame, area);
    }
}

/// The title bar: show name, device and master level.
fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let controller = &app.session.controller;
    let master = controller.master_gain_db();

    // The mode badge is the first thing in the bar: at a glance, is this show or edit?
    let (mode_label, mode_bg) = if app.mode.is_show() {
        (" SHOW ", Color::Green)
    } else {
        (" EDIT ", ACCENT_BG)
    };

    let mut spans = vec![
        Span::styled(
            mode_label,
            Style::default()
                .bg(mode_bg)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            " QUEGO ",
            Style::default()
                .bg(ACCENT_BG)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            controller.display_title(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ];

    spans.push(Span::raw("  │  "));
    let audio = app.session.audio_summary();
    spans.push(if controller.is_running() {
        Span::styled(audio, Style::default().fg(Color::Green))
    } else {
        Span::styled(audio, Style::default().fg(Color::Red))
    });

    spans.push(Span::raw("  │  master "));
    spans.push(Span::styled(
        format!("{master:+.1} dB"),
        level_style(master),
    ));

    let active = controller.active_count();
    if active > 0 {
        spans.push(Span::raw("  │  "));
        spans.push(Span::styled(
            format!("{active} playing"),
            Style::default().fg(Color::Cyan),
        ));
    }

    let errors = controller.status().xruns;
    if errors > 0 {
        spans.push(Span::raw("  │  "));
        spans.push(Span::styled(
            format!("{errors} dropout(s)"),
            Style::default().fg(Color::Red),
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The cue list.
fn draw_cue_list(frame: &mut Frame, area: Rect, app: &mut App) {
    let controller = &app.session.controller;
    let playhead = controller.playhead();
    let focused = app.focus == Focus::Cues;

    let header = Row::new(vec![
        Cell::from(""),
        Cell::from("#"),
        Cell::from("Name"),
        Cell::from("Len"),
        Cell::from("Vol"),
        Cell::from("In"),
        Cell::from("Out"),
        Cell::from("Loop"),
        Cell::from("C"),
    ])
    .style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row> = controller
        .cues()
        .iter()
        .enumerate()
        .map(|(index, cue)| cue_row(controller, cue, index == playhead))
        .collect();

    let widths = [
        Constraint::Length(2), // playhead / state marker
        Constraint::Length(6), // number
        Constraint::Min(12),   // name
        Constraint::Length(7), // length
        Constraint::Length(7), // volume
        Constraint::Length(5), // fade in
        Constraint::Length(5), // fade out
        Constraint::Length(5), // loop
        Constraint::Length(2), // continue marker
    ];

    let title = if controller.cues().is_empty() {
        " Cues — press n to add one ".to_string()
    } else {
        format!(" Cues ({}) ", controller.cues().len())
    };

    let table = Table::new(rows, widths)
        .header(header)
        .block(pane_block(&title, focused))
        .row_highlight_style(
            Style::default()
                .bg(if focused { ACCENT_BG } else { Color::DarkGray })
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("");

    let mut state = TableState::default().with_selected(Some(app.cursor));
    frame.render_stateful_widget(table, area, &mut state);
}

/// One row of the cue list.
fn cue_row<'a>(controller: &Controller, cue: &'a Cue, is_playhead: bool) -> Row<'a> {
    let playing = controller.is_cue_playing(cue.id);
    // A control cue aimed at a deleted cue is as broken as a missing audio file.
    let broken =
        controller.cue_error(cue.id).is_some() || controller.show().has_missing_target(cue);

    let marker = match (is_playhead, playing) {
        (true, true) => "▶▸",
        (true, false) => "▶ ",
        (false, true) => " ▸",
        (false, false) => "  ",
    };

    let length = controller
        .cue_duration(cue.id)
        .map(format_time_short)
        .unwrap_or_else(|| "--:--".to_string());

    let audio = cue.audio_params();
    let gain = audio
        .map(|a| format!("{:+.1}", a.gain_db))
        .unwrap_or_default();
    let fade_in = audio
        .map(|a| fade_cell(a.fade_in.seconds))
        .unwrap_or_default();
    let fade_out = audio
        .map(|a| fade_cell(a.fade_out.seconds))
        .unwrap_or_default();
    let looping = audio
        .map(|a| match a.loop_mode {
            LoopMode::Off => "·".to_string(),
            LoopMode::Forever => "∞".to_string(),
            LoopMode::Times(times) => format!("×{times}"),
        })
        .unwrap_or_default();

    let mut style = Style::default();
    if let Some([r, g, b]) = cue.color.rgb() {
        style = style.fg(Color::Rgb(r, g, b));
    }
    if !cue.armed {
        style = style
            .fg(Color::DarkGray)
            .add_modifier(Modifier::CROSSED_OUT);
    }
    if broken {
        style = style.fg(Color::Red);
    }
    if playing {
        style = style.add_modifier(Modifier::BOLD);
    }

    // A control cue's target is what matters at a glance, and its summary already names a
    // missing target, so only an audio cue needs the warning spelled out.
    let name = match controller.show().control_summary(cue) {
        Some(summary) => summary,
        None if broken => format!("{} (missing)", cue.display_name()),
        None => cue.display_name(),
    };

    Row::new(vec![
        Cell::from(marker),
        Cell::from(cue.number.clone()),
        Cell::from(name),
        Cell::from(length),
        Cell::from(gain),
        Cell::from(fade_in),
        Cell::from(fade_out),
        Cell::from(looping),
        Cell::from(cue.continue_mode.marker()),
    ])
    .style(style)
}

/// Format a fade time for the narrow cue-list columns.
fn fade_cell(seconds: f64) -> String {
    if seconds <= 0.0 {
        "·".to_string()
    } else if seconds < 10.0 {
        format!("{seconds:.1}")
    } else {
        format!("{seconds:.0}")
    }
}

/// The inspector pane.
fn draw_inspector(frame: &mut Frame, area: Rect, app: &App) {
    let focused = app.focus == Focus::Inspector;
    let Some(cue) = app.selected_cue() else {
        frame.render_widget(
            Paragraph::new("No cue selected").block(pane_block(" Inspector ", focused)),
            area,
        );
        return;
    };

    let block = pane_block(&format!(" Inspector — cue {} ", cue.number), focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // A measured-level line above the fields. The waveform is not drawn in a terminal, so
    // this is the operator's only view of how hot the file actually is.
    let (levels_area, inner) = if inner.height > 2 {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(1)])
            .split(inner);
        (Some(split[0]), split[1])
    } else {
        (None, inner)
    };

    if let Some(levels_area) = levels_area {
        let line = match app.session.controller.cue_levels(cue.id) {
            Some(levels) if !levels.is_silent() => Line::from(vec![
                Span::styled("level ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("peak {:.1}", levels.peak_db()),
                    Style::default().fg(if levels.peak_db() > -0.5 {
                        Color::Red
                    } else {
                        Color::Gray
                    }),
                ),
                Span::styled(
                    format!(" · rms {:.1} dBFS", levels.rms_db()),
                    Style::default().fg(Color::Gray),
                ),
                Span::styled(
                    format!("   N normalise → {}", app.normalize_target_label()),
                    Style::default().fg(Color::DarkGray),
                ),
            ]),
            Some(_) => Line::from(Span::styled(
                "level  silent",
                Style::default().fg(Color::DarkGray),
            )),
            None => Line::from(Span::styled(
                "level  audio not loaded",
                Style::default().fg(Color::DarkGray),
            )),
        };
        frame.render_widget(Paragraph::new(line), levels_area);
    }

    let rows: Vec<Row> = Field::for_cue(cue)
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let selected = focused && index == app.inspector_field;
            let label_style = if selected {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            Row::new(vec![
                Cell::from(field.label()).style(label_style),
                Cell::from(field.value_in(cue, app.session.controller.show())),
            ])
        })
        .collect();

    let table = Table::new(rows, [Constraint::Length(16), Constraint::Min(10)])
        .row_highlight_style(if focused {
            Style::default().bg(ACCENT_BG).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        });

    let mut state = TableState::default().with_selected(if focused {
        Some(app.inspector_field)
    } else {
        None
    });
    frame.render_stateful_widget(table, inner, &mut state);
}

/// The list of things currently playing.
fn draw_transport(frame: &mut Frame, area: Rect, app: &App) {
    let focused = app.focus == Focus::Transport;
    let block = pane_block(" Playing ", focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let playbacks = app.session.controller.active_playbacks();
    if playbacks.is_empty() {
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vec![Constraint::Length(1); playbacks.len()])
        .split(inner);

    for (index, playback) in playbacks.iter().enumerate() {
        let Some(row) = rows.get(index) else { break };
        let selected = focused && index == app.transport_cursor;
        let status = &playback.status;

        // Name, then a bar, then the clock.
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(20),
                Constraint::Min(10),
                Constraint::Length(24),
            ])
            .split(*row);

        let name_style = if selected {
            Style::default().bg(ACCENT_BG).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let label = format!(
            "{}{:<4}{}",
            if selected { "›" } else { " " },
            playback.number,
            playback.name
        );
        frame.render_widget(
            Paragraph::new(truncate(&label, columns[0].width as usize)).style(name_style),
            columns[0],
        );

        let colour = match status.phase {
            VoicePhase::PreWait => Color::Yellow,
            VoicePhase::FadingIn => Color::LightGreen,
            VoicePhase::FadingOut => Color::LightRed,
            VoicePhase::Paused => Color::DarkGray,
            _ => Color::Green,
        };
        frame.render_widget(
            Gauge::default()
                .ratio(status.progress().clamp(0.0, 1.0) as f64)
                .label("")
                .gauge_style(Style::default().fg(colour).bg(Color::Black)),
            columns[1],
        );

        let clock = if status.phase == VoicePhase::PreWait {
            let remaining = status.pre_wait_remaining as f64 / status.sample_rate.max(1) as f64;
            format!("wait {}", format_time(remaining))
        } else {
            format!(
                "{}/{} {:+.0}dB {}",
                format_time(status.elapsed()),
                format_time(status.duration()),
                gain_to_db(status.gain),
                status.phase.label()
            )
        };
        frame.render_widget(
            Paragraph::new(clock)
                .alignment(Alignment::Right)
                .style(Style::default().fg(Color::Gray)),
            columns[2],
        );
    }
}

/// Per-channel output meters.
fn draw_meters(frame: &mut Frame, area: Rect, app: &App) {
    let block = pane_block(" Output ", false);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.meters.is_empty() || inner.width < 8 {
        return;
    }

    // One column per output channel, so an eight-output card is readable at a glance.
    let count = app.meters.len();
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(vec![Constraint::Ratio(1, count as u32); count])
        .split(inner);

    for (index, level) in app.meters.iter().enumerate() {
        let Some(column) = columns.get(index) else {
            break;
        };
        let db = gain_to_db(*level);
        // Map -60..0 dB onto the bar, which is where the useful detail lives.
        let ratio = ((db + 60.0) / 60.0).clamp(0.0, 1.0) as f64;
        let colour = if db > -0.5 {
            Color::Red
        } else if db > -6.0 {
            Color::Yellow
        } else {
            Color::Green
        };
        frame.render_widget(
            Gauge::default()
                .ratio(ratio)
                .label(format!("{}", index + 1))
                .gauge_style(Style::default().fg(colour).bg(Color::Black)),
            *column,
        );
    }
}

/// The bottom line: the latest notice, or key hints.
fn draw_status(frame: &mut Frame, area: Rect, app: &App) {
    let notice = app.session.controller.last_notice();
    let line = match notice {
        Some(notice) => {
            let style = match notice.level {
                NoticeLevel::Info => Style::default().fg(Color::Gray),
                NoticeLevel::Warning => Style::default().fg(Color::Yellow),
                NoticeLevel::Error => Style::default().fg(Color::Red),
            };
            Line::from(vec![
                Span::styled(
                    match notice.level {
                        NoticeLevel::Info => " i ",
                        NoticeLevel::Warning => " ! ",
                        NoticeLevel::Error => " ✗ ",
                    },
                    style.add_modifier(Modifier::REVERSED),
                ),
                Span::raw(" "),
                // Saturating: the level marker and its padding take six columns, which a
                // very narrow terminal may not have at all.
                Span::styled(
                    truncate(&notice.text, (area.width as usize).saturating_sub(6)),
                    style,
                ),
            ])
        }
        None => Line::from(Span::styled(
            format!(" {}", app.focus_hint()),
            Style::default().fg(Color::DarkGray),
        )),
    };
    frame.render_widget(Paragraph::new(line), area);
}

/// The modal prompt line.
fn draw_prompt(frame: &mut Frame, area: Rect, prompt: &crate::app::Prompt) {
    let height = if prompt.error.is_some() || !prompt.hint.is_empty() {
        5
    } else {
        3
    };
    let box_area = centered(area, 80, height);
    frame.render_widget(Clear, box_area);

    let mut lines = vec![Line::from(vec![
        Span::styled("› ", Style::default().fg(ACCENT)),
        Span::raw(prompt.input.clone()),
        // A block cursor, so it is obvious the prompt is taking input.
        Span::styled("█", Style::default().fg(ACCENT)),
    ])];

    if let Some(error) = &prompt.error {
        lines.push(Line::from(Span::styled(
            error.clone(),
            Style::default().fg(Color::Red),
        )));
    } else if !prompt.hint.is_empty() {
        lines.push(Line::from(Span::styled(
            prompt.hint.clone(),
            Style::default().fg(Color::DarkGray),
        )));
    }

    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: true }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(ACCENT))
                .title(format!(" {} ", prompt.title)),
        ),
        box_area,
    );
}

/// The help overlay.
fn draw_help(frame: &mut Frame, area: Rect) {
    let sections: [(&str, &[(&str, &str)]); 4] = [
        (
            "Transport",
            &[
                ("space", "GO — fire the cue at the playhead"),
                ("f", "fire the selected cue, leaving the playhead"),
                ("s", "stop the selected cue, using its fade-out"),
                ("S", "stop everything over two seconds"),
                ("x / X", "panic — cut all output at once"),
                ("p", "move the playhead to the selected cue"),
                ("r", "rewind the playhead to the first cue"),
            ],
        ),
        (
            "Navigation",
            &[
                ("j / k, ↓ / ↑", "move within the focused pane"),
                ("g / G", "first / last"),
                ("PgUp / PgDn", "move ten at a time"),
                ("Tab", "move between cues, playing and inspector"),
                ("i, Enter", "open or close the inspector"),
                ("?", "this help; any key closes it"),
            ],
        ),
        (
            "Editing",
            &[
                ("Enter", "edit the inspector field, or pause a playback"),
                ("h / l, ← / →", "change the selected field"),
                ("- / =", "selected cue volume, one dB at a time"),
                ("[ / ]", "master volume"),
                ("N", "normalise the selected cue's volume"),
                ("M", "normalise every cue, so they sit at one level"),
                ("t", "change what normalising aims at"),
                ("a", "arm or disarm the selected cue"),
                ("m", "switch between edit mode and show mode"),
                ("n", "add an audio cue"),
                ("c", "add a control cue aimed at the selected cue"),
                ("d / D", "duplicate / delete the selected cue"),
                ("J / K", "move the selected cue down / up"),
            ],
        ),
        (
            "Session",
            &[
                ("w, Ctrl-S", "save"),
                ("W", "save as"),
                ("o, Ctrl-O", "open a show"),
                ("q, Ctrl-Q", "quit"),
            ],
        ),
    ];

    let mut lines: Vec<Line> = Vec::new();
    for (title, entries) in sections {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            title,
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )));
        for (keys, description) in entries {
            lines.push(Line::from(vec![
                Span::styled(format!("  {keys:<14}"), Style::default().fg(Color::Yellow)),
                Span::raw(*description),
            ]));
        }
    }

    let height = (lines.len() as u16 + 2).min(area.height);
    let box_area = centered(area, 72, height);
    frame.render_widget(Clear, box_area);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(ACCENT))
                .title(" Keys "),
        ),
        box_area,
    );
}

/// A pane border, highlighted when the pane has the keyboard.
fn pane_block(title: &str, focused: bool) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(if focused {
            BorderType::Thick
        } else {
            BorderType::Plain
        })
        .border_style(Style::default().fg(if focused { ACCENT } else { Color::DarkGray }))
        .title(title.to_string())
        .title_style(Style::default().fg(if focused { Color::White } else { Color::Gray }))
}

/// Colour a level: red when hot, yellow when close, otherwise plain.
fn level_style(db: f32) -> Style {
    if db > 0.0 {
        Style::default().fg(Color::Yellow)
    } else if db <= -59.9 {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default().fg(Color::Gray)
    }
}

/// Centre a box of at most `width` columns and `height` rows inside `area`.
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

/// Shorten a string to fit, with an ellipsis.
fn truncate(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text.chars().count() <= width {
        return text.to_string();
    }
    let keep = width.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use quego_app::{BackendKind, Session, SessionArgs};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn app_with(cues: usize) -> App {
        let mut args = SessionArgs::default();
        args.audio.backend = BackendKind::Null;
        let session = Session::start(&args, None).unwrap();
        let mut app = App::new(session);
        for index in 0..cues {
            let mut cue = Cue::audio(format!("cue{index}.wav"));
            cue.name = format!("Cue number {index}");
            app.session.controller.add_cue(cue);
        }
        app.tick();
        app
    }

    /// Render once at the given size and return the flattened text.
    fn render(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<Vec<_>>()
            .chunks(width as usize)
            .map(|row| row.concat())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_an_empty_show() {
        let mut app = app_with(0);
        let text = render(&mut app, 100, 30);
        assert!(text.contains("QUEGO"));
        assert!(text.contains("press n to add one"));
    }

    #[test]
    fn renders_the_cue_list() {
        let mut app = app_with(3);
        let text = render(&mut app, 100, 30);
        assert!(text.contains("Cues (3)"));
        assert!(text.contains("Cue number 0"));
        assert!(text.contains("▶"), "the playhead should be marked");
    }

    #[test]
    fn renders_the_inspector() {
        let mut app = app_with(1);
        app.inspector = true;
        app.focus = Focus::Inspector;
        let text = render(&mut app, 120, 34);
        assert!(text.contains("Inspector"));
        assert!(text.contains("Fade in"));
        assert!(text.contains("Routing"));
    }

    #[test]
    fn renders_the_help_overlay() {
        let mut app = app_with(1);
        app.help = true;
        let text = render(&mut app, 100, 40);
        assert!(text.contains("Keys"));
        assert!(text.contains("GO"));
        assert!(text.contains("panic"));
    }

    #[test]
    fn renders_a_prompt_with_its_error() {
        let mut app = app_with(1);
        app.prompt = Some(crate::app::Prompt {
            kind: crate::app::PromptKind::SaveAs,
            title: "Save show as".to_string(),
            hint: "hint text".to_string(),
            input: "act1".to_string(),
            error: Some("that will not do".to_string()),
        });
        let text = render(&mut app, 100, 30);
        assert!(text.contains("Save show as"));
        assert!(text.contains("act1"));
        assert!(text.contains("that will not do"));
    }

    #[test]
    fn survives_a_tiny_terminal() {
        // Operators do resize windows mid-show; drawing must never panic.
        let mut app = app_with(5);
        for (width, height) in [(20, 6), (10, 4), (5, 3), (1, 1), (200, 60)] {
            let _ = render(&mut app, width, height);
        }
    }

    #[test]
    fn survives_a_tiny_terminal_with_every_overlay_open() {
        let mut app = app_with(3);
        app.inspector = true;
        app.help = true;
        app.prompt = Some(crate::app::Prompt {
            kind: crate::app::PromptKind::AddCue,
            title: "Add".to_string(),
            hint: String::new(),
            input: String::new(),
            error: None,
        });
        for (width, height) in [(20, 6), (8, 4), (2, 2), (120, 40)] {
            let _ = render(&mut app, width, height);
        }
    }

    #[test]
    fn truncation_fits_the_width() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 5), "hell…");
        assert_eq!(truncate("hello", 0), "");
        // Multi-byte characters must not be split mid-character.
        assert_eq!(truncate("naïve café", 6).chars().count(), 6);
    }

    #[test]
    fn centering_never_leaves_the_area() {
        let area = Rect::new(0, 0, 40, 10);
        let inner = centered(area, 80, 20);
        assert!(inner.width <= area.width && inner.height <= area.height);
        assert!(inner.x + inner.width <= area.x + area.width);
        assert!(inner.y + inner.height <= area.y + area.height);
    }

    #[test]
    fn fade_cells_stay_narrow() {
        assert_eq!(fade_cell(0.0), "·");
        assert_eq!(fade_cell(2.5), "2.5");
        assert_eq!(fade_cell(30.0), "30");
        assert!(fade_cell(120.0).len() <= 5);
    }

    #[test]
    fn disarmed_and_broken_cues_are_marked() {
        let mut app = app_with(2);
        let id = app.session.controller.cues()[0].id;
        app.session.controller.edit_cue(id, |cue| cue.armed = false);
        app.tick();
        let text = render(&mut app, 100, 30);
        // The second cue's file does not exist, so it is flagged.
        assert!(text.contains("(missing)"), "unloadable cues should say so");
    }
}
