//! # Quego core
//!
//! The portable heart of Quego, a cue-based sound playback application for theatre and
//! live performance. This crate holds the show document, the audio engine and the
//! controller that frontends drive. It contains no user interface and no platform-specific
//! audio code, so the same core runs behind the graphical frontend, the terminal frontend,
//! and any future one.
//!
//! ## Layers
//!
//! ```text
//!   frontends      quego-gui (egui)        quego-tui (ratatui)
//!                          \                    /
//!   application                    quego-app
//!                                      |
//!   this crate     Controller -> Engine -> Renderer -> Voice
//!                                      |
//!   device         AudioBackend trait: quego-backend-cpal, NullBackend
//! ```
//!
//! Frontends talk only to [`controller::Controller`]. The controller owns the show and
//! speaks to the realtime [`audio::Renderer`] over a lock-free command channel, reading
//! status back through atomics. Audio devices sit behind [`backend::AudioBackend`], so a
//! platform is added by implementing one trait.
//!
//! ## Realtime discipline
//!
//! The audio callback never allocates, locks or blocks. Cue audio is decoded and
//! sample-rate converted up front; routing matrices are computed on the control thread;
//! finished voices are handed back to the control thread to be dropped there.
//!
//! ## Example
//!
//! ```no_run
//! use quego_core::backend::{StreamRequest, null::NullBackend};
//! use quego_core::controller::Controller;
//! use quego_core::show::Cue;
//!
//! # fn main() -> quego_core::error::Result<()> {
//! let mut controller = Controller::new();
//! controller.attach_engine(&NullBackend::new(), &StreamRequest::new())?;
//!
//! let id = controller.add_cue(Cue::audio("thunder.wav"));
//! controller.go()?;              // fire the cue at the playhead
//! controller.tick();             // refresh status, run follow-ons
//! # let _ = id;
//! # Ok(())
//! # }
//! ```

#![warn(missing_docs)]

pub mod audio;
pub mod backend;
pub mod controller;
pub mod engine;
pub mod error;
pub mod protocol;
pub mod show;
pub mod units;

pub use controller::Controller;
pub use error::{Error, Result};
pub use show::{Cue, Show};

/// Version of this crate, for display in about boxes and logs.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
