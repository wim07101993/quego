//! Custom widgets: the waveform trim editor and the output meters.

use egui::{Color32, Rect, Response, Sense, Stroke, StrokeKind, Ui, Vec2, pos2};
use quego_core::audio::AudioClip;
use quego_core::units::gain_to_db;

/// Colours shared by the custom widgets, so the drawing code reads in terms of meaning.
pub struct Palette;

impl Palette {
    /// Waveform background.
    pub const WAVE_BG: Color32 = Color32::from_rgb(0x1a, 0x1c, 0x22);
    /// Waveform inside the trimmed region.
    pub const WAVE: Color32 = Color32::from_rgb(0x6f, 0x9b, 0xd1);
    /// Waveform outside the trimmed region.
    pub const WAVE_MUTED: Color32 = Color32::from_rgb(0x3a, 0x40, 0x4c);
    /// Trim handles.
    pub const HANDLE: Color32 = Color32::from_rgb(0xe0, 0xc2, 0x6a);
    /// The playhead of a running instance.
    pub const PLAYHEAD: Color32 = Color32::from_rgb(0x7e, 0xd3, 0x8c);
    /// Meter fill below -6 dB.
    pub const METER_OK: Color32 = Color32::from_rgb(0x5c, 0xb0, 0x6b);
    /// Meter fill between -6 and -1 dB.
    pub const METER_WARM: Color32 = Color32::from_rgb(0xd6, 0xb5, 0x4a);
    /// Meter fill above -1 dB.
    pub const METER_HOT: Color32 = Color32::from_rgb(0xd4, 0x54, 0x4f);
    /// Meter background.
    pub const METER_BG: Color32 = Color32::from_rgb(0x15, 0x17, 0x1c);
}

/// What the operator did to the waveform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WaveformAction {
    /// Nothing.
    None,
    /// Drag the start point to this time, in seconds.
    SetStart(f64),
    /// Drag the end point to this time, in seconds.
    SetEnd(f64),
    /// Jump playing instances to this time, in seconds.
    Seek(f64),
}

/// Where the trim handles are, in seconds.
pub struct TrimPoints {
    /// Start of the region to play.
    pub start: f64,
    /// End of the region, or `None` to play to the end of the file.
    pub end: Option<f64>,
}

/// Most the waveform display will amplify a quiet clip, as a linear factor.
///
/// Roughly +34 dB. Enough to make normal programme material fill the box, without turning
/// the noise floor of a near-silent file into a solid block.
const MAX_DISPLAY_GAIN: f32 = 50.0;

/// Vertical scale for drawing a clip's waveform.
///
/// Drawing on a strictly linear scale is useless in practice: programme material sits well
/// below full scale, so a true-to-scale waveform is a flat line and the trim handles become
/// impossible to place. Scaling to the clip's own peak makes the shape visible. The true
/// level is reported as text alongside, so nothing about this is misleading.
fn display_gain(peak: f32) -> f32 {
    if peak > 1.0 / MAX_DISPLAY_GAIN {
        0.95 / peak
    } else if peak > 0.0 {
        MAX_DISPLAY_GAIN
    } else {
        1.0
    }
}

