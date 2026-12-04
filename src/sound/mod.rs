//! The shared sound (0.52.0): every computer's sound in the headphones of
//! one, the one that listens, each at its own volume.
//!
//! The listening computer hands each computer of its list a stream id and
//! a key over the authenticated channel of the arrangement, every few
//! seconds while it listens ([`crate::arrangement::sound`]); a computer that
//! sends its sound (`sound_send`, on by default) records what it plays,
//! 5 ms at a time, and sends it sealed ([`wire`]) by UDP to the port of the
//! listening one (`sound_port`, 4243), which holds each stream a little
//! ([`jitter`]), mixes them and plays them. Unless `sound_keep_speakers`,
//! the speakers of a sending computer are silent meanwhile. A sending
//! computer that hears nothing from the listening one for
//! [`OFFER_LIFETIME`] stops. With `sound_send_microphone` (0.64.0) the
//! microphone of a sending computer is mixed into what it sends
//! ([`Feed`]).
//!
//! The sound is recorded and played with the threads of [`Listener`] and
//! [`Sender`], away from the loop of the service.

// on systems without a backend (macOS) the threads only wait, and what
// records, mixes and plays is not used
#![cfg_attr(
    not(any(target_os = "linux", windows)),
    allow(dead_code, unused_imports)
)]

pub(crate) mod cable;
pub(crate) mod control;
pub(crate) mod jitter;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod win;
pub(crate) mod wire;

use std::{
    collections::{HashMap, VecDeque},
    net::{Ipv6Addr, SocketAddr, UdpSocket},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(windows)]
use win as backend;

use jitter::Jitter;
use wire::{PCM_BYTES, Seal, StreamId};

/// the port the listening computer receives the sound on
pub(crate) const DEFAULT_PORT: u16 = 4243;
/// how often the listening computer hands out its streams again
pub(crate) const OFFER_PERIOD: Duration = Duration::from_secs(5);
/// a sending computer stops when it heard nothing for this long
pub(crate) const OFFER_LIFETIME: Duration = Duration::from_secs(16);
/// The streams of one sending computer received at once (0.56.0): every
/// offer hands out a new one, and the one before stays good for the
/// datagrams still on the way.
pub(crate) const KEPT_STREAMS: usize = 2;

/// whether this system can share its sound
pub(crate) const SUPPORTED: bool = cfg!(any(target_os = "linux", windows));

/// Why the sound received cannot go into a microphone (0.63.0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MicrophoneError {
    /// Windows: no virtual audio cable to play into
    NoCable,
    Failed(String),
}

/// Where the sound received goes (0.63.0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Output {
    Speakers,
    /// into a microphone of this computer, for the other programs;
    /// `device`: the output of the virtual audio cable on Windows
    /// (`sound_microphone_device`), the first known one when `None`
    Microphone {
        device: Option<String>,
    },
}

/// What a sending computer says about its microphone, which goes with its
/// sound (0.64.0).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct VoiceState {
    /// the name of the microphone, while it records
    pub(crate) input: Option<String>,
    pub(crate) error: Option<String>,
}

/// how long a microphone that failed is not opened again
const VOICE_RETRY: Duration = Duration::from_secs(5);
/// the microphone held before it is mixed in (20 ms)
const VOICE_START: usize = 4 * wire::SAMPLES;
/// the microphone held at most (60 ms)
const VOICE_MOST: usize = 12 * wire::SAMPLES;

/// The microphone between the thread that records it and the one that
/// sends (0.64.0). They follow two clocks, the microphone's and the
/// output's, which differ a little: like a stream received, the microphone
/// is held a little before it is mixed in, held again when it runs dry, and
/// its oldest samples go when it runs ahead.
#[derive(Debug, Default)]
pub(crate) struct Feed {
    samples: VecDeque<i16>,
    mixing: bool,
}

impl Feed {
    /// recorded: `samples`, both channels
    pub(crate) fn push(&mut self, samples: &[i16]) {
        self.samples.extend(samples);
        if self.samples.len() > VOICE_MOST {
            // whole frames, both channels
            let extra = (self.samples.len() - VOICE_START) & !1;
            self.samples.drain(..extra);
        }
    }

    /// the next 5 ms to mix in, while there is enough
    pub(crate) fn take(&mut self) -> Option<[i16; wire::SAMPLES]> {
        if !self.mixing && self.samples.len() < VOICE_START {
            return None;
        }
        if self.samples.len() < wire::SAMPLES {
            self.mixing = false;
            return None;
        }
        self.mixing = true;
        let mut out = [0i16; wire::SAMPLES];
        for (o, s) in out.iter_mut().zip(self.samples.drain(..wire::SAMPLES)) {
            *o = s;
        }
        Some(out)
    }

