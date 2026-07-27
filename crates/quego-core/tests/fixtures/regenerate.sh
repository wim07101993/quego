#!/usr/bin/env bash
# Regenerate the decode fixtures used by tests/formats.rs.
#
# Each is the same quarter-second 440 Hz mono sine at 44.1 kHz, kept short and low-bitrate
# so the committed files stay small. Requires ffmpeg with libmp3lame and libvorbis.
set -euo pipefail

cd "$(dirname "$0")"

ffmpeg -v error -y -f lavfi -i "sine=frequency=440:duration=0.25:sample_rate=44100" \
    -ac 1 -c:a pcm_s16le tone.wav

ffmpeg -v error -y -i tone.wav -c:a flac -compression_level 8 tone.flac
ffmpeg -v error -y -i tone.wav -c:a libmp3lame -b:a 64k tone.mp3
ffmpeg -v error -y -i tone.wav -c:a libvorbis -q:a 1 tone.ogg

# Opus only decodes at 48 kHz, so this one is generated at its native rate rather than
# resampled from the 44.1 kHz source. Used by the tests only under `--features opus`.
ffmpeg -v error -y -f lavfi -i "sine=frequency=440:duration=0.25:sample_rate=48000" \
    -ac 1 -c:a libopus -b:a 32k tone.opus

rm tone.wav
ls -l tone.flac tone.mp3 tone.ogg tone.opus
