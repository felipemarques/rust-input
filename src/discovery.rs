//! Finding the other computers that run RustInput on the local network
//! (0.40.0).
//!
//! Every RustInput with `discovery` on (off by default, the user switches it
//! on: it sends the name of the computer to the network) tells the others about
//! itself with UDP broadcasts on [`DISCOVERY_PORT`]: its name, the
//! fingerprint of its certificate, its port, version and system. It does
//! when it starts, every [`ANNOUNCE_EVERY`] and when asked: while a window
//! shows the computers, this one asks every [`QUERY_EVERY`] and the others
//! answer it right away. Turned off or closing, it says goodbye.
//!
//! What is found is only a suggestion: adding a computer found this way does
//! not authorize it, the code of the pairing does (anyone on the network can
//! send these broadcasts).
//!
//! Two sockets: one on [`DISCOVERY_PORT`], shared with other programs on the
//! computer (several RustInput of the tests, for instance), for broadcasts,
//! and one of its own for the answers to its questions, which are sent to
//! it alone.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use rustinput_ipc::Discovered;
use serde::{Deserialize, Serialize};
use tokio::{
    net::UdpSocket,
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};

/// the UDP port the computers tell each other about themselves on
pub(crate) const DISCOVERY_PORT: u16 = 4241;
/// "RustInput Discovery", version 1
const MAGIC: &str = "RID1";
const ANNOUNCE_EVERY: Duration = Duration::from_secs(60);
const QUERY_EVERY: Duration = Duration::from_secs(5);
/// a computer not heard of for this long is gone from the list
const FORGET_AFTER: Duration = Duration::from_secs(3 * ANNOUNCE_EVERY.as_secs());
/// largest message taken
const MAX_MESSAGE: usize = 1024;
/// Computers kept in the list, at most (0.59.0): anyone may send datagrams
/// with a new fingerprint each, and each one was kept for three minutes and
/// sorted and sent to the window with all the others.
const MAX_SEEN: usize = 64;
/// entries kept from one source address, at most (0.72.0)
const MAX_PER_ADDRESS: usize = 4;
/// a full list makes room for a newcomer by dropping the entry heard of
/// longest ago, if that one was not heard of for this long
const EVICT_AFTER: Duration = Duration::from_secs(10);
/// the list goes to the window at most twice a second
const REPORT_EVERY: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    /// here I am, to everyone
    Announce,
    /// who is there? to everyone, answered to the sender alone
    Query,
    /// here I am, to who asked
    Answer,
    /// I am gone (turned off or closing)
    Bye,
}

/// what goes in every datagram, as JSON
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Message {
    magic: String,
    kind: Kind,
    name: String,
    fingerprint: String,
    port: u16,
    version: String,
    os: String,
}

/// this computer, as it tells the others
#[derive(Clone, Debug)]
pub(crate) struct Me {
    pub(crate) name: String,
    pub(crate) fingerprint: String,
    pub(crate) port: u16,
}

impl Me {
    fn message(&self, kind: Kind) -> Message {
        Message {
            magic: MAGIC.into(),
            kind,
            name: self.name.clone(),
            fingerprint: self.fingerprint.clone(),
            port: self.port,
            version: env!("CARGO_PKG_VERSION").into(),
            os: std::env::consts::OS.into(),
        }
    }
}

/// at most `max` characters, without control characters nor those that
/// turn the text around
fn clean(text: &str, max: usize) -> String {
    rustinput_ipc::plain_text(text, max)
}

/// a datagram of another RustInput, if it is one
fn parse(bytes: &[u8]) -> Option<Message> {
    let message: Message = serde_json::from_slice(bytes).ok()?;
    if message.magic != MAGIC || message.fingerprint.is_empty() || message.port == 0 {
        return None;
    }
    Some(Message {
        name: clean(&message.name, 64),
        fingerprint: clean(&message.fingerprint, 128),
        version: clean(&message.version, 32),
        os: clean(&message.os, 32),
        ..message
    })
}