    /// the 5 ms recorded `pcm` with the microphone mixed in, when there is
    /// some
    fn mix_into(&mut self, pcm: &mut [u8; PCM_BYTES]) {
        if let Some(voice) = self.take() {
            *pcm = wire::bytes(&jitter::mix(&[(wire::samples(pcm), 1.0), (voice, 1.0)]));
        }
    }
}

/// The microphone recorded while the sound is sent: the thread that
/// records it stops when dropped.
struct VoiceRecording {
    /// the microphone asked for, the default one when `None`
    device: Option<String>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for VoiceRecording {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Records the microphone `device` (the default one when `None`) into
/// `feed` until `stop`, opening it again a while after it failed.
fn record_voice(
    device: Option<String>,
    feed: Arc<Mutex<Feed>>,
    state: Arc<Mutex<VoiceState>>,
    stop: Arc<AtomicBool>,
) {
    #[cfg(any(target_os = "linux", windows))]
    while !stop.load(Ordering::Relaxed) {
        let error = match backend::Voice::open(device.as_deref()) {
            Ok(mut voice) => {
                log::info!("sound: the microphone {} goes with the sound", voice.name());
                *state.lock().expect("lock") = VoiceState {
                    input: Some(voice.name().to_owned()),
                    error: None,
                };
                let mut pcm = [0u8; PCM_BYTES];
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Err(e) = voice.read(&mut pcm) {
                        break e;
                    }
                    feed.lock().expect("lock").push(&wire::samples(&pcm));
                }
            }
            Err(e) => e,
        };
        {
            let mut state = state.lock().expect("lock");
            if state.error.as_ref() != Some(&error) {
                log::warn!("sound: the microphone does not go with the sound: {error}");
            }
            *state = VoiceState {
                input: None,
                error: Some(error),
            };
        }
        *feed.lock().expect("lock") = Feed::default();
        let again = Instant::now() + VOICE_RETRY;
        while Instant::now() < again && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (device, feed, stop);
        state.lock().expect("lock").error = Some("this system does not share its sound".into());
    }
}

/// what the thread that plays says about the microphone
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MicrophoneState {
    /// the name of the microphone to choose in the other programs, once
    /// it is there
    pub(crate) input: Option<String>,
    pub(crate) error: Option<MicrophoneError>,
}

impl std::fmt::Display for MicrophoneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCable => write!(
                f,
                "no virtual audio cable to play into: install VB-CABLE (https://vb-audio.com/Cable/)"
            ),
            Self::Failed(why) => write!(f, "{why}"),
        }
    }
}

/// puts back what an earlier RustInput left (the speakers it silenced)
pub(crate) fn clean_up() {
    #[cfg(any(target_os = "linux", windows))]
    if let Err(e) = backend::clean_up() {
        log::debug!("sound: nothing to put back ({e})");
    }
}

