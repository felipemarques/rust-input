//! The virtual audio cable a Windows computer plays the sound received
//! into, for it to come out of a microphone (0.63.0). Windows makes no
//! microphone without a driver: a cable is a driver whose output (where
//! RustInput plays) comes out of its input (the microphone the other
//! programs choose). Only names here, so it is tested on every system.

#![cfg_attr(not(windows), allow(dead_code))]

/// How much a known cable is preferred (lower is better); None for any
/// ordinary device, which is never picked on its own.
///
/// Names as the products register them: VB-CABLE "CABLE Input (VB-Audio
/// Virtual Cable)", A+B / C+D "CABLE-A Input (VB-Audio Cable A)"; Virtual
/// Audio Cable "Line 1 (Virtual Audio Cable)"; Voicemeeter "Voicemeeter
/// Input (VB-Audio Voicemeeter VAIO)", "Voicemeeter Aux Input (...)",
/// "Voicemeeter VAIO3 Input (...)".
fn rank(output: &str) -> Option<u8> {
    let name = output.to_lowercase();
    if name.contains("cable input")
        || (name.starts_with("cable-") && name.contains(" input") && name.contains("vb-audio"))
    {
        Some(0)
    } else if name.starts_with("line ") && name.contains("(virtual audio cable)") {
        Some(1)
    } else if name.contains("voicemeeter") && name.contains("input") {
        Some(2)
    } else {
        None
    }
}

/// The output to play on among `outputs` (their names): `wanted`
/// (`sound_microphone_device`) or the first known cable. A `wanted` that
/// matches nothing gives None, never another device: the caller says so.
pub(crate) fn pick(outputs: &[String], wanted: Option<&str>) -> Option<usize> {
    if let Some(wanted) = wanted.map(str::trim).filter(|w| !w.is_empty()) {
        let wanted = wanted.to_lowercase();
        return outputs
            .iter()
            .position(|o| o.to_lowercase() == wanted)
            .or_else(|| {
                outputs
                    .iter()
                    .position(|o| o.to_lowercase().contains(&wanted))
            });
    }
    outputs
        .iter()
        .enumerate()
        .filter_map(|(i, o)| rank(o).map(|r| (r, i)))
        .min()
        .map(|(_, i)| i)
}

/// the microphone of the cable whose output is `output`, as the other
/// programs name it
pub(crate) fn input_of(output: &str) -> String {
    let lower = output.to_lowercase();
    // "(VB-Audio ...)" stays, the part before it changes
    let (head, tail) = match output.find(" (") {
        Some(at) => (&output[..at], &output[at..]),
        None => (output, ""),
    };
    let head_lower = head.to_lowercase();
    if rank(output) == Some(0) {
        if let Some(at) = head_lower.rfind(" input") {
            return format!("{} Output{tail}", &head[..at]);
        }
    } else if rank(output) == Some(2) && lower.contains("voicemeeter") {
        // the virtual input N comes out at the bus B(N)
        let bus = if head_lower.contains("vaio3") {
            "B3"
        } else if head_lower.contains("aux") {
            "B2"
        } else {
            "B1"
        };
        let tail = tail.replace("VoiceMeeter", "Voicemeeter");
        return format!("Voicemeeter Out {bus}{tail}");
    }
    output.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn prefers_vb_cable_then_vac_then_voicemeeter() {
        let o = names(&[
            "Speakers (Realtek(R) Audio)",
            "Voicemeeter Input (VB-Audio Voicemeeter VAIO)",
            "Line 1 (Virtual Audio Cable)",
            "CABLE Input (VB-Audio Virtual Cable)",
        ]);
        assert_eq!(pick(&o, None), Some(3));
        assert_eq!(pick(&o[..3], None), Some(2));
        assert_eq!(pick(&o[..2], None), Some(1));
    }

    #[test]
    fn cable_a_and_b_count() {
        let o = names(&["Speakers (Realtek)", "CABLE-B Input (VB-Audio Cable B)"]);
        assert_eq!(pick(&o, None), Some(1));
    }

    #[test]
    fn never_an_ordinary_device() {
        let o = names(&[
            "Speakers (Realtek(R) Audio)",
            "HDMI (NVIDIA)",
            "Headset (Cable Co)",
        ]);
        assert_eq!(pick(&o, None), None);
        assert_eq!(pick(&[], None), None);
    }

    #[test]
    fn wanted_exact_then_contains_and_no_fallback() {
        let o = names(&[
            "CABLE Input (VB-Audio Virtual Cable)",
            "CABLE-A Input (VB-Audio Cable A)",
            "Speakers (Realtek)",
        ]);
        assert_eq!(pick(&o, Some("cable-a input (vb-audio cable a)")), Some(1));
        assert_eq!(pick(&o, Some("cable-a")), Some(1));
        assert_eq!(pick(&o, Some("speakers")), Some(2));
        assert_eq!(pick(&o, Some("nothing like it")), None);
    }

    #[test]
    fn input_of_known_cables() {
        assert_eq!(
            input_of("CABLE Input (VB-Audio Virtual Cable)"),
            "CABLE Output (VB-Audio Virtual Cable)"
        );
        assert_eq!(
            input_of("CABLE-C Input (VB-Audio Cable C)"),
            "CABLE-C Output (VB-Audio Cable C)"
        );
        assert_eq!(
            input_of("Line 1 (Virtual Audio Cable)"),
            "Line 1 (Virtual Audio Cable)"
        );
        assert_eq!(
            input_of("Voicemeeter Input (VB-Audio Voicemeeter VAIO)"),
            "Voicemeeter Out B1 (VB-Audio Voicemeeter VAIO)"
        );
        assert_eq!(
            input_of("Voicemeeter Aux Input (VB-Audio Voicemeeter AUX VAIO)"),
            "Voicemeeter Out B2 (VB-Audio Voicemeeter AUX VAIO)"
        );
        assert_eq!(
            input_of("Voicemeeter VAIO3 Input (VB-Audio Voicemeeter VAIO3)"),
            "Voicemeeter Out B3 (VB-Audio Voicemeeter VAIO3)"
        );
        assert_eq!(input_of("Speakers (Realtek)"), "Speakers (Realtek)");
    }
}
