//! Compressed-format decode coverage.
//!
//! The unit tests in `audio::decode` hand-write WAV files so they need no fixtures, but that
//! only exercises the PCM path. FLAC, MP3 and Vorbis cannot be written by hand, so this
//! suite decodes committed fixtures instead — see `tests/fixtures/regenerate.sh` for how
//! they were produced.
//!
//! Each fixture is the same quarter-second 440 Hz sine, so a decode is only counted as
//! correct if the tone actually comes back out: a codec that silently produced noise, or
//! that dropped a channel, would still parse but would fail the frequency check.

use std::path::PathBuf;

use quego_core::audio::{load_clip, supported_extensions};

/// The tone every fixture encodes.
const TONE_HZ: f64 = 440.0;
/// Sample rate every fixture was encoded at.
const FIXTURE_RATE: u32 = 44_100;
/// Nominal fixture length. Lossy encoders pad the ends, so this is never matched exactly.
const FIXTURE_SECONDS: f64 = 0.25;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Energy at `frequency` relative to the signal's total energy, via the Goertzel algorithm.
///
/// A clean tone at that frequency scores near 1.0; noise or silence scores near 0.
fn tone_ratio(samples: &[f32], rate: u32, frequency: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let omega = std::f64::consts::TAU * frequency / rate as f64;
    let coefficient = 2.0 * omega.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    let mut total = 0.0f64;
    for &sample in samples {
        let sample = sample as f64;
        let s0 = sample + coefficient * s1 - s2;
        s2 = s1;
        s1 = s0;
        total += sample * sample;
    }
    if total <= 0.0 {
        return 0.0;
    }
    // Goertzel power, normalised against the energy the whole signal carries.
    let power = s1 * s1 + s2 * s2 - coefficient * s1 * s2;
    (power / (samples.len() as f64 * 0.5) / total).clamp(0.0, 1.0)
}

/// Decode a fixture at its native rate and assert it really is the reference tone.
fn assert_decodes_the_tone(name: &str) {
    let path = fixture(name);
    assert!(path.exists(), "missing fixture {}", path.display());

    // A target rate of 0 means "keep the file's own rate", so this checks the decoder
    // without the resampler in the way.
    let clip = load_clip(&path, 0).unwrap_or_else(|e| panic!("{name} should decode: {e}"));

    assert_eq!(clip.channels, 1, "{name}: expected mono");
    assert_eq!(clip.sample_rate, FIXTURE_RATE, "{name}: wrong sample rate");
    assert!(!clip.was_resampled(), "{name}: should not have resampled");

    // Lossy encoders bracket the audio with delay and padding, so allow generous slack
    // around the nominal length rather than pinning an exact frame count.
    let expected = (FIXTURE_SECONDS * FIXTURE_RATE as f64) as usize;
    assert!(
        clip.frames >= expected / 2 && clip.frames <= expected * 2,
        "{name}: expected about {expected} frames, got {}",
        clip.frames
    );

    let ratio = tone_ratio(&clip.samples, clip.sample_rate, TONE_HZ);
    assert!(
        ratio > 0.5,
        "{name}: decoded audio is not a {TONE_HZ} Hz tone (energy ratio {ratio:.3})"
    );
}

#[test]
fn decodes_flac() {
    assert_decodes_the_tone("tone.flac");
}

#[test]
fn decodes_mp3() {
    assert_decodes_the_tone("tone.mp3");
}

#[test]
fn decodes_ogg_vorbis() {
    assert_decodes_the_tone("tone.ogg");
}

#[test]
fn resamples_a_compressed_file_to_the_engine_rate() {
    let clip = load_clip(fixture("tone.flac"), 48_000).expect("flac should decode");
    assert_eq!(clip.sample_rate, 48_000);
    assert_eq!(clip.source_sample_rate, FIXTURE_RATE);
    assert!(clip.was_resampled());
    // Resampling must preserve pitch, not just frame count.
    let ratio = tone_ratio(&clip.samples, clip.sample_rate, TONE_HZ);
    assert!(
        ratio > 0.5,
        "resampled tone drifted (energy ratio {ratio:.3})"
    );
}

/// Everything the fixtures prove decodable must be offered by the file dialogs, and the
/// list must not promise anything the decoder cannot actually open.
#[test]
fn the_advertised_extensions_match_what_decodes() {
    for name in ["tone.flac", "tone.mp3", "tone.ogg"] {
        let extension = name.rsplit('.').next().unwrap();
        assert!(
            supported_extensions().contains(&extension),
            "{extension} decodes but is not offered in file dialogs"
        );
    }

    // Opus is only decodable when this crate was built with the `opus` feature, so the
    // advertised list has to track the build rather than being fixed.
    assert_eq!(
        supported_extensions().contains(&"opus"),
        cfg!(feature = "opus"),
        "the opus extension should be offered exactly when it can be decoded"
    );

    for extension in supported_extensions() {
        assert!(
            !extension.starts_with('.')
                && extension
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
            "{extension:?} is not a bare lowercase extension; rfd expects no leading dot"
        );
    }
}

/// Opus needs libopus, so it is only built and only tested when the feature is on.
#[cfg(feature = "opus")]
#[test]
fn decodes_opus() {
    let path = fixture("tone.opus");
    let clip = load_clip(&path, 0).expect("opus should decode");
    assert_eq!(clip.channels, 1);
    // Opus always decodes at 48 kHz regardless of what went in.
    assert_eq!(clip.sample_rate, 48_000);

    let expected = (FIXTURE_SECONDS * 48_000.0) as usize;
    assert!(
        clip.frames >= expected / 2 && clip.frames <= expected * 2,
        "expected about {expected} frames, got {}",
        clip.frames
    );

    let ratio = tone_ratio(&clip.samples, clip.sample_rate, TONE_HZ);
    assert!(
        ratio > 0.5,
        "opus did not decode the tone (ratio {ratio:.3})"
    );
}

/// Without the feature, an Opus file must say what to do about it rather than reporting a
/// bare "unsupported codec" that leaves the operator guessing.
#[cfg(not(feature = "opus"))]
#[test]
fn opus_without_the_feature_explains_itself() {
    let error = load_clip(fixture("tone.opus"), 0)
        .expect_err("opus should not decode without the feature")
        .to_string();
    assert!(
        error.contains("--features opus"),
        "the error should name the build flag, got {error:?}"
    );
    assert!(
        error.contains("ffmpeg"),
        "and offer a way out without rebuilding, got {error:?}"
    );
}

/// The decoder documents that the extension is only a hint, so a mislabelled file must
/// still play — operators rename files, and a wrong suffix should not lose a cue mid-show.
#[test]
fn decodes_a_file_with_the_wrong_extension() {
    let dir = std::env::temp_dir().join("quego-formats-mislabelled");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let liar = dir.join("actually-flac.wav");
    std::fs::copy(fixture("tone.flac"), &liar).unwrap();

    let clip = load_clip(&liar, 0).expect("content sniffing should beat the extension");
    let ratio = tone_ratio(&clip.samples, clip.sample_rate, TONE_HZ);
    assert!(
        ratio > 0.5,
        "mislabelled flac did not decode (ratio {ratio:.3})"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
