//! File transfers between devices.
//!
//! Copied files go to another device over a channel of their own: TLS over
//! TCP, on the same port number as the input channel, so a large transfer
//! does not hold up mouse and keyboard. The connecting side of the input
//! channel opens it as soon as the peer announced the feature, and both
//! directions share it. Both sides authenticate with the certificate of the
//! input channel (see [`tls`]).
//!
//! Files are sent when the user picks "Copy to RustInput" in a file manager
//! (see [`menu`]), and, if enabled, whenever the pointer moves to another
//! device while files are copied. Transfers to a device run one after the
//! other and the files of a transfer one by one. Received files land in a
//! folder of their own (see [`store`]) and the clipboard then points at them
//! as cut files: pasting moves them out of that folder to wherever the user
//! pastes, so nothing is left behind. Everything is written to a log (see
//! [`journal`]).
//!
//! With a device that announced `CAP_FILE_RESUME` (0.37.0) a transfer whose
//! connection is lost is not given up: the receiver keeps what arrived, the
//! sender keeps the transfer, and once they are connected again it goes on
//! from the first byte that is missing (see [`store`]).

mod history;
mod journal;
mod manifest;
pub(crate) mod menu;
mod net;
mod receive;
mod send;
mod store;
pub(crate) mod tls;
mod wire;

