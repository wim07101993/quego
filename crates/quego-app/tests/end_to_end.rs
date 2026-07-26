//! End-to-end tests: a real show, through the real controller and engine, to a real device.
//!
//! The hardware tests skip themselves when no output device can be opened, so this suite
//! passes on a headless CI machine while still exercising the whole chain on a workstation.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use quego_core::backend::{AudioBackend, StreamRequest, null::NullBackend};
use quego_core::controller::Controller;
use quego_core::show::{ContinueMode, FadeSpec, LoopMode, Routing};

/// Write a sine tone as a 16-bit WAV.
fn write_tone(path: &Path, seconds: f64, frequency: f64, channels: u16, rate: u32) {
    let frames = (seconds * rate as f64) as usize;
    let block_align = channels * 2;
    let data_len = (frames * block_align as usize) as u32;

    let mut file = std::fs::File::create(path).expect("cannot create the test tone");
    file.write_all(b"RIFF").unwrap();
    file.write_all(&(36 + data_len).to_le_bytes()).unwrap();
    file.write_all(b"WAVEfmt ").unwrap();
    file.write_all(&16u32.to_le_bytes()).unwrap();
    file.write_all(&1u16.to_le_bytes()).unwrap();
    file.write_all(&channels.to_le_bytes()).unwrap();
    file.write_all(&rate.to_le_bytes()).unwrap();
    file.write_all(&(rate * block_align as u32).to_le_bytes())
        .unwrap();
    file.write_all(&block_align.to_le_bytes()).unwrap();
    file.write_all(&16u16.to_le_bytes()).unwrap();
    file.write_all(b"data").unwrap();
    file.write_all(&data_len.to_le_bytes()).unwrap();

    for frame in 0..frames {
        let t = frame as f64 / rate as f64;
        let value = ((t * frequency * std::f64::consts::TAU).sin() * 12_000.0) as i16;
        for _ in 0..channels {
            file.write_all(&value.to_le_bytes()).unwrap();
        }
    }
}