enum Request {
    /// a window shows the computers: ask for them now and then
    Look(bool),
    /// tell about this computer and look for the others, or neither
    Enable(bool),
    /// the port of this computer changed
    Port(u16),
}

/// what the service uses to talk to the discovery
#[derive(Clone)]
pub(crate) struct DiscoveryHandle {
    tx: UnboundedSender<Request>,
}

impl DiscoveryHandle {
    /// whether a window shows the computers found
    pub(crate) fn look(&self, look: bool) {
        let _ = self.tx.send(Request::Look(look));
    }

    pub(crate) fn enable(&self, enabled: bool) {
        let _ = self.tx.send(Request::Enable(enabled));
    }

    pub(crate) fn set_port(&self, port: u16) {
        let _ = self.tx.send(Request::Port(port));
    }
}

/// A computer heard of.
struct Seen {
    message: Message,
    address: IpAddr,
    at: Instant,
}

/// Starts the discovery on `port` (normally [`DISCOVERY_PORT`]); every
/// change of the computers found goes to `found`.
pub(crate) fn spawn(
    me: Me,
    port: u16,
    enabled: bool,
    found: UnboundedSender<Vec<Discovered>>,
) -> DiscoveryHandle {
    let (tx, rx) = unbounded_channel();
    tokio::task::spawn_local(run(me, port, enabled, found, rx));
    DiscoveryHandle { tx }
}

/// a UDP socket on `port` (0: any), for broadcasts, shared with others on
/// the same port
fn socket(port: u16) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    if port != 0 {
        socket.set_reuse_address(true)?;
    }
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    UdpSocket::from_std(socket.into())
}

struct Discovery {
    me: Me,
    port: u16,
    enabled: bool,
    looking: bool,
    shared: Option<UdpSocket>,
    own: Option<UdpSocket>,
    seen: HashMap<String, Seen>,
    found: UnboundedSender<Vec<Discovered>>,
    last: Option<Vec<Discovered>>,
    /// when the list was last sent, and whether it changed since
    last_report: Option<Instant>,
    dirty: bool,
}

impl Discovery {
    fn open(&mut self) {
        match (socket(self.port), socket(0)) {
            (Ok(shared), Ok(own)) => {
                self.shared = Some(shared);
                self.own = Some(own);
                log::info!("discovery: on UDP port {}", self.port);
            }
            (Err(e), _) | (_, Err(e)) => {
                log::warn!("discovery: UDP port {} not available: {e}", self.port);
            }
        }
    }

    async fn close(&mut self) {
        self.send(Kind::Bye, self.broadcast()).await;
        self.shared = None;
        self.own = None;
        self.seen.clear();
        self.report_now();
    }