pub(crate) use manifest::files_key;
pub(crate) use tls::AuthorizedKeys;

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fs, io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use local_channel::mpsc::{Receiver, Sender, channel};
use rustinput_ipc::{
    LEFT_OUT_CHANGED, LEFT_OUT_GONE, LEFT_OUT_UNREADABLE, LeftOut, TransferInfo, TransferState,
    human_size,
};
use tokio::{
    io::{AsyncWriteExt, ReadHalf, WriteHalf},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::{JoinHandle, spawn_local},
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use webrtc_dtls::crypto::Certificate;

use self::{history::*, receive::*, send::*};
use crate::{
    arrangement::{self, Arrangement},
    clipboard::{ClipboardHandle, ClipboardMsg, Peer},
    crypto,
    pairing::{self, Pairing},
};
use journal::Journal;
use manifest::Manifest;
use wire::{CHUNK_SIZE, Entry, Frame, Position};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_DELAY: Duration = Duration::from_secs(5);
const REPORT_INTERVAL: Duration = Duration::from_millis(250);
/// File managers may start one process per selected item for "Copy to
/// RustInput" (Explorer does): what arrives within this time goes together.
const MERGE_DELAY: Duration = Duration::from_millis(700);
/// how often received files are checked for having been pasted
const WATCH_INTERVAL: Duration = Duration::from_secs(1);
/// Received files that left the clipboard unpasted are removed after this
/// long: pasting them as a copy may still be reading them.
const REPLACED_GRACE: Duration = Duration::from_secs(10 * 60);
/// finished transfers kept for the transfers window
const MAX_HISTORY: usize = 100;
/// frames waiting to be written on a connection, data has to wait for room
const WRITE_QUEUE: usize = 8;
/// why a transfer stopped when its connection went away
const LOST: &str = "the connection was lost";
/// A resumable transfer offered again by itself that had arrived already
/// (its `Complete` was lost with the connection): the sender takes this
/// `Decline` for the `Complete`.
const ALREADY_RECEIVED: &str = "already received";
/// how long the device of a waiting transfer is tried every
/// [`RECONNECT_DELAY`], then every [`STANDBY_DELAY`]
const STANDBY_EAGER: Duration = Duration::from_secs(2 * 60);
const STANDBY_DELAY: Duration = Duration::from_secs(60);
/// how long an offer waits for another connection that held the same
/// transfer to be closed
const PREEMPT_WAIT: Duration = Duration::from_secs(3);

type Stream = TlsStream<TcpStream>;

/// the files of a transfer with their sizes, for the log
type Listing = Vec<(String, u64)>;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Files sent by themselves that are larger than the user wants to receive
/// without being asked (see [`FilesHandle::set_ask_above`]): the service asks
/// the window, and answers on `reply`.
pub(crate) struct Ask {
    /// to tell the answer apart
    pub(crate) id: u64,
    /// the sending device
    pub(crate) peer: String,
    pub(crate) files: u32,
    pub(crate) bytes: u64,
    pub(crate) reply: oneshot::Sender<bool>,
}

/// a device that takes part in file transfers
#[derive(Clone, Debug)]
pub(crate) struct PeerInfo {
    pub(crate) peer: Peer,
    /// fingerprint of its certificate, which its file channel must present
    pub(crate) fingerprint: String,
    /// where its file channel listens, for devices this one connects to
    pub(crate) connect_to: Option<SocketAddr>,
    /// its transfers go on where they stopped (`CAP_FILE_RESUME`)
    pub(crate) resume: bool,
}

impl PeerInfo {
    /// whether this device opens the file channel to the peer
    fn initiated(&self) -> bool {
        matches!(self.peer, Peer::Outgoing(_))
    }
}

enum Request {
    AddPeer(PeerInfo),
    RemovePeer(Peer),
    Send(Peer, Vec<PathBuf>, bool),
    AskAbove(u64),
    SendNow(Vec<PathBuf>),
    Cancel(u64),
    CancelAll,
    RemoveReceived,
    ChangePort(u16),
}

/// what the rest of the service uses to talk to the file transfers
#[derive(Clone)]
pub(crate) struct FilesHandle {
    tx: Sender<Request>,
}

impl FilesHandle {
    fn request(&self, request: Request) {
        // the task only ends together with the service
        let _ = self.tx.send(request);
    }

    /// the peer announced file transfers
    pub(crate) fn add_peer(&self, info: PeerInfo) {
        self.request(Request::AddPeer(info));
    }

    pub(crate) fn remove_peer(&self, peer: Peer) {
        self.request(Request::RemovePeer(peer));
    }

    /// sends the copied `paths` (files and folders) to the peer
    /// `automatic`: because they were copied when the pointer moved there,
    /// not because the user chose to send them
    pub(crate) fn send(&self, peer: Peer, paths: Vec<PathBuf>, automatic: bool) {
        self.request(Request::Send(peer, paths, automatic));
    }

    /// files sent by themselves larger than this many bytes are received
    /// only when the user says so, 0: never asked
    pub(crate) fn set_ask_above(&self, bytes: u64) {
        self.request(Request::AskAbove(bytes));
    }

    /// sends `paths` to every connected device right away ("Copy to
    /// RustInput"), together with what follows within [`MERGE_DELAY`]
    pub(crate) fn send_now(&self, paths: Vec<PathBuf>) {
        self.request(Request::SendNow(paths));
    }

    /// cancels the transfer with the id it was reported with
    pub(crate) fn cancel(&self, id: u64) {
        self.request(Request::Cancel(id));
    }

    pub(crate) fn cancel_all(&self) {
        self.request(Request::CancelAll);
    }

    /// removes the received files that were not pasted
    pub(crate) fn remove_received(&self) {
        self.request(Request::RemoveReceived);
    }

    pub(crate) fn change_port(&self, port: u16) {
        self.request(Request::ChangePort(port));
    }
}

/// Starts the file transfers. Whenever the transfers change, their state is
/// sent to `reports`. The TCP port also takes pairing (see [`pairing`]); file
/// channels only if `enabled`.
// one argument per thing the TCP port answers for
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    cert: Certificate,
    authorized: AuthorizedKeys,
    port: u16,
    clipboard: ClipboardHandle,
    reports: Sender<Vec<TransferInfo>>,
    asks: Sender<Ask>,
    pairing: Pairing,
    arrangement: Arrangement,
    enabled: bool,
) -> FilesHandle {
    let (tx, requests) = channel();
    let (internal_tx, internal_rx) = channel();
    let received_dir = rustinput_ipc::received_dir().filter(|_| enabled);
    match &received_dir {
        // nothing of an earlier run is on the clipboard anymore
        // as the user: as SYSTEM, a link put into the folder between looking
        // and removing would have SYSTEM remove elsewhere (0.60.0)
        Some(dir) => {
            if let Err(e) = as_user(|| {
                store::cleanup(dir, 0);
                Ok(())
            }) {
                log::warn!("the received files are not cleaned up: {e}");
            }
        }
        None if enabled => log::warn!("no folder for received files, they will be refused"),
        None => {}
    }
    let acceptor = match tls::server_config(&cert) {
        Ok(config) => Some(TlsAcceptor::from(config)),
        Err(e) => {
            log::warn!("file channel: can not accept connections: {e}");
            None
        }
    };
    let mut task = Task {
        requests,
        internal_rx,
        internal_tx,
        reports,
        asks,
        ask_above: Default::default(),
        clipboard,
        cert,
        authorized,
        acceptor,
        listener: None,
        pairing,
        arrangement,
        enabled,
        received_dir,
        journal: Journal::open(),
        peers: HashMap::new(),
        conns: HashMap::new(),
        connecting: HashSet::new(),
        outgoing: Vec::new(),
        incoming: HashMap::new(),
        standby: HashMap::new(),
        busy: Default::default(),
        refused: Default::default(),
        received_tags: Default::default(),
        history: Vec::new(),
        explicit: Vec::new(),
        explicit_at: None,
        next_transfer: 0,
        next_uid: 1,
        next_conn: 0,
        last_live: None,
        history_cache: Vec::new(),
        dirty: true,
    };
    task.listen(port);
    spawn_local(task.run());
    FilesHandle { tx }
}

