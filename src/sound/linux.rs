//! The shared sound on Linux (0.52.0), through libpulse, which PulseAudio
//! and PipeWire (pipewire-pulse) both answer.
//!
//! A sink's monitor follows its mute and volume, so muting the speakers
//! would silence what is recorded too. To send the sound of this computer
//! without playing it here, RustInput adds a silent sink, `rustinput_sound`,
//! makes it the default (what plays moves there at once) and records its
//! monitor. The sink keeps the name of the output that was the default
//! before in its properties, so the speakers come back also after RustInput
//! stopped without putting them back itself ([`clean_up`], at the next
//! start).

use std::{cell::RefCell, rc::Rc};

use libpulse_binding::{
    callbacks::ListResult,
    context::{Context, FlagSet, State},
    def::BufferAttr,
    mainloop::standard::{IterateResult, Mainloop},
    operation::{Operation, State as OperationState},
    sample::{Format, Spec},
    stream::Direction,
};
use libpulse_simple_binding::Simple;

use super::{
    MicrophoneError,
    wire::{CHANNELS, PCM_BYTES, RATE},
};

/// the silent sink; its monitor is `rustinput_sound.monitor`
pub(crate) const SINK: &str = "rustinput_sound";
/// in the arguments of the module of the sink: the output to put back
const RESTORE: &str = "rustinput.restore=";
/// the sink the sound received is played into (0.63.0); programs do not
/// see it as a microphone
const MICROPHONE_SINK: &str = "rustinput_microphone_in";
/// the microphone the other programs choose: it remaps the monitor of
/// [`MICROPHONE_SINK`] (a remapped source is not a monitor, so browsers and
/// Discord list it)
const MICROPHONE_SOURCE: &str = "rustinput_microphone";
/// in the arguments of the modules of the microphone: the process that made them
const PID_TAG: &str = "rustinput.pid=";
/// what the other programs list for the microphone
const MICROPHONE_NAME: &str = "RustInput";
/// Held while the modules of the microphone are removed or added: the
/// clean-up at start and the listener run at once, and a microphone loaded
/// while the one left by a crash is still going away gets refused.
static MICROPHONE_MODULES: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn spec() -> Spec {
    Spec {
        format: Format::S16le,
        channels: CHANNELS as u8,
        rate: RATE,
    }
}

/// a connection to the sound server for a few requests
struct Pulse {
    // the context goes before the loop it runs on
    context: Context,
    mainloop: Mainloop,
}

impl Pulse {
    fn connect() -> Result<Self, String> {
        let mainloop = Mainloop::new().ok_or("no loop for the sound server")?;
        let mut context =
            Context::new(&mainloop, "RustInput").ok_or("no connection to the sound server")?;
        context
            .connect(None, FlagSet::NOAUTOSPAWN, None)
            .map_err(|e| format!("the sound server: {e}"))?;
        let mut pulse = Self { context, mainloop };
        loop {
            match pulse.context.get_state() {
                State::Ready => return Ok(pulse),
                State::Failed | State::Terminated => {
                    return Err("the sound server refused the connection".into());
                }
                _ => pulse.turn()?,
            }
        }
    }

    fn turn(&mut self) -> Result<(), String> {
        match self.mainloop.iterate(true) {
            IterateResult::Success(_) => Ok(()),
            _ => Err("the sound server went away".into()),
        }
    }

    fn wait<F: ?Sized>(&mut self, operation: Operation<F>) -> Result<(), String> {
        while operation.get_state() == OperationState::Running {
            self.turn()?;
        }
        Ok(())
    }

    fn default_sink(&mut self) -> Result<Option<String>, String> {
        let found = Rc::new(RefCell::new(None));
        let into = Rc::clone(&found);
        let operation = self.context.introspect().get_server_info(move |info| {
            *into.borrow_mut() = info.default_sink_name.as_ref().map(|n| n.to_string());
        });
        self.wait(operation)?;
        Ok(found.take())
    }

    fn set_default_sink(&mut self, name: &str) -> Result<bool, String> {
        let done = Rc::new(RefCell::new(false));
        let into = Rc::clone(&done);
        let operation = self
            .context
            .set_default_sink(name, move |ok| *into.borrow_mut() = ok);
        self.wait(operation)?;
        Ok(done.take())
    }