/// a stream id and a key, new
pub(crate) fn new_stream() -> (StreamId, [u8; 32]) {
    use ring::rand::SecureRandom;
    let rng = ring::rand::SystemRandom::new();
    let mut stream = [0u8; 8];
    let mut key = [0u8; 32];
    rng.fill(&mut stream).expect("random bytes");
    rng.fill(&mut key).expect("random bytes");
    (stream, key)
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let text = text.trim();
    if text.len() != 2 * N {
        return None;
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// one stream of a sending computer, on the listening one
struct Stream {
    id: StreamId,
    seal: Seal,
    replay: wire::Replay,
}

/// one sending computer, on the listening one: its streams, the newest
/// last, feed one jitter (its numbers go on from one stream to the next)
struct Source {
    streams: Vec<Stream>,
    jitter: Jitter,
    volume: f32,
    muted: bool,
    heard: Option<Instant>,
}

impl Source {
    fn new(volume: u8, muted: bool) -> Self {
        Self {
            streams: Vec::new(),
            jitter: Jitter::default(),
            volume: f32::from(volume.min(100)) / 100.0,
            muted,
            heard: None,
        }
    }

    /// receives `stream` too, sealed with `key`; the oldest is let go
    fn add(&mut self, stream: StreamId, key: &[u8; 32]) {
        if self.streams.iter().any(|s| s.id == stream) {
            return;
        }
        self.streams.push(Stream {
            id: stream,
            seal: Seal::new(stream, key),
            replay: wire::Replay::default(),
        });
        if self.streams.len() > KEPT_STREAMS {
            self.streams.remove(0);
        }
    }

    /// Takes `datagram` if it is of one of its streams, opens with its key
    /// and was not taken already; whether it was of its streams at all.
    fn take(&mut self, stream: StreamId, datagram: &[u8]) -> bool {
        let Some(s) = self.streams.iter_mut().find(|s| s.id == stream) else {
            return false;
        };
        if let Some((number, pcm)) = s.seal.open(datagram) {
            if s.replay.take(number) {
                self.jitter.push(number, wire::samples(&pcm));
                self.heard = Some(Instant::now());
            }
        }
        true
    }
}

/// The listening side: receives the streams handed out, mixes and plays
/// them, on the speakers or into a microphone. Stops when dropped.
pub(crate) struct Listener {
    port: u16,
    /// by the handle of the computer in the list
    sources: Arc<Mutex<HashMap<u64, Source>>>,
    /// where the thread that plays puts the sound
    output: Arc<Mutex<Output>>,
    microphone: Arc<Mutex<MicrophoneState>>,
    /// notified when a datagram is accepted: the thread that plays waits
    /// on it while nothing plays
    wake: Arc<Condvar>,
    /// when the sound last played on the output
    played: Arc<Mutex<Option<Instant>>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

/// teardowns of senders and listeners under way, off the thread that asked
static TEARDOWNS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// Runs `job` (joining threads, putting the speakers back) on a short-lived
/// thread, so that the thread of the service does not wait for it.
fn teardown(job: impl FnOnce() + Send + 'static) {
    match std::thread::Builder::new()
        .name("sound-teardown".into())
        .spawn(job)
    {
        Ok(handle) => TEARDOWNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handle),
        Err(e) => log::warn!("sound: no thread to stop on: {e}"),
    }
}

/// Waits for the teardowns under way: what starts next (a sender, a
/// listener) finds the speakers back and the port free.
pub(crate) fn await_teardowns() {
    let handles: Vec<_> = std::mem::take(&mut *TEARDOWNS.lock().unwrap_or_else(|e| e.into_inner()));
    for handle in handles {
        let _ = handle.join();
    }
}

/// a UDP socket for both IPv4 and IPv6 on `port`
fn bind(port: u16) -> Result<UdpSocket, String> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))
        .and_then(|s| {
            s.set_only_v6(false)?;
            s.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
            Ok(s)
        })
        .map(UdpSocket::from)
        .or_else(|_| UdpSocket::bind(("0.0.0.0", port)))
        .map_err(|e| format!("UDP port {port}: {e}"))?;
    Ok(socket)
}

impl Listener {
    /// listens on UDP `port` and plays to `output`; `failed` hears why
    /// playing does not work
    pub(crate) fn start(
        port: u16,
        output: Output,
        failed: impl Fn(String) + Send + 'static,
    ) -> Result<Self, String> {
        await_teardowns();
        let socket = bind(port)?;
        let port = socket.local_addr().map(|a| a.port()).unwrap_or(port);
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .map_err(|e| e.to_string())?;
        let sources: Arc<Mutex<HashMap<u64, Source>>> = Default::default();
        let output = Arc::new(Mutex::new(output));
        let microphone: Arc<Mutex<MicrophoneState>> = Default::default();
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Condvar::new());
        let played: Arc<Mutex<Option<Instant>>> = Default::default();
        let receive = {
            let (sources, stop, wake) = (sources.clone(), stop.clone(), wake.clone());
            std::thread::Builder::new()
                .name("sound-receive".into())
                .spawn(move || receive(socket, sources, wake, stop))
                .map_err(|e| e.to_string())?
        };
        let play = {
            let (sources, output, microphone, wake, played, stop) = (
                sources.clone(),
                output.clone(),
                microphone.clone(),
                wake.clone(),
                played.clone(),
                stop.clone(),
            );
            std::thread::Builder::new()
                .name("sound-play".into())
                .spawn(move || play(sources, output, microphone, wake, played, stop, failed))
                .map_err(|e| e.to_string())?
        };
        log::info!("sound: listening on UDP port {port}");
        Ok(Self {
            port,
            sources,
            output,
            microphone,
            wake,
            played,
            stop,
            threads: vec![receive, play],
        })
    }

    /// plays to `output` from now on
    pub(crate) fn set_output(&self, output: Output) {
        *self.output.lock().expect("lock") = output;
    }

    /// the microphone, while the sound goes into one
    pub(crate) fn microphone(&self) -> MicrophoneState {
        self.microphone.lock().expect("lock").clone()
    }

    /// whether the sound played on the output after `at`
    pub(crate) fn played_after(&self, at: Instant) -> bool {
        self.played.lock().expect("lock").is_some_and(|p| p > at)
    }

    /// the UDP port it listens on
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// receives the stream `stream` of the computer `source`, sealed with
    /// `key` (`volume` and `muted` count for a computer not received yet)
    pub(crate) fn add(
        &self,
        source: u64,
        stream: StreamId,
        key: &[u8; 32],
        volume: u8,
        muted: bool,
    ) {
        let mut sources = self.sources.lock().expect("lock");
        sources
            .entry(source)
            .or_insert_with(|| Source::new(volume, muted))
            .add(stream, key);
    }

    /// whether the sound of the computer `source` is received
    pub(crate) fn receives(&self, source: u64) -> bool {
        self.sources.lock().expect("lock").contains_key(&source)
    }

    pub(crate) fn remove(&self, source: u64) {
        self.sources.lock().expect("lock").remove(&source);
    }

    pub(crate) fn set_volume(&self, source: u64, volume: u8, muted: bool) {
        if let Some(source) = self.sources.lock().expect("lock").get_mut(&source) {
            source.volume = f32::from(volume.min(100)) / 100.0;
            source.muted = muted;
        }
    }

    /// whether sound of the computer `source` arrived in the last second
    pub(crate) fn heard(&self, source: u64) -> bool {
        self.sources
            .lock()
            .expect("lock")
            .get(&source)
            .and_then(|s| s.heard)
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake.notify_all();
        let threads: Vec<_> = std::mem::take(&mut self.threads);
        // the threads end, and the output and the microphone with them,
        // away from the thread that dropped it
        teardown(move || {
            for thread in threads {
                let _ = thread.join();
            }
            log::info!("sound: no longer listening");
        });
    }
}

