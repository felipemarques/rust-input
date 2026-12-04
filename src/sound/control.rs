//! What the service keeps about the shared sound (0.52.0): whether this
//! computer listens, the streams it handed out to the computers of its
//! list, and the computer it sends its own sound to. The service does the
//! asking over the network; this decides.

use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use rustinput_ipc::{ClientHandle, SoundSource, SoundState};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::{
    KEPT_STREAMS, Listener, MicrophoneError, OFFER_LIFETIME, OFFER_PERIOD, Output, Sender,
    from_hex, new_stream, to_hex, wire::StreamId,
};

/// after sending failed by itself, offers are refused this long
const REFUSE_AFTER_FAILURE: Duration = Duration::from_secs(60);
/// the streams this computer sent under, with the number it got to
const KEPT_NUMBERS: usize = 32;
/// how often listening is tried again after it failed to start
const LISTEN_RETRY: Duration = Duration::from_secs(10);

/// the streams handed out to one computer of the list
struct Offer {
    /// the newest last: a new one at every offer (0.56.0), so that a
    /// sending computer that starts again never uses a key it used, which
    /// would repeat its nonces
    streams: Vec<(StreamId, [u8; 32])>,
    name: String,
    fingerprint: Option<String>,
    answer: Option<Result<(), String>>,
}

/// what this computer sends its sound to
struct Sending {
    sender: Sender,
    /// the fingerprint, the name and the address of the listening computer
    listener: String,
    name: String,
    ip: IpAddr,
    until: Instant,
    /// the listening computer puts the sound into a microphone (0.63.0):
    /// nobody hears it there, so the speakers here keep playing
    microphone: bool,
    /// whether the speakers play while it sends
    keep_speakers: bool,
}

/// a stream to hand out: to whom, and what
pub(crate) struct OfferRequest {
    pub(crate) handle: ClientHandle,
    pub(crate) fingerprint: Option<String>,
    pub(crate) port: u16,
    pub(crate) id: StreamId,
    pub(crate) stream: String,
    pub(crate) key: String,
    /// the sound goes into a microphone here (0.63.0)
    pub(crate) microphone: bool,
}

/// what the configuration says about the sound
#[derive(Default)]
pub(crate) struct SoundSettings {
    pub(crate) listen: bool,
    pub(crate) send: bool,
    pub(crate) keep_speakers: bool,
    pub(crate) microphone: bool,
    pub(crate) microphone_device: Option<String>,
    /// the microphone of this computer goes with its sound (0.64.0)
    pub(crate) send_microphone: bool,
    pub(crate) send_microphone_device: Option<String>,
    pub(crate) port: u16,
}

pub(crate) struct SoundControl {
    listen: bool,
    send: bool,
    keep_speakers: bool,
    /// the sound received goes into a microphone, not the speakers (0.63.0)
    microphone: bool,
    /// Windows: the output of the virtual audio cable to play into
    microphone_device: Option<String>,
    /// the microphone of this computer goes with its sound (0.64.0)
    send_microphone: bool,
    /// the microphone to send, the default one when `None`
    send_microphone_device: Option<String>,
    port: u16,
    listener: Option<Listener>,
    offers: HashMap<ClientHandle, Offer>,
    next_offers: Instant,
    sending: Option<Sending>,
    /// the streams sent under and the number reached: a listening computer
    /// older than 0.56.0 hands out the same stream again, and numbering from
    /// 0 again under its key would repeat nonces
    numbers: VecDeque<(StreamId, u32)>,
    error: Option<String>,
    /// when `error` was a failure of playing, so that it goes once sound
    /// plays again
    play_error_at: Option<Instant>,
    /// listening failed to start (the port was busy): when to try again
    listen_retry: Option<Instant>,
    refuse: Option<(Instant, String)>,
    failures_tx: UnboundedSender<String>,
    /// why recording or playing stopped by itself, from their threads
    pub(crate) failures: UnboundedReceiver<String>,
}

impl SoundControl {
    pub(crate) fn new(settings: SoundSettings) -> Self {
        let SoundSettings {
            listen,
            send,
            keep_speakers,
            microphone,
            microphone_device,
            send_microphone,
            send_microphone_device,
            port,
        } = settings;
        let (failures_tx, failures) = unbounded_channel();
        let mut control = Self {
            listen: false,
            send,
            keep_speakers,
            microphone,
            microphone_device,
            send_microphone,
            send_microphone_device,
            port,
            listener: None,
            offers: HashMap::new(),
            next_offers: Instant::now(),
            sending: None,
            numbers: VecDeque::new(),
            error: None,
            play_error_at: None,
            listen_retry: None,
            refuse: None,
            failures_tx,
            failures,
        };
        control.set_listen(listen);
        control
    }

