//! Audio: decoding files into memory and mixing them in realtime.
//!
//! Nothing in here talks to an audio device. [`render::Renderer`] is handed an interleaved
//! buffer and fills it; where that buffer comes from is the backend's problem.

pub mod clip;
pub mod decode;
pub(crate) mod loader;
pub mod render;
pub mod resample;
pub mod voice;

pub use clip::{AudioClip, PeakBucket};
pub use decode::{load_clip, supported_extensions};
pub use render::{MAX_VOICES, Renderer, Retired};
pub use voice::Voice;