fn receive(
    socket: UdpSocket,
    sources: Arc<Mutex<HashMap<u64, Source>>>,
    wake: Arc<Condvar>,
    stop: Arc<AtomicBool>,
) {
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::Relaxed) {
        let Ok((n, _)) = socket.recv_from(&mut buf) else {
            continue;
        };
        let datagram = &buf[..n];
        let Some(stream) = wire::stream_of(datagram) else {
            continue;
        };
        let mut sources = sources.lock().expect("lock");
        for source in sources.values_mut() {
            if source.take(stream, datagram) {
                wake.notify_one();
                break;
            }
        }
    }
}

/// how long the thread that plays waits for sound while it has none
const IDLE_WAIT: Duration = Duration::from_millis(100);
/// the pace of the turns, and of a thread that has nothing to do yet
const TURN: Duration = Duration::from_millis(5);
/// how long without sound before the output is let go
const IDLE_RELEASE: Duration = Duration::from_secs(2);
/// how long the output (or the microphone) is not asked for again after it
/// failed; the same for repeating a failure
const RETRY_AFTER: Duration = Duration::from_secs(10);

/// when the output may be asked for again
struct Retry {
    at: Instant,
}

impl Retry {
    fn new(now: Instant) -> Self {
        Self { at: now }
    }

    fn due(&self, now: Instant) -> bool {
        now >= self.at
    }

    /// the output failed: not again before [`RETRY_AFTER`]
    fn failed(&mut self, now: Instant) {
        self.at = now + RETRY_AFTER;
    }

    fn reset(&mut self, now: Instant) {
        self.at = now;
    }
}

/// Tells a failure once: again only when the text differs or
/// [`RETRY_AFTER`] has passed.
#[derive(Default)]
struct Report {
    last: Option<(String, Instant)>,
}

impl Report {
    fn should(&mut self, now: Instant, text: &str) -> bool {
        if let Some((last, at)) = &self.last {
            if last == text && now.duration_since(*at) < RETRY_AFTER {
                return false;
            }
        }
        self.last = Some((text.to_owned(), now));
        true
    }
}

/// The next 5 ms of each source that has some, with its volume, into
/// `turn` (emptied first).
fn collect_turn(sources: &mut HashMap<u64, Source>, turn: &mut Vec<([i16; wire::SAMPLES], f32)>) {
    turn.clear();
    turn.extend(sources.values_mut().filter_map(|s| {
        let volume = if s.muted { 0.0 } else { s.volume };
        s.jitter.pop().map(|samples| (samples, volume))
    }));
}

/// how long the microphone is not asked for again after it failed
const MICROPHONE_RETRY: Duration = RETRY_AFTER;