    /// whether the service has something to do every second
    pub(crate) fn active(&self) -> bool {
        self.listener.is_some() || self.sending.is_some() || self.listen_retry.is_some()
    }

    /// starts or stops listening; when it stops, the computers to tell
    /// (their fingerprints)
    pub(crate) fn set_listen(&mut self, on: bool) -> Vec<(ClientHandle, String)> {
        self.listen = on;
        if !super::SUPPORTED {
            return Vec::new();
        }
        if on && self.listener.is_none() {
            // a computer that listens does not send its own sound
            self.stop_sending();
            self.try_listen();
            return Vec::new();
        }
        if !on {
            self.listener = None;
            self.listen_retry = None;
            let told = self
                .offers
                .drain()
                .filter_map(|(handle, offer)| offer.fingerprint.map(|f| (handle, f)))
                .collect();
            if self.error.is_some() && self.sending.is_none() {
                self.error = None;
            }
            return told;
        }
        Vec::new()
    }

    /// starts listening; when it fails, tries again at the next tick after
    /// [`LISTEN_RETRY`]. Whether the state changed.
    fn try_listen(&mut self) -> bool {
        let failures = self.failures_tx.clone();
        match Listener::start(self.port, self.output(), move |e| {
            let _ = failures.send(e);
        }) {
            Ok(listener) => {
                self.listener = Some(listener);
                self.error = None;
                self.play_error_at = None;
                self.listen_retry = None;
                self.next_offers = Instant::now();
                true
            }
            Err(e) => {
                let changed = self.error.as_ref() != Some(&e);
                if changed {
                    log::warn!("sound: {e}");
                }
                self.error = Some(e);
                self.listen_retry = Some(Instant::now() + LISTEN_RETRY);
                changed
            }
        }
    }

    /// stops sending, keeping the number reached; whether it was sending
    fn stop_sending(&mut self) -> bool {
        let Some(sending) = self.sending.take() else {
            return false;
        };
        let (streams, next) = sending.sender.finish();
        for stream in streams {
            self.numbers.retain(|(s, _)| *s != stream);
            self.numbers.push_back((stream, next));
        }
        while self.numbers.len() > KEPT_NUMBERS {
            self.numbers.pop_front();
        }
        true
    }

    /// the first number to send under `stream`
    fn first_number(&self, stream: &StreamId) -> u32 {
        self.numbers
            .iter()
            .find(|(s, _)| s == stream)
            .map_or(0, |(_, next)| *next)
    }

    pub(crate) fn set_send(&mut self, on: bool) {
        self.send = on;
        if !on {
            self.stop_sending();
        }
    }

    pub(crate) fn set_keep_speakers(&mut self, on: bool) {
        self.keep_speakers = on;
        // started again with or without the speakers at the next offer
        if self
            .sending
            .as_ref()
            .is_some_and(|s| s.keep_speakers != (on || s.microphone))
        {
            self.stop_sending();
        }
    }

    /// The microphone that goes with the sound sent: `None` when none does,
    /// `Some(None)` for the default one.
    fn voice(&self) -> Option<Option<String>> {
        self.send_microphone
            .then(|| self.send_microphone_device.clone())
    }

    /// The microphone of this computer goes with its sound, or no longer
    /// (0.64.0): at once, while it sends too.
    pub(crate) fn set_send_microphone(&mut self, on: bool) {
        self.send_microphone = on;
        let voice = self.voice();
        if let Some(sending) = &mut self.sending {
            sending.sender.set_voice(voice);
        }
    }

    /// where the sound received goes
    fn output(&self) -> Output {
        match self.microphone {
            true => Output::Microphone {
                device: self.microphone_device.clone(),
            },
            false => Output::Speakers,
        }
    }

    /// The sound received goes into a microphone of this computer, or to
    /// its speakers again (0.63.0).
    pub(crate) fn set_microphone(&mut self, on: bool) {
        if self.microphone == on {
            return;
        }
        self.microphone = on;
        if let Some(listener) = &self.listener {
            listener.set_output(self.output());
            // the sending computers learn at once whether to keep their
            // speakers playing
            self.next_offers = Instant::now();
        }
    }

