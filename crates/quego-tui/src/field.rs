//! The editable properties of a cue, as a list the inspector can walk.
//!
//! Each field knows its own label, how to render its current value, and how to change it.
//! Keeping that in one place means the inspector is a loop rather than a wall of match arms.

use quego_core::show::{
    ContinueMode, ControlAction, Cue, CueColor, FadeCurve, LoopMode, Routing, Show,
};
use quego_core::units::format_time;

/// How a field is edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// Typed in, through a prompt.
    Text,
    /// Stepped through a fixed set of values.
    Cycle,
    /// Flipped between two states.
    Toggle,
}

/// One editable property of a cue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// Operator-facing cue number.
    Number,
    /// Short name.
    Name,
    /// Operator notes.
    Description,
    /// Colour tag.
    Color,
    /// Whether GO will fire this cue.
    Armed,
    /// Audio file path.
    Path,
    /// Playback gain in dB.
    Gain,
    /// Fade-in duration.
    FadeInTime,
    /// Fade-in curve.
    FadeInCurve,
    /// Fade-out duration.
    FadeOutTime,
    /// Fade-out curve.
    FadeOutCurve,
    /// Whether the fade-out runs into the end point.
    FadeOutAtEnd,
    /// Start point in seconds.
    Start,
    /// End point in seconds.
    End,
    /// Looping behaviour.
    Loop,
    /// Delay before the cue starts.
    PreWait,
    /// Delay before the follow-on.
    PostWait,
    /// What happens after this cue fires.
    Continue,
    /// Whether the file is summed to mono before routing.
    MonoSum,
    /// Output patch.
    Routing,
    /// What a control cue does to its target.
    ControlAction,
    /// The cue a control cue acts on.
    ControlTarget,
    /// Fade used when a control cue stops its target.
    ControlFadeTime,
    /// Curve of that fade.
    ControlFadeCurve,
}

/// Fields shown for an audio cue, in inspector order.
const AUDIO_FIELDS: [Field; 20] = Field::ALL;

/// Fields shown for a control cue, in inspector order.
///
/// Deliberately short: a control cue has no file, level or patch, and offering those would
/// invite the operator to set values that do nothing.
const CONTROL_FIELDS: [Field; 11] = [
    Field::Number,
    Field::Name,
    Field::Description,
    Field::Color,
    Field::Armed,
    Field::ControlAction,
    Field::ControlTarget,
    Field::ControlFadeTime,
    Field::ControlFadeCurve,
    Field::PreWait,
    Field::PostWait,
];

impl Field {
    /// Every audio-cue field, in inspector order.
    pub const ALL: [Field; 20] = [
        Field::Number,
        Field::Name,
        Field::Description,
        Field::Color,
        Field::Armed,
        Field::Path,
        Field::Gain,
        Field::FadeInTime,
        Field::FadeInCurve,
        Field::FadeOutTime,
        Field::FadeOutCurve,
        Field::FadeOutAtEnd,
        Field::Start,
        Field::End,
        Field::Loop,
        Field::PreWait,
        Field::PostWait,
        Field::Continue,
        Field::MonoSum,
        Field::Routing,
    ];

