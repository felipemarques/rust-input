//! Accepting the DTLS connections of the other devices (0.59.0), in place
//! of `webrtc_dtls::listener`. That one made one handshake at a time: a
//! stranger sending a ClientHello every two seconds, and never answering,
//! kept everyone else out. And the UDP demultiplexer under it
//! (`webrtc_util::conn::conn_udp_listener`) kept every address that ever
//! sent one, each with a buffer without limit, so datagrams sent to them
//! filled the memory of the daemon.
//!
//! Here each handshake runs in a task of its own, for at most
//! [`HANDSHAKE_TIMEOUT`]. Handshakes under way are limited, from one address
//! ([`MAX_PENDING_FROM`]) and in all ([`MAX_PENDING`]), and a new one makes
//! room by dropping the oldest under way rather than being refused: the
//! source of a datagram can be forged, and refusing would let someone fill
//! the place of a device with handshakes in its name. A device's own
//! handshake takes milliseconds, so it gets through unless the network is
//! flooded. Connections that got through are at most [`MAX_PEERS`]; at most
//! [`QUEUE`] datagrams wait for a connection to read them; and a connection
//! is forgotten as it closes, or after [`IDLE`] without a datagram (a
//! connected device pings twice a second).
//!
//! A connection forgotten that way only waits from then on, until it is
//! closed, and gives no error (0.66.1): the reader of `webrtc_dtls` reads
//! again at once after any error but a fatal alert, so an error each time
//! kept a core busy for as long as the other device stayed asleep or off.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use tokio::{
    net::UdpSocket,
    sync::{Mutex as AsyncMutex, mpsc},
    task::JoinHandle,
    time::timeout,
};
use webrtc_dtls::{config::Config, conn::DTLSConn};
use webrtc_util::Conn;

/// handshakes under way at once from one address, and in all
pub(crate) const MAX_PENDING_FROM: usize = 4;
pub(crate) const MAX_PENDING: usize = 64;
/// connections that got through their handshake, at most
pub(crate) const MAX_PEERS: usize = 256;
/// datagrams waiting for a connection to read them, at most
pub(crate) const QUEUE: usize = 256;
/// how long a handshake may take
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// a connection that received nothing for this long is gone
pub(crate) const IDLE: Duration = Duration::from_secs(30);
/// the largest datagram read
const MAX_DATAGRAM: usize = 64 * 1024;
/// the first byte of a DTLS record of the handshake, and the size of a header
const HANDSHAKE: u8 = 22;
const RECORD_HEADER: usize = 13;

/// handshakes started per second in all, and from one address (with the
/// same number as a burst): the source can be forged, but the limit is on
/// the start, before anything is copied, spawned or generated
const START_RATE: f64 = 50.0;
const START_RATE_FROM: f64 = 5.0;
/// addresses the limit remembers, at most
const MAX_LIMITED: usize = 1024;

/// a token bucket
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn new(burst: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            at: now,
        }
    }

    /// takes a token, refilled at `rate` per second up to `rate`
    fn take(&mut self, rate: f64, now: Instant) -> bool {
        let passed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + passed * rate).min(rate);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// how fast new handshakes may start, overall and per source address
struct StartLimit {
    all: Bucket,
    from: HashMap<IpAddr, Bucket>,
}

impl StartLimit {
    fn new(now: Instant) -> Self {
        Self {
            all: Bucket::new(START_RATE, now),
            from: HashMap::new(),
        }
    }

    /// whether a handshake from `ip` may start now
    fn allow(&mut self, ip: IpAddr, now: Instant) -> bool {
        if self.from.len() >= MAX_LIMITED && !self.from.contains_key(&ip) {
            // forget those that would be full again by now
            self.from
                .retain(|_, b| now.saturating_duration_since(b.at).as_secs_f64() < 1.0);
            if self.from.len() >= MAX_LIMITED {
                return false;
            }
        }
        let bucket = self
            .from
            .entry(ip)
            .or_insert_with(|| Bucket::new(START_RATE_FROM, now));
        if !bucket.take(START_RATE_FROM, now) {
            return false;
        }
        self.all.take(START_RATE, now)
    }
}

/// a handshake that failed, with the address it came from and, when the
/// certificate of the other side was refused, its fingerprint (0.72.0: it
/// travels with the failure, not in a queue that goes by order)
#[derive(Debug)]
pub(crate) struct Failed {
    pub(crate) error: webrtc_dtls::Error,
    pub(crate) addr: SocketAddr,
    pub(crate) fingerprint: Option<String>,
}

