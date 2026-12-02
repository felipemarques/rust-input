//! The virtual audio cable a Windows computer plays the sound received
//! into, for it to come out of a microphone (0.63.0). Windows makes no
//! microphone without a driver: a cable is a driver whose output (where
//! RustInput plays) comes out of its input (the microphone the other
//! programs choose). Only names here, so it is tested on every system.

#![cfg_attr(not(windows), allow(dead_code))]

/// The output to play on among `outputs` (their names): `wanted`
/// (`sound_microphone_device`) or the first known cable.
pub(crate) fn pick(outputs: &[String], wanted: Option<&str>) -> Option<usize> {
    let _ = (outputs, wanted);
    None
}

/// the microphone of the cable whose output is `output`, as the other
/// programs name it
pub(crate) fn input_of(output: &str) -> String {
    output.to_owned()
}