    /// The fields worth showing for `cue`.
    ///
    /// The inspector is driven by this rather than by one fixed list, so each kind of cue
    /// shows only the settings that actually apply to it.
    pub fn for_cue(cue: &Cue) -> &'static [Field] {
        if cue.control_params().is_some() {
            &CONTROL_FIELDS
        } else {
            &AUDIO_FIELDS
        }
    }

    /// Label shown in the inspector.
    pub fn label(self) -> &'static str {
        match self {
            Field::Number => "Number",
            Field::Name => "Name",
            Field::Description => "Description",
            Field::Color => "Colour",
            Field::Armed => "Armed",
            Field::Path => "File",
            Field::Gain => "Volume",
            Field::FadeInTime => "Fade in",
            Field::FadeInCurve => "Fade in curve",
            Field::FadeOutTime => "Fade out",
            Field::FadeOutCurve => "Fade out curve",
            Field::FadeOutAtEnd => "Fade out at end",
            Field::Start => "Start point",
            Field::End => "End point",
            Field::Loop => "Loop",
            Field::PreWait => "Pre-wait",
            Field::PostWait => "Post-wait",
            Field::Continue => "Continue",
            Field::MonoSum => "Sum to mono",
            Field::Routing => "Routing",
            Field::ControlAction => "Action",
            Field::ControlTarget => "Target",
            Field::ControlFadeTime => "Fade out",
            Field::ControlFadeCurve => "Fade out curve",
        }
    }

    /// How this field is edited.
    pub fn kind(self) -> FieldKind {
        match self {
            Field::Color
            | Field::FadeInCurve
            | Field::FadeOutCurve
            | Field::Loop
            | Field::Continue
            | Field::ControlAction
            | Field::ControlFadeCurve => FieldKind::Cycle,
            Field::Armed | Field::FadeOutAtEnd | Field::MonoSum => FieldKind::Toggle,
            _ => FieldKind::Text,
        }
    }

    /// Hint shown while typing a new value.
    pub fn hint(self) -> &'static str {
        match self {
            Field::Gain => "decibels, e.g. -6",
            Field::FadeInTime | Field::FadeOutTime => "seconds, 0 for an instant change",
            Field::Start => "seconds from the start of the file",
            Field::End => "seconds, or blank to play to the end of the file",
            Field::PreWait | Field::PostWait => "seconds",
            Field::ControlFadeTime => "seconds, 0 to stop the target at once",
            Field::ControlTarget => "cue number to act on, or blank for everything that is playing",
            Field::Path => "path to an audio file",
            Field::Routing => {
                "e.g. 1>1 2>2, or 1>5@-6; when summing to mono only source 1 is used; \
                 blank for the default patch"
            }
            _ => "",
        }
    }

    /// Current value, formatted for display.
    pub fn value(self, cue: &Cue) -> String {
        let audio = cue.audio_params();
        let control = cue.control_params();
        match self {
            Field::ControlAction => control
                .map(|c| c.action.label().to_string())
                .unwrap_or_default(),
            // Resolving a target to a name needs the whole show; see `value_in`.
            Field::ControlTarget => control
                .map(|c| match c.target {
                    None => "everything playing".to_string(),
                    Some(_) => "(a cue)".to_string(),
                })
                .unwrap_or_default(),
            Field::ControlFadeTime => control.map(|c| seconds(c.fade.seconds)).unwrap_or_default(),
            Field::ControlFadeCurve => control
                .map(|c| c.fade.curve.label().to_string())
                .unwrap_or_default(),
            Field::Number => cue.number.clone(),
            Field::Name => cue.name.clone(),
            Field::Description => {
                if cue.description.is_empty() {
                    "(none)".to_string()
                } else {
                    cue.description.clone()
                }
            }
            Field::Color => cue.color.label().to_string(),
            Field::Armed => yes_no(cue.armed),
            Field::Path => audio
                .map(|a| a.path.display().to_string())
                .unwrap_or_default(),
            Field::Gain => audio
                .map(|a| format!("{:+.1} dB", a.gain_db))
                .unwrap_or_default(),
            Field::FadeInTime => audio
                .map(|a| seconds(a.fade_in.seconds))
                .unwrap_or_default(),
            Field::FadeInCurve => audio
                .map(|a| a.fade_in.curve.label().to_string())
                .unwrap_or_default(),
            Field::FadeOutTime => audio
                .map(|a| seconds(a.fade_out.seconds))
                .unwrap_or_default(),
            Field::FadeOutCurve => audio
                .map(|a| a.fade_out.curve.label().to_string())
                .unwrap_or_default(),
            Field::FadeOutAtEnd => audio.map(|a| yes_no(a.fade_out_at_end)).unwrap_or_default(),
            Field::Start => audio.map(|a| format_time(a.start)).unwrap_or_default(),
            Field::End => audio
                .map(|a| match a.end {
                    Some(end) => format_time(end),
                    None => "end of file".to_string(),
                })
                .unwrap_or_default(),
            Field::Loop => audio
                .map(|a| match a.loop_mode {
                    LoopMode::Off => "off".to_string(),
                    LoopMode::Forever => "forever".to_string(),
                    LoopMode::Times(times) => format!("{times} times"),
                })
                .unwrap_or_default(),
            Field::PreWait => seconds(cue.pre_wait),
            Field::PostWait => seconds(cue.post_wait),
            Field::Continue => cue.continue_mode.label().to_string(),
            Field::MonoSum => audio.map(|a| yes_no(a.routing.mono)).unwrap_or_default(),
            Field::Routing => audio
                .map(|a| describe_routing(&a.routing))
                .unwrap_or_default(),
        }
    }

    /// Current value, resolving anything that needs the rest of the show.
    ///
    /// Only a control cue's target needs this: it is stored as an id, and an id means
    /// nothing to an operator. Everything else defers to [`Field::value`].
    pub fn value_in(self, cue: &Cue, show: &Show) -> String {
        match (self, cue.control_params()) {
            (Field::ControlTarget, Some(control)) => show.control_target_label(control),
            _ => self.value(cue),
        }
    }

    /// The value to pre-fill when the operator starts typing.
    ///
    /// Deliberately raw rather than the formatted display value, so that editing a gain
    /// offers `-6` and not `-6.0 dB`.
    pub fn edit_value(self, cue: &Cue) -> String {
        let audio = cue.audio_params();
        match self {
            Field::Description => cue.description.clone(),
            Field::Gain => audio.map(|a| format!("{}", a.gain_db)).unwrap_or_default(),
            Field::FadeInTime => audio
                .map(|a| format!("{}", a.fade_in.seconds))
                .unwrap_or_default(),
            Field::FadeOutTime => audio
                .map(|a| format!("{}", a.fade_out.seconds))
                .unwrap_or_default(),
            Field::Start => audio.map(|a| format!("{}", a.start)).unwrap_or_default(),
            Field::End => audio
                .and_then(|a| a.end)
                .map(|end| format!("{end}"))
                .unwrap_or_default(),
            Field::PreWait => format!("{}", cue.pre_wait),
            Field::PostWait => format!("{}", cue.post_wait),
            Field::ControlFadeTime => cue
                .control_params()
                .map(|c| format!("{}", c.fade.seconds))
                .unwrap_or_default(),
            // Typed as a cue number, which the caller resolves against the show.
            Field::ControlTarget => String::new(),
            Field::Routing => audio
                .map(|a| encode_routing(&a.routing))
                .unwrap_or_default(),
            _ => self.value(cue),
        }
    }

    /// Apply a typed value, returning a message for the operator if it will not do.
    pub fn apply(self, cue: &mut Cue, input: &str) -> Result<(), String> {
        let input = input.trim();
        match self {
            Field::Number => cue.number = input.to_string(),
            Field::Name => cue.name = input.to_string(),
            Field::Description => cue.description = input.to_string(),
            Field::PreWait => cue.pre_wait = parse_seconds(input)?,
            Field::PostWait => cue.post_wait = parse_seconds(input)?,
            Field::ControlFadeTime => {
                let Some(control) = cue.control_params_mut() else {
                    return Err("this cue is not a control cue".to_string());
                };
                control.fade.seconds = parse_seconds(input)?;
            }
            // The target is resolved from a cue number by the caller, which can see the
            // whole show; by the time it reaches a cue there is nothing left to parse.
            Field::ControlTarget => {
                return Err("the target is set from the cue list".to_string());
            }
            _ => {
                let Some(audio) = cue.audio_params_mut() else {
                    return Err("this cue has no audio settings".to_string());
                };
                match self {
                    Field::Path => {
                        if input.is_empty() {
                            return Err("a cue needs a file".to_string());
                        }
                        audio.path = input.into();
                    }
                    Field::Gain => {
                        audio.gain_db = input
                            .parse::<f32>()
                            .map_err(|_| format!("{input:?} is not a number of decibels"))?
                            .clamp(-120.0, 24.0);
                    }
                    Field::FadeInTime => audio.fade_in.seconds = parse_seconds(input)?,
                    Field::FadeOutTime => audio.fade_out.seconds = parse_seconds(input)?,
                    Field::Start => audio.start = parse_seconds(input)?,
                    Field::End => {
                        audio.end = if input.is_empty() {
                            None
                        } else {
                            Some(parse_seconds(input)?)
                        };
                    }
                    Field::Routing => {
                        // Editing the patch must not disturb the mono setting: that is its
                        // own field, and losing it here would silently change the mix.
                        let mono = audio.routing.mono;
                        audio.routing = parse_routing(input)?;
                        audio.routing.mono = mono;
                    }
                    // Cycled and toggled fields never come through here.
                    _ => return Err("this field is changed with Enter, not typed".to_string()),
                }
            }
        }
        Ok(())
    }

    /// Step a cycled field, or flip a toggle. `delta` is +1 or -1.
    pub fn cycle(self, cue: &mut Cue, delta: i32) {
        match self {
            Field::Armed => cue.armed = !cue.armed,
            Field::Color => cue.color = step(&CueColor::ALL, cue.color, delta),
            Field::Continue => {
                cue.continue_mode = step(&ContinueMode::ALL, cue.continue_mode, delta)
            }
            Field::ControlAction => {
                if let Some(control) = cue.control_params_mut() {
                    control.action = step(&ControlAction::ALL, control.action, delta);
                }
            }
            Field::ControlFadeCurve => {
                if let Some(control) = cue.control_params_mut() {
                    control.fade.curve = step(&FadeCurve::ALL, control.fade.curve, delta);
                }
            }
            _ => {
                let Some(audio) = cue.audio_params_mut() else {
                    return;
                };
                match self {
                    Field::FadeInCurve => {
                        audio.fade_in.curve = step(&FadeCurve::ALL, audio.fade_in.curve, delta)
                    }
                    Field::FadeOutCurve => {
                        audio.fade_out.curve = step(&FadeCurve::ALL, audio.fade_out.curve, delta)
                    }
                    Field::FadeOutAtEnd => audio.fade_out_at_end = !audio.fade_out_at_end,
                    Field::MonoSum => {
                        audio.routing.mono = !audio.routing.mono;
                        // The source numbers mean something different now, so a patch left
                        // over from the other mode would be misleading.
                        audio.routing.points.clear();
                    }
                    Field::Loop => {
                        // A small ladder rather than every integer: off, 2, 3, 5, 10, forever.
                        const LADDER: [LoopMode; 6] = [
                            LoopMode::Off,
                            LoopMode::Times(2),
                            LoopMode::Times(3),
                            LoopMode::Times(5),
                            LoopMode::Times(10),
                            LoopMode::Forever,
                        ];
                        let current = LADDER
                            .iter()
                            .position(|mode| *mode == audio.loop_mode)
                            .unwrap_or(0);
                        let next =
                            (current as i32 + delta).rem_euclid(LADDER.len() as i32) as usize;
                        audio.loop_mode = LADDER[next];
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Step through a fixed list of values, wrapping at both ends.
fn step<T: PartialEq + Copy>(values: &[T], current: T, delta: i32) -> T {
    if values.is_empty() {
        return current;
    }
    let index = values.iter().position(|v| *v == current).unwrap_or(0) as i32;
    let next = (index + delta).rem_euclid(values.len() as i32) as usize;
    values[next]
}

fn yes_no(value: bool) -> String {
    if value { "yes" } else { "no" }.to_string()
}

fn seconds(value: f64) -> String {
    if value <= 0.0 {
        "off".to_string()
    } else {
        format!("{value:.2} s")
    }
}

/// Parse a non-negative number of seconds.
fn parse_seconds(input: &str) -> Result<f64, String> {
    if input.is_empty() {
        return Ok(0.0);
    }
    let value: f64 = input
        .parse()
        .map_err(|_| format!("{input:?} is not a number of seconds"))?;
    if value < 0.0 {
        return Err("a time cannot be negative".to_string());
    }
    if !value.is_finite() {
        return Err("that is not a usable time".to_string());
    }
    Ok(value)
}

/// Describe a patch for display.
pub fn describe_routing(routing: &Routing) -> String {
    if routing.is_default() {
        return "default".to_string();
    }

    let mut parts: Vec<String> = routing
        .points
        .iter()
        .map(|point| {
            // Channels are shown one-based, the way outputs are labelled on hardware. In
            // mono there is only one source, so naming it would be noise.
            let target = if routing.mono {
                format!("{}", point.dest + 1)
            } else {
                format!("{}>{}", point.source + 1, point.dest + 1)
            };
            if point.gain_db == 0.0 {
                target
            } else {
                format!("{target}@{:+.1}", point.gain_db)
            }
        })
        .collect();
    parts.sort();

    if routing.mono {
        if parts.is_empty() {
            "mono → default".to_string()
        } else {
            format!("mono → {}", parts.join(" "))
        }
    } else {
        parts.join(" ")
    }
}

/// Encode a patch in the form the prompt accepts.
fn encode_routing(routing: &Routing) -> String {
    if routing.is_default() {
        return String::new();
    }
    describe_routing(routing)
}

/// Parse a patch written as `src>dst` or `src>dst@gain`, separated by spaces or commas.
///
/// Channel numbers are one-based here because that is how outputs are labelled everywhere
/// else; they are stored zero-based.
pub fn parse_routing(input: &str) -> Result<Routing, String> {
    let mut routing = Routing::default();
    if input.trim().is_empty() {
        return Ok(routing);
    }

    for token in input.split([',', ' ', ';']).filter(|t| !t.is_empty()) {
        let (pair, gain) = match token.split_once('@') {
            Some((pair, gain)) => {
                let gain: f32 = gain
                    .trim()
                    .parse()
                    .map_err(|_| format!("{gain:?} in {token:?} is not a gain in decibels"))?;
                (pair, gain)
            }
            None => (token, 0.0),
        };

        let (source, dest) = pair
            .split_once('>')
            .ok_or_else(|| format!("{token:?} should look like 1>2 or 1>2@-6"))?;
        let source: u16 = source
            .trim()
            .parse()
            .map_err(|_| format!("{source:?} in {token:?} is not a channel number"))?;
        let dest: u16 = dest
            .trim()
            .parse()
            .map_err(|_| format!("{dest:?} in {token:?} is not a channel number"))?;
        if source == 0 || dest == 0 {
            return Err("channels are numbered from 1".to_string());
        }
        routing.set(source - 1, dest - 1, gain);
    }
    Ok(routing)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue() -> Cue {
        Cue::audio("rain.wav")
    }

    #[test]
    fn every_field_renders_a_value() {
        let cue = cue();
        for field in Field::ALL {
            let value = field.value(&cue);
            assert!(!field.label().is_empty(), "{field:?} should have a label");
            // Only optional text fields may be blank.
            if !matches!(field, Field::Number | Field::Name) {
                assert!(!value.is_empty(), "{field:?} rendered nothing");
            }
        }
    }

    #[test]
    fn text_fields_round_trip_through_editing() {
        let mut cue = cue();
        for (field, input) in [
            (Field::Number, "12.5"),
            (Field::Name, "Thunder"),
            (Field::Description, "on the flash"),
            (Field::Gain, "-6.5"),
            (Field::FadeInTime, "2.5"),
            (Field::FadeOutTime, "4"),
            (Field::Start, "1.25"),
            (Field::End, "8"),
            (Field::PreWait, "0.5"),
            (Field::PostWait, "1.5"),
        ] {
            field.apply(&mut cue, input).expect("should accept");
        }

        assert_eq!(cue.number, "12.5");
        assert_eq!(cue.name, "Thunder");
        assert_eq!(cue.description, "on the flash");
        assert_eq!(cue.pre_wait, 0.5);
        assert_eq!(cue.post_wait, 1.5);
        let audio = cue.audio_params().unwrap();
        assert_eq!(audio.gain_db, -6.5);
        assert_eq!(audio.fade_in.seconds, 2.5);
        assert_eq!(audio.fade_out.seconds, 4.0);
        assert_eq!(audio.start, 1.25);
        assert_eq!(audio.end, Some(8.0));

        // The pre-filled edit value parses back to the same thing.
        for field in [Field::Gain, Field::FadeInTime, Field::Start, Field::PreWait] {
            let raw = field.edit_value(&cue);
            let mut copy = cue.clone();
            field
                .apply(&mut copy, &raw)
                .expect("its own value should parse");
            assert_eq!(field.value(&copy), field.value(&cue), "{field:?}");
        }
    }

    #[test]
    fn bad_input_is_rejected_with_a_message() {
        let mut cue = cue();
        let error = Field::Gain.apply(&mut cue, "loud").unwrap_err();
        assert!(error.contains("loud"), "should quote the input: {error}");
        assert!(
            Field::FadeInTime.apply(&mut cue, "-3").is_err(),
            "negative time"
        );
        assert!(Field::Start.apply(&mut cue, "abc").is_err());
        assert!(
            Field::Path.apply(&mut cue, "").is_err(),
            "a cue needs a file"
        );
        // The cue is unchanged after a rejected edit.
        assert_eq!(cue.audio_params().unwrap().gain_db, 0.0);
    }

    #[test]
    fn a_blank_end_point_means_the_whole_file() {
        let mut cue = cue();
        Field::End.apply(&mut cue, "5").unwrap();
        assert_eq!(cue.audio_params().unwrap().end, Some(5.0));
        Field::End.apply(&mut cue, "").unwrap();
        assert_eq!(cue.audio_params().unwrap().end, None);
        assert_eq!(Field::End.value(&cue), "end of file");
    }

    #[test]
    fn gain_is_clamped_to_something_sane() {
        let mut cue = cue();
        Field::Gain.apply(&mut cue, "999").unwrap();
        assert_eq!(cue.audio_params().unwrap().gain_db, 24.0);
        Field::Gain.apply(&mut cue, "-999").unwrap();
        assert_eq!(cue.audio_params().unwrap().gain_db, -120.0);
    }

    #[test]
    fn toggles_flip() {
        let mut cue = cue();
        assert!(cue.armed);
        Field::Armed.cycle(&mut cue, 1);
        assert!(!cue.armed);
        Field::Armed.cycle(&mut cue, 1);
        assert!(cue.armed);

        assert!(cue.audio_params().unwrap().fade_out_at_end);
        Field::FadeOutAtEnd.cycle(&mut cue, 1);
        assert!(!cue.audio_params().unwrap().fade_out_at_end);
    }

    #[test]
    fn cycles_wrap_in_both_directions() {
        let mut cue = cue();

        // Forwards through every curve and back to where it started.
        let start = cue.audio_params().unwrap().fade_in.curve;
        for _ in 0..FadeCurve::ALL.len() {
            Field::FadeInCurve.cycle(&mut cue, 1);
        }
        assert_eq!(cue.audio_params().unwrap().fade_in.curve, start);

        // Stepping back from the first entry wraps around to the last.
        cue.audio_params_mut().unwrap().fade_in.curve = FadeCurve::ALL[0];
        Field::FadeInCurve.cycle(&mut cue, -1);
        assert_eq!(
            cue.audio_params().unwrap().fade_in.curve,
            *FadeCurve::ALL.last().unwrap()
        );

        Field::Continue.cycle(&mut cue, 1);
        assert_ne!(cue.continue_mode, ContinueMode::Stop);
        Field::Color.cycle(&mut cue, 1);
        assert_ne!(cue.color, CueColor::None);
    }

    #[test]
    fn the_loop_ladder_steps_through_useful_counts() {
        let mut cue = cue();
        assert_eq!(cue.audio_params().unwrap().loop_mode, LoopMode::Off);
        Field::Loop.cycle(&mut cue, 1);
        assert_eq!(cue.audio_params().unwrap().loop_mode, LoopMode::Times(2));
        Field::Loop.cycle(&mut cue, -1);
        assert_eq!(cue.audio_params().unwrap().loop_mode, LoopMode::Off);
        Field::Loop.cycle(&mut cue, -1);
        assert_eq!(
            cue.audio_params().unwrap().loop_mode,
            LoopMode::Forever,
            "stepping back from off reaches forever"
        );
    }

    #[test]
    fn routing_is_written_and_read_one_based() {
        let routing = parse_routing("1>1 2>2").unwrap();
        assert_eq!(routing.gain_db(0, 0), Some(0.0));
        assert_eq!(routing.gain_db(1, 1), Some(0.0));
        assert_eq!(describe_routing(&routing), "1>1 2>2");

        let routing = parse_routing("1>5@-6.5").unwrap();
        assert_eq!(routing.gain_db(0, 4), Some(-6.5));
        assert_eq!(describe_routing(&routing), "1>5@-6.5");

        // Separators are interchangeable.
        let routing = parse_routing("1>3, 2>4 ; 1>7@-3").unwrap();
        assert_eq!(routing.points.len(), 3);

        // Blank means the default patch.
        assert!(parse_routing("").unwrap().is_default());
        assert!(parse_routing("   ").unwrap().is_default());
        assert_eq!(describe_routing(&Routing::default()), "default");
    }

    #[test]
    fn bad_routing_is_rejected_with_a_message() {
        for input in ["1", "1>", ">2", "a>b", "1>2@loud", "0>1", "1>0"] {
            let error = parse_routing(input).unwrap_err();
            assert!(!error.is_empty(), "{input:?} should explain itself");
        }
    }

    #[test]
    fn routing_survives_a_round_trip_through_the_prompt() {
        let mut cue = cue();
        Field::Routing.apply(&mut cue, "1>5@-6 2>6@-6").unwrap();
        let encoded = Field::Routing.edit_value(&cue);
        let mut copy = cue.clone();
        Field::Routing.apply(&mut copy, &encoded).unwrap();
        assert_eq!(
            copy.audio_params().unwrap().routing,
            cue.audio_params().unwrap().routing
        );
    }

    #[test]
    fn summing_to_mono_is_a_toggle_that_resets_the_patch() {
        let mut cue = cue();
        assert_eq!(Field::MonoSum.kind(), FieldKind::Toggle);
        assert_eq!(Field::MonoSum.value(&cue), "no");

        // Patch something in stereo, then switch to mono.
        Field::Routing.apply(&mut cue, "1>1 2>2").unwrap();
        Field::MonoSum.cycle(&mut cue, 1);

        let routing = &cue.audio_params().unwrap().routing;
        assert!(routing.mono);
        assert!(
            routing.points.is_empty(),
            "the old stereo patch would mean something else in mono, so it is cleared"
        );
        assert_eq!(Field::MonoSum.value(&cue), "yes");

        // A mono patch reads as destinations only.
        Field::Routing.apply(&mut cue, "1>5 1>6").unwrap();
        assert_eq!(Field::Routing.value(&cue), "mono → 5 6");

        // And back again.
        Field::MonoSum.cycle(&mut cue, 1);
        assert!(!cue.audio_params().unwrap().routing.mono);
        assert_eq!(Field::Routing.value(&cue), "default");
    }

    #[test]
    fn a_mono_patch_with_a_trim_reads_clearly() {
        let mut cue = cue();
        Field::MonoSum.cycle(&mut cue, 1);
        Field::Routing.apply(&mut cue, "1>3@-6").unwrap();
        assert_eq!(Field::Routing.value(&cue), "mono → 3@-6.0");
        assert_eq!(Field::MonoSum.value(&cue), "yes");
    }

    #[test]
    fn field_kinds_match_how_they_are_edited() {
        assert_eq!(Field::Gain.kind(), FieldKind::Text);
        assert_eq!(Field::Armed.kind(), FieldKind::Toggle);
        assert_eq!(Field::FadeInCurve.kind(), FieldKind::Cycle);
        // A cycled field refuses typed input rather than silently ignoring it.
        let mut cue = cue();
        assert!(Field::FadeInCurve.apply(&mut cue, "linear").is_err());
    }
}