/// progress of a transfer, shared with the task moving its data
#[derive(Clone, Debug, Default)]
struct Progress {
    files: u32,
    files_done: u32,
    bytes: u64,
    bytes_done: u64,
    current: Option<String>,
    /// went on where it stopped: the bytes there already, and when
    resumed: Option<(u64, u64)>,
    /// what did not go or come as it was, and why
    left_out: Vec<LeftOut>,
}

/// the transfer the reader of a connection is receiving
#[derive(Clone, Debug)]
struct Receive {
    id: u32,
    started_ms: u64,
    progress: Progress,
    /// resumable: "<fingerprint>/<key>", and the folder kept to go on with
    kept: Option<(String, PathBuf)>,
}

/// The last [`Recent::CAP`] tags noted, the oldest forgotten first: what is
/// kept per transfer for the whole run would only grow.
#[derive(Default)]
struct Recent {
    set: HashSet<String>,
    order: std::collections::VecDeque<String>,
}

impl Recent {
    const CAP: usize = 1024;

    fn insert(&mut self, tag: String) {
        if !self.set.insert(tag.clone()) {
            return;
        }
        self.order.push_back(tag);
        while self.order.len() > Self::CAP {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
    }

    fn contains(&self, tag: &str) -> bool {
        self.set.contains(tag)
    }

    fn remove(&mut self, tag: &str) {
        if self.set.remove(tag) {
            self.order.retain(|t| t != tag);
        }
    }
}

/// Keys of resumable transfers being received right now, "<fingerprint of
/// the sender>/<key>": the same files offered over a second connection are
/// not written into the same folder. Removed when dropped.
struct Busy {
    keys: Rc<RefCell<HashSet<String>>>,
    tag: String,
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.keys.borrow_mut().remove(&self.tag);
    }
}

struct Conn {
    fingerprint: String,
    /// this device opened the connection
    initiated: bool,
    /// where it connected to, if it opened it
    addr: Option<SocketAddr>,
    writer: mpsc::Sender<Frame>,
    receiving: Rc<RefCell<Option<Receive>>>,
    tasks: [JoinHandle<()>; 2],
}

