# Quego

Cue-based sound playback for theatre and live performance, written in Rust. In the spirit of
QLab and Linux Show Player: build a list of audio cues, then run the show from a keyboard.

Quego is a graphical application (`quego`) built on a user-interface-free engine.

## What it does today

- **Any number of cues at once.** Every cue can overlap any other, and a cue can overlap
  itself: fire it three times and you get three independent playbacks with their own
  positions, levels and fades.
- **Per-cue volume**, in decibels, adjustable live. Moving a cue's fader while it plays is
  heard immediately.
- **Normalisation** — measure the level of what a cue actually plays and set its volume to a
  target, either by peak or by RMS loudness. Run it over the whole show and the cues stop
  jumping in level between one another. It is non-destructive: the audio files are never
  rewritten, only the cue's fader moves, so the result is visible and adjustable afterwards.
  Loudness normalisation is held back automatically if it would push peaks into clipping.
- **Fade in and fade out**, each with its own duration and curve (linear, equal-power,
  S-curve, or logarithmic). Fade-outs can be set to land exactly on the cue's end point
  rather than cutting off.
- **Start and end points**, set by dragging handles on the waveform or by typing exact times.
- **Replacing a cue's file** — point a cue at a new version of its sound, or pick the same file
  again to reload it after it was overwritten. Levels, fades, trim points, routing and the rest
  of the cue's settings stay as they were.
- **Descriptions** — free-form operator notes per cue, plus show-level production notes.
- **Looping** — off, a set number of times, or forever.
- **Pre-wait and follow-on** — delay a cue after firing it, and have it auto-continue to the
  next cue (immediately) or auto-follow (when it finishes), with an optional post-wait.
- **Output routing** — a per-cue matrix from file channels to device outputs, with a trim on
  each connection, plus a **sum-to-mono** option that collapses a file to one signal so it can
  be placed on a single speaker without discarding half the recording. This is the groundwork
  for spatial playback (see below).
- **Control cues** — cues that act on other cues instead of making sound. A control cue can
  **stop** another cue (with its own fade), **start** it, **pause**, **resume** or **toggle**
  it. Leave the target empty and it applies to everything that is playing, which is how you
  build a "stop the world" cue that sits in the list and can be fired by GO like anything
  else. Targets are held by identity, so renumbering the show cannot silently repoint one,
  and a control cue whose target has been deleted is flagged in the cue list rather than
  failing quietly mid-show.
- **Edit mode and show mode.** Building a show and running one want different interfaces, so
  they are separate. In **edit** mode the inspector is on screen and everything is editable. In
  **show** mode the inspector gives way to large transport controls — GO, stop all, panic,
  rewind, master fader and meters — and the editing actions are taken away, so a stray click or
  mistyped key cannot reorder, delete or retarget anything mid-performance. What you still get
  is everything you actually ride during a show: the transport, the playhead, the master fader
  and per-cue levels. Toggle with `Ctrl-M` or the mode button. It is an interface distinction
  only — nothing about the show file or the engine changes.
- **Cue list housekeeping** — numbering, colour tags, arming, reordering, duplication, cut,
  copy and paste.
- **Master fader**, per-output-channel meters, and a panic key that cuts everything at once.
- **Shows are JSON** under the `.quego` extension, with relative media paths so a show folder
  can be copied between machines and platforms.

## Audio formats

