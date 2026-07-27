//! Icon characters, kept in one place because most of the obvious ones do not work.
//!
//! egui bundles four fonts. The **Proportional** family — everything that is not explicitly
//! monospace, so every button, menu and label — is `Ubuntu-Light`, `NotoEmoji-Regular` and
//! `emoji-icon-font`. `Hack-Regular` is in the *Monospace* family only.
//!
//! That distinction is the trap. Arrows (`→ ← ↑ ↓`), `▸`, `●` and `◆` exist **only** in
//! `Hack-Regular`, so they draw as blank boxes in a button while looking perfectly fine in
//! a source file. `✎` and `＋` are in none of the four fonts at all.
//!
//! Every icon the interface draws is declared here so that adding one is a deliberate act
//! next to this warning, and so `glyphs_are_renderable` can check the lot. That test parses
//! the real font tables, so it will reject a new constant the fonts cannot draw rather than
//! leaving it to be spotted on screen.

/// Fire the cue at the playhead.
pub const GO: &str = "▶ GO";
/// Fade everything out.
pub const STOP_ALL: &str = "■ Stop all";
/// Cut all output at once.
pub const PANIC: &str = "⚠ PANIC";
/// Send the playhead back to the first cue.
pub const REWIND: &str = "⏮ Rewind";
/// The running half of the mode selector.
pub const SHOW_MODE: &str = "▶ Show";

/// Marks the cue the playhead is sitting on.
pub const PLAYHEAD: &str = "▶";
/// Marks a cue that is currently sounding.
pub const PLAYING: &str = "⏵";
/// Stop one playback.
pub const STOP: &str = "■";
/// Hold a playback where it is.
pub const PAUSE: &str = "⏸";
/// Let a held playback run on.
pub const RESUME: &str = "▶";

/// Separates a source from its destination, as in `Stop » 12 Thunder`.
///
/// Stands in for `→`, which the Proportional family cannot draw.
pub const TO: &str = "»";
/// Loops forever.
pub const FOREVER: &str = "∞";
/// Multiplication sign, for `×3` loop counts.
pub const TIMES: &str = "×";
/// Separates facts on one line.
pub const DOT: &str = "·";

/// An informational notice.
pub const INFO: &str = "ℹ";
/// A warning notice.
pub const WARNING: &str = "⚠";
/// An error notice.
pub const ERROR: &str = "✖";

/// Every constant above, so the coverage test can check the lot.
#[cfg(test)]
pub const ALL: &[&str] = &[
    GO, STOP_ALL, PANIC, REWIND, SHOW_MODE, PLAYHEAD, PLAYING, STOP, PAUSE, RESUME, TO, FOREVER,
    TIMES, DOT, INFO, WARNING, ERROR,
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Code points a TrueType file's `cmap` table maps.
    ///
    /// Only formats 4 and 12 are handled; between them they cover every font egui bundles.
    fn code_points(font: &[u8]) -> HashSet<u32> {
        let mut covered = HashSet::new();
        let u16_at = |o: usize| u16::from_be_bytes([font[o], font[o + 1]]);
        let u32_at =
            |o: usize| u32::from_be_bytes([font[o], font[o + 1], font[o + 2], font[o + 3]]);

        let table_count = u16_at(4) as usize;
        let mut cmap = None;
        for index in 0..table_count {
            let record = 12 + index * 16;
            if &font[record..record + 4] == b"cmap" {
                cmap = Some(u32_at(record + 8) as usize);
            }
        }
        let Some(cmap) = cmap else { return covered };

        // Prefer a format 12 subtable when there is one: it reaches beyond the BMP.
        let subtable_count = u16_at(cmap + 2) as usize;
        let mut chosen: Option<(u16, usize)> = None;
        for index in 0..subtable_count {
            let record = cmap + 4 + index * 8;
            let offset = cmap + u32_at(record + 4) as usize;
            match u16_at(offset) {
                12 => {
                    chosen = Some((12, offset));
                    break;
                }
                4 if chosen.is_none() => chosen = Some((4, offset)),
                _ => {}
            }
        }
        let Some((format, offset)) = chosen else {
            return covered;
        };

        if format == 4 {
            let segments = u16_at(offset + 6) as usize / 2;
            let ends = offset + 14;
            let starts = ends + segments * 2 + 2;
            for segment in 0..segments {
                let end = u16_at(ends + segment * 2);
                let start = u16_at(starts + segment * 2);
                if start == 0xFFFF {
                    continue;
                }
                for point in start..=end {
                    covered.insert(point as u32);
                }
            }
        } else {
            let groups = u32_at(offset + 12) as usize;
            for group in 0..groups {
                let record = offset + 16 + group * 12;
                let start = u32_at(record);
                let end = u32_at(record + 4);
                for point in start..=end.min(start + 0x1_0000) {
                    covered.insert(point);
                }
            }
        }
        covered
    }

    /// The family egui uses for buttons, menus and labels.
    ///
    /// `Hack-Regular` is deliberately absent: it belongs to the Monospace family, and
    /// assuming otherwise is exactly what made `\u{2192}` and `\u{2191}` look fine in the
    /// source and blank on screen.
    fn proportional_coverage() -> HashSet<u32> {
        let mut covered = HashSet::new();
        for font in [
            epaint_default_fonts::UBUNTU_LIGHT,
            epaint_default_fonts::NOTO_EMOJI_REGULAR,
            epaint_default_fonts::EMOJI_ICON,
        ] {
            covered.extend(code_points(font));
        }
        covered
    }

    #[test]
    fn every_icon_is_renderable() {
        let covered = proportional_coverage();
        assert!(
            covered.len() > 500,
            "the fonts did not parse; {} code points is implausible",
            covered.len()
        );

        let mut missing = Vec::new();
        for icon in ALL {
            for character in icon.chars() {
                if !character.is_ascii() && !covered.contains(&(character as u32)) {
                    missing.push(format!(
                        "{character:?} (U+{:04X}) in {icon:?}",
                        character as u32
                    ));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "these icons would draw as blank boxes:\n  {}",
            missing.join("\n  ")
        );
    }

    /// The cue list draws these too, and they come from the core rather than from this
    /// module, so they need the same check.
    #[test]
    fn continue_markers_are_renderable() {
        let covered = proportional_coverage();
        for mode in quego_core::show::ContinueMode::ALL {
            for character in mode.marker().chars() {
                assert!(
                    character.is_ascii() || covered.contains(&(character as u32)),
                    "the {mode:?} marker {character:?} would draw as a blank box"
                );
            }
        }
    }

    /// A guard on the guard: if this stopped failing, the coverage check would be worthless.
    #[test]
    fn the_coverage_check_rejects_a_missing_glyph() {
        let covered = proportional_coverage();
        // U+270E PENCIL is in none of the bundled fonts; it is what shipped as a blank box.
        assert!(
            !covered.contains(&0x270E),
            "U+270E is unexpectedly present, so this test proves nothing"
        );
        // And one that genuinely is there, so the check is not simply always false.
        assert!(covered.contains(&0x25B6), "U+25B6 should be renderable");
    }
}
