//! Quego's graphical frontend.
//!
//! Runs the same show, engine and controller as the terminal frontend, drawn with egui.

#![warn(missing_docs)]
// A GUI binary should not also open a console window on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod glyph;
mod widgets;

use anyhow::{Context, Result};
use app::QuegoApp;
use clap::Parser;
use quego_app::{Session, SessionArgs, print_devices};

/// Command line for the graphical frontend.
#[derive(Debug, Parser)]
#[command(
    name = "quego",
    version,
    about = "Cue-based sound playback for live performance",
    long_about = "Quego plays a list of audio cues for theatre and live performance: any \
                  number at once, each with its own volume, fades, start and end points, \
                  and output routing.\n\nA terminal interface is available as quego-tui."
)]
struct Cli {
    /// Options shared with the terminal frontend.
    #[command(flatten)]
    session: SessionArgs,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.session.audio.list_devices {
        let backend = cli.session.audio.backend();
        return print_devices(backend.as_ref());
    }

    // The graphical frontend has a terminal to log to, so logs go to stderr unless the
    // operator asked for a file.
    let session = Session::start(&cli.session, None)?;

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(app::default_window_size())
            .with_min_inner_size([900.0, 600.0])
            .with_title("Quego"),
        ..Default::default()
    };

    eframe::run_native(
        "Quego",
        options,
        Box::new(|cc| {
            // Dark by default: this is a tool used in a darkened booth.
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(QuegoApp::new(session)))
        }),
    )
    .map_err(|error| anyhow::anyhow!("{error}"))
    .context("the graphical frontend failed to start")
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
        let cli = Cli::parse_from(["quego", "show.quego", "--host", "jack", "-c", "8"]);
        assert_eq!(cli.session.audio.host.as_deref(), Some("jack"));
        assert_eq!(cli.session.audio.channels, Some(8));
    }
}