Decoding is done by [Symphonia](https://github.com/pdeljanov/symphonia), in pure Rust with no
external codec libraries to install.

| Container | Codecs |
|---|---|
| WAV / AIFF / CAF (`.wav`, `.wave`, `.aiff`, `.aif`, `.aifc`, `.caf`) | PCM, ADPCM, ALAC |
| FLAC (`.flac`) | FLAC |
| MPEG audio (`.mp3`, `.mp2`) | MP1, MP2, MP3 |
| Ogg (`.ogg`, `.oga`) | Vorbis, FLAC |
| MP4 / ISO-BMFF (`.m4a`, `.mp4`, `.aac`) | AAC, ALAC |
| Matroska (`.mka`) | any of the above |
| Ogg Opus (`.opus`) | Opus — **opt-in**, see below |

Files are decoded fully into memory and sample-rate converted to the output device's rate when
they are added, so playback itself never waits on a disk or a decoder. Decoding runs on
background threads, several files at a time, so the window stays responsive while a large show
loads; the status bar counts the files still to go.

The format is detected from the file's **contents**, not its name — a file with the wrong
extension, or none at all, still plays. The extension list only decides what the file dialogs
offer by default; every dialog also has an **All files** option, so an oddly-named file can
always be picked and tried.

### Opus

Opus is **opt-in**, because Symphonia has no Opus decoder of its own and the only trustworthy
one is the reference C library:

```sh
cargo build --release --features opus
```

That pulls in [`symphonia-adapter-libopus`], which builds libopus from source — so there is no
package to install at runtime, but the **build** needs `cmake` and `libclang` on top of the
usual toolchain. It is the reference implementation rather than a reimplementation, which
matters more for a show than a shorter dependency list does.

To run it straight from the source tree, the feature has to be named on the same command:

```sh
cargo run -p quego-gui --features opus   # the binary is called `quego`
```

A binary built without the feature will not list `.opus` in its file dialog, and opening one
anyway says so plainly rather than failing with a bare "unsupported codec". Convert ahead of
time instead:

```sh
ffmpeg -i cue.opus cue.flac
```

[`symphonia-adapter-libopus`]: https://crates.io/crates/symphonia-adapter-libopus

## Installing

Needs a Rust toolchain (1.90 or newer).

```sh
git clone https://github.com/wim07101993/quego
cd quego
cargo build --release
```

The binary lands in `target/release/quego`.

### Platform notes

| Platform | Default audio host | Extra build requirements |
|---|---|---|
| Linux | ALSA (routes through PipeWire or PulseAudio if one is running) | ALSA development headers |
| macOS | CoreAudio | none |
| Windows | WASAPI | none |

Optional audio hosts are Cargo features, since each needs its own development headers:

```sh
cargo build --release --features jack        # JACK / PipeWire-JACK
cargo build --release --features pipewire    # native PipeWire
cargo build --release --features pulseaudio  # native PulseAudio
cargo build --release --features realtime    # ask the OS for realtime audio thread priority
cargo build --release --features opus        # Opus playback (needs cmake and libclang)
```

## Running

```sh
quego                          # start with an empty show
quego show.quego               # open a show

quego --list-devices           # what audio hosts and outputs exist
quego --host jack --device "Scarlett 18i20" --channels 8 --buffer-frames 256
quego --backend null           # run silently, for editing on a machine with no audio
```

The options are `--host`, `--device`, `--sample-rate`,
`--channels`, `--buffer-frames`, `--backend`, `--no-audio`, `--verbose`, `--log-file`.
Command-line options override the device remembered in the show file, so a show built on one
rig opens on another without editing.

### Keys

Help → Keyboard shortcuts lists them all:

| Key | Action |
|---|---|
| `Space` | GO — fire the cue at the playhead |
| `Esc` | Panic — cut all output immediately |
| `Enter` | Fire the selected cue without moving the playhead |
| `S` | Stop the selected cue, using its fade-out |
| `Ctrl-M` | Switch between edit mode and show mode |
| `Delete` | Delete the selected cue (edit mode only) |
| `Home` | Rewind to the first cue |
| `Up` / `Down` | Move the selection |
| `Ctrl-Up` / `Ctrl-Down` | Move the selected cue up or down the list |
| Drag a cue | Move it to a new place in the list (edit mode only) |
| Right-click a cue | Cut, copy, duplicate, paste or delete it, or replace its audio file |
| `Ctrl-X` / `Ctrl-C` / `Ctrl-V` | Cut, copy or paste the selected cue; paste lands below the selection |
| `Ctrl-S`, `Ctrl-O` | Save, open |

Control cues are added from Cues → Add control cue.

The playhead follows the selection: picking a cue parks the playhead
on it, so the highlighted cue is always the one GO will fire, and GO moves the highlight along
as the show runs. Once the show has passed its last cue and everything has stopped, GO starts
the highlighted cue again rather than refusing until you rewind. It will not do this while a
cue is still playing — mid-show, GO that has run out of cues says so instead of restarting.

Because of that, there is no separate "move the playhead" command: selecting a cue already is
one.

### Levels and normalisation

Programme material almost never sits near full scale, so the waveform display is scaled to
the clip's own peak — otherwise it would be a flat line and the trim handles impossible to
place. The true level is always stated as text next to it (`peak -16.0 dBFS`), and the
inspector shows the measured peak and RMS of the region the cue actually plays, so a scaled
waveform can never mislead you about how hot a file is.

Normalisation uses that measurement:

- **Loudness (RMS)** matches how loud cues sound relative to each other. This is what you
  want when a show's cues came from different sources and jump in level. If the required gain
  would push peaks above −0.3 dBFS, it is held back to that ceiling and you are told.
- **Peak** just puts the loudest sample at a fixed level. Predictable, but two cues normalised
  to the same peak can still sound very different in loudness.

Trimming a cue changes the answer, because only the played region is measured. Nothing is
written to your audio files.

## How it is put together

The layering exists so that the user interface and the audio device are both replaceable
without touching the parts that decide what a show *is*.

```
  frontend                      quego-gui (egui)
                                    |
  application                   quego-app                     CLI, logging, session bootstrap
                                    |
  core                        Controller                      show document, playhead, cue firing
                                    |
                                  Engine                       lock-free command queue + status atomics
                                    |
                                 Renderer                      the audio callback: mixes N voices
                                    |
                                  Voice                        one playback: envelope, trim, loop, routing
                                    |
  device            AudioBackend trait                         quego-backend-cpal, NullBackend
```

- **`quego-core`** holds the show model and the audio engine. It has no user-interface code
  and no platform-specific audio code, and it does not depend on cpal.
- **`quego-backend-cpal`** is the only crate that knows about real audio hardware. Adding a
  backend means implementing two traits (`AudioBackend`, `AudioStream`) and nothing else.
  `NullBackend`, inside the core, renders into nothing — useful headless, in tests, and for
  telling a mixer problem apart from a driver problem.
- **`quego-app`** holds everything a frontend needs besides drawing: argument parsing, device
  selection, logging, show loading. A second frontend would reuse it rather than repeat it.
- **`quego-gui`** only draws and translates input into `Controller` calls.

### Realtime behaviour

The audio callback never allocates, locks, or blocks:

- Cue audio is decoded into memory and sample-rate converted **when the cue is loaded**, not
  while it plays, on background threads that hand finished clips to the controller's tick. A
  show cannot glitch because the filesystem stalled, and the window does not freeze while it
  loads.
- Voice slots are preallocated (64 of them), so starting a cue never touches the allocator.
- Routing matrices are computed on the control thread and moved into the audio thread.
- Commands travel over a bounded lock-free queue; status comes back through atomics.
- Finished voices are handed **back** to the control thread to be dropped there, so freeing a
  clip reference never happens inside the callback.

### The show file

JSON, with a format marker and version so later versions can migrate older documents:

```json
{
  "format": "quego-show",
  "version": 1,
  "title": "Macbeth — Act One",
  "master_gain_db": 0.0,
  "cues": [
    {
      "id": "…",
      "number": "1",
      "name": "Preshow music",
      "description": "Start as the house opens",
      "continue_mode": "auto-follow",
      "kind": "audio",
      "path": "audio/preshow.flac",
      "gain_db": -6.0,
      "fade_in": { "seconds": 3.0, "curve": "equal-power" },
      "start": 0.0,
      "routing": {
        "mono": true,
        "points": [{ "source": 0, "dest": 4, "gain_db": -3.0 }]
      }
    },
    {
      "id": "…",
      "number": "2",
      "name": "Kill the music",
      "kind": "control",
      "action": "stop",
      "target": "…",
      "fade": { "seconds": 2.0, "curve": "equal-power" }
    }
  ]
}
```

Media paths are rewritten each time the show is saved: relative when the file sits inside the
show's own directory, absolute when it does not. So a show folder can be copied between
machines intact, while a cue pointing at a shared library elsewhere on disk keeps working —
and saving a copy into another folder repoints nothing behind your back. The `kind`
tag selects the cue type, so a show written by an older version still loads.

## Roadmap

Two features are designed in, not bolted on later:

### MIDI

Not implemented yet. The engine is already driven entirely by `EngineCommand` messages over a
queue, and cue payloads are a tagged enum (`"kind": "audio"`), so MIDI arrives as:

1. A MIDI input thread that translates notes and program changes into existing controller
   calls (`go`, `fire`, `stop_cue`) — no engine changes at all.
2. A `CuePayload::Midi` variant for sending MIDI out, which existing show files stay
   compatible with because of the tag.
3. MIDI Show Control on top of the same translation layer.

### Multi-output and spatial playback

The routing matrix is already in the data model, the engine, and both interfaces, and the
mixer already writes an arbitrary number of output channels. On an 8-output interface today:

```sh
quego --device "Scarlett 18i20" --channels 8
```

Then tick a cue's routing grid to send it to outputs 5 and 6 only, with a trim on each. The
per-channel meters confirm where it landed.

For stereo source material, tick **Sum to mono** first: the file collapses to a single signal
that can be aimed at one speaker. Without it you would either throw away one channel or fold
two channels into one output at the wrong level. The sum is an average, so correlated material
keeps its level exactly and the result can never clip.

What is *not* there yet, and would build on this:

- Named output groups ("stage left", "surrounds") instead of bare channel numbers, so a show
  is portable between rigs with different patch orders.
- Fading a cue's position over time — panning a sound across the stage during playback — which
  means giving each routing point its own envelope, the same machinery the level envelope
  already uses.
- Distance and delay per output.

Also on the list: crossfade cues, group cues, waveform zooming, undo, and a cue-list search.

## Development

```sh
cargo test              # unit tests plus end-to-end tests
cargo clippy --all-targets
cargo doc --open -p quego-core
```

The end-to-end tests in `crates/quego-app/tests/` open the real audio device and assert that
signal reaches the output meters. They skip themselves when no device can be opened, so they
pass on a headless machine.

## Licence

MIT or Apache-2.0, at your option.
