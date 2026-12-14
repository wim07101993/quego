//! Audio fixtures shared by the test suites.
//!
//! Every crate needed the same "write a short WAV so a cue has something real to play", and
//! four copies of it had drifted into slightly different shapes. This is a dev-dependency
//! only: nothing here is compiled into a released binary.
//!
//! Deliberately depends on nothing, not even `quego-core`, so that `quego-core`'s own tests
//! can use it without a dependency cycle.

use std::io::Write;
use std::path::{Path, PathBuf};

/// A fresh, empty directory under the system temp dir, cleared of any previous run's files.
pub fn empty_temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)
        .unwrap_or_else(|e| panic!("cannot create {}: {e}", dir.display()));
    dir
}

/// Write a 16-bit PCM WAV of `frames`, one `Vec<i16>` per frame.
///
/// The most general form; the helpers below cover the common cases.
pub fn write_wav_frames(path: &Path, channels: u16, rate: u32, frames: &[Vec<i16>]) {
    let bits = 16u16;
    let block_align = channels * bits / 8;
    let data_len = (frames.len() * block_align as usize) as u32;

    let mut file = std::fs::File::create(path)
        .unwrap_or_else(|e| panic!("cannot create {}: {e}", path.display()));
    file.write_all(b"RIFF").unwrap();
    file.write_all(&(36 + data_len).to_le_bytes()).unwrap();
    file.write_all(b"WAVEfmt ").unwrap();
    file.write_all(&16u32.to_le_bytes()).unwrap();
    file.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
    file.write_all(&channels.to_le_bytes()).unwrap();
    file.write_all(&rate.to_le_bytes()).unwrap();
    file.write_all(&(rate * block_align as u32).to_le_bytes())
        .unwrap();
    file.write_all(&block_align.to_le_bytes()).unwrap();
    file.write_all(&bits.to_le_bytes()).unwrap();
    file.write_all(b"data").unwrap();
    file.write_all(&data_len.to_le_bytes()).unwrap();
    for frame in frames {
        for sample in frame {
            file.write_all(&sample.to_le_bytes()).unwrap();
        }
    }
}

/// A mono square wave at a known amplitude, so peak and RMS are both exactly that value.
pub fn write_square(path: &Path, seconds: f64, rate: u32, amplitude: i16) {
    let count = (seconds * rate as f64) as usize;
    let frames: Vec<Vec<i16>> = (0..count)
        .map(|i| vec![if i % 2 == 0 { amplitude } else { -amplitude }])
        .collect();
    write_wav_frames(path, 1, rate, &frames);
}

/// A sine at `frequency`, copied to every channel.
///
/// Used by tests that check the audio really came back rather than merely that something did.
pub fn write_tone(path: &Path, seconds: f64, frequency: f64, channels: u16, rate: u32) {
    const AMPLITUDE: f64 = 12_000.0;
    let count = (seconds * rate as f64) as usize;
    let frames: Vec<Vec<i16>> = (0..count)
        .map(|i| {
            let t = i as f64 / rate as f64;
            let value = ((t * frequency * std::f64::consts::TAU).sin() * AMPLITUDE) as i16;
            vec![value; channels.max(1) as usize]
        })
        .collect();
    write_wav_frames(path, channels, rate, &frames);
}

/// The everyday case: a short mono cue at 48 kHz that is audible but not loud.
pub fn write_cue_wav(path: &Path, seconds: f64) {
    write_square(path, seconds, 48_000, 12_000);
}