pub(crate) type Accepted = Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), Failed>;

/// the connection of one remote address
struct Slot {
    /// which one, as another may take its address later
    id: u64,
    datagrams: mpsc::Sender<Vec<u8>>,
    /// since when its handshake is under way; `None` once through
    pending: Option<Instant>,
}

/// the connections of the remote addresses
#[derive(Default)]
struct Table {
    slots: Mutex<HashMap<SocketAddr, Slot>>,
}

impl Table {
    /// forgets the connection `id` of `addr`, if it is still the one there
    fn remove(&self, addr: SocketAddr, id: u64) {
        let mut slots = self.slots.lock().expect("lock");
        if slots.get(&addr).is_some_and(|s| s.id == id) {
            slots.remove(&addr);
        }
    }

    fn through(&self, addr: SocketAddr, id: u64) {
        if let Some(slot) = self.slots.lock().expect("lock").get_mut(&addr) {
            if slot.id == id {
                slot.pending = None;
            }
        }
    }
}

/// Whether a handshake from `from` may start, making room for it: the
/// oldest handshake under way from its address, or of all, is dropped (its
/// channel closes, so it fails). Refused only when too many connections got
/// through.
fn make_room(slots: &mut HashMap<SocketAddr, Slot>, from: SocketAddr) -> bool {
    let through = slots.values().filter(|s| s.pending.is_none()).count();
    if through >= MAX_PEERS {
        return false;
    }
    let oldest = |slots: &HashMap<SocketAddr, Slot>, same_ip: bool| {
        slots
            .iter()
            .filter(|(a, _)| !same_ip || a.ip() == from.ip())
            .filter_map(|(a, s)| s.pending.map(|at| (*a, at)))
            .min_by_key(|(_, at)| *at)
            .map(|(a, _)| a)
    };
    let pending_from = slots
        .iter()
        .filter(|(a, s)| a.ip() == from.ip() && s.pending.is_some())
        .count();
    if pending_from >= MAX_PENDING_FROM {
        if let Some(a) = oldest(slots, true) {
            slots.remove(&a);
        }
    }
    if slots.values().filter(|s| s.pending.is_some()).count() >= MAX_PENDING {
        if let Some(a) = oldest(slots, false) {
            slots.remove(&a);
        }
    }
    true
}

/// A connection with one remote address, over the socket of the listener.
struct Peer {
    socket: Arc<UdpSocket>,
    addr: SocketAddr,
    id: u64,
    datagrams: AsyncMutex<mpsc::Receiver<Vec<u8>>>,
    table: Weak<Table>,
}

impl Peer {
    fn forget(&self) {
        if let Some(table) = self.table.upgrade() {
            table.remove(self.addr, self.id);
        }
    }

    /// A connection that is gone: forgotten, and nothing more to read, ever.
    /// Never an error, which the reader of `webrtc_dtls` would answer by
    /// reading again at once, in a loop; it stops when the connection is
    /// closed (by `listen`, when nothing came for a while) or dropped.
    async fn gone(&self) -> webrtc_util::Result<usize> {
        self.forget();
        std::future::pending().await
    }
}

#[async_trait]
impl Conn for Peer {
    async fn connect(&self, _addr: SocketAddr) -> webrtc_util::Result<()> {
        Ok(())
    }

    async fn recv(&self, buf: &mut [u8]) -> webrtc_util::Result<usize> {
        let mut datagrams = self.datagrams.lock().await;
        match timeout(IDLE, datagrams.recv()).await {
            Ok(Some(datagram)) => {
                let n = datagram.len().min(buf.len());
                buf[..n].copy_from_slice(&datagram[..n]);
                Ok(n)
            }
            // the slot was dropped (forgotten, or room made for another
            // handshake)
            Ok(None) => self.gone().await,
            Err(_) => {
                log::debug!("{}: nothing for {} s, closed", self.addr, IDLE.as_secs());
                self.gone().await
            }
        }
    }

    async fn recv_from(&self, buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        Ok((self.recv(buf).await?, self.addr))
    }

    async fn send(&self, buf: &[u8]) -> webrtc_util::Result<usize> {
        Ok(self.socket.send_to(buf, self.addr).await?)
    }

    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> webrtc_util::Result<usize> {
        Ok(self.socket.send_to(buf, target).await?)
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(self.addr)
    }

