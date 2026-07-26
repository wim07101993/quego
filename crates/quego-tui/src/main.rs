//! Quego's terminal frontend.
//!
//! Runs the same show, engine and controller as the graphical frontend, drawn with ratatui.
//! Useful over SSH, on a machine with no desktop, and when a keyboard-only interface is
//! simply faster to operate.

#![warn(missing_docs)]

mod app;
mod field;
mod ui;

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use app::App;
use clap::Parser;
use quego_app::{Session, SessionArgs, default_log_path, print_devices};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};

/// Redraw interval. Fast enough for meters to look live, slow enough to leave the CPU alone.
const FRAME_TIME: Duration = Duration::from_millis(33);

/// Command line for the terminal frontend.
#[derive(Debug, Parser)]
#[command(
    name = "quego-tui",
    version,
    about = "Cue-based sound playback for live performance — terminal interface",
    long_about = "Quego plays a list of audio cues for theatre and live performance: any \
                  number at once, each with its own volume, fades, start and end points, \
                  and output routing.\n\nPress ? inside the application for the key map."
)]
struct Cli {
    /// Options shared with the graphical frontend.
    #[command(flatten)]
    session: SessionArgs,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Device listing is a plain stdout report, so it runs before the terminal is taken over.
    if cli.session.audio.list_devices {
        let backend = cli.session.audio.backend();
        return print_devices(backend.as_ref());
    }

    // Logs must never reach the terminal here: a stray warning would scribble over the
    // interface. They go to a file instead, named in the closing message.
    let session = Session::start(&cli.session, Some(default_log_path("quego-tui")))?;
    let log_path = session.log_path.clone();

    let mut terminal = ratatui::try_init().context("cannot initialise the terminal")?;
    let result = run(&mut terminal, App::new(session));
    ratatui::restore();

    if let Some(path) = log_path {
        // Printed after the terminal is restored, so it survives on screen.
        eprintln!("Logs: {}", path.display());
    }
    result
}

/// The main loop: draw, wait briefly for a key, repeat.
fn run(terminal: &mut DefaultTerminal, mut app: App) -> Result<()> {
    while !app.should_quit {
        let frame_started = Instant::now();

        app.tick();
        terminal
            .draw(|frame| ui::draw(frame, &mut app))
            .context("cannot draw the interface")?;

        // Spend whatever is left of the frame waiting for input, so the meters keep moving
        // even when nobody is typing.
        let remaining = FRAME_TIME.saturating_sub(frame_started.elapsed());
        if event::poll(remaining).context("cannot read from the terminal")? {
            match event::read().context("cannot read from the terminal")? {
                // Only act on presses; repeats and releases would double-fire cues.
                Event::Key(key) if key.kind == KeyEventKind::Press => app.on_key(key),
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_help_text_mentions_the_essentials() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        let help = command.render_long_help().to_string();
        assert!(help.contains("--list-devices"));
        assert!(help.contains("--channels"));
        assert!(help.contains("--host"));
        assert!(help.contains("SHOW.quego"));
    }

    #[test]
    fn the_command_line_parses() {
        let cli = Cli::parse_from(["quego-tui", "show.quego", "--backend", "null", "-c", "8"]);
        assert_eq!(cli.session.audio.channels, Some(8));
        assert!(cli.session.show.is_some());
    }
}
