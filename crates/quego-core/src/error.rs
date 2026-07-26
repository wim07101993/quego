//! Error type shared by the whole core.

use std::path::PathBuf;

use crate::show::CueId;

/// Everything that can go wrong loading, saving or playing a show.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A filesystem operation failed.
    #[error("{path}: {source}")]
    Io {
        /// The path being read or written.
        path: PathBuf,
        /// The underlying I/O error.
        source: std::io::Error,
    },

    /// The show file is not valid JSON, or does not match the expected shape.
    #[error("malformed show file: {0}")]
    ShowParse(#[from] serde_json::Error),

    /// The file parsed but is not a Quego show.
    #[error("not a Quego show file (format marker was {found:?})")]
    NotAShowFile {
        /// The marker that was found instead.
        found: String,
    },

    /// The show was written by a newer version of Quego.
    #[error(
        "show file needs a newer Quego: format version {found}, this build supports {supported}"
    )]
    ShowVersion {
        /// Version found in the file.
        found: u32,
        /// Highest version this build understands.
        supported: u32,
    },

    /// An audio file could not be decoded.
    #[error("cannot decode {path}: {message}")]
    Decode {
        /// The audio file.
        path: PathBuf,
        /// What the decoder reported.
        message: String,
    },

    /// The audio file decoded but contains no usable audio.
    #[error("{path} contains no audio")]
    EmptyAudio {
        /// The audio file.
        path: PathBuf,
    },

    /// Sample-rate conversion failed.
    #[error("cannot resample {from} Hz to {to} Hz: {message}")]
    Resample {
        /// Source rate.
        from: u32,
        /// Target rate.
        to: u32,
        /// What the resampler reported.
        message: String,
    },

    /// The audio backend refused a request.
    #[error("audio backend: {0}")]
    Backend(String),

    /// No audio device matched the request.
    #[error("no output device matching {requested:?}")]
    DeviceNotFound {
        /// What was asked for.
        requested: String,
    },

    /// An operation needed a running audio engine.
    #[error("the audio engine is not running")]
    EngineNotRunning,

    /// A cue id did not correspond to any cue in the show.
    #[error("no cue with id {0}")]
    UnknownCue(CueId),

    /// The cue exists but cannot be played as asked.
    #[error("cannot play cue {number}: {message}")]
    CueNotPlayable {
        /// The cue's operator-facing number.
        number: String,
        /// Why not.
        message: String,
    },

    /// GO found nothing to fire. Not about any one cue, so it names none.
    #[error("nothing to GO: {0}")]
    NothingToGo(String),
}

impl Error {
    /// Helper for wrapping an I/O error with the path it happened on.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }
}

/// Convenience alias used throughout the core.
pub type Result<T, E = Error> = std::result::Result<T, E>;