    async fn close(&self) -> webrtc_util::Result<()> {
        self.forget();
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// Listens for DTLS on `addr`; the connections that got through their
/// handshake, and the handshakes that failed, come out of [`accept`].
/// Stops when dropped.
///
/// [`accept`]: DtlsListener::accept
pub(crate) struct DtlsListener {
    accepted: mpsc::Receiver<Accepted>,
    task: JoinHandle<()>,
    addr: SocketAddr,
}

impl DtlsListener {
    pub(crate) async fn bind(addr: SocketAddr, config: Config) -> io::Result<Self> {
        let socket = Arc::new(UdpSocket::bind(addr).await?);
        let addr = socket.local_addr()?;
        let (accepted_tx, accepted) = mpsc::channel(MAX_PEERS);
        let task = tokio::spawn(demux(socket, Arc::default(), config, accepted_tx));
        Ok(Self {
            accepted,
            task,
            addr,
        })
    }

    /// where it listens (the port, when it was 0)
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// the next connection, or handshake that failed
    pub(crate) async fn accept(&mut self) -> Option<Accepted> {
        self.accepted.recv().await
    }
}

impl Drop for DtlsListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn demux(
    socket: Arc<UdpSocket>,
    table: Arc<Table>,
    config: Config,
    accepted: mpsc::Sender<Accepted>,
) {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut next_id = 0u64;
    let mut limit = StartLimit::new(Instant::now());
    let mut limited = 0u64;
    let mut last_report = Instant::now();
    loop {
        let (n, from) = match socket.recv_from(&mut buf).await {
            Ok(received) => received,
            Err(e) => {
                // an ICMP error of an earlier send, on some systems
                log::debug!("dtls: {e}");
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        let known = table
            .slots
            .lock()
            .expect("lock")
            .get(&from)
            .map(|s| s.datagrams.clone());
        if let Some(datagrams) = known {
            // full: dropped, as the network could have
            let _ = datagrams.try_send(buf[..n].to_vec());
            continue;
        }
        // only a handshake opens a connection
        if n < RECORD_HEADER || buf[0] != HANDSHAKE {
            continue;
        }
        // not too fast, and before anything is copied or spawned
        let now = Instant::now();
        if !limit.allow(from.ip(), now) {
            limited += 1;
            if now.duration_since(last_report) >= Duration::from_secs(60) {
                log::info!("dtls: {limited} handshakes dropped for starting too fast");
                limited = 0;
                last_report = now;
            }
            continue;
        }
        let datagram = buf[..n].to_vec();
        next_id += 1;
        let id = next_id;
        let (tx, rx) = mpsc::channel(QUEUE);
        {
            let mut slots = table.slots.lock().expect("lock");
            if !make_room(&mut slots, from) {
                log::debug!("dtls: {from} refused, {} connections open", slots.len());
                continue;
            }
            slots.insert(
                from,
                Slot {
                    id,
                    datagrams: tx.clone(),
                    pending: Some(Instant::now()),
                },
            );
        }
        let _ = tx.try_send(datagram);
        drop(tx);
        let peer = Arc::new(Peer {
            socket: socket.clone(),
            addr: from,
            id,
            datagrams: AsyncMutex::new(rx),
            table: Arc::downgrade(&table),
        });
        // the fingerprint of the certificate this handshake refuses
        let refused: Arc<Mutex<Option<String>>> = Arc::default();
        let mut config = config.clone();
        if let Some(inner) = config.verify_peer_certificate.take() {
            let refused = refused.clone();
            config.verify_peer_certificate = Some(Arc::new(move |certs, chains| {
                let result = inner(certs, chains);
                if let ([cert], Err(_)) = (certs, &result) {
                    *refused.lock().expect("lock") =
                        Some(crate::crypto::generate_fingerprint(cert));
                }
                result
            }));
        }
        let (accepted, table) = (accepted.clone(), table.clone());
        tokio::spawn(async move {
            match timeout(HANDSHAKE_TIMEOUT, DTLSConn::new(peer, config, false, None)).await {
                Ok(Ok(conn)) => {
                    table.through(from, id);
                    let conn: Arc<dyn Conn + Send + Sync> = Arc::new(conn);
                    let _ = accepted.send(Ok((conn, from))).await;
                }
                Ok(Err(error)) => {
                    table.remove(from, id);
                    let fingerprint = refused.lock().expect("lock").take();
                    let failed = Failed {
                        error,
                        addr: from,
                        fingerprint,
                    };
                    let _ = accepted.send(Err(failed)).await;
                }
                Err(_) => {
                    table.remove(from, id);
                    log::debug!("dtls: {from} did not finish its handshake in time");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn peer(rx: mpsc::Receiver<Vec<u8>>, table: &Arc<Table>) -> Peer {
        Peer {
            socket: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            addr: "127.0.0.1:9".parse().unwrap(),
            id: 1,
            datagrams: AsyncMutex::new(rx),
            table: Arc::downgrade(table),
        }
    }

    /// The reader of webrtc-dtls reads again at once after an error: a
    /// closed connection returning one kept a core busy (0.66.1).
    #[tokio::test]
    async fn a_closed_connection_waits_instead_of_failing() {
        let table = Arc::new(Table::default());
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let peer = peer(rx, &table).await;
        let mut buf = [0u8; 16];
        for _ in 0..3 {
            let read = timeout(Duration::from_millis(30), peer.recv(&mut buf)).await;
            assert!(read.is_err(), "a closed connection answered {read:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_is_forgotten_and_waits() {
        let table = Arc::new(Table::default());
        let (tx, rx) = mpsc::channel(4);
        let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        table.slots.lock().unwrap().insert(addr, slot(1, None));
        let peer = peer(rx, &table).await;
        let mut buf = [0u8; 16];
        tx.try_send(vec![1, 2, 3]).unwrap();
        assert_eq!(peer.recv(&mut buf).await.unwrap(), 3);
        let read = timeout(IDLE * 3, peer.recv(&mut buf)).await;
        assert!(read.is_err(), "an idle connection answered {read:?}");
        assert!(
            !table.slots.lock().unwrap().contains_key(&addr),
            "not forgotten"
        );
        drop(tx);
    }

    #[test]
    fn handshakes_start_at_a_limited_rate() {
        let start = Instant::now();
        let mut limit = StartLimit::new(start);
        let one: IpAddr = "192.168.1.7".parse().unwrap();
        let other: IpAddr = "192.168.1.8".parse().unwrap();
        let passed = (0..20).filter(|_| limit.allow(one, start)).count();
        assert_eq!(passed, START_RATE_FROM as usize);
        // another address is not held back by it
        assert!(limit.allow(other, start));
        // a second later it has its tokens again
        let later = start + Duration::from_secs(1);
        assert!(limit.allow(one, later));
        // all together: no more than the overall rate
        let mut limit = StartLimit::new(start);
        let passed = (0..=255u8)
            .flat_map(|a| (0..4u8).map(move |b| IpAddr::from([10, 0, b, a])))
            .filter(|ip| limit.allow(*ip, start))
            .count();
        assert_eq!(passed, START_RATE as usize);
    }

    fn slot(id: u64, pending: Option<Instant>) -> Slot {
        let (datagrams, _) = mpsc::channel(1);
        Slot {
            id,
            datagrams,
            pending,
        }
    }

    #[test]
    fn a_new_handshake_makes_room_rather_than_being_refused() {
        let at = |ip: u8, port: u16| SocketAddr::from(([192, 168, 1, ip], port));
        let start = Instant::now();
        let mut slots = HashMap::new();
        // handshakes in the name of .7, never finished (its address forged)
        for port in 0..MAX_PENDING_FROM as u16 {
            assert!(make_room(&mut slots, at(7, port)));
            let when = start + Duration::from_millis(u64::from(port));
            slots.insert(at(7, port), slot(u64::from(port), Some(when)));
        }
        // .7 itself: the oldest under way makes room
        assert!(make_room(&mut slots, at(7, 9999)));
        assert!(!slots.contains_key(&at(7, 0)));
        assert_eq!(slots.len(), MAX_PENDING_FROM - 1);
        // connections that got through are not dropped for handshakes
        let mut slots: HashMap<_, _> = (0..MAX_PEERS as u16)
            .map(|p| (at(9, p), slot(u64::from(p), None)))
            .collect();
        assert!(!make_room(&mut slots, at(10, 1)), "too many through");
        assert_eq!(slots.len(), MAX_PEERS);
    }
}