    fn sink_exists(&mut self, name: &str) -> Result<bool, String> {
        let found = Rc::new(RefCell::new(false));
        let into = Rc::clone(&found);
        let operation = self
            .context
            .introspect()
            .get_sink_info_by_name(name, move |item| {
                if let ListResult::Item(_) = item {
                    *into.borrow_mut() = true;
                }
            });
        self.wait(operation)?;
        Ok(found.take())
    }

    /// the modules that made our sink: their index, and the output each
    /// says to put back
    fn ours(&mut self) -> Result<Vec<(u32, Option<String>)>, String> {
        let found = Rc::new(RefCell::new(Vec::new()));
        let into = Rc::clone(&found);
        let operation = self.context.introspect().get_module_info_list(move |item| {
            if let ListResult::Item(module) = item {
                let argument = module.argument.as_deref().unwrap_or("");
                if module.name.as_deref() == Some("module-null-sink")
                    && argument
                        .split_whitespace()
                        .any(|word| word == format!("sink_name={SINK}"))
                {
                    into.borrow_mut().push((module.index, restore_of(argument)));
                }
            }
        });
        self.wait(operation)?;
        Ok(found.take())
    }

    /// the default output and the default input
    fn defaults(&mut self) -> Result<(Option<String>, Option<String>), String> {
        let found = Rc::new(RefCell::new((None, None)));
        let into = Rc::clone(&found);
        let operation = self.context.introspect().get_server_info(move |info| {
            *into.borrow_mut() = (
                info.default_sink_name.as_ref().map(|n| n.to_string()),
                info.default_source_name.as_ref().map(|n| n.to_string()),
            );
        });
        self.wait(operation)?;
        Ok(found.take())
    }

    fn set_default_source(&mut self, name: &str) -> Result<bool, String> {
        let done = Rc::new(RefCell::new(false));
        let into = Rc::clone(&done);
        let operation = self
            .context
            .set_default_source(name, move |ok| *into.borrow_mut() = ok);
        self.wait(operation)?;
        Ok(done.take())
    }

    /// the modules that made our microphone: their index, what they make
    /// and the process that loaded them (none when the tag is missing)
    fn microphone_modules(&mut self) -> Result<Vec<(u32, Part, Option<u32>)>, String> {
        let found = Rc::new(RefCell::new(Vec::new()));
        let into = Rc::clone(&found);
        let operation = self.context.introspect().get_module_info_list(move |item| {
            if let ListResult::Item(module) = item {
                let argument = module.argument.as_deref().unwrap_or("");
                if let Some(part) = part_of(module.name.as_deref().unwrap_or(""), argument) {
                    into.borrow_mut()
                        .push((module.index, part, pid_of(argument)));
                }
            }
        });
        self.wait(operation)?;
        Ok(found.take())
    }

    /// loads a module; the index it got
    fn load(&mut self, name: &str, argument: &str) -> Result<u32, String> {
        let index = Rc::new(RefCell::new(u32::MAX));
        let into = Rc::clone(&index);
        let operation = self
            .context
            .introspect()
            .load_module(name, argument, move |loaded| *into.borrow_mut() = loaded);
        self.wait(operation)?;
        match index.take() {
            u32::MAX => Err(format!("the sound server would not load {name}")),
            loaded => Ok(loaded),
        }
    }

    /// the sources of the server: their name, description and whether they
    /// are the monitor of a sink
    fn sources(&mut self) -> Result<Vec<SourceInfo>, String> {
        let found = Rc::new(RefCell::new(Vec::new()));
        let into = Rc::clone(&found);
        let operation = self.context.introspect().get_source_info_list(move |item| {
            if let ListResult::Item(source) = item {
                let name = source.name.as_deref().unwrap_or("").to_owned();
                into.borrow_mut().push(SourceInfo {
                    description: source
                        .description
                        .as_deref()
                        .filter(|d| !d.is_empty())
                        .unwrap_or(&name)
                        .to_owned(),
                    monitor: source.monitor_of_sink.is_some(),
                    name,
                });
            }
        });
        self.wait(operation)?;
        Ok(found.take())
    }