impl Drop for Conn {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// a transfer being received, by connection and id on it
struct IncomingInfo {
    uid: u64,
    started_ms: u64,
    listing: Listing,
}

enum Internal {
    Connected {
        fingerprint: String,
        initiated: bool,
        addr: Option<SocketAddr>,
        stream: Box<Stream>,
    },
    ConnectFailed {
        fingerprint: String,
    },
    Retry {
        fingerprint: String,
    },
    Scanned {
        id: u32,
        manifest: Result<Manifest, String>,
    },
    /// a frame about a transfer this device sends
    Frame {
        conn: u64,
        frame: Frame,
    },
    Streamed {
        id: u32,
        result: Result<(), String>,
    },
    /// a transfer is coming in
    Receiving {
        conn: u64,
        id: u32,
        started_ms: u64,
        listing: Listing,
        /// resumable: "<fingerprint>/<key>"
        tag: Option<String>,
        /// it goes on at this many bytes
        resumed: Option<u64>,
    },
    Received {
        conn: u64,
        id: u32,
        paths: Vec<PathBuf>,
        progress: Progress,
    },
    ReceiveFailed {
        conn: u64,
        id: u32,
        reason: String,
        progress: Progress,
    },
    Closed {
        conn: u64,
    },
    /// a transfer offered on `conn` is large and was sent by itself: the
    /// user decides
    Ask {
        conn: u64,
        files: u32,
        bytes: u64,
        reply: oneshot::Sender<bool>,
    },
    /// The resumable transfer "<fingerprint>/<key>" is offered again on
    /// `conn` while another connection still receives it: that one is dead
    /// without knowing it (the sender only offers it on one connection at a
    /// time), and is closed.
    Preempt {
        conn: u64,
        tag: String,
    },
    /// Files were removed on a thread that may block (see
    /// [`Task::remove_blocking`]); `error` if they could not be.
    Removed {
        what: String,
        error: Option<String>,
    },
    /// A transfer kept to go on with was put aside by a new offer on its
    /// connection: it is told like one interrupted (0.58.0), so the user
    /// sees it and can remove it, rather than its folder staying unseen.
    Replaced {
        conn: u64,
        receive: Receive,
    },
}

struct Task {
    requests: Receiver<Request>,
    internal_rx: Receiver<Internal>,
    internal_tx: Sender<Internal>,
    reports: Sender<Vec<TransferInfo>>,
    /// large transfers sent by themselves, for the user to decide
    asks: Sender<Ask>,
    /// see [`FilesHandle::set_ask_above`]
    ask_above: Rc<Cell<u64>>,
    clipboard: ClipboardHandle,
    cert: Certificate,
    authorized: AuthorizedKeys,
    acceptor: Option<TlsAcceptor>,
    listener: Option<JoinHandle<()>>,
    pairing: Pairing,
    arrangement: Arrangement,
    /// file channels are taken
    enabled: bool,
    received_dir: Option<PathBuf>,
    journal: Journal,
    peers: HashMap<Peer, PeerInfo>,
    conns: HashMap<u64, Conn>,
    /// fingerprints a connection is being opened to
    connecting: HashSet<String>,
    outgoing: Vec<Outgoing>,
    incoming: HashMap<(u64, u32), IncomingInfo>,
    /// Where to connect to again while a resumable transfer with a device
    /// waits for its connection, by fingerprint: when the input channel is
    /// gone as well, the device is no longer among `peers`, and the
    /// transfer would only go on once the pointer crosses to it.
    standby: HashMap<String, (SocketAddr, Instant)>,
    /// resumable transfers being received, see [`Busy`]
    busy: Rc<RefCell<HashSet<String>>>,
    /// resumable transfers cancelled here, "<fingerprint>/<key>": offered
    /// again, they are refused
    refused: Rc<RefCell<Recent>>,
    /// resumable transfers received in this run
    received_tags: Rc<RefCell<Recent>>,
    history: Vec<Record>,
    /// chosen in a file manager, waiting for the rest of the selection
    explicit: Vec<PathBuf>,
    explicit_at: Option<tokio::time::Instant>,
    next_transfer: u32,
    next_uid: u64,
    next_conn: u64,
    /// the transfers under way as last reported
    last_live: Option<Vec<TransferInfo>>,
    /// the finished ones as last reported, kept so that they are not copied
    /// again while they do not change
    history_cache: Vec<TransferInfo>,
    /// something changed since the history was last looked at
    dirty: bool,
}

impl Task {
    async fn run(mut self) {
        let mut report = tokio::time::interval(REPORT_INTERVAL);
        report.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut watch = tokio::time::interval(WATCH_INTERVAL);
        watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let merge = self.explicit_at;
            tokio::select! {
                request = self.requests.recv() => match request {
                    Some(request) => {
                        self.dirty = true;
                        self.request(request)
                    }
                    None => break,
                },
                Some(event) = self.internal_rx.recv() => {
                    self.dirty = true;
                    self.internal(event).await
                }
                _ = tokio::time::sleep_until(merge.unwrap_or_else(tokio::time::Instant::now)), if merge.is_some() => {
                    self.dirty = true;
                    self.send_explicit();
                }
                _ = watch.tick() => self.watch_received(),
                _ = report.tick() => self.report(),
            }
        }
    }

    fn uid(&mut self) -> u64 {
        let uid = self.next_uid;
        self.next_uid += 1;
        uid
    }