/// Draw a waveform with draggable start and end handles.
///
/// This is how start and end points get set in practice: by eye, against the shape of the
/// audio, rather than by typing numbers and guessing.
pub fn waveform(
    ui: &mut Ui,
    clip: &AudioClip,
    trim: &TrimPoints,
    playheads: &[f64],
    height: f32,
) -> (Response, WaveformAction) {
    let width = ui.available_width().max(32.0);
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, height), Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, Palette::WAVE_BG);

    let duration = clip.duration();
    if duration <= 0.0 || rect.width() < 4.0 {
        return (response, WaveformAction::None);
    }

    // Map between time and x, so every hit test below is in the same terms.
    let time_to_x = |seconds: f64| -> f32 {
        rect.left() + (seconds / duration).clamp(0.0, 1.0) as f32 * rect.width()
    };
    let x_to_time =
        |x: f32| -> f64 { ((x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64 * duration };

    let start = trim.start.clamp(0.0, duration);
    let end = trim.end.unwrap_or(duration).clamp(0.0, duration);

    // The region outside the trim is dimmed rather than hidden, so it stays obvious that
    // there is more audio in the file.
    let columns = rect.width().floor().max(1.0) as usize;
    let buckets = clip.waveform(0, clip.frames, columns);
    let mid_y = rect.center().y;
    let half_height = rect.height() * 0.46;
    let gain = display_gain(clip.peak);

    for (index, bucket) in buckets.iter().enumerate() {
        let x = rect.left() + index as f32 + 0.5;
        let seconds = x_to_time(x);
        let inside = seconds >= start && seconds <= end;
        let colour = if inside {
            Palette::WAVE
        } else {
            Palette::WAVE_MUTED
        };
        // At least a hairline, so silence still reads as a centre line.
        let top = mid_y - ((bucket.max * gain).clamp(-1.0, 1.0) * half_height).max(0.5);
        let bottom = mid_y - ((bucket.min * gain).clamp(-1.0, 1.0) * half_height).min(-0.5);
        painter.vline(x, top..=bottom, Stroke::new(1.0, colour));
    }

    // Trim handles.
    let start_x = time_to_x(start);
    let end_x = time_to_x(end);
    for x in [start_x, end_x] {
        painter.vline(x, rect.y_range(), Stroke::new(1.5, Palette::HANDLE));
    }
    painter.rect_filled(
        Rect::from_min_max(
            pos2(start_x, rect.top()),
            pos2(start_x + 3.0, rect.top() + 6.0),
        ),
        1.0,
        Palette::HANDLE,
    );
    painter.rect_filled(
        Rect::from_min_max(pos2(end_x - 3.0, rect.top()), pos2(end_x, rect.top() + 6.0)),
        1.0,
        Palette::HANDLE,
    );

    // Playheads for every running instance of this cue.
    for playhead in playheads {
        let x = time_to_x(*playhead);
        painter.vline(x, rect.y_range(), Stroke::new(1.5, Palette::PLAYHEAD));
    }

    painter.rect_stroke(
        rect,
        2.0,
        Stroke::new(1.0, Color32::from_gray(60)),
        StrokeKind::Inside,
    );

    // Interaction: whichever handle is nearer wins the drag, unless the pointer is well
    // clear of both, in which case a click seeks.
    let action = if let Some(pointer) = response.interact_pointer_pos() {
        let seconds = x_to_time(pointer.x);
        let to_start = (pointer.x - start_x).abs();
        let to_end = (pointer.x - end_x).abs();
        const GRAB: f32 = 6.0;

        if response.dragged() {
            if to_start <= to_end && to_start < GRAB.max(rect.width() * 0.02) {
                WaveformAction::SetStart(seconds.min(end))
            } else if to_end < GRAB.max(rect.width() * 0.02) {
                WaveformAction::SetEnd(seconds.max(start))
            } else {
                WaveformAction::None
            }
        } else if response.clicked() {
            WaveformAction::Seek(seconds)
        } else {
            WaveformAction::None
        }
    } else {
        WaveformAction::None
    };

    (response, action)
}

/// Draw a horizontal bar of per-channel output meters.
///
/// One bar per output channel, numbered from one to match the labels on hardware.
pub fn output_meters(ui: &mut Ui, levels: &[f32], height: f32) {
    if levels.is_empty() {
        ui.label(egui::RichText::new("no output").weak());
        return;
    }

    let width = ui.available_width().max(40.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter_at(rect);

    let gap = 2.0;
    let bar_width =
        ((rect.width() - gap * (levels.len() - 1) as f32) / levels.len() as f32).max(1.0);

    for (index, level) in levels.iter().enumerate() {
        let left = rect.left() + index as f32 * (bar_width + gap);
        let bar = Rect::from_min_max(
            pos2(left, rect.top()),
            pos2(left + bar_width, rect.bottom()),
        );
        painter.rect_filled(bar, 1.0, Palette::METER_BG);

        let db = gain_to_db(*level);
        // -60..0 dB across the bar: the range where the detail matters.
        let filled = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
        if filled > 0.0 {
            let colour = if db > -1.0 {
                Palette::METER_HOT
            } else if db > -6.0 {
                Palette::METER_WARM
            } else {
                Palette::METER_OK
            };
            let top = bar.bottom() - bar.height() * filled;
            painter.rect_filled(
                Rect::from_min_max(pos2(bar.left(), top), pos2(bar.right(), bar.bottom())),
                1.0,
                colour,
            );
        }

        // Channel number, if there is room for it.
        if bar_width >= 14.0 {
            painter.text(
                pos2(bar.center().x, bar.bottom() - 1.0),
                egui::Align2::CENTER_BOTTOM,
                format!("{}", index + 1),
                egui::FontId::proportional(9.0),
                Color32::from_gray(150),
            );
        }
    }
}

/// Draw a thin progress bar with a label, used for the transport rows.
pub fn progress_row(ui: &mut Ui, progress: f32, colour: Color32, label: &str) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 14.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, Palette::METER_BG);

    let filled = progress.clamp(0.0, 1.0);
    if filled > 0.0 {
        painter.rect_filled(
            Rect::from_min_max(
                rect.min,
                pos2(rect.left() + rect.width() * filled, rect.bottom()),
            ),
            2.0,
            colour,
        );
    }
    painter.text(
        pos2(rect.left() + 4.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(10.0),
        Color32::from_gray(220),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_clip(seconds: f64) -> AudioClip {
        let rate = 48_000;
        let frames = (seconds * rate as f64) as usize;
        let samples: Vec<f32> = (0..frames)
            .map(|i| ((i as f64 / 50.0).sin() * 0.8) as f32)
            .collect();
        AudioClip::new(samples, 1, rate, rate)
    }

    /// Run one headless egui frame and hand the closure a `Ui` to draw into.
    fn with_ui(f: impl FnOnce(&mut Ui)) {
        let ctx = egui::Context::default();
        // `run_ui` gives a root `Ui` without needing a window or a graphics device, which is
        // what lets these widgets be tested at all.
        let mut f = Some(f);
        let _ = ctx.run_ui(Default::default(), |ui| {
            if let Some(f) = f.take() {
                egui::CentralPanel::default().show(ui, f);
            }
        });
    }

    #[test]
    fn display_gain_makes_quiet_audio_visible_without_exploding_silence() {
        // Full scale needs no help.
        assert!((display_gain(1.0) - 0.95).abs() < 0.01);
        // A -30 dB clip is lifted to nearly fill the box.
        let quiet = display_gain(0.0316);
        assert!(quiet > 20.0 && quiet < MAX_DISPLAY_GAIN, "got {quiet}");
        assert!((0.0316 * quiet - 0.95).abs() < 0.05, "should reach ~0.95");
        // Something essentially silent is capped rather than amplified without limit.
        assert_eq!(display_gain(1e-9), MAX_DISPLAY_GAIN);
        // True silence is left alone.
        assert_eq!(display_gain(0.0), 1.0);
    }

    #[test]
    fn waveform_draws_without_interaction() {
        let clip = test_clip(2.0);
        with_ui(|ui| {
            let trim = TrimPoints {
                start: 0.5,
                end: Some(1.5),
            };
            let (_, action) = waveform(ui, &clip, &trim, &[0.75], 60.0);
            assert_eq!(action, WaveformAction::None, "no pointer, no action");
        });
    }

    #[test]
    fn waveform_survives_a_degenerate_clip() {
        // An empty clip must not divide by zero.
        let clip = AudioClip::new(Vec::new(), 2, 48_000, 48_000);
        with_ui(|ui| {
            let trim = TrimPoints {
                start: 0.0,
                end: None,
            };
            let (_, action) = waveform(ui, &clip, &trim, &[], 40.0);
            assert_eq!(action, WaveformAction::None);
        });
    }

    #[test]
    fn waveform_handles_trim_points_outside_the_clip() {
        let clip = test_clip(1.0);
        with_ui(|ui| {
            // Nonsense values from a hand-edited show file must not panic.
            let trim = TrimPoints {
                start: -5.0,
                end: Some(9_999.0),
            };
            let _ = waveform(ui, &clip, &trim, &[-1.0, 500.0], 50.0);
        });
    }

    #[test]
    fn waveform_copes_with_a_tiny_area() {
        let clip = test_clip(1.0);
        with_ui(|ui| {
            ui.set_max_width(3.0);
            let trim = TrimPoints {
                start: 0.0,
                end: None,
            };
            let _ = waveform(ui, &clip, &trim, &[], 4.0);
        });
    }

    #[test]
    fn meters_draw_for_any_channel_count() {
        for channels in [0, 1, 2, 8, 32] {
            let levels = vec![0.5; channels];
            with_ui(|ui| output_meters(ui, &levels, 30.0));
        }
    }

    #[test]
    fn meters_clamp_out_of_range_levels() {
        with_ui(|ui| output_meters(ui, &[-1.0, 0.0, 1.0, 99.0, f32::NAN], 30.0));
    }

    #[test]
    fn progress_rows_clamp_their_progress() {
        with_ui(|ui| {
            progress_row(ui, -1.0, Palette::METER_OK, "under");
            progress_row(ui, 0.5, Palette::METER_OK, "half");
            progress_row(ui, 2.0, Palette::METER_OK, "over");
            progress_row(ui, f32::NAN, Palette::METER_OK, "nan");
        });
    }
}
