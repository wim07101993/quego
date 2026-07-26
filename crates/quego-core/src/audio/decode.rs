//! Decoding audio files into [`AudioClip`]s via Symphonia.

use std::path::Path;

use symphonia::core::audio::GenericAudioBufferRef;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;

use crate::audio::clip::AudioClip;
use crate::audio::resample::resample_interleaved;
use crate::error::{Error, Result};

/// File extensions [`load_clip`] can decode, for frontend file dialogs.
///
/// This is a convenience for file pickers, not a gate. Decoding is driven by the file's
/// contents, so a file with the wrong suffix — or none at all — still plays; the list only
/// decides what a dialog offers to show by default.
///
/// Opus is deliberately absent: Symphonia can demux it out of an Ogg stream but ships no
/// Opus decoder, so offering it in a dialog would only produce a cue that fails to load.
/// Grouped by container:
/// RIFF, AIFF and CAF (PCM, ADPCM, ALAC); FLAC; MPEG audio (MP1/MP2/MP3);
/// Ogg (Vorbis, FLAC); MP4 and raw ADTS (AAC, ALAC); Matroska.
#[rustfmt::skip]
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "wav", "wave", "aiff", "aif", "aifc", "caf",
    "flac",
    "mp3", "mp2",
    "ogg", "oga",
    "m4a", "mp4", "aac",
    "mka",
];

/// Decode `path` in full and convert it to `target_rate`.
///
/// Container and codec are detected from the file's contents, with the extension used only
/// as a hint, so a mislabelled file still plays.
pub fn load_clip(path: impl AsRef<Path>, target_rate: u32) -> Result<AudioClip> {
    let path = path.as_ref();
    let (samples, channels, source_rate) = decode_file(path)?;

    if samples.is_empty() {
        return Err(Error::EmptyAudio {
            path: path.to_path_buf(),
        });
    }

    let samples = if target_rate == 0 || source_rate == target_rate {
        samples
    } else {
        resample_interleaved(&samples, channels, source_rate, target_rate)?
    };

    let rate = if target_rate == 0 {
        source_rate
    } else {
        target_rate
    };
    Ok(AudioClip::new(samples, channels, rate, source_rate))
}

/// Decode a file to interleaved f32 at its native rate.
///
/// Returns the samples, channel count and sample rate.
fn decode_file(path: &Path) -> Result<(Vec<f32>, u16, u32)> {
    let file = std::fs::File::open(path).map_err(|source| Error::io(path, source))?;

    let stream = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());

    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(extension);
    }

    let decode_error = |message: String| Error::Decode {
        path: path.to_path_buf(),
        message,
    };

    let mut reader = symphonia::default::get_probe()
        .probe(
            &hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| decode_error(e.to_string()))?;

    let track = reader
        .default_track(TrackType::Audio)
        .ok_or_else(|| decode_error("file contains no audio track".to_string()))?;
    let track_id = track.id;
    let codec_params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or_else(|| decode_error("audio track has no codec parameters".to_string()))?
        .clone();

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
        .map_err(|e| decode_error(e.to_string()))?;

    // Pre-size from the declared frame count when the container provides one, so long
    // files do not spend the decode repeatedly reallocating.
    let declared_channels = codec_params
        .channels
        .as_ref()
        .map(|c| c.count())
        .unwrap_or(2);
    let mut samples: Vec<f32> = Vec::new();
    if let Some(frames) = reader
        .default_track(TrackType::Audio)
        .and_then(|t| t.num_frames)
    {
        samples.reserve((frames as usize).saturating_mul(declared_channels));
    }

    let mut scratch: Vec<f32> = Vec::new();
    let mut spec: Option<(u32, u16)> = None;

    loop {
        let packet = match reader.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            // A truncated tail is common in the wild; keep whatever decoded cleanly.
            Err(SymphoniaError::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(e) => return Err(decode_error(e.to_string())),
        };

        if packet.track_id != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(buffer) => {
                append_interleaved(&buffer, &mut samples, &mut scratch, &mut spec);
            }
            // Individual corrupt packets are skipped rather than failing the whole load.
            Err(SymphoniaError::DecodeError(message)) => {
                log::warn!("{}: skipping undecodable packet: {message}", path.display());
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
            }
            Err(e) => return Err(decode_error(e.to_string())),
        }
    }

    let (rate, channels) = spec.ok_or_else(|| Error::EmptyAudio {
        path: path.to_path_buf(),
    })?;

    // Guard against a truncated final frame so `samples.len()` is always a whole number
    // of frames.
    let channels_usize = channels.max(1) as usize;
    samples.truncate(samples.len() / channels_usize * channels_usize);

    Ok((samples, channels, rate))
}