    /// name of the device with `fingerprint`, as authorized on this one
    fn name(&self, fingerprint: &str) -> String {
        self.authorized
            .read()
            .expect("lock")
            .get(fingerprint)
            .cloned()
            .unwrap_or_else(|| fingerprint.chars().take(11).collect())
    }

    fn conn_for(&self, fingerprint: &str, initiated: bool) -> Option<u64> {
        self.conns
            .iter()
            .find(|(_, c)| c.fingerprint == fingerprint && c.initiated == initiated)
            .map(|(&id, _)| id)
    }

    fn request(&mut self, request: Request) {
        match request {
            Request::AddPeer(info) => {
                log::debug!("file transfers with {}", info.peer);
                let connect =
                    info.connect_to.is_some() && self.conn_for(&info.fingerprint, true).is_none();
                let fingerprint = info.fingerprint.clone();
                self.peers.insert(info.peer, info);
                if connect {
                    self.connect(fingerprint);
                }
                self.start_next();
            }
            Request::RemovePeer(peer) => {
                self.peers.remove(&peer);
                // transfers still waiting for this device are dropped, running
                // ones finish or fail with their connection; resumable ones
                // wait for the device to be back
                let waiting: Vec<u32> = self
                    .outgoing
                    .iter()
                    .filter(|o| o.peer == peer && o.conn().is_none() && !o.resume)
                    .map(|o| o.id)
                    .collect();
                for id in waiting {
                    self.fail_outgoing(id, "the device disconnected".into());
                }
            }
            Request::Send(peer, paths, automatic) => self.send(peer, paths, automatic),
            Request::AskAbove(bytes) => self.ask_above.set(bytes),
            Request::SendNow(paths) => {
                self.explicit.extend(paths);
                self.explicit_at = Some(tokio::time::Instant::now() + MERGE_DELAY);
            }
            Request::Cancel(uid) => self.cancel(uid),
            Request::CancelAll => self.cancel_all(),
            Request::RemoveReceived => self.remove_received(),
            Request::ChangePort(port) => self.listen(port),
        }
    }