    fn source_exists(&mut self, name: &str) -> Result<bool, String> {
        let found = Rc::new(RefCell::new(false));
        let into = Rc::clone(&found);
        let operation = self
            .context
            .introspect()
            .get_source_info_by_name(name, move |item| {
                if let ListResult::Item(_) = item {
                    *into.borrow_mut() = true;
                }
            });
        self.wait(operation)?;
        Ok(found.take())
    }

    /// Removes the modules of a microphone whose process is gone (or never
    /// said which it was), the sources before the sinks they read, and
    /// waits until they are gone. Those of a live process stay: returns
    /// whether one of them is the source. Called with [`MICROPHONE_MODULES`]
    /// held.
    fn remove_dead_microphones(&mut self) -> Result<bool, String> {
        let mut modules = self.microphone_modules()?;
        modules.sort_by_key(|(_, part, _)| *part);
        let mut alive = false;
        let mut removed = false;
        for (module, part, pid) in modules {
            if pid.is_some_and(process_exists) {
                alive |= part == Part::Source;
                continue;
            }
            log::info!("sound: removing the microphone an earlier RustInput left");
            self.unload(module)?;
            removed = true;
        }
        // PipeWire takes the devices away a moment after the modules
        if removed && !alive {
            for _ in 0..30 {
                if !self.sink_exists(MICROPHONE_SINK)? && !self.source_exists(MICROPHONE_SOURCE)? {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        Ok(alive)
    }

    fn load_sink(&mut self, restore: &str) -> Result<u32, String> {
        let index = Rc::new(RefCell::new(u32::MAX));
        let into = Rc::clone(&index);
        // a name with a space or a quote would break the arguments
        let restore: String = restore
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
            .collect();
        let argument = format!(
            "sink_name={SINK} sink_properties=\"device.description=RustInput {RESTORE}{restore}\""
        );
        let operation =
            self.context
                .introspect()
                .load_module("module-null-sink", &argument, move |loaded| {
                    *into.borrow_mut() = loaded
                });
        self.wait(operation)?;
        match index.take() {
            u32::MAX => Err("the sound server would not add the sink of RustInput".into()),
            loaded => Ok(loaded),
        }
    }

    fn unload(&mut self, index: u32) -> Result<(), String> {
        let operation = self.context.introspect().unload_module(index, |_| {});
        self.wait(operation)
    }

    /// puts `restore` back as the default output, if it is still there,
    /// and removes the sink of `module`
    fn put_back(&mut self, module: u32, restore: Option<&str>) -> Result<(), String> {
        if self.default_sink()?.as_deref() == Some(SINK) {
            if let Some(restore) = restore.filter(|r| !r.is_empty()) {
                if self.sink_exists(restore)? {
                    self.set_default_sink(restore)?;
                }
            }
        }
        self.unload(module)
    }
}

/// the output named after `rustinput.restore=` in the arguments
fn restore_of(argument: &str) -> Option<String> {
    let at = argument.find(RESTORE)? + RESTORE.len();
    let name: String = argument[at..]
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// the two modules of the microphone
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    // first, to be removed before the sink it reads
    Source,
    Sink,
}

/// which part of our microphone a module is, by its name and arguments
fn part_of(name: &str, argument: &str) -> Option<Part> {
    let has = |word: String| argument.split_whitespace().any(|w| w == word);
    match name {
        "module-null-sink" if has(format!("sink_name={MICROPHONE_SINK}")) => Some(Part::Sink),
        "module-remap-source" if has(format!("source_name={MICROPHONE_SOURCE}")) => {
            Some(Part::Source)
        }
        _ => None,
    }
}

/// the process named after `rustinput.pid=` in the arguments
fn pid_of(argument: &str) -> Option<u32> {
    let at = argument.find(PID_TAG)? + PID_TAG.len();
    let digits: String = argument[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

fn process_exists(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Nested quotes keep the space of the description inside one property,
/// on PulseAudio and on pipewire-pulse.
fn sink_arguments(pid: u32) -> String {
    format!(
        "sink_name={MICROPHONE_SINK} rate=48000 channels=2 \
         sink_properties=\"device.description='RustInput microphone' {PID_TAG}{pid}\""
    )
}

fn source_arguments(pid: u32) -> String {
    format!(
        "master={MICROPHONE_SINK}.monitor source_name={MICROPHONE_SOURCE} \
         source_properties=\"device.description={MICROPHONE_NAME} {PID_TAG}{pid}\""
    )
}

/// Removes the sink of an earlier RustInput that stopped without removing
/// it (crash, `kill -9`), putting the output it replaced back; and the
/// microphone it left, unless its process still runs (this one may be
/// making its own at this very moment).
pub(crate) fn clean_up() -> Result<(), String> {
    let mut pulse = Pulse::connect()?;
    // the speakers come back also when this fails
    let removed = {
        let _held = MICROPHONE_MODULES.lock().unwrap_or_else(|e| e.into_inner());
        pulse.remove_dead_microphones()
    };
    if let Err(e) = removed {
        log::warn!("sound: the microphone an earlier RustInput left stays: {e}");
    }
    for (module, restore) in pulse.ours()? {
        log::info!(
            "sound: putting back {} in place of the sink of RustInput",
            restore.as_deref().unwrap_or("the default output")
        );
        pulse.put_back(module, restore.as_deref())?;
    }
    Ok(())
}

/// The speakers of this computer moved to the silent sink while the sound
/// goes to another computer; put back when dropped.
pub(crate) struct Silenced {
    module: u32,
    restore: Option<String>,
}

/// moves what plays here to the silent sink, which is recorded instead
pub(crate) fn silence() -> Result<Silenced, String> {
    let mut pulse = Pulse::connect()?;
    for (module, restore) in pulse.ours()? {
        pulse.put_back(module, restore.as_deref())?;
    }
    let restore = pulse.default_sink()?.filter(|s| s != SINK);
    let module = pulse.load_sink(restore.as_deref().unwrap_or(""))?;
    if !pulse.set_default_sink(SINK)? {
        let _ = pulse.unload(module);
        return Err("the sound server would not make the sink of RustInput the default".into());
    }
    log::info!(
        "sound: the speakers ({}) are silent while the sound goes to another computer",
        restore.as_deref().unwrap_or("?")
    );
    Ok(Silenced { module, restore })
}

impl Drop for Silenced {
    fn drop(&mut self) {
        let result =
            Pulse::connect().and_then(|mut p| p.put_back(self.module, self.restore.as_deref()));
        match result {
            Ok(()) => log::info!(
                "sound: the speakers ({}) play again",
                self.restore.as_deref().unwrap_or("?")
            ),
            Err(e) => log::warn!("sound: the speakers could not be put back: {e}"),
        }
    }
}

/// the monitor of the output that plays now
pub(crate) fn default_monitor() -> Result<String, String> {
    let sink = Pulse::connect()?
        .default_sink()?
        .ok_or("the sound server has no output")?;
    Ok(format!("{sink}.monitor"))
}

/// What records the sound of this computer: the monitor of the silent
/// sink, with the speakers silenced, or the one of the speakers.
pub(crate) struct Capture {
    // the recorder goes before the speakers come back
    recorder: Recorder,
    _silenced: Option<Silenced>,
}

impl Capture {
    pub(crate) fn new(keep_speakers: bool) -> Result<Self, String> {
        if keep_speakers {
            return Ok(Self {
                recorder: Recorder::new(&default_monitor()?)?,
                _silenced: None,
            });
        }
        let silenced = silence()?;
        let recorder = Recorder::new(&format!("{SINK}.monitor"))?;
        Ok(Self {
            recorder,
            _silenced: Some(silenced),
        })
    }

    /// the next 5 ms; waits for them
    pub(crate) fn read(&mut self, into: &mut [u8; PCM_BYTES]) -> Result<(), String> {
        self.recorder.read(into)
    }
}

/// records 5 ms at a time from a monitor, or from a microphone
pub(crate) struct Recorder(Simple);

impl Recorder {
    pub(crate) fn new(source: &str) -> Result<Self, String> {
        Self::open(source, "the sound of this computer for another one")
    }

    /// `what`: what the sound server shows of the recording
    fn open(source: &str, what: &str) -> Result<Self, String> {
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: PCM_BYTES as u32,
        };
        Simple::new(
            None,
            "RustInput",
            Direction::Record,
            Some(source),
            what,
            &spec(),
            None,
            Some(&attr),
        )
        .map(Self)
        .map_err(|e| format!("recording {source}: {e}"))
    }

    pub(crate) fn read(&mut self, into: &mut [u8; PCM_BYTES]) -> Result<(), String> {
        self.0.read(into).map_err(|e| format!("recording: {e}"))
    }
}

/// a source of the sound server
#[derive(Clone, Debug, PartialEq, Eq)]
struct SourceInfo {
    name: String,
    description: String,
    /// the monitor of a sink: what it plays, not a microphone
    monitor: bool,
}

/// The microphone to send among `sources` (0.64.0): `wanted`, by its name
/// or its description, else the default source, else the first. Never a
/// monitor (the sound of this computer, sent already) nor the microphone
/// RustInput makes.
fn pick_voice<'a>(
    sources: &'a [SourceInfo],
    default: Option<&str>,
    wanted: Option<&str>,
) -> Result<&'a SourceInfo, String> {
    let microphones = || {
        sources
            .iter()
            .filter(|s| !s.monitor && s.name != MICROPHONE_SOURCE)
    };
    if let Some(wanted) = wanted.map(str::trim).filter(|w| !w.is_empty()) {
        return microphones()
            .find(|s| s.name == wanted || s.description == wanted)
            .ok_or_else(|| format!("no microphone called {wanted}"));
    }
    default
        .and_then(|d| microphones().find(|s| s.name == d))
        .or_else(|| microphones().next())
        .ok_or_else(|| "this computer has no microphone".to_owned())
}

/// The microphone of this computer, recorded to go with its sound (0.64.0).
pub(crate) struct Voice {
    recorder: Recorder,
    name: String,
}

impl Voice {
    /// records `device` (a source of the sound server), or the default
    /// microphone
    pub(crate) fn open(device: Option<&str>) -> Result<Self, String> {
        let (source, name) = {
            let mut pulse = Pulse::connect()?;
            let sources = pulse.sources()?;
            let default = pulse.defaults()?.1;
            let picked = pick_voice(&sources, default.as_deref(), device)?;
            (picked.name.clone(), picked.description.clone())
        };
        let recorder = Recorder::open(&source, "the microphone of this computer for another one")?;
        Ok(Self { recorder, name })
    }

    /// the name the sound settings show
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// the next 5 ms, 48 kHz stereo; waits for them
    pub(crate) fn read(&mut self, into: &mut [u8; PCM_BYTES]) -> Result<(), String> {
        self.recorder.read(into)
    }
}

/// The microphone the sound received goes into (0.63.0): a sink to play
/// into and a source, which the other programs choose, that remaps the
/// monitor of the sink. Both are removed when dropped.
pub(crate) struct Microphone {
    sink_module: u32,
    source_module: u32,
    output: String,
    input: String,
}

impl Microphone {
    /// adds the microphone (`device` is for Windows)
    pub(crate) fn new(device: Option<&str>) -> Result<Self, MicrophoneError> {
        let _ = device;
        Self::add().map_err(MicrophoneError::Failed)
    }

    fn add() -> Result<Self, String> {
        let _held = MICROPHONE_MODULES.lock().unwrap_or_else(|e| e.into_inner());
        let mut pulse = Pulse::connect()?;
        if pulse.remove_dead_microphones()? {
            return Err("another RustInput has the microphone".into());
        }
        // a new device may become the default; the user's choice stays
        let (sink, source) = pulse.defaults()?;
        let pid = std::process::id();
        let sink_module = pulse.load("module-null-sink", &sink_arguments(pid))?;
        let source_module = match pulse.load("module-remap-source", &source_arguments(pid)) {
            Ok(module) => module,
            Err(e) => {
                let _ = pulse.unload(sink_module);
                return Err(e);
            }
        };
        let ours = |name: &str| {
            name == MICROPHONE_SINK
                || name == MICROPHONE_SOURCE
                || name == format!("{MICROPHONE_SINK}.monitor")
        };
        // the server may switch a moment later, so look twice
        for turn in 0..2 {
            if turn > 0 {
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            let (now_sink, now_source) = pulse.defaults()?;
            if now_sink.as_deref().is_some_and(ours) {
                if let Some(back) = sink.as_deref().filter(|s| !ours(s)) {
                    pulse.set_default_sink(back)?;
                }
            }
            if now_source.as_deref().is_some_and(ours) {
                if let Some(back) = source.as_deref().filter(|s| !ours(s)) {
                    pulse.set_default_source(back)?;
                }
            }
        }
        log::info!("sound: the microphone {MICROPHONE_NAME} is ready");
        Ok(Self {
            sink_module,
            source_module,
            output: MICROPHONE_SINK.into(),
            input: MICROPHONE_NAME.into(),
        })
    }

    /// the output to play on, for the sound to come out of the microphone
    pub(crate) fn output(&self) -> &str {
        &self.output
    }

    /// the name of the microphone to choose in the other programs
    pub(crate) fn input(&self) -> &str {
        &self.input
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        // the source reads the sink, so it goes first
        let _held = MICROPHONE_MODULES.lock().unwrap_or_else(|e| e.into_inner());
        let result = Pulse::connect().and_then(|mut p| {
            let source = p.unload(self.source_module);
            let sink = p.unload(self.sink_module);
            source.and(sink)
        });
        match result {
            Ok(()) => log::info!("sound: the microphone {MICROPHONE_NAME} is removed"),
            Err(e) => log::warn!("sound: the microphone could not be removed: {e}"),
        }
    }
}

/// plays on an output of this computer
pub(crate) struct Player(Simple);

impl Player {
    /// plays on `output` (its name), or on the default one
    pub(crate) fn new(output: Option<&str>) -> Result<Self, String> {
        // about 20 ms in the server: little delay, and room for a late turn
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: (4 * PCM_BYTES) as u32,
            prebuf: (2 * PCM_BYTES) as u32,
            minreq: PCM_BYTES as u32,
            fragsize: u32::MAX,
        };
        Simple::new(
            None,
            "RustInput",
            Direction::Playback,
            output,
            "the sound of the other computers",
            &spec(),
            None,
            Some(&attr),
        )
        .map(Self)
        .map_err(|e| format!("playing: {e}"))
    }

    /// plays 5 ms; waits while the server holds enough
    pub(crate) fn write(&mut self, pcm: &[u8; PCM_BYTES]) -> Result<(), String> {
        self.0.write(pcm).map_err(|e| format!("playing: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(name: &str, description: &str, monitor: bool) -> SourceInfo {
        SourceInfo {
            name: name.into(),
            description: description.into(),
            monitor,
        }
    }

    #[test]
    fn the_microphone_sent_is_never_a_monitor_nor_ours() {
        let sources = [
            source("alsa_output.pci.monitor", "Monitor of Speakers", true),
            source(MICROPHONE_SOURCE, "RustInput", false),
            source("alsa_input.usb-headset", "Headset Microphone", false),
            source("alsa_input.pci.analog", "Built-in Microphone", false),
        ];
        let pick = |default, wanted| pick_voice(&sources, default, wanted).map(|s| s.name.as_str());
        // the default source, when it is a microphone
        assert_eq!(
            pick(Some("alsa_input.pci.analog"), None),
            Ok("alsa_input.pci.analog")
        );
        // a default that is a monitor or ours: the first microphone
        assert_eq!(
            pick(Some("alsa_output.pci.monitor"), None),
            Ok("alsa_input.usb-headset")
        );
        assert_eq!(
            pick(Some(MICROPHONE_SOURCE), None),
            Ok("alsa_input.usb-headset")
        );
        assert_eq!(pick(None, None), Ok("alsa_input.usb-headset"));
        // asked for by name or by description
        assert_eq!(
            pick(None, Some("Built-in Microphone")),
            Ok("alsa_input.pci.analog")
        );
        assert_eq!(
            pick(None, Some(" alsa_input.usb-headset ")),
            Ok("alsa_input.usb-headset")
        );
        // never another one than asked for, nor a monitor asked for
        assert!(pick(None, Some("Webcam")).is_err());
        assert!(pick(None, Some("alsa_output.pci.monitor")).is_err());
        assert!(pick_voice(&sources[..2], None, None).is_err());
    }

    #[test]
    fn the_output_to_put_back() {
        let argument = format!(
            "sink_name={SINK} sink_properties=\"device.description=RustInput {RESTORE}alsa_output.usb-X.iec958-stereo\""
        );
        assert_eq!(
            restore_of(&argument).as_deref(),
            Some("alsa_output.usb-X.iec958-stereo")
        );
        assert_eq!(restore_of(&format!("sink_name={SINK}")), None);
        assert_eq!(restore_of(&format!("{RESTORE}\"")), None);
    }

    #[test]
    fn the_process_of_the_microphone() {
        assert_eq!(pid_of(&sink_arguments(1234)), Some(1234));
        assert_eq!(pid_of(&source_arguments(77)), Some(77));
        assert_eq!(pid_of(&format!("sink_name={MICROPHONE_SINK}")), None);
        assert_eq!(pid_of(&format!("{PID_TAG}x")), None);
    }

    #[test]
    fn the_modules_of_the_microphone_are_known() {
        assert_eq!(
            part_of("module-null-sink", &sink_arguments(1)),
            Some(Part::Sink)
        );
        assert_eq!(
            part_of("module-remap-source", &source_arguments(1)),
            Some(Part::Source)
        );
        // not ours: another name, or the silent sink of the speakers
        assert_eq!(part_of("module-null-sink", "sink_name=other"), None);
        assert_eq!(
            part_of("module-null-sink", &format!("sink_name={SINK}")),
            None
        );
        assert_eq!(part_of("module-remap-source", &sink_arguments(1)), None);
        // the sources go before the sinks
        assert!(Part::Source < Part::Sink);
    }

    #[test]
    fn the_arguments_keep_the_description_in_one_property() {
        let sink = sink_arguments(5);
        assert!(sink.contains(
            "sink_properties=\"device.description='RustInput microphone' rustinput.pid=5\""
        ));
        assert!(sink.contains("rate=48000 channels=2"));
        let source = source_arguments(5);
        assert!(source.contains("master=rustinput_microphone_in.monitor"));
        assert!(
            source.contains("source_properties=\"device.description=RustInput rustinput.pid=5\"")
        );
    }

    #[test]
    fn this_process_exists_and_a_far_one_does_not() {
        assert!(process_exists(std::process::id()));
        assert!(!process_exists(999_999_999));
    }

    /// The private sound server of the test: refuses anything else, so the
    /// audio of the session is never touched.
    fn private_server() {
        let server = std::env::var("PULSE_SERVER").unwrap_or_default();
        let path = server.strip_prefix("unix:").unwrap_or("");
        assert!(
            path.starts_with("/tmp/") && path.ends_with("/pulse/native"),
            "PULSE_SERVER must point to a private stack (e2e-tests/audio_stack.sh <dir>, \
             PULSE_SERVER=unix:<dir>/pulse/native with <dir> under /tmp); it is {server:?}"
        );
    }

    fn microphone_modules_now() -> Vec<(u32, Part, Option<u32>)> {
        Pulse::connect().unwrap().microphone_modules().unwrap()
    }

    fn source_exists(name: &str) -> bool {
        let mut pulse = Pulse::connect().unwrap();
        let found = Rc::new(RefCell::new(false));
        let into = Rc::clone(&found);
        let operation = pulse
            .context
            .introspect()
            .get_source_info_by_name(name, move |item| {
                if let ListResult::Item(_) = item {
                    *into.borrow_mut() = true;
                }
            });
        pulse.wait(operation).unwrap();
        found.take()
    }

    /// the level (peak) and the zero crossings per second of one second
    fn level_and_pitch(source: &str) -> (i16, usize) {
        let mut recorder = Recorder::new(source).unwrap();
        let mut samples = Vec::new();
        let mut chunk = [0u8; PCM_BYTES];
        // 1.5 s, the first half second may still be silent
        for _ in 0..300 {
            recorder.read(&mut chunk).unwrap();
            for pair in 0..chunk.len() / 2 {
                samples.push(i16::from_le_bytes([chunk[2 * pair], chunk[2 * pair + 1]]));
            }
        }
        let mono: Vec<i16> = samples.iter().step_by(CHANNELS).copied().collect();
        // the last second
        let from = mono.len().saturating_sub(RATE as usize);
        let mono = &mono[from..];
        let peak = mono.iter().map(|s| s.saturating_abs()).max().unwrap_or(0);
        let crossings = mono.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
        (peak, crossings / 2)
    }

    /// Needs a private PipeWire stack:
    /// `e2e-tests/audio_stack.sh /tmp/mic` in another terminal, then
    /// `PULSE_SERVER=unix:/tmp/mic/pulse/native cargo test -p rustinput
    /// sound::linux -- --ignored --test-threads=1`
    #[test]
    #[ignore = "needs a private sound server, see the comment"]
    fn the_microphone_on_a_private_server() {
        private_server();
        let (sink, source) = Pulse::connect().unwrap().defaults().unwrap();
        assert!(
            microphone_modules_now().is_empty(),
            "leftovers before the test"
        );

        // a leftover of a dead process goes; one of this process stays
        {
            let mut pulse = Pulse::connect().unwrap();
            pulse
                .load("module-null-sink", &sink_arguments(999_999))
                .unwrap();
            pulse
                .load("module-remap-source", &source_arguments(999_999))
                .unwrap();
            assert_eq!(microphone_modules_now().len(), 2);
            clean_up().unwrap();
            assert!(
                microphone_modules_now().is_empty(),
                "the dead leftover stayed"
            );
            pulse
                .load("module-null-sink", &sink_arguments(std::process::id()))
                .unwrap();
            pulse
                .load("module-remap-source", &source_arguments(std::process::id()))
                .unwrap();
            clean_up().unwrap();
            assert_eq!(
                microphone_modules_now().len(),
                2,
                "clean_up removed a live one"
            );
            // another process has the microphone
            assert_eq!(
                Microphone::new(None).err(),
                Some(MicrophoneError::Failed(
                    "another RustInput has the microphone".into()
                ))
            );
            for (module, _, _) in microphone_modules_now() {
                pulse.unload(module).ok();
            }
            assert!(microphone_modules_now().is_empty());
        }

        // a leftover without a tag is removed by new
        Pulse::connect()
            .unwrap()
            .load("module-null-sink", &format!("sink_name={MICROPHONE_SINK}"))
            .unwrap();

        let mic = Microphone::new(None).unwrap();
        assert_eq!(mic.output(), "rustinput_microphone_in");
        assert_eq!(mic.input(), "RustInput");
        assert_eq!(microphone_modules_now().len(), 2);
        assert!(source_exists("rustinput_microphone"));
        let (now_sink, now_source) = Pulse::connect().unwrap().defaults().unwrap();
        assert_eq!((now_sink, now_source), (sink.clone(), source.clone()));

        // 440 Hz in the output comes out of the microphone
        let mut player = Player::new(Some(mic.output())).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let playing = std::sync::Arc::clone(&stop);
        let tone = std::thread::spawn(move || {
            let mut pcm = [0u8; PCM_BYTES];
            let mut n = 0u64;
            while !playing.load(std::sync::atomic::Ordering::Relaxed) {
                for frame in 0..PCM_BYTES / (2 * CHANNELS) {
                    let t = n as f32 / RATE as f32;
                    let v = ((t * 440.0 * std::f32::consts::TAU).sin() * 12000.0) as i16;
                    for channel in 0..CHANNELS {
                        let at = 2 * (frame * CHANNELS + channel);
                        pcm[at..at + 2].copy_from_slice(&v.to_le_bytes());
                    }
                    n += 1;
                }
                player.write(&pcm).unwrap();
            }
        });
        let (peak, hz) = level_and_pitch("rustinput_microphone");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        tone.join().unwrap();
        assert!(peak > 2000, "level {peak}");
        assert!((420..=460).contains(&hz), "{hz} Hz");

        drop(mic);
        assert!(microphone_modules_now().is_empty());
        assert!(!source_exists("rustinput_microphone"));
        let (now_sink, now_source) = Pulse::connect().unwrap().defaults().unwrap();
        assert_eq!((now_sink, now_source), (sink, source));
    }
}