/// Append one decoded buffer to `samples`, recording the stream's spec on the first buffer.
fn append_interleaved(
    buffer: &GenericAudioBufferRef<'_>,
    samples: &mut Vec<f32>,
    scratch: &mut Vec<f32>,
    spec: &mut Option<(u32, u16)>,
) {
    let buffer_spec = buffer.spec();
    let channels = buffer_spec.channels().count().max(1) as u16;
    let rate = buffer_spec.rate();

    match spec {
        None => *spec = Some((rate, channels)),
        Some((known_rate, known_channels)) => {
            // Mid-stream format changes are rare and would corrupt the interleaving, so
            // stop rather than splice mismatched audio together.
            if *known_rate != rate || *known_channels != channels {
                log::warn!(
                    "audio stream changed format mid-file ({known_channels}ch @ {known_rate} Hz \
                     -> {channels}ch @ {rate} Hz); ignoring the remainder"
                );
                return;
            }
        }
    }

    if buffer.frames() == 0 {
        return;
    }

    // `copy_to_vec_interleaved` resizes the destination to exactly this buffer, so decode
    // into scratch and append.
    buffer.copy_to_vec_interleaved(scratch);
    samples.extend_from_slice(scratch);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Write a minimal 16-bit PCM WAV file, so the decode path can be tested without
    /// committing binary fixtures.
    fn write_wav(path: &Path, channels: u16, rate: u32, frames: &[Vec<i16>]) {
        let bits = 16u16;
        let block_align = channels * bits / 8;
        let data_len = (frames.len() * block_align as usize) as u32;
        let mut file = std::fs::File::create(path).unwrap();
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

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("quego-decode-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn decodes_a_stereo_wav() {
        let dir = temp_dir("stereo");
        let path = dir.join("tone.wav");
        let frames: Vec<Vec<i16>> = (0..1000)
            .map(|i| {
                let value = ((i as f64 / 1000.0 * std::f64::consts::TAU).sin() * 20_000.0) as i16;
                vec![value, -value]
            })
            .collect();
        write_wav(&path, 2, 44_100, &frames);

        let clip = load_clip(&path, 44_100).unwrap();
        assert_eq!(clip.channels, 2);
        assert_eq!(clip.sample_rate, 44_100);
        assert_eq!(clip.frames, 1000);
        assert!(!clip.was_resampled());
        // Left and right are inverted copies of each other.
        for frame in 0..1000 {
            let left = clip.samples[frame * 2];
            let right = clip.samples[frame * 2 + 1];
            assert!(
                (left + right).abs() < 1e-4,
                "channels not mirrored at {frame}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resamples_to_the_engine_rate() {
        let dir = temp_dir("resample");
        let path = dir.join("tone.wav");
        let frames: Vec<Vec<i16>> = (0..44_100).map(|_| vec![10_000]).collect();
        write_wav(&path, 1, 44_100, &frames);

        let clip = load_clip(&path, 48_000).unwrap();
        assert_eq!(clip.sample_rate, 48_000);
        assert_eq!(clip.source_sample_rate, 44_100);
        assert!(clip.was_resampled());
        assert!(
            clip.frames.abs_diff(48_000) < 10,
            "expected about 48000 frames, got {}",
            clip.frames
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_missing_files() {
        let error = load_clip("/nonexistent/quego/nope.wav", 48_000).unwrap_err();
        assert!(matches!(error, Error::Io { .. }), "got {error:?}");
    }

    #[test]
    fn reports_undecodable_files() {
        let dir = temp_dir("garbage");
        let path = dir.join("not-audio.wav");
        std::fs::write(&path, b"this is not an audio file at all").unwrap();
        assert!(load_clip(&path, 48_000).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_empty_files() {
        let dir = temp_dir("empty");
        let path = dir.join("silence.wav");
        write_wav(&path, 2, 48_000, &[]);
        let error = load_clip(&path, 48_000).unwrap_err();
        assert!(
            matches!(error, Error::EmptyAudio { .. } | Error::Decode { .. }),
            "got {error:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