    async fn internal(&mut self, event: Internal) {
        match event {
            Internal::Connected {
                fingerprint,
                initiated,
                addr,
                stream,
            } => self.connected(fingerprint, initiated, addr, *stream),
            Internal::ConnectFailed { fingerprint } => {
                self.connecting.remove(&fingerprint);
                self.retry_later(fingerprint);
            }
            Internal::Retry { fingerprint } => {
                if self.conn_for(&fingerprint, true).is_none() {
                    self.connect(fingerprint);
                }
            }
            Internal::Scanned { id, manifest } => match manifest {
                Ok(manifest) => {
                    let peer = self
                        .outgoing
                        .iter()
                        .find(|o| o.id == id)
                        .map(|o| self.name(&o.fingerprint));
                    if let (Some(peer), Some(o)) =
                        (peer, self.outgoing.iter_mut().find(|o| o.id == id))
                    {
                        *o.progress.borrow_mut() = Progress {
                            files: manifest.files() as u32,
                            bytes: manifest.bytes(),
                            left_out: manifest.left_out.clone(),
                            ..Default::default()
                        };
                        o.listing = listing(&manifest.entries);
                        let text = format!(
                            "↑ to {peer}: sending {}, {}",
                            files(manifest.files() as u32),
                            human_size(manifest.bytes())
                        );
                        if o.resume {
                            o.key = Some(manifest::resume_key(&manifest));
                        }
                        o.manifest = Some(Rc::new(manifest));
                        o.state = OutState::Waiting;
                        self.journal.write(&text);
                    }
                    self.start_next();
                }
                Err(reason) => self.fail_outgoing(id, reason),
            },
            Internal::Frame { conn, frame } => self.frame(conn, frame).await,
            Internal::Streamed { id, result } => match result {
                Ok(()) => {
                    if let Some(o) = self.outgoing.iter_mut().find(|o| o.id == id) {
                        if let OutState::Streaming(conn, _) = o.state {
                            o.state = OutState::Streamed(conn);
                        }
                    }
                }
                Err(reason) => {
                    let Some(o) = self.outgoing.iter().find(|o| o.id == id) else {
                        return;
                    };
                    // its connection was closed meanwhile, which interrupted it
                    if !matches!(o.state, OutState::Streaming(..)) {
                        return;
                    }
                    let resumable = o.key.is_some();
                    if resumable && reason == LOST {
                        self.interrupt(id);
                    } else {
                        self.send_frame(id, |id| Frame::Cancel { id }).await;
                        self.fail_outgoing(id, reason);
                    }
                }
            },
            Internal::Receiving {
                conn,
                id,
                started_ms,
                listing,
                tag,
                resumed,
            } => {
                let bytes = listing.iter().map(|(_, size)| size).sum();
                let text = match resumed {
                    Some(at) => format!(
                        "↓ from {}: going on with {}, {}, at {}",
                        self.conn_name(conn),
                        files(listing.len() as u32),
                        human_size(bytes),
                        human_size(at)
                    ),
                    None => format!(
                        "↓ from {}: receiving {}, {}",
                        self.conn_name(conn),
                        files(listing.len() as u32),
                        human_size(bytes)
                    ),
                };
                self.journal.write(&text);
                // the interrupted transfer goes on under the same id
                let earlier = tag.and_then(|tag| {
                    self.history.iter().position(|r| {
                        r.info.state == TransferState::Interrupted
                            && r.kept.as_ref().is_some_and(|(t, _)| *t == tag)
                    })
                });
                if let Some(index) = earlier {
                    let record = self.history.remove(index);
                    self.incoming.insert(
                        (conn, id),
                        IncomingInfo {
                            uid: record.info.id,
                            started_ms,
                            listing: Vec::new(),
                        },
                    );
                }
                let info = self.incoming_info(conn, id, started_ms);
                info.listing = listing;
            }
            Internal::Received {
                conn,
                id,
                paths,
                progress,
            } => self.received(conn, id, paths, progress),
            Internal::ReceiveFailed {
                conn,
                id,
                reason,
                progress,
            } => {
                let peer = self.conn_name(conn);
                log::warn!("receiving files from {peer} failed: {reason}");
                self.receive_failed(conn, id, peer, progress, reason);
            }
            Internal::Closed { conn } => self.closed(conn),
            Internal::Ask {
                conn,
                files,
                bytes,
                reply,
            } => {
                let id = self.uid();
                let peer = self.conn_name(conn);
                log::info!("{peer} sends {} by itself: asking", human_size(bytes));
                let ask = Ask {
                    id,
                    peer,
                    files,
                    bytes,
                    reply,
                };
                // without the service the answer is no
                let _ = self.asks.send(ask);
            }
            Internal::Removed { what, error } => {
                if let Some(error) = error {
                    log::warn!("could not remove {what}: {error}");
                }
            }
            Internal::Replaced { conn, receive } => {
                if let Some(kept) = receive.kept {
                    let peer = self.conn_name(conn);
                    self.receive_interrupted(conn, receive.id, peer, receive.progress, kept);
                }
            }
            Internal::Preempt { conn, tag } => {
                let stale: Vec<u64> = self
                    .conns
                    .iter()
                    .filter(|(&c, _)| c != conn)
                    .filter(|(_, c)| {
                        c.receiving
                            .borrow()
                            .as_ref()
                            .and_then(|r| r.kept.as_ref())
                            .is_some_and(|(t, _)| *t == tag)
                    })
                    .map(|(&c, _)| c)
                    .collect();
                for c in stale {
                    log::info!("file channel: the transfer goes on over a newer connection");
                    self.closed(c);
                }
            }
        }
    }

    /// cancels the transfer reported with `uid`
    fn cancel(&mut self, uid: u64) {
        if let Some(id) = self.outgoing.iter().find(|o| o.uid == uid).map(|o| o.id) {
            self.cancel_outgoing(id);
            return;
        }
        let incoming = self
            .incoming
            .iter()
            .find(|(_, i)| i.uid == uid)
            .map(|(&key, _)| key);
        // the sender answers with Cancel, then the reader discards the files
        if let Some(c) = incoming.and_then(|(conn, id)| self.conns.get(&conn).map(|c| (c, id))) {
            let _ = c.0.writer.try_send(Frame::Abort { id: c.1 });
            return;
        }
        // interrupted here: what was kept goes, and the sender is refused
        // when it offers the files again
        let interrupted = self
            .history
            .iter()
            .position(|r| r.info.id == uid && r.info.state == TransferState::Interrupted);
        if let Some(index) = interrupted {
            let record = &mut self.history[index];
            let kept = record.kept.take();
            record.info.state = TransferState::Failed("cancelled".into());
            record.info.finished_ms = Some(now_ms());
            let text = format!(
                "↓ from {}: {} cancelled, what had arrived is removed",
                record.info.peer,
                files(record.info.files)
            );
            self.journal.write(&text);
            if let Some((tag, root)) = kept {
                self.remove_partial_blocking(root);
                self.refused.borrow_mut().insert(tag);
            }
        }
    }