fn play(
    sources: Arc<Mutex<HashMap<u64, Source>>>,
    output: Arc<Mutex<Output>>,
    microphone: Arc<Mutex<MicrophoneState>>,
    wake: Arc<Condvar>,
    played: Arc<Mutex<Option<Instant>>>,
    stop: Arc<AtomicBool>,
    failed: impl Fn(String),
) {
    #[cfg(any(target_os = "linux", windows))]
    {
        // The player goes before the microphone it plays into: a stream
        // left on a sink that goes away moves to the speakers.
        let mut player: Option<backend::Player> = None;
        let mut mic: Option<backend::Microphone> = None;
        // the output the player and the microphone are for
        let mut applied: Option<Output> = None;
        let mut mic_at = Instant::now();
        let mut idle_since: Option<Instant> = None;
        let mut retry = Retry::new(Instant::now());
        let mut report = Report::default();
        let mut turn = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            let wanted = output.lock().expect("lock").clone();
            if applied.as_ref() != Some(&wanted) {
                player = None;
                mic = None;
                *microphone.lock().expect("lock") = MicrophoneState::default();
                applied = Some(wanted.clone());
                mic_at = Instant::now();
                retry.reset(mic_at);
            }
            // The microphone stays while the sound goes into it, also in
            // silence: a program that chose it would lose it otherwise.
            if let (Output::Microphone { device }, None) = (&wanted, &mic) {
                if Instant::now() >= mic_at {
                    let made = backend::Microphone::new(device.as_deref());
                    let mut state = microphone.lock().expect("lock");
                    match made {
                        Ok(made) => {
                            log::info!(
                                "sound: the sound received goes into the microphone {}",
                                made.input()
                            );
                            *state = MicrophoneState {
                                input: Some(made.input().to_owned()),
                                error: None,
                            };
                            mic = Some(made);
                        }
                        Err(e) => {
                            if state.error.as_ref() != Some(&e) {
                                log::warn!("sound: no microphone: {e}");
                            }
                            state.error = Some(e);
                            mic_at = Instant::now() + MICROPHONE_RETRY;
                        }
                    }
                }
            }
            let mut guard = sources.lock().expect("lock");
            collect_turn(&mut guard, &mut turn);
            if turn.is_empty() {
                // nothing to play: the output is let go after a while
                if idle_since.get_or_insert_with(Instant::now).elapsed() > IDLE_RELEASE {
                    player = None;
                }
                // asleep until a datagram comes (or a moment passes, for
                // what else the loop watches), not every 5 ms
                drop(wake.wait_timeout(guard, IDLE_WAIT).expect("lock"));
                continue;
            }
            drop(guard);
            idle_since = None;
            // what is meant for the microphone never plays on the speakers
            let to = match &wanted {
                Output::Speakers => Some(None),
                Output::Microphone { .. } => mic.as_ref().map(|m| Some(m.output())),
            };
            let Some(to) = to else {
                std::thread::sleep(TURN);
                continue;
            };
            let now = Instant::now();
            if player.is_none() && retry.due(now) {
                match backend::Player::new(to) {
                    Ok(p) => player = Some(p),
                    Err(e) => {
                        if report.should(now, &e) {
                            failed(e);
                        }
                        retry.failed(now);
                    }
                }
            }
            let pcm = wire::bytes(&jitter::mix(&turn));
            match player.as_mut() {
                // waits while the output holds enough: the pace of the turns
                Some(p) => {
                    match p.write(&pcm) {
                        Ok(()) => *played.lock().expect("lock") = Some(Instant::now()),
                        Err(e) => {
                            // not again at once: a server that keeps
                            // breaking the stream is not asked 200 times
                            // a second
                            let now = Instant::now();
                            if report.should(now, &e) {
                                failed(e);
                            }
                            retry.failed(now);
                            player = None;
                        }
                    }
                }
                None => std::thread::sleep(TURN),
            }
        }
        drop(player);
        drop(mic);
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (sources, output, microphone, wake, played, failed);
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// where a sending computer sends: the address and the seal of the stream
struct Target {
    to: SocketAddr,
    stream: StreamId,
    seal: Seal,
    /// every stream sent under, the newest last: the numbers go on from
    /// one to the next, so where they got to is where all of them are
    used: Vec<StreamId>,
}

/// streams a sender remembers having sent under (as many as the service
/// keeps the numbers of)
const MAX_USED: usize = 32;

/// The sending side: records the sound of this computer and sends it to
/// the listening one. Stops when dropped, and the speakers play again.
pub(crate) struct Sender {
    target: Arc<Mutex<Target>>,
    /// the number of the next datagram
    next: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// the microphone mixed into what is sent (0.64.0)
    feed: Arc<Mutex<Feed>>,
    voice: Option<VoiceRecording>,
    voice_state: Arc<Mutex<VoiceState>>,
}

impl Sender {
    /// sends to `to` the stream `stream` sealed with `key`, numbering from
    /// `first`; with `keep_speakers` this computer plays its sound too.
    /// `failed` hears why it stopped by itself.
    pub(crate) fn start(
        to: SocketAddr,
        stream: StreamId,
        key: &[u8; 32],
        first: u32,
        keep_speakers: bool,
        failed: impl Fn(String) + Send + 'static,
    ) -> Self {
        // the speakers of the sender before are back first
        await_teardowns();
        let target = Arc::new(Mutex::new(Target {
            to,
            stream,
            seal: Seal::new(stream, key),
            used: vec![stream],
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let next = Arc::new(AtomicU32::new(first));
        let feed: Arc<Mutex<Feed>> = Default::default();
        // (tests have no sound to record)
        let thread = if cfg!(test) {
            None
        } else {
            let (target, stop, next, feed) =
                (target.clone(), stop.clone(), next.clone(), feed.clone());
            std::thread::Builder::new()
                .name("sound-send".into())
                .spawn(move || {
                    if let Err(e) = send(target, next, stop, feed, keep_speakers) {
                        log::warn!("sound: sending stopped: {e}");
                        failed(e);
                    }
                })
                .ok()
        };
        log::info!("sound: sending to {to}");
        Self {
            target,
            next,
            stop,
            thread,
            feed,
            voice: None,
            voice_state: Default::default(),
        }
    }

    /// Mixes the microphone `voice` into what it sends from now on (0.64.0):
    /// `Some(None)` the default one, `None` none.
    pub(crate) fn set_voice(&mut self, voice: Option<Option<String>>) {
        if self.voice.as_ref().map(|v| &v.device) == voice.as_ref() {
            return;
        }
        // the recording before goes first, with what it held
        self.voice = None;
        *self.feed.lock().expect("lock") = Feed::default();
        *self.voice_state.lock().expect("lock") = VoiceState::default();
        let Some(device) = voice else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (device, feed, state, stop) = (
                device.clone(),
                self.feed.clone(),
                self.voice_state.clone(),
                stop.clone(),
            );
            std::thread::Builder::new()
                .name("sound-voice".into())
                .spawn(move || record_voice(device, feed, state, stop))
                .map_err(|e| {
                    self.voice_state.lock().expect("lock").error = Some(e.to_string());
                })
                .ok()
        };
        self.voice = Some(VoiceRecording {
            device,
            stop,
            thread,
        });
    }

    /// the microphone mixed into what it sends
    pub(crate) fn voice(&self) -> VoiceState {
        self.voice_state.lock().expect("lock").clone()
    }

    /// Stops; the streams it sent under and the number it got to, so that
    /// a sending started again under one of those keys goes on from there
    /// (a listening computer older than 0.56.0 hands out the same stream
    /// again). All of them, not only the last: the numbers go on from one
    /// stream to the next, and one sent under before may come back.
    ///
    /// The thread ends away from the caller ([`await_teardowns`]): the
    /// numbers are closed here at once ([`claim`]), under the lock the
    /// thread takes them in, so whatever it still sends was numbered
    /// before the one given, and no number comes twice.
    pub(crate) fn finish(self) -> (Vec<StreamId>, u32) {
        let (used, next) = {
            let target = self.target.lock().expect("lock");
            (
                target.used.clone(),
                self.next.swap(CLOSED, Ordering::SeqCst),
            )
        };
        drop(self);
        (used, next)
    }

    /// The listening computer handed out its stream again (perhaps a new
    /// one, or from another address). `first` is the number a stream sent
    /// under before got to: from a new stream on, the numbers start there
    /// at least, in the same lock the thread takes them in, so none sealed
    /// under that key comes again.
    pub(crate) fn retarget(&self, to: SocketAddr, stream: StreamId, key: &[u8; 32], first: u32) {
        let mut target = self.target.lock().expect("lock");
        // `send` notices a new address, and a new family
        target.to = to;
        if target.stream != stream {
            self.next.fetch_max(first, Ordering::SeqCst);
            target.stream = stream;
            target.seal = Seal::new(stream, key);
            target.used.retain(|s| *s != stream);
            target.used.push(stream);
            if target.used.len() > MAX_USED {
                target.used.remove(0);
            }
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // the thread ends, and the speakers play again, away from the
        // thread that dropped it; the voice recording goes with it
        let thread = self.thread.take();
        let voice = self.voice.take();
        teardown(move || {
            drop(voice);
            if let Some(thread) = thread {
                let _ = thread.join();
            }
            log::info!("sound: no longer sending");
        });
    }
}

/// [`Sender::next`] once [`Sender::finish`] took the numbers: none is
/// handed out any more (nor this one: a stream that got this far ran out)
const CLOSED: u32 = u32::MAX;

/// The number for the next datagram, taken in one step with the finishing
/// ([`Sender::finish`]), which takes what is left: `None` once it did.
fn claim(next: &AtomicU32) -> Option<u32> {
    let mut n = next.load(Ordering::SeqCst);
    loop {
        if n == CLOSED {
            return None;
        }
        match next.compare_exchange_weak(n, n + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Some(n),
            Err(now) => n = now,
        }
    }
}

/// a UDP socket of the family of `to`
fn socket_for(to: &SocketAddr) -> std::io::Result<UdpSocket> {
    UdpSocket::bind(if to.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })
}

/// whether the socket (`v4`: it is an IPv4 one) cannot send to `to`
fn needs_new_socket(v4: bool, to: &SocketAddr) -> bool {
    v4 != to.is_ipv4()
}

fn send(
    target: Arc<Mutex<Target>>,
    next: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    feed: Arc<Mutex<Feed>>,
    keep_speakers: bool,
) -> Result<(), String> {
    #[cfg(any(target_os = "linux", windows))]
    {
        let mut capture = backend::Capture::new(keep_speakers)?;
        let mut to = target.lock().expect("lock").to;
        let mut socket = socket_for(&to).map_err(|e| e.to_string())?;
        let mut pcm = [0u8; PCM_BYTES];
        let mut warned = false;
        while !stop.load(Ordering::Relaxed) {
            capture.read(&mut pcm)?;
            feed.lock().expect("lock").mix_into(&mut pcm);
            // a key is for one stream, whose numbers never come back: the
            // number is taken in the lock that a new stream and the
            // finishing take, so it is sealed under the stream it was for
            let sealed = {
                let target = target.lock().expect("lock");
                claim(&next).map(|number| (target.to, target.seal.seal(number, &pcm)))
            };
            let Some((now_to, datagram)) = sealed else {
                break;
            };
            if now_to != to {
                // retargeted: a new address may be of the other family
                if needs_new_socket(socket.local_addr().is_ok_and(|a| a.is_ipv4()), &now_to) {
                    socket = socket_for(&now_to).map_err(|e| e.to_string())?;
                }
                to = now_to;
                warned = false;
            }
            if let Err(e) = socket.send_to(&datagram, to) {
                if !warned {
                    log::warn!("sound: sending to {to}: {e}");
                    warned = true;
                }
            }
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (target, next, stop, feed, keep_speakers);
        Err("this system does not share its sound".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_of_streams_and_keys() {
        let (stream, key) = new_stream();
        assert_eq!(from_hex::<8>(&to_hex(&stream)), Some(stream));
        assert_eq!(from_hex::<32>(&to_hex(&key)), Some(key));
        assert_eq!(from_hex::<8>("abc"), None);
        assert_eq!(from_hex::<8>("zz00000000000000"), None);
    }

    #[test]
    fn a_listener_receives_what_is_sealed_for_it() {
        let listener = Listener::start(0, Output::Speakers, |_| {}).expect("listening");
        let (stream, key) = new_stream();
        let (other, other_key) = new_stream();
        listener.add(1, stream, &key, 100, false);
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = ("127.0.0.1", listener.port());
        // one datagram only: the stream holds two before it plays, so this
        // test never plays anything on the computer running it
        socket
            .send_to(&Seal::new(other, &other_key).seal(0, &[0; PCM_BYTES]), to)
            .unwrap();
        socket
            .send_to(&Seal::new(stream, &other_key).seal(0, &[0; PCM_BYTES]), to)
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!listener.heard(1), "not sealed with its key");
        socket
            .send_to(&Seal::new(stream, &key).seal(0, &[0; PCM_BYTES]), to)
            .unwrap();
        let mut heard = false;
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(50));
            heard |= listener.heard(1);
        }
        assert!(heard);
        assert!(!listener.heard(2));
    }

    #[test]
    fn a_failed_output_is_not_asked_for_again_at_once() {
        let t0 = Instant::now();
        let mut retry = Retry::new(t0);
        assert!(retry.due(t0));
        retry.failed(t0);
        assert!(!retry.due(t0));
        assert!(!retry.due(t0 + RETRY_AFTER - Duration::from_millis(1)));
        assert!(retry.due(t0 + RETRY_AFTER));
        retry.failed(t0 + RETRY_AFTER);
        retry.reset(t0 + RETRY_AFTER);
        assert!(retry.due(t0 + RETRY_AFTER));
    }

    #[test]
    fn a_failure_is_told_once_per_text_and_period() {
        let t0 = Instant::now();
        let mut report = Report::default();
        assert!(report.should(t0, "playing: broken"));
        assert!(!report.should(t0 + Duration::from_secs(1), "playing: broken"));
        assert!(report.should(t0 + Duration::from_secs(2), "another"));
        assert!(!report.should(t0 + Duration::from_secs(3), "another"));
        assert!(report.should(t0 + Duration::from_secs(2) + RETRY_AFTER, "another"));
    }

    #[test]
    fn a_turn_takes_what_is_ready_and_reuses_its_room() {
        let mut sources = HashMap::new();
        let (s1, k1) = new_stream();
        let mut source = Source::new(50, false);
        source.add(s1, &k1);
        let pcm = [0; PCM_BYTES];
        source.take(s1, &Seal::new(s1, &k1).seal(0, &pcm));
        source.take(s1, &Seal::new(s1, &k1).seal(1, &pcm));
        sources.insert(1u64, source);
        let mut turn = vec![([1; wire::SAMPLES], 1.0)];
        collect_turn(&mut sources, &mut turn);
        assert_eq!(turn.len(), 1);
        assert_eq!(turn[0].1, 0.5);
        sources.clear();
        collect_turn(&mut sources, &mut turn);
        assert!(turn.is_empty());
    }

    #[test]
    fn no_number_is_handed_out_twice_across_a_finish() {
        let next = AtomicU32::new(7);
        assert_eq!(claim(&next), Some(7));
        assert_eq!(claim(&next), Some(8));
        // finishing takes what is left: the sending thread gets no more
        assert_eq!(next.swap(CLOSED, Ordering::SeqCst), 9);
        assert_eq!(claim(&next), None);
        // a stream at the end of its numbers stops instead of wrapping
        let next = AtomicU32::new(CLOSED - 1);
        assert_eq!(claim(&next), Some(CLOSED - 1));
        assert_eq!(claim(&next), None);
    }

    #[test]
    fn the_socket_follows_the_family_of_the_address() {
        let v4: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let v6: SocketAddr = "[::1]:1".parse().unwrap();
        assert!(!needs_new_socket(true, &v4));
        assert!(needs_new_socket(true, &v6));
        assert!(needs_new_socket(false, &v4));
        assert!(!needs_new_socket(false, &v6));
    }

    fn feed(v: i16, frames: usize) -> Vec<i16> {
        vec![v; frames * wire::CHANNELS]
    }

    #[test]
    fn the_microphone_is_held_then_mixed_in() {
        let mut f = Feed::default();
        // 15 ms: held
        for _ in 0..3 {
            f.push(&feed(100, wire::FRAMES));
        }
        assert_eq!(f.take(), None);
        f.push(&feed(100, wire::FRAMES));
        // 20 ms: mixed in, 5 ms at a time, while there is some
        for _ in 0..4 {
            assert_eq!(f.take(), Some([100; wire::SAMPLES]));
        }
        // ran dry: held again until 20 ms are there
        assert_eq!(f.take(), None);
        f.push(&feed(7, wire::FRAMES));
        assert_eq!(f.take(), None);
        // mixing into what is recorded
        for _ in 0..3 {
            f.push(&feed(7, wire::FRAMES));
        }
        let mut pcm = wire::bytes(&[1000; wire::SAMPLES]);
        f.mix_into(&mut pcm);
        assert_eq!(wire::samples(&pcm), [1007; wire::SAMPLES]);
    }

    #[test]
    fn a_microphone_that_runs_ahead_loses_its_oldest() {
        let mut f = Feed::default();
        for v in 0..20 {
            f.push(&feed(v, wire::FRAMES));
        }
        // never more than 60 ms: then back to 20, the newest kept
        assert!(f.samples.len() <= VOICE_MOST);
        assert_eq!(f.samples.len() % wire::CHANNELS, 0);
        assert_eq!(f.samples.back(), Some(&19));
        // past 60 ms at the 13th push, the newest 20 ms stayed (9 to 12)
        assert_eq!(f.take(), Some([9; wire::SAMPLES]));
    }

    #[test]
    fn a_new_stream_at_every_offer() {
        let ((s1, k1), (s2, k2), (s3, k3)) = (new_stream(), new_stream(), new_stream());
        let mut source = Source::new(100, false);
        source.add(s1, &k1);
        let pcm = [0; PCM_BYTES];
        assert!(source.take(s1, &Seal::new(s1, &k1).seal(0, &pcm)));
        assert_eq!(source.jitter.held(), 1);
        // sent again: not taken twice
        source.take(s1, &Seal::new(s1, &k1).seal(0, &pcm));
        assert_eq!(source.jitter.held(), 1);
        // the next stream goes on with the numbers, the one before stays
        source.add(s2, &k2);
        source.take(s2, &Seal::new(s2, &k2).seal(1, &pcm));
        source.take(s1, &Seal::new(s1, &k1).seal(2, &pcm));
        assert_eq!(source.jitter.held(), 3);
        // two offers later the first is let go
        source.add(s3, &k3);
        assert!(!source.take(s1, &Seal::new(s1, &k1).seal(3, &pcm)));
        assert_eq!(source.jitter.held(), 3);
        // not sealed with the key of its stream
        source.take(s3, &Seal::new(s3, &k1).seal(4, &pcm));
        assert_eq!(source.jitter.held(), 3);
    }
}