    /// The streams to hand out now, to the computers of the list switched
    /// on (`clients`: handle, name, fingerprint if known); every
    /// [`OFFER_PERIOD`] while listening.
    pub(crate) fn offers_due(
        &mut self,
        clients: &[(ClientHandle, String, Option<String>)],
    ) -> Vec<OfferRequest> {
        let Some(listener) = &self.listener else {
            return Vec::new();
        };
        let now = Instant::now();
        if now < self.next_offers {
            return Vec::new();
        }
        self.next_offers = now + OFFER_PERIOD;
        // computers no longer in the list or switched off
        let gone: Vec<_> = self
            .offers
            .keys()
            .filter(|h| !clients.iter().any(|c| c.0 == **h))
            .copied()
            .collect();
        for handle in gone {
            if self.offers.remove(&handle).is_some() {
                listener.remove(handle);
            }
        }
        let port = listener.port();
        clients
            .iter()
            .map(|(handle, name, fingerprint)| {
                let offer = self.offers.entry(*handle).or_insert_with(|| Offer {
                    streams: Vec::new(),
                    name: name.clone(),
                    fingerprint: None,
                    answer: None,
                });
                let (stream, key) = new_stream();
                offer.streams.push((stream, key));
                if offer.streams.len() > KEPT_STREAMS {
                    offer.streams.remove(0);
                }
                // a computer sending already moves to it as soon as it is
                // told: ready for it before the answer
                if listener.receives(*handle) {
                    listener.add(*handle, stream, &key, 100, false);
                }
                offer.name = name.clone();
                if offer.fingerprint.is_none() {
                    offer.fingerprint = fingerprint.clone();
                }
                OfferRequest {
                    handle: *handle,
                    fingerprint: offer.fingerprint.clone(),
                    port,
                    id: stream,
                    stream: to_hex(&stream),
                    key: to_hex(&key),
                    microphone: self.microphone,
                }
            })
            .collect()
    }

    /// The answer of a computer to its stream `stream`. Once it is known
    /// whose certificate it has, its sound is received at `volume`.
    pub(crate) fn answered(
        &mut self,
        handle: ClientHandle,
        fingerprint: Option<String>,
        stream: StreamId,
        answer: Result<(), String>,
        volume: (u8, bool),
    ) {
        let Some(offer) = self.offers.get_mut(&handle) else {
            return;
        };
        if fingerprint.is_some() {
            offer.fingerprint = fingerprint;
        }
        if let (Some(listener), Ok(())) = (&self.listener, &answer) {
            // a stream handed out not long ago
            if let Some((_, key)) = offer.streams.iter().find(|(s, _)| *s == stream) {
                listener.add(handle, stream, key, volume.0, volume.1);
            }
        }
        offer.answer = Some(answer);
    }

    /// the fingerprint of a client whose stream was handed out
    pub(crate) fn fingerprint(&self, handle: ClientHandle) -> Option<String> {
        self.offers.get(&handle).and_then(|o| o.fingerprint.clone())
    }

    pub(crate) fn set_volume(&self, handle: ClientHandle, volume: u8, muted: bool) {
        if let (Some(listener), true) = (&self.listener, self.offers.contains_key(&handle)) {
            listener.set_volume(handle, volume, muted);
        }
    }