    fn broadcast(&self) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::BROADCAST, self.port))
    }

    async fn send(&self, kind: Kind, to: SocketAddr) {
        let Some(own) = &self.own else {
            return;
        };
        let Ok(bytes) = serde_json::to_vec(&self.me.message(kind)) else {
            return;
        };
        if let Err(e) = own.send_to(&bytes, to).await {
            log::debug!("discovery: {kind:?} to {to}: {e}");
        }
    }

    /// a datagram from `from`
    async fn heard(&mut self, bytes: &[u8], from: SocketAddr) {
        let Some(message) = parse(bytes) else {
            return;
        };
        if message.fingerprint == self.me.fingerprint {
            return;
        }
        match message.kind {
            Kind::Query => self.send(Kind::Answer, from).await,
            Kind::Bye => {
                // only from the address it was heard at: anyone may send one
                // in the name of another computer
                let from_there = self
                    .seen
                    .get(&message.fingerprint)
                    .is_some_and(|s| s.address == from.ip());
                if from_there {
                    self.seen.remove(&message.fingerprint);
                    self.report();
                }
                return;
            }
            Kind::Announce | Kind::Answer => {}
        }
        if !self.admit(&message.fingerprint, from.ip(), Instant::now()) {
            log::debug!("discovery: {from} not listed");
            return;
        }
        let fingerprint = message.fingerprint.clone();
        self.seen.insert(
            fingerprint,
            Seen {
                message,
                address: from.ip(),
                at: Instant::now(),
            },
        );
        self.report();
    }

    /// Whether the computer `fingerprint` heard of at `ip` may be listed (or
    /// updated), making room if need be.
    fn admit(&mut self, fingerprint: &str, ip: IpAddr, now: Instant) -> bool {
        match self.seen.get(fingerprint) {
            // listed from another address: that one stays until it is gone
            Some(s) if s.address != ip => {
                return now.duration_since(s.at) >= FORGET_AFTER;
            }
            Some(_) => return true,
            None => {}
        }
        let from_ip = self.seen.values().filter(|s| s.address == ip).count();
        if from_ip >= MAX_PER_ADDRESS {
            return false;
        }
        if self.seen.len() >= MAX_SEEN {
            let oldest = self
                .seen
                .iter()
                .min_by_key(|(_, s)| s.at)
                .map(|(fp, s)| (fp.clone(), now.duration_since(s.at)));
            match oldest {
                Some((fp, age)) if age >= EVICT_AFTER => {
                    self.seen.remove(&fp);
                }
                _ => return false,
            }
        }
        true
    }

    /// forgets the computers not heard of for long
    fn forget(&mut self) {
        let before = self.seen.len();
        self.seen.retain(|_, s| s.at.elapsed() < FORGET_AFTER);
        if self.seen.len() != before {
            self.report();
        }
    }

    /// sends the computers found if that changed, at most twice a second:
    /// what changes in between goes with the next (see [`Discovery::flush`])
    fn report(&mut self) {
        if self
            .last_report
            .is_some_and(|at| at.elapsed() < REPORT_EVERY)
        {
            self.dirty = true;
            return;
        }
        self.report_now();
    }

    /// sends what was held back by [`Discovery::report`]
    fn flush(&mut self) {
        if self.dirty {
            self.report();
        }
    }

    fn report_now(&mut self) {
        self.dirty = false;
        self.last_report = Some(Instant::now());
        let mut found: Vec<Discovered> = self
            .seen
            .values()
            .map(|s| Discovered {
                name: s.message.name.clone(),
                address: s.address,
                port: s.message.port,
                fingerprint: s.message.fingerprint.clone(),
                version: s.message.version.clone(),
                os: s.message.os.clone(),
                authorized: false,
                added: false,
            })
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name).then(a.address.cmp(&b.address)));
        if self.last.as_ref() != Some(&found) {
            let _ = self.found.send(found.clone());
            self.last = Some(found);
        }
    }
}

/// how long to wait after a receive error, rather than read again at once
const ERROR_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// the sockets are opened again at the next announcement after this many
/// receive errors in a row
const ERRORS_TO_REBIND: u32 = 20;

fn rebind_after_errors(errors: u32) -> bool {
    errors >= ERRORS_TO_REBIND
}

/// receives on `socket`, or waits forever without one
async fn receive(socket: Option<&UdpSocket>, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    match socket {
        Some(socket) => socket.recv_from(buffer).await,
        None => std::future::pending().await,
    }
}

