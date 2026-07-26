//! Small shared numeric helpers: decibels, gains and time formatting.

/// Level below which a gain is treated as true silence.
pub const SILENCE_DB: f32 = -120.0;

/// Lowest gain offered by the UI faders.
pub const MIN_FADER_DB: f32 = -60.0;

/// Highest gain offered by the UI faders.
pub const MAX_FADER_DB: f32 = 12.0;

/// Ceiling that normalisation keeps peaks below, in dBFS.
///
/// Slightly under full scale so that a normalised cue cannot clip the output, leaving room
/// for the inter-sample peaks that reappear after sample-rate conversion.
pub const PEAK_CEILING_DB: f32 = -0.3;

/// Default target for peak normalisation, in dBFS.
pub const DEFAULT_PEAK_TARGET_DB: f32 = -1.0;

/// Default target for loudness normalisation, in dBFS RMS.
///
/// About the level of well-mastered programme material, and a sensible place to land a set
/// of cues so they sit at a consistent loudness.
pub const DEFAULT_RMS_TARGET_DB: f32 = -18.0;

/// Convert decibels to a linear amplitude factor.
///
/// Anything at or below [`SILENCE_DB`] collapses to exactly `0.0` so that fades to
/// silence do not leave a residual DC-level trickle in the mix.
#[inline]
pub fn db_to_gain(db: f32) -> f32 {
    if db <= SILENCE_DB {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}

/// Convert a linear amplitude factor to decibels.
#[inline]
pub fn gain_to_db(gain: f32) -> f32 {
    if gain <= 0.0 {
        SILENCE_DB
    } else {
        20.0 * gain.log10()
    }
}

/// Linear interpolation between `a` and `b`.
#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Format a duration in seconds as `m:ss.d`, the form used in cue lists.
pub fn format_time(seconds: f64) -> String {
    if !seconds.is_finite() {
        return "--:--".to_string();
    }
    let negative = seconds < 0.0;
    let seconds = seconds.abs();
    let total_tenths = (seconds * 10.0).round() as u64;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    let sign = if negative { "-" } else { "" };
    if mins >= 60 {
        format!(
            "{sign}{}:{:02}:{:02}.{}",
            mins / 60,
            mins % 60,
            secs,
            tenths
        )
    } else {
        format!("{sign}{mins}:{secs:02}.{tenths}")
    }
}

/// Format a duration in seconds as `m:ss`, without tenths.
pub fn format_time_short(seconds: f64) -> String {
    if !seconds.is_finite() {
        return "--:--".to_string();
    }
    let total_secs = seconds.abs().round() as u64;
    let sign = if seconds < 0.0 { "-" } else { "" };
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    if mins >= 60 {
        format!("{sign}{}:{:02}:{:02}", mins / 60, mins % 60, secs)
    } else {
        format!("{sign}{mins}:{secs:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_round_trip() {
        for db in [-48.0_f32, -12.0, -6.0, 0.0, 6.0] {
            let back = gain_to_db(db_to_gain(db));
            assert!((back - db).abs() < 1e-3, "{db} -> {back}");
        }
    }

    #[test]
    fn unity_and_silence() {
        assert!((db_to_gain(0.0) - 1.0).abs() < 1e-6);
        assert_eq!(db_to_gain(SILENCE_DB), 0.0);
        assert_eq!(db_to_gain(-200.0), 0.0);
        // -6 dB is roughly half amplitude.
        assert!((db_to_gain(-6.0) - 0.501).abs() < 0.01);
    }

    #[test]
    fn time_formatting() {
        assert_eq!(format_time(0.0), "0:00.0");
        assert_eq!(format_time(83.45), "1:23.5");
        assert_eq!(format_time_short(83.45), "1:23");
        assert_eq!(format_time(3723.0), "1:02:03.0");
    }
}