    /// The computer with the certificate `from`, called `name`, at `addr`,
    /// listens and asks for the sound of this one; `microphone`: it puts
    /// the sound into a microphone (the speakers here keep playing).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn incoming(
        &mut self,
        from: &str,
        name: &str,
        addr: SocketAddr,
        port: u16,
        stream: &str,
        key: &str,
        microphone: bool,
    ) -> Result<(), String> {
        if !super::SUPPORTED {
            return Err("this system does not share its sound".into());
        }
        if !self.send {
            return Err("sending its sound is off there".into());
        }
        if self.listen {
            return Err("it listens itself".into());
        }
        if let Some((until, why)) = &self.refuse {
            if Instant::now() < *until {
                return Err(why.clone());
            }
            self.refuse = None;
        }
        let (Some(stream), Some(key)) = (from_hex::<8>(stream), from_hex::<32>(key)) else {
            return Err("a stream that is not one".into());
        };
        let to = SocketAddr::new(addr.ip(), port);
        let until = Instant::now() + OFFER_LIFETIME;
        let keep_speakers = self.keep_speakers || microphone;
        let first = self.first_number(&stream);
        if let Some(sending) = &mut self.sending {
            if sending.listener != from && Instant::now() < sending.until {
                return Err(format!("it sends its sound to {}", sending.name));
            }
            if sending.listener == from && sending.keep_speakers == keep_speakers {
                sending.sender.retarget(to, stream, &key, first);
                sending.until = until;
                sending.ip = addr.ip();
                sending.microphone = microphone;
                return Ok(());
            }
        }
        // to another listening computer, whose time ran out, or to the
        // same one with or without the speakers now
        self.stop_sending();
        let failures = self.failures_tx.clone();
        // after stopping: what it got to under this key is kept now
        let first = self.first_number(&stream);
        let mut sender = Sender::start(to, stream, &key, first, keep_speakers, move |e| {
            let _ = failures.send(e);
        });
        sender.set_voice(self.voice());
        self.sending = Some(Sending {
            sender,
            listener: from.to_owned(),
            name: name.to_owned(),
            ip: addr.ip(),
            until,
            microphone,
            keep_speakers,
        });
        self.error = None;
        self.play_error_at = None;
        Ok(())
    }

    /// the certificate and the address of the computer this one sends its
    /// sound to
    pub(crate) fn sending_to(&self) -> Option<(String, IpAddr)> {
        self.sending.as_ref().map(|s| (s.listener.clone(), s.ip))
    }

    /// the computer with the certificate `from` no longer listens
    pub(crate) fn stopped(&mut self, from: &str) {
        if self.sending.as_ref().is_some_and(|s| s.listener == from) {
            self.stop_sending();
        }
    }

    /// recording or playing stopped by itself
    pub(crate) fn failed(&mut self, why: String) {
        let now = Instant::now();
        // what stopped the sending is refused for a while; a failure of
        // playing goes once sound plays again
        self.play_error_at = if self.stop_sending() {
            self.refuse = Some((now + REFUSE_AFTER_FAILURE, why.clone()));
            None
        } else {
            Some(now)
        };
        self.error = Some(why);
    }

    /// every second: stops sending when the listening computer went quiet;
    /// whether something changed
    pub(crate) fn tick(&mut self) -> bool {
        let mut changed = false;
        if self.listen
            && self.listener.is_none()
            && self.listen_retry.is_some_and(|at| Instant::now() >= at)
        {
            changed |= self.try_listen();
        }
        if let (Some(at), Some(listener)) = (self.play_error_at, &self.listener) {
            if listener.played_after(at) {
                self.error = None;
                self.play_error_at = None;
                changed = true;
            }
        }
        if self
            .sending
            .as_ref()
            .is_some_and(|s| Instant::now() >= s.until)
        {
            log::info!("sound: the listening computer went quiet");
            self.stop_sending();
            return true;
        }
        changed
    }

    /// what the window shows; `volume` gives the volume of a fingerprint
    pub(crate) fn state(&self, volume: impl Fn(&str) -> (u8, bool)) -> SoundState {
        let mut sources: Vec<SoundSource> = self
            .offers
            .iter()
            .map(|(handle, offer)| {
                let (volume, muted) = offer.fingerprint.as_deref().map_or((100, false), &volume);
                SoundSource {
                    handle: *handle,
                    name: offer.name.clone(),
                    volume,
                    muted,
                    answer: offer.answer.clone(),
                    heard: self.listener.as_ref().is_some_and(|l| l.heard(*handle)),
                }
            })
            .collect();
        sources.sort_by_key(|s| s.handle);
        let microphone = self
            .listener
            .as_ref()
            .filter(|_| self.microphone)
            .map(Listener::microphone)
            .unwrap_or_default();
        let needs_cable = microphone.error == Some(MicrophoneError::NoCable);
        let voice = self
            .sending
            .as_ref()
            .filter(|_| self.send_microphone)
            .map(|s| s.sender.voice())
            .unwrap_or_default();
        SoundState {
            supported: super::SUPPORTED,
            listen: self.listen,
            send: self.send,
            keep_speakers: self.keep_speakers,
            sources,
            sending_to: self.sending.as_ref().map(|s| s.name.clone()),
            sending_to_microphone: self.sending.as_ref().is_some_and(|s| s.microphone),
            microphone: self.microphone,
            microphone_input: microphone.input,
            needs_cable,
            send_microphone: self.send_microphone,
            send_microphone_input: voice.input,
            send_microphone_error: voice.error,
            // a missing cable is told on its own
            error: self.error.clone().or(microphone
                .error
                .filter(|_| !needs_cable)
                .map(|e| e.to_string())),
        }
    }
}