async fn run(
    me: Me,
    port: u16,
    enabled: bool,
    found: UnboundedSender<Vec<Discovered>>,
    mut requests: UnboundedReceiver<Request>,
) {
    let mut d = Discovery {
        me,
        port,
        enabled,
        looking: false,
        shared: None,
        own: None,
        seen: HashMap::new(),
        found,
        last: None,
        last_report: None,
        dirty: false,
    };
    if d.enabled {
        d.open();
        d.send(Kind::Announce, d.broadcast()).await;
    }
    let mut announce = tokio::time::interval(ANNOUNCE_EVERY);
    announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut query = tokio::time::interval(QUERY_EVERY);
    query.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut flush = tokio::time::interval(REPORT_EVERY);
    flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // receive errors in a row
    let mut errors = 0u32;
    let (mut shared_buffer, mut own_buffer) = ([0; MAX_MESSAGE], [0; MAX_MESSAGE]);
    loop {
        tokio::select! {
            request = requests.recv() => match request {
                None => break,
                Some(Request::Look(look)) => {
                    d.looking = look;
                    if look && d.enabled {
                        d.send(Kind::Query, d.broadcast()).await;
                    }
                }
                Some(Request::Enable(enabled)) if enabled != d.enabled => {
                    d.enabled = enabled;
                    if enabled {
                        d.open();
                        d.send(Kind::Announce, d.broadcast()).await;
                    } else {
                        d.close().await;
                        log::info!("discovery: off");
                    }
                }
                Some(Request::Enable(_)) => {}
                Some(Request::Port(port)) => {
                    d.me.port = port;
                    if d.enabled {
                        d.send(Kind::Announce, d.broadcast()).await;
                    }
                }
            },
            received = receive(d.shared.as_ref(), &mut shared_buffer) => match received {
                Ok((length, from)) => {
                    errors = 0;
                    let bytes = shared_buffer[..length].to_vec();
                    d.heard(&bytes, from).await;
                }
                Err(e) => {
                    log::debug!("discovery: {e}");
                    errors = errors.saturating_add(1);
                    tokio::time::sleep(ERROR_WAIT).await;
                }
            },
            received = receive(d.own.as_ref(), &mut own_buffer) => match received {
                Ok((length, from)) => {
                    errors = 0;
                    let bytes = own_buffer[..length].to_vec();
                    d.heard(&bytes, from).await;
                }
                Err(e) => {
                    log::debug!("discovery: {e}");
                    errors = errors.saturating_add(1);
                    tokio::time::sleep(ERROR_WAIT).await;
                }
            },
            _ = flush.tick(), if d.dirty => d.flush(),
            _ = announce.tick(), if d.enabled => {
                if rebind_after_errors(errors) {
                    log::info!("discovery: reading keeps failing, the sockets are opened again");
                    errors = 0;
                    d.shared = None;
                    d.own = None;
                    d.open();
                }
                d.send(Kind::Announce, d.broadcast()).await;
                d.forget();
            }
            _ = query.tick(), if d.enabled && d.looking => {
                d.send(Kind::Query, d.broadcast()).await;
                d.forget();
            }
        }
    }
    if d.enabled {
        d.close().await;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn many_errors_in_a_row_rebind() {
        assert!(!super::rebind_after_errors(super::ERRORS_TO_REBIND - 1));
        assert!(super::rebind_after_errors(super::ERRORS_TO_REBIND));
    }

    use super::*;

    fn me(name: &str, fingerprint: &str) -> Me {
        Me {
            name: name.into(),
            fingerprint: fingerprint.into(),
            port: 4242,
        }
    }

    fn discovery() -> Discovery {
        let (found, _rx) = unbounded_channel();
        Discovery {
            me: me("me", "aa"),
            port: 0,
            enabled: false,
            looking: false,
            shared: None,
            own: None,
            seen: HashMap::new(),
            found,
            last: None,
            last_report: None,
            dirty: false,
        }
    }

    fn seen(fingerprint: &str, ip: IpAddr, at: Instant) -> Seen {
        Seen {
            message: me("x", fingerprint).message(Kind::Announce),
            address: ip,
            at,
        }
    }

    #[test]
    fn a_computer_listed_is_not_taken_over_from_another_address() {
        let mut d = discovery();
        let (a, b): (IpAddr, IpAddr) = ("10.0.0.1".parse().unwrap(), "10.0.0.2".parse().unwrap());
        let now = Instant::now();
        d.seen.insert("fp".into(), seen("fp", a, now));
        assert!(d.admit("fp", a, now));
        assert!(!d.admit("fp", b, now));
        // until the entry is gone
        assert!(d.admit("fp", b, now + FORGET_AFTER));
    }

    #[test]
    fn one_address_lists_only_a_few_and_a_full_list_makes_room() {
        let mut d = discovery();
        let spoofer: IpAddr = "10.0.0.9".parse().unwrap();
        let now = Instant::now();
        for n in 0..MAX_PER_ADDRESS {
            let fp = format!("s{n}");
            assert!(d.admit(&fp, spoofer, now));
            d.seen.insert(fp.clone(), seen(&fp, spoofer, now));
        }
        assert!(!d.admit("s-more", spoofer, now));
        // a full list: newcomers wait unless the oldest was quiet for long
        let mut d = discovery();
        for n in 0..MAX_SEEN {
            let ip = IpAddr::from([10, 1, (n / 200) as u8, (n % 200) as u8]);
            d.seen
                .insert(format!("f{n}"), seen(&format!("f{n}"), ip, now));
        }
        let newcomer: IpAddr = "10.0.0.5".parse().unwrap();
        assert!(!d.admit("new", newcomer, now));
        assert!(d.admit("new", newcomer, now + EVICT_AFTER));
        assert_eq!(d.seen.len(), MAX_SEEN - 1);
    }

    #[test]
    fn the_list_goes_out_at_most_twice_a_second() {
        let mut d = discovery();
        let (found, mut rx) = unbounded_channel();
        d.found = found;
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        d.seen.insert("a".into(), seen("a", ip, Instant::now()));
        d.report();
        d.seen.insert("b".into(), seen("b", ip, Instant::now()));
        d.report();
        assert_eq!(rx.try_recv().unwrap().len(), 1);
        assert!(rx.try_recv().is_err());
        assert!(d.dirty);
        d.last_report = Some(Instant::now() - REPORT_EVERY);
        d.flush();
        assert_eq!(rx.try_recv().unwrap().len(), 2);
    }

    #[test]
    fn messages_of_other_programs_are_ignored() {
        let good = serde_json::to_vec(&me("laptop", "aa:bb").message(Kind::Announce)).unwrap();
        let message = parse(&good).unwrap();
        assert_eq!(
            (message.name.as_str(), message.kind),
            ("laptop", Kind::Announce)
        );
        assert!(parse(b"hello").is_none());
        let mut other = me("x", "aa").message(Kind::Query);
        other.magic = "XYZ1".into();
        assert!(parse(&serde_json::to_vec(&other).unwrap()).is_none());
        // names without control characters, not too long
        let long = me(&format!("a\u{202e}b\nc{}", "x".repeat(100)), "aa").message(Kind::Answer);
        let message = parse(&serde_json::to_vec(&long).unwrap()).unwrap();
        assert!(message.name.starts_with("abc"));
        assert_eq!(message.name.chars().count(), 64);
    }

    // broadcasts to this computer itself, which CI runners of other systems
    // may not have
    #[cfg_attr(not(target_os = "linux"), ignore)]
    #[tokio::test]
    async fn computers_find_each_other() {
        // a port of its own, not the one of a RustInput running here
        let port = 4290;
        let (found_a, mut a_found) = unbounded_channel();
        let (found_b, _b_found) = unbounded_channel();
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let a = spawn(me("A", "fa"), port, true, found_a);
                let _b = spawn(me("B", "fb"), port, true, found_b);
                a.look(true);
                let list = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let list = a_found.recv().await.unwrap();
                        if !list.is_empty() {
                            return list;
                        }
                    }
                })
                .await
                .expect("B is found");
                assert_eq!(list.len(), 1);
                assert_eq!(
                    (list[0].name.as_str(), list[0].fingerprint.as_str()),
                    ("B", "fb")
                );
                assert_eq!(list[0].port, 4242);
                drop(_b);
                // B says goodbye
                let gone = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if a_found.recv().await.unwrap().is_empty() {
                            return;
                        }
                    }
                })
                .await;
                assert!(gone.is_ok(), "B is gone from the list");
            })
            .await;
    }
}