fn workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("quego-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Pump the controller until `predicate` holds, up to `timeout`.
fn wait_until(
    controller: &mut Controller,
    timeout: Duration,
    predicate: impl Fn(&Controller) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        controller.tick();
        if predicate(controller) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    controller.tick();
    predicate(controller)
}

/// Open the platform's real audio backend, or `None` when there is no usable device.
fn real_engine(controller: &mut Controller) -> Option<Box<dyn AudioBackend>> {
    let backend: Box<dyn AudioBackend> = Box::new(quego_backend_cpal::CpalBackend::new());
    match controller.attach_engine(backend.as_ref(), &StreamRequest::new()) {
        Ok(()) => Some(backend),
        Err(error) => {
            eprintln!("skipping hardware test: no usable audio device ({error})");
            None
        }
    }
}

#[test]
fn plays_a_cue_through_the_real_audio_device() {
    let dir = workspace("hardware");
    let tone = dir.join("tone.wav");
    write_tone(&tone, 2.0, 440.0, 2, 48_000);

    let mut controller = Controller::new();
    let Some(_backend) = real_engine(&mut controller) else {
        return;
    };

    let info = controller.stream_info().cloned().expect("a stream is open");
    eprintln!("playing through {info}");
    assert!(info.sample_rate >= 8_000, "an implausible sample rate");
    assert!(info.channels >= 1);

    let id = controller.add_audio_cue(&tone);
    assert!(
        controller.cue_error(id).is_none(),
        "the tone should decode: {:?}",
        controller.cue_error(id)
    );

    // Cue audio is converted to the device's rate on load.
    let clip = controller.cue_clip(id).expect("the clip should be cached");
    assert_eq!(clip.sample_rate, info.sample_rate);

    controller.fire(id).expect("the cue should fire");

    // The output meters are the proof: samples reached the device callback.
    let heard = wait_until(&mut controller, Duration::from_secs(3), |controller| {
        controller
            .status()
            .channel_peaks
            .iter()
            .any(|peak| *peak > 0.001)
    });
    assert!(
        heard,
        "no signal reached the output; peaks were {:?}",
        controller.status().channel_peaks
    );

    controller.stop_all(FadeSpec::instant());
    assert!(wait_until(&mut controller, Duration::from_secs(2), |c| {
        c.active_count() == 0
    }));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn several_cues_overlap_on_the_real_device() {
    let dir = workspace("hardware-overlap");
    let mut controller = Controller::new();
    let Some(_backend) = real_engine(&mut controller) else {
        return;
    };

    // Three different pitches, so the mix is audibly a chord rather than one tone.
    for (index, frequency) in [220.0, 277.2, 330.0].iter().enumerate() {
        let path = dir.join(format!("tone{index}.wav"));
        write_tone(&path, 2.0, *frequency, 2, 48_000);
        let id = controller.add_audio_cue(&path);
        controller.edit_cue(id, |cue| {
            // Keep the sum well clear of clipping.
            cue.audio_params_mut().unwrap().gain_db = -12.0;
        });
        controller.fire(id).expect("each cue should fire");
    }

    assert!(
        wait_until(&mut controller, Duration::from_secs(2), |c| {
            c.active_count() == 3
        }),
        "all three cues should play at once"
    );

    let peaks = controller.status().channel_peaks.clone();
    assert!(
        peaks.iter().any(|peak| *peak > 0.001),
        "the mix should be audible: {peaks:?}"
    );
    assert!(
        peaks.iter().all(|peak| *peak <= 1.0),
        "the mix must not exceed full scale: {peaks:?}"
    );

    controller.panic();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_whole_show_runs_end_to_end_silently() {
    // Same path as the hardware tests, but on the null backend so it always runs.
    let dir = workspace("show");
    let mut controller = Controller::new();
    controller
        .attach_engine(&NullBackend::new(), &StreamRequest::new().with_channels(4))
        .expect("the null backend always opens");

    // A three-cue show: a looping bed, a trimmed effect that auto-follows, and a sting.
    let bed = dir.join("bed.wav");
    let effect = dir.join("effect.wav");
    let sting = dir.join("sting.wav");
    write_tone(&bed, 1.0, 110.0, 2, 44_100); // deliberately 44.1k, so it resamples
    write_tone(&effect, 1.0, 440.0, 1, 48_000); // mono, so it uses default spreading
    write_tone(&sting, 0.5, 880.0, 2, 48_000);

    let bed_id = controller.add_audio_cue(&bed);
    controller.edit_cue(bed_id, |cue| {
        cue.name = "Rain bed".to_string();
        cue.description = "Runs under the whole scene".to_string();
        let audio = cue.audio_params_mut().unwrap();
        audio.loop_mode = LoopMode::Forever;
        audio.fade_in = FadeSpec::new(0.1);
        audio.gain_db = -18.0;
    });

    let effect_id = controller.add_audio_cue(&effect);
    controller.edit_cue(effect_id, |cue| {
        cue.name = "Thunder".to_string();
        cue.continue_mode = ContinueMode::AutoFollow;
        let audio = cue.audio_params_mut().unwrap();
        audio.start = 0.1;
        audio.end = Some(0.3);
        // Aim it at the third and fourth outputs: the spatial case.
        audio.routing.set(0, 2, -3.0);
        audio.routing.set(0, 3, -3.0);
    });

    let sting_id = controller.add_audio_cue(&sting);
    controller.edit_cue(sting_id, |cue| cue.name = "Sting".to_string());

    // The 44.1 kHz file was converted for the device.
    let clip = controller.cue_clip(bed_id).unwrap();
    assert_eq!(clip.source_sample_rate, 44_100);
    assert_eq!(clip.sample_rate, controller.sample_rate());
    assert!(clip.was_resampled());

    // The trimmed cue reports its trimmed length, not the file's.
    let trimmed = controller.cue_duration(effect_id).unwrap();
    assert!(
        (trimmed - 0.2).abs() < 0.01,
        "expected a 0.2 s region, got {trimmed}"
    );

    // Run the show: GO the bed, then GO the effect, which follows on into the sting.
    controller.go().expect("bed");
    assert!(wait_until(&mut controller, Duration::from_secs(2), |c| {
        c.is_cue_playing(bed_id)
    }));

    controller.go().expect("effect");
    assert!(
        wait_until(&mut controller, Duration::from_secs(3), |c| {
            c.is_cue_playing(sting_id)
        }),
        "the auto-follow should have fired the sting"
    );
    assert!(
        controller.is_cue_playing(bed_id),
        "the looping bed should still be running underneath"
    );
    assert!(
        !controller.is_cue_playing(effect_id),
        "the effect ended before its follow-on"
    );

    // Save and reopen: everything survives the round trip.
    let path = dir.join("show.quego");
    controller.save_as(&path).expect("save");
    let reopened = Controller::open(&path).expect("reopen");
    assert_eq!(reopened.cues().len(), 3);
    let effect_again = reopened
        .cues()
        .iter()
        .find(|cue| cue.name == "Thunder")
        .expect("the cue should come back");
    let audio = effect_again.audio_params().unwrap();
    assert_eq!(effect_again.continue_mode, ContinueMode::AutoFollow);
    assert_eq!(audio.start, 0.1);
    assert_eq!(audio.end, Some(0.3));
    assert_eq!(audio.routing.gain_db(0, 2), Some(-3.0));
    assert_eq!(audio.routing.gain_db(0, 3), Some(-3.0));

    controller.panic();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn summing_to_mono_places_a_stereo_file_on_one_speaker() {
    // The spatial workflow: take a stereo recording, sum it to mono, and put it on a single
    // output. Verified through the per-channel meters, which is the same thing an operator
    // would check on the desk.
    let dir = workspace("mono-routing");
    let tone = dir.join("stereo.wav");
    write_tone(&tone, 1.0, 440.0, 2, 48_000);

    let mut controller = Controller::new();
    controller
        .attach_engine(&NullBackend::new(), &StreamRequest::new().with_channels(8))
        .expect("the null backend always opens");

    let id = controller.add_audio_cue(&tone);
    controller.edit_cue(id, |cue| {
        let audio = cue.audio_params_mut().unwrap();
        audio.loop_mode = LoopMode::Forever;
        // Upstage centre, say: output 5 only.
        audio.routing = Routing::mono_to([4]);
    });
    controller.fire(id).expect("fire");

    let landed = wait_until(&mut controller, Duration::from_secs(2), |controller| {
        controller
            .status()
            .channel_peaks
            .get(4)
            .is_some_and(|peak| *peak > 0.001)
    });
    assert!(landed, "the mono sum should reach output 5");

    let peaks = controller.status().channel_peaks.clone();
    for (channel, peak) in peaks.iter().enumerate() {
        if channel == 4 {
            assert!(*peak > 0.001, "output 5 should carry the mono sum");
            // The tone is identical in both channels, so summing must not make it louder.
            assert!(
                *peak <= 1.0,
                "the mono sum must not exceed full scale: {peak}"
            );
        } else {
            assert_eq!(*peak, 0.0, "output {} should be silent", channel + 1);
        }
    }

    controller.panic();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_mono_sum_holds_the_level_of_correlated_stereo() {
    // A "stereo" file whose channels are identical is the common case. Summing it must not
    // change how loud it is, or every spatial cue would need re-levelling by hand.
    let dir = workspace("mono-level");
    let tone = dir.join("correlated.wav");
    write_tone(&tone, 1.0, 440.0, 2, 48_000);

    let mut controller = Controller::new();
    controller
        .attach_engine(&NullBackend::new(), &StreamRequest::new().with_channels(2))
        .unwrap();

    // The same file twice: once channel-for-channel, once summed to mono.
    let plain = controller.add_audio_cue(&tone);
    controller.edit_cue(plain, |cue| {
        cue.audio_params_mut().unwrap().loop_mode = LoopMode::Forever;
    });
    controller.fire(plain).unwrap();
    assert!(wait_until(&mut controller, Duration::from_secs(2), |c| {
        c.status().channel_peaks.first().is_some_and(|p| *p > 0.001)
    }));
    let stereo_peak = controller.status().channel_peaks[0];
    controller.stop_all(FadeSpec::instant());
    assert!(wait_until(&mut controller, Duration::from_secs(2), |c| {
        c.active_count() == 0
    }));

    let summed = controller.add_audio_cue(&tone);
    controller.edit_cue(summed, |cue| {
        let audio = cue.audio_params_mut().unwrap();
        audio.loop_mode = LoopMode::Forever;
        audio.routing = Routing::mono_to([0]);
    });
    controller.fire(summed).unwrap();
    assert!(wait_until(&mut controller, Duration::from_secs(2), |c| {
        c.status().channel_peaks.first().is_some_and(|p| *p > 0.001)
    }));
    let mono_peak = controller.status().channel_peaks[0];

    assert!(
        (stereo_peak - mono_peak).abs() < 0.02,
        "summing changed the level: {stereo_peak} then {mono_peak}"
    );

    controller.panic();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn routing_places_a_cue_on_chosen_outputs() {
    // The foundation of the surround use case: a cue should reach only the outputs it is
    // patched to, verified through the per-channel meters.
    let dir = workspace("routing");
    let tone = dir.join("tone.wav");
    write_tone(&tone, 1.0, 440.0, 1, 48_000);

    let mut controller = Controller::new();
    controller
        .attach_engine(&NullBackend::new(), &StreamRequest::new().with_channels(8))
        .expect("the null backend always opens");
    assert_eq!(controller.output_channels(), 8);

    let id = controller.add_audio_cue(&tone);
    controller.edit_cue(id, |cue| {
        let audio = cue.audio_params_mut().unwrap();
        audio.loop_mode = LoopMode::Forever;
        // Upstage right only, say.
        audio.routing.set(0, 5, 0.0);
    });
    controller.fire(id).expect("fire");

    let landed = wait_until(&mut controller, Duration::from_secs(2), |controller| {
        controller
            .status()
            .channel_peaks
            .get(5)
            .is_some_and(|peak| *peak > 0.001)
    });
    assert!(landed, "channel 6 should carry the cue");

    let peaks = controller.status().channel_peaks.clone();
    assert_eq!(peaks.len(), 8);
    for (channel, peak) in peaks.iter().enumerate() {
        if channel == 5 {
            assert!(*peak > 0.001, "channel {} should be live", channel + 1);
        } else {
            assert_eq!(*peak, 0.0, "channel {} should be silent", channel + 1);
        }
    }

    controller.panic();
    let _ = std::fs::remove_dir_all(&dir);
}