impl Drop for SoundControl {
    fn drop(&mut self) {
        // the speakers are back and the port free before the process ends
        self.sending = None;
        self.listener = None;
        super::await_teardowns();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offer_hands_out_a_new_key() {
        // listening only: nothing is recorded, and with nothing received
        // nothing plays on the computer running the test
        let mut control = SoundControl::new(SoundSettings {
            listen: true,
            ..Default::default()
        });
        if control.listener.is_none() {
            return;
        }
        let clients = vec![(7, "k11".to_owned(), Some("aa".to_owned()))];
        let first = control.offers_due(&clients);
        control.next_offers = Instant::now();
        let second = control.offers_due(&clients);
        assert_eq!((first.len(), second.len()), (1, 1));
        assert_ne!(first[0].key, second[0].key);
        assert_ne!(first[0].stream, second[0].stream);
        let listener = control.listener.as_ref().expect("listening");
        assert!(!listener.receives(7));
        // the answer to the first offer: its stream is received
        control.answered(7, None, first[0].id, Ok(()), (100, false));
        assert!(control.listener.as_ref().expect("listening").receives(7));
        // a stream never handed out is not
        control.offers.clear();
        control.answered(7, None, [9; 8], Ok(()), (100, false));
    }

    #[test]
    fn sending_again_under_a_key_goes_on_with_its_numbers() {
        let mut control = SoundControl::new(SoundSettings::default());
        control.numbers.push_back(([1; 8], 500));
        assert_eq!(control.first_number(&[1; 8]), 500);
        assert_eq!(control.first_number(&[2; 8]), 0);
    }

    const KEY: &str = "0000000000000000000000000000000000000000000000000000000000000001";
    const STREAM: &str = "0000000000000001";

    fn sender_control(keep_speakers: bool) -> SoundControl {
        SoundControl::new(SoundSettings {
            send: true,
            keep_speakers,
            ..Default::default()
        })
    }

    fn addr() -> SocketAddr {
        "192.168.1.5:9".parse().unwrap()
    }

    fn incoming(
        c: &mut SoundControl,
        from: &str,
        stream: &str,
        microphone: bool,
    ) -> Result<(), String> {
        c.incoming(from, from, addr(), 4243, stream, KEY, microphone)
    }

    #[test]
    fn the_same_listener_is_retargeted_not_restarted() {
        // (macOS has no sound to share)
        if !super::super::SUPPORTED {
            return;
        }
        let mut c = sender_control(false);
        incoming(&mut c, "a", STREAM, false).unwrap();
        incoming(&mut c, "a", "0000000000000002", false).unwrap();
        // still the same sender: no stream was let go
        assert!(c.numbers.is_empty());
        let sending = c.sending.as_ref().unwrap();
        assert_eq!(sending.sender.target.lock().unwrap().stream[7], 2);
    }

    #[test]
    fn every_stream_sent_under_keeps_its_numbers() {
        // (macOS has no sound to share)
        if !super::super::SUPPORTED {
            return;
        }
        const OTHER: &str = "0000000000000002";
        let mut c = sender_control(false);
        // an earlier sending got to 500 under the first stream
        c.numbers.push_back((from_hex::<8>(STREAM).unwrap(), 500));
        incoming(&mut c, "a", OTHER, false).unwrap();
        // back to the first stream: its numbers start where they got to
        incoming(&mut c, "a", STREAM, false).unwrap();
        let next = c
            .sending
            .as_ref()
            .unwrap()
            .sender
            .next
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(next >= 500, "{next}");
        // to the other one again and stopping: both are kept, not only the last
        incoming(&mut c, "a", OTHER, false).unwrap();
        c.set_send(false);
        assert_eq!(c.first_number(&from_hex::<8>(STREAM).unwrap()), next);
        assert_eq!(c.first_number(&from_hex::<8>(OTHER).unwrap()), next);
    }

    #[test]
    fn another_listener_waits_for_the_first_to_go_quiet() {
        // (macOS has no sound to share)
        if !super::super::SUPPORTED {
            return;
        }
        let mut c = sender_control(false);
        incoming(&mut c, "a", STREAM, false).unwrap();
        let e = incoming(&mut c, "b", "0000000000000002", false).unwrap_err();
        assert!(e.contains("it sends its sound to"));
        // its time ran out: the other one takes over, the first stream stays
        c.sending.as_mut().unwrap().until = Instant::now();
        incoming(&mut c, "b", "0000000000000002", false).unwrap();
        assert_eq!(c.sending.as_ref().unwrap().listener, "b");
        assert_eq!(c.numbers.len(), 1);
    }

    #[test]
    fn a_computer_that_listens_or_sends_nothing_refuses() {
        let mut c = sender_control(false);
        c.send = false;
        assert!(incoming(&mut c, "a", STREAM, false).is_err());
        c.send = true;
        c.listen = true;
        assert!(incoming(&mut c, "a", STREAM, false).is_err());
        c.listen = false;
        assert!(incoming(&mut c, "a", "zz", false).is_err());
        assert!(c.sending.is_none());
    }

    #[test]
    fn after_a_failure_offers_are_refused_for_a_while() {
        // (macOS has no sound to share)
        if !super::super::SUPPORTED {
            return;
        }
        let mut c = sender_control(false);
        incoming(&mut c, "a", STREAM, false).unwrap();
        c.failed("recording: broken".into());
        assert!(c.sending.is_none());
        assert_eq!(
            incoming(&mut c, "a", STREAM, false),
            Err("recording: broken".into())
        );
        assert_eq!(c.error.as_deref(), Some("recording: broken"));
        // the failure of a sender is not one of playing
        assert!(c.play_error_at.is_none());
        // the time passed
        c.refuse = Some((Instant::now(), "x".into()));
        assert!(incoming(&mut c, "a", STREAM, false).is_ok());
        assert!(c.error.is_none());
    }

    #[test]
    fn a_change_of_speakers_restarts_the_sending() {
        // (macOS has no sound to share)
        if !super::super::SUPPORTED {
            return;
        }
        let mut c = sender_control(false);
        incoming(&mut c, "a", STREAM, false).unwrap();
        // the listener now puts the sound into a microphone: the speakers
        // keep playing, so the sender starts again
        incoming(&mut c, "a", STREAM, true).unwrap();
        assert_eq!(c.numbers.len(), 1);
        assert!(c.sending.as_ref().unwrap().keep_speakers);
        // the setting changes: stopped, to start again at the next offer
        let mut c = sender_control(false);
        incoming(&mut c, "a", STREAM, false).unwrap();
        c.set_keep_speakers(true);
        assert!(c.sending.is_none());
        incoming(&mut c, "a", STREAM, false).unwrap();
        assert!(c.sending.as_ref().unwrap().keep_speakers);
        // unchanged: not stopped
        c.set_keep_speakers(true);
        assert!(c.sending.is_some());
    }

    #[test]
    fn a_failure_of_playing_goes_once_sound_plays_again() {
        let mut c = SoundControl::new(SoundSettings {
            listen: true,
            ..Default::default()
        });
        if c.listener.is_none() {
            return;
        }
        c.failed("playing: broken".into());
        assert!(c.play_error_at.is_some());
        assert!(!c.tick(), "nothing played since");
        assert_eq!(c.error.as_deref(), Some("playing: broken"));
        *c.listener.as_ref().unwrap().played.lock().unwrap() =
            Some(Instant::now() + Duration::from_millis(1));
        assert!(c.tick());
        assert!(c.error.is_none() && c.play_error_at.is_none());
    }

    #[test]
    fn listening_that_failed_to_start_is_tried_again() {
        // the port is busy, for IPv6 and IPv4 (a socket only for IPv6, the
        // default on Windows, leaves IPv4 to take)
        let busy = super::super::bind(0).unwrap();
        let port = busy.local_addr().unwrap().port();
        // Windows lets an IPv4 socket share the port of one for both
        // families: hold that too (elsewhere it is taken already)
        let busy4 = std::net::UdpSocket::bind(("0.0.0.0", port)).ok();
        let mut c = SoundControl::new(SoundSettings {
            listen: true,
            port,
            ..Default::default()
        });
        if !super::super::SUPPORTED {
            return;
        }
        assert!(c.listener.is_none() && c.error.is_some());
        assert!(c.active(), "the service keeps ticking");
        assert!(!c.tick(), "not yet");
        // the port is free and the time came
        drop((busy, busy4));
        c.listen_retry = Some(Instant::now());
        assert!(c.tick());
        assert!(c.listener.is_some() && c.error.is_none());
        assert!(c.listen_retry.is_none());
        // listening off: no more retries
        c.set_listen(false);
        assert!(!c.active());
    }
}