    fn cancel_all(&mut self) {
        let ids: Vec<u32> = self.outgoing.iter().map(|o| o.id).collect();
        for id in ids {
            self.cancel_outgoing(id);
        }
        for conn in self.conns.values() {
            if let Some(receive) = conn.receiving.borrow().as_ref() {
                let _ = conn.writer.try_send(Frame::Abort { id: receive.id });
            }
        }
        let interrupted: Vec<u64> = self
            .history
            .iter()
            .filter(|r| r.info.state == TransferState::Interrupted && r.kept.is_some())
            .map(|r| r.info.id)
            .collect();
        for uid in interrupted {
            self.cancel(uid);
        }
    }

    fn conn_name(&self, conn: u64) -> String {
        self.conns
            .get(&conn)
            .map(|c| self.name(&c.fingerprint))
            .unwrap_or_default()
    }
}

/// "1 file", "3 files"
fn files(n: u32) -> String {
    if n == 1 {
        "1 file".to_owned()
    } else {
        format!("{n} files")
    }
}

/// the files of a transfer with their sizes
fn listing(entries: &[Entry]) -> Listing {
    entries
        .iter()
        .filter(|e| !e.dir)
        .map(|e| (e.path.clone(), e.size))
        .collect()
}

/// Runs `f` with the rights of the user logged on: when RustInput runs as
/// SYSTEM, the files it sends are listed and opened as that user, so no
/// program can have it send what the user may not read.
fn as_user<T>(f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    {
        crate::windows_system::as_session_user(f)
    }
    #[cfg(not(windows))]
    {
        f()
    }
}

#[cfg(test)]
mod task_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn at(file: u32, offset: u64, tail: &[u8]) -> Position {
        Position {
            file,
            offset,
            tail: if tail.is_empty() {
                [0; wire::TAIL_HASH]
            } else {
                Sha256::digest(tail).into()
            },
        }
    }

    #[tokio::test]
    async fn the_sender_goes_on_where_the_receiver_has_the_same_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Pasta");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("a.bin"), b"0123456789").unwrap();
        fs::write(folder.join("b.bin"), b"abcdef").unwrap();
        let manifest = manifest::scan(std::slice::from_ref(&folder)).unwrap();
        // the receiver has a.bin and "abc" of b.bin
        let from = resume_at(&manifest, at(1, 3, b"abc")).await.unwrap();
        assert_eq!((from.file, from.offset), (1, 3));
        // what it has is not this file: b.bin again
        let from = resume_at(&manifest, at(1, 3, b"xyz")).await.unwrap();
        assert_eq!((from.file, from.offset), (1, 0));
        // longer than the file, or nothing of it
        let from = resume_at(&manifest, at(1, 99, b"abc")).await.unwrap();
        assert_eq!((from.file, from.offset), (1, 0));
        let from = resume_at(&manifest, at(0, 0, b"")).await.unwrap();
        assert_eq!(from, Position::default());
        // everything arrived
        let from = resume_at(&manifest, at(2, 0, b"")).await.unwrap();
        assert_eq!((from.file, from.offset), (2, 0));
        assert!(resume_at(&manifest, at(3, 0, b"")).await.is_err());
        // a file that changed since it was copied is had from its start,
        // which skips it
        fs::write(folder.join("b.bin"), b"abcdefgh").unwrap();
        let from = resume_at(&manifest, at(1, 3, b"abc")).await.unwrap();
        assert_eq!((from.file, from.offset), (1, 0));
    }

    /// the frames `stream` sends for `manifest`, and its progress
    async fn streamed(
        manifest: &Manifest,
        resumable: bool,
    ) -> (Vec<Frame>, Progress, Result<(), String>) {
        let (writer, mut frames) = mpsc::channel(64);
        let progress = Rc::new(RefCell::new(Progress {
            files: manifest.files() as u32,
            bytes: manifest.bytes(),
            ..Default::default()
        }));
        let result = tokio::task::LocalSet::new()
            .run_until(stream(
                1,
                manifest,
                Position::default(),
                resumable,
                writer,
                progress.clone(),
            ))
            .await;
        let mut sent = Vec::new();
        while let Ok(frame) = frames.try_recv() {
            sent.push(frame);
        }
        let progress = progress.borrow().clone();
        (sent, progress, result)
    }

    #[tokio::test]
    async fn files_that_can_not_be_sent_as_they_were_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["a.bin", "b.bin", "c.bin"].map(|n| dir.path().join(n));
        for f in &files {
            fs::write(f, b"0123").unwrap();
        }
        let manifest = manifest::scan(&files).unwrap();
        // after it was copied: one goes away, one gets longer
        fs::remove_file(&files[0]).unwrap();
        fs::write(&files[1], b"0123456").unwrap();
        let (sent, progress, result) = streamed(&manifest, true).await;
        assert!(result.is_ok());
        let skips: Vec<(u32, String)> = sent
            .iter()
            .filter_map(|f| match f {
                Frame::Skip { file, why, .. } => Some((*file, why.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(skips, [(0, "gone".into()), (1, "changed".into())]);
        let data: Vec<u8> = sent
            .iter()
            .filter_map(|f| match f {
                Frame::Data { bytes, .. } => Some(bytes.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(data, b"0123", "only c.bin");
        assert_eq!((progress.files_done, progress.bytes_done), (3, 12));
        let left: Vec<&str> = progress.left_out.iter().map(|l| l.path.as_str()).collect();
        assert_eq!(left, ["a.bin", "b.bin"]);
        // a peer that can not skip: the transfer ends, as before
        let (_, _, result) = streamed(&manifest, false).await;
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn what_is_left_out_of_a_copy_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Pasta");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("ok.txt"), b"ok").unwrap();
        std::os::unix::fs::symlink(dir.path(), folder.join("volta")).unwrap();
        std::os::unix::net::UnixListener::bind(folder.join("tomada")).unwrap();
        let manifest = manifest::scan(std::slice::from_ref(&folder)).unwrap();
        let left: Vec<(&str, &str)> = manifest
            .left_out
            .iter()
            .map(|l| (l.path.as_str(), l.why.as_str()))
            .collect();
        assert_eq!(left, [("Pasta/tomada", "special"), ("Pasta/volta", "link")]);
        assert_eq!(manifest.files(), 1);
    }

    #[tokio::test]
    async fn the_rest_is_streamed_from_the_position() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.bin"), b"0123456789").unwrap();
        fs::write(dir.path().join("b.bin"), b"abcdef").unwrap();
        let manifest =
            manifest::scan(&[dir.path().join("a.bin"), dir.path().join("b.bin")]).unwrap();
        let (writer, mut frames) = mpsc::channel(16);
        let progress = Rc::new(RefCell::new(Progress {
            files: 2,
            bytes: 16,
            ..Default::default()
        }));
        let from = Position {
            file: 1,
            offset: 2,
            ..Default::default()
        };
        tokio::task::LocalSet::new()
            .run_until(stream(7, &manifest, from, true, writer, progress.clone()))
            .await
            .unwrap();
        let mut data = Vec::new();
        while let Ok(frame) = frames.try_recv() {
            match frame {
                Frame::Data { id: 7, bytes } => data.extend(bytes),
                frame => panic!("{frame:?}"),
            }
        }
        assert_eq!(data, b"cdef");
        let progress = progress.borrow();
        assert_eq!((progress.files_done, progress.bytes_done), (2, 16));
        assert_eq!(progress.resumed.map(|(bytes, _)| bytes), Some(12));
    }

    #[test]
    fn the_key_follows_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.bin");
        fs::write(&file, b"0123").unwrap();
        let key = manifest::resume_key(&manifest::scan(std::slice::from_ref(&file)).unwrap());
        assert_eq!(key.len(), 64);
        assert_eq!(
            key,
            manifest::resume_key(&manifest::scan(std::slice::from_ref(&file)).unwrap())
        );
        fs::write(&file, b"01234").unwrap();
        assert_ne!(key, manifest::resume_key(&manifest::scan(&[file]).unwrap()));
    }
}
