use crate::client::ClientManager;
use crate::clipboard::{ClipboardHandle, ClipboardMsg, Peer};
use crate::config::local_commit;
use crate::crypto;
use crate::netstats::NetStats;
use local_channel::mpsc::{Receiver, Sender, channel};
use rustinput_ipc::{ClientHandle, DEFAULT_PORT};
use rustinput_proto::{
    CAP_CURSOR_POSITION, CAP_EDGE_SPAN, CAP_PAUSE, CAP_SWITCHED_OFF, Datagram, HANDSHAKE_PROBE,
    MAX_DATAGRAM_SIZE, MAX_EVENT_SIZE, ProtoEvent,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, RwLock},
    time::Duration,
};
use thiserror::Error;

/// events of the peers waiting for the capture to read them, at most
const RECV_QUEUE: usize = 1024;
use tokio::{
    net::UdpSocket,
    sync::Mutex,
    task::{JoinSet, spawn_local},
};
use webrtc_dtls::{
    config::{Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
};
use webrtc_util::Conn;

#[derive(Debug, Error)]
pub(crate) enum RustInputConnectionError {
    #[error(transparent)]
    Bind(#[from] io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    Webrtc(#[from] webrtc_util::Error),
    #[error("not connected")]
    NotConnected,
    #[error("emulation is disabled on the target device")]
    TargetEmulationDisabled,
    #[error("Connection timed out")]
    Timeout,
    #[error("its certificate is not authorized on this device")]
    NotAuthorized,
}

const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// the DTLS side of a connection this device opens
pub(crate) fn dtls_config(cert: Certificate) -> Config {
    Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        insecure_skip_verify: true,
        extended_master_secret: ExtendedMasterSecretType::Require,
        cipher_suites: crypto::DTLS_CIPHER_SUITES.to_vec(),
        ..Default::default()
    }
}

async fn connect(
    addr: SocketAddr,
    cert: Certificate,
) -> Result<(Arc<dyn Conn + Sync + Send>, SocketAddr), (SocketAddr, RustInputConnectionError)> {
    log::info!("connecting to {addr} ...");
    let conn = Arc::new(
        UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| (addr, e.into()))?,
    );
    conn.connect(addr).await.map_err(|e| (addr, e.into()))?;
    let config = dtls_config(cert);
    let timeout = tokio::time::sleep(DEFAULT_CONNECTION_TIMEOUT);
    tokio::select! {
        _ = timeout => Err((addr, RustInputConnectionError::Timeout)),
        result = DTLSConn::new(conn, config, true, None) => match result {
            Ok(dtls_conn) => Ok((Arc::new(dtls_conn), addr)),
            Err(e) => Err((addr, e.into())),
        }
    }
}

async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), RustInputConnectionError> {
    let mut joinset = JoinSet::new();
    for &addr in addrs {
        joinset.spawn_local(connect(addr, cert.clone()));
    }
    loop {
        match joinset.join_next().await {
            None => return Err(RustInputConnectionError::NotConnected),
            Some(r) => match r.expect("join error") {
                Ok(conn) => return Ok(conn),
                Err((a, e)) => {
                    log::warn!("failed to connect to {a}: `{e}`")
                }
            },
        };
    }
}

type Conns = Rc<Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>>;

/// what came from the connections to the clients
pub(crate) enum Received {
    /// an event of the client
    Event(ClientHandle, ProtoEvent),
    /// The client answered with a certificate (its fingerprint) that is not
    /// authorized here: no input goes to it.
    NotAuthorized(ClientHandle, String),
}

/// sends raw datagrams over the connections to the clients
#[derive(Clone)]
pub(crate) struct OutgoingLinks {
    client_manager: ClientManager,
    conns: Conns,
}

impl OutgoingLinks {
    /// returns whether the datagram was handed to a connection
    pub(crate) async fn send(&self, handle: ClientHandle, datagram: &[u8]) -> bool {
        let Some(addr) = self.client_manager.active_addr(handle) else {
            return false;
        };
        let conn = self.conns.lock().await.get(&addr).cloned();
        match conn {
            Some(conn) => conn.send(datagram).await.is_ok(),
            None => false,
        }
    }
}

/// state shared by the tasks serving the connections to the clients
#[derive(Clone)]
struct Shared {
    client_manager: ClientManager,
    conns: Conns,
    tx: tokio::sync::mpsc::Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    /// clients that answered with a certificate not authorized here
    refused: Sender<(ClientHandle, String)>,
}

/// what a connection needs to take part in clipboard synchronization
#[derive(Clone)]
struct ClipboardContext {
    clipboard: ClipboardHandle,
    /// fingerprints authorized on this machine
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
}

pub(crate) struct RustInputConnection {
    cert: Certificate,
    client_manager: ClientManager,
    conns: Conns,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    recv_rx: tokio::sync::mpsc::Receiver<(ClientHandle, ProtoEvent)>,
    recv_tx: tokio::sync::mpsc::Sender<(ClientHandle, ProtoEvent)>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    clipboard: ClipboardContext,
    netstats: NetStats,
    refused_rx: Receiver<(ClientHandle, String)>,
    refused_tx: Sender<(ClientHandle, String)>,
}

impl RustInputConnection {
    pub(crate) fn new(
        cert: Certificate,
        client_manager: ClientManager,
        authorized_keys: Arc<RwLock<HashMap<String, String>>>,
        clipboard: ClipboardHandle,
        netstats: NetStats,
    ) -> Self {
        let (recv_tx, recv_rx) = tokio::sync::mpsc::channel(RECV_QUEUE);
        let (refused_tx, refused_rx) = channel();
        Self {
            cert,
            client_manager,
            conns: Default::default(),
            connecting: Default::default(),
            recv_rx,
            recv_tx,
            ping_response: Default::default(),
            clipboard: ClipboardContext {
                clipboard,
                authorized_keys,
            },
            netstats,
            refused_rx,
            refused_tx,
        }
    }

    /// the optional features the client announced
    pub(crate) fn peer_capabilities(&self, handle: ClientHandle) -> u32 {
        self.client_manager.peer_capabilities(handle)
    }

    pub(crate) fn links(&self) -> OutgoingLinks {
        OutgoingLinks {
            client_manager: self.client_manager.clone(),
            conns: self.conns.clone(),
        }
    }

    pub(crate) async fn recv(&mut self) -> Received {
        tokio::select! {
            refused = self.refused_rx.recv() => {
                let (handle, fingerprint) = refused.expect("channel closed");
                Received::NotAuthorized(handle, fingerprint)
            }
            event = self.recv_rx.recv() => {
                let (handle, event) = event.expect("channel closed");
                Received::Event(handle, event)
            }
        }
    }

    /// The client is connected and answers, but takes no input: it is
    /// paused there or has no input emulation. Before the first connection
    /// (which the first crossing opens) it is not known, so not refused.
    pub(crate) fn refuses(&self, handle: ClientHandle) -> bool {
        self.client_manager.active_addr(handle).is_some() && !self.client_manager.alive(handle)
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), RustInputConnectionError> {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let buf = &buf[..len];
        if let Some(addr) = self.client_manager.active_addr(handle) {
            let conn = {
                let conns = self.conns.lock().await;
                conns.get(&addr).cloned()
            };
            if let Some(conn) = conn {
                if !self.client_manager.alive(handle) {
                    return Err(RustInputConnectionError::TargetEmulationDisabled);
                }
                match conn.send(buf).await {
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("client {handle} failed to send: {e}");
                        // closed too: its ping task and its receive loop end
                        // with it, instead of living on beside the next
                        // connection to the same address
                        let _ = conn.close().await;
                        disconnect(&self.client_manager, handle, addr, &conn, &self.conns).await;
                        return Err(e.into());
                    }
                }
                log::trace!("{event} >->->->->- {addr}");
                return Ok(());
            }
        }

        // check if we are already trying to connect
        let mut connecting = self.connecting.lock().await;
        if !connecting.contains(&handle) {
            connecting.insert(handle);
            // connect in the background
            let shared = Shared {
                client_manager: self.client_manager.clone(),
                conns: self.conns.clone(),
                tx: self.recv_tx.clone(),
                ping_response: self.ping_response.clone(),
                refused: self.refused_tx.clone(),
            };
            spawn_local(connect_to_handle(
                shared,
                self.cert.clone(),
                handle,
                self.connecting.clone(),
                self.clipboard.clone(),
                self.netstats.clone(),
            ));
        }
        Err(RustInputConnectionError::NotConnected)
    }
}

async fn connect_to_handle(
    shared: Shared,
    cert: Certificate,
    handle: ClientHandle,
    connecting: Rc<Mutex<HashSet<ClientHandle>>>,
    clipboard: ClipboardContext,
    netstats: NetStats,
) -> Result<(), RustInputConnectionError> {
    let Shared {
        client_manager,
        conns,
        ping_response,
        refused,
        ..
    } = shared.clone();
    log::info!("client {handle} connecting ...");
    // sending did not work, figure out active conn.
    if let Some(addrs) = client_manager.get_ips(handle) {
        let port = client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        let addrs = addrs
            .into_iter()
            .map(|a| SocketAddr::new(a, port))
            .collect::<Vec<_>>();
        log::info!("client ({handle}) connecting ... (ips: {addrs:?})");
        let res = connect_any(&addrs, cert).await;
        let (conn, addr) = match res {
            Ok(c) => c,
            Err(e) => {
                connecting.lock().await.remove(&handle);
                return Err(e);
            }
        };
        // The input goes only to the device whose certificate is authorized
        // here: whoever answers at the address of the client (a computer
        // that took the address of one that is off, or one in the middle)
        // would get every key typed for it. Lan Mouse did not check this.
        let fingerprint = peer_fingerprint(&conn).await;
        let authorized = fingerprint.as_ref().is_some_and(|fp| {
            clipboard
                .authorized_keys
                .read()
                .expect("lock")
                .contains_key(fp)
        });
        if !authorized {
            log::warn!(
                "client {handle} @ {addr} answered with the certificate {}, not authorized on \
                 this device: nothing is sent to it",
                fingerprint.as_deref().unwrap_or("(none)")
            );
            let _ = conn.close().await;
            connecting.lock().await.remove(&handle);
            if let Some(fingerprint) = fingerprint {
                let _ = refused.send((handle, fingerprint));
            }
            return Err(RustInputConnectionError::NotAuthorized);
        }
        log::info!("client ({handle}) connected @ {addr}");
        let conn = netstats.meter(addr, conn);
        client_manager.set_active_addr(handle, Some(addr));
        conns.lock().await.insert(addr, conn.clone());
        connecting.lock().await.remove(&handle);

        // Find out whether the peer knows the newer events without
        // sending one: Lan Mouse up to 0.11.0 disconnects on event types
        // it does not know, but ignores this acknowledgement. A newer
        // listener answers it with its Hello and Capabilities, to which
        // [`receive_loop`] replies with ours.
        let (buf, len) = ProtoEvent::Ack(HANDSHAKE_PROBE).into();
        if let Err(e) = conn.send(&buf[..len]).await {
            log::debug!("handshake probe to {addr} failed: {e}");
        }

        // poll connection for active
        // and while it lasts, the certificate must stay authorized
        spawn_local(ping_pong(
            addr,
            conn.clone(),
            ping_response.clone(),
            fingerprint
                .clone()
                .map(|fp| (fp, clipboard.authorized_keys.clone())),
        ));

        // receiver
        spawn_local(receive_loop(
            shared,
            handle,
            addr,
            conn,
            // the clipboard too: the certificate of the peer is authorized
            // here (checked above)
            fingerprint.map(|fingerprint| (clipboard.clipboard, fingerprint)),
        ));
        return Ok(());
    }
    connecting.lock().await.remove(&handle);
    Err(RustInputConnectionError::NotConnected)
}

async fn ping_pong(
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    ping_response: Rc<RefCell<HashSet<SocketAddr>>>,
    authorized: Option<(String, crate::files::tls::AuthorizedKeys)>,
) {
    loop {
        let (buf, len) = ProtoEvent::Ping.into();

        // send 4 pings, at least one must be answered
        for _ in 0..4 {
            // no input goes on to a device the user no longer authorizes
            if let Some((fingerprint, keys)) = &authorized {
                if !keys.read().expect("lock").contains_key(fingerprint) {
                    log::info!("{addr} is no longer authorized here: its connection is closed");
                    let _ = conn.close().await;
                    return;
                }
            }
            if let Err(e) = conn.send(&buf[..len]).await {
                log::warn!("{addr}: send error `{e}`, closing connection");
                let _ = conn.close().await;
                break;
            }
            log::trace!("PING >->->->->- {addr}");

            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        if !ping_response.borrow_mut().remove(&addr) {
            log::warn!("{addr} did not respond, closing connection");
            let _ = conn.close().await;
            return;
        }
    }
}

/// whether the certificate presented by the peer is authorized on this device
/// fingerprint of the certificate the peer presented
pub(crate) async fn peer_fingerprint(conn: &Arc<dyn Conn + Send + Sync>) -> Option<String> {
    let conn = conn.as_any().downcast_ref::<DTLSConn>()?;
    let certs = conn.connection_state().await.peer_certificates;
    certs.first().map(|cert| crypto::generate_fingerprint(cert))
}

/// the optional features of this build, with those of the clipboard
pub(crate) fn capability_flags(clipboard: u32) -> u32 {
    CAP_CURSOR_POSITION | CAP_EDGE_SPAN | CAP_PAUSE | CAP_SWITCHED_OFF | clipboard
}

/// tells the peer our build and optional features
pub(crate) async fn introduce(conn: &Arc<dyn Conn + Send + Sync>, addr: SocketAddr, flags: u32) {
    let hello = ProtoEvent::Hello {
        commit: local_commit(),
    };
    for event in [hello, ProtoEvent::Capabilities(flags)] {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        if let Err(e) = conn.send(&buf[..len]).await {
            log::debug!("sending {event} to {addr} failed: {e}");
        }
    }
}

async fn receive_loop(
    shared: Shared,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: Arc<dyn Conn + Send + Sync>,
    // set if the clipboard may be shared with this peer, with its fingerprint
    clipboard: Option<(ClipboardHandle, String)>,
) {
    let Shared {
        client_manager,
        conns,
        tx,
        ping_response,
        ..
    } = shared;
    let peer = Peer::Outgoing(handle);
    let flags = capability_flags(clipboard.as_ref().map_or(0, |(c, _)| c.capabilities()));
    // whether the peer was told our build and features
    let mut introduced = false;
    let mut buf = [0u8; MAX_DATAGRAM_SIZE];
    while let Ok(len) = conn.recv(&mut buf).await {
        match Datagram::decode(&buf[..len]) {
            Ok(Datagram::Event(event)) => {
                log::trace!("{addr} <==<==<== {event}");
                if matches!(
                    event,
                    ProtoEvent::Hello { .. } | ProtoEvent::Capabilities(_)
                ) && !introduced
                {
                    // the peer answered the probe: it knows these events
                    introduced = true;
                    introduce(&conn, addr, flags).await;
                }
                match event {
                    ProtoEvent::Pong(b) => {
                        client_manager.set_active_addr(handle, Some(addr));
                        client_manager.set_alive(handle, b);
                        // a paused peer follows with `Paused(true)`, one
                        // that has this computer switched off with
                        // `SwitchedOff(true)`
                        if b {
                            client_manager.set_paused(handle, false);
                            client_manager.set_switched_off(handle, false);
                        }
                        ping_response.borrow_mut().insert(addr);
                    }
                    ProtoEvent::Paused(paused) => {
                        client_manager.set_paused(handle, paused);
                        if paused {
                            client_manager.set_switched_off(handle, false);
                        }
                    }
                    ProtoEvent::SwitchedOff(off) => {
                        client_manager.set_switched_off(handle, off);
                        if off {
                            client_manager.set_paused(handle, false);
                        }
                    }
                    ProtoEvent::Hello { commit } => {
                        client_manager.set_peer_commit(handle, Some(commit));
                    }
                    ProtoEvent::Capabilities(flags) => {
                        client_manager.set_peer_capabilities(handle, flags);
                        if let Some((clipboard, fingerprint)) = &clipboard {
                            clipboard.notify(ClipboardMsg::Capabilities {
                                peer,
                                flags,
                                fingerprint: fingerprint.clone(),
                                // the file channel listens on the port of the input channel
                                connect_to: Some(addr),
                            });
                        }
                    }
                    // The only reader runs while a capture session does: with
                    // none (capture down) a peer could make the queue grow
                    // for as long as it is connected. Full: dropped.
                    event => {
                        let _ = tx.try_send((handle, event));
                    }
                }
            }
            Ok(Datagram::Clipboard(frame)) => {
                if let Some((clipboard, _)) = &clipboard {
                    clipboard.notify(ClipboardMsg::Frame { peer, frame });
                }
            }
            // Skip undecodable datagrams without dropping the
            // connection. Each DTLS recv is one framed message, so
            // skipping is safe and keeps us forward-compatible with
            // peers that send event types we don't yet know about.
            Err(e) => log::debug!("ignoring undecodable event from {addr}: {e}"),
        }
    }
    log::warn!("recv error");
    if let Some((clipboard, _)) = &clipboard {
        clipboard.notify(ClipboardMsg::Disconnected { peer });
    }
    disconnect(&client_manager, handle, addr, &conn, &conns).await;
}

/// Forgets `conn` at `addr`, if that is still the connection kept there:
/// a newer one to the same address stays.
async fn forget(
    conns: &Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>,
    addr: SocketAddr,
    conn: &Arc<dyn Conn + Send + Sync>,
) -> bool {
    let mut conns = conns.lock().await;
    if conns.get(&addr).is_some_and(|kept| Arc::ptr_eq(kept, conn)) {
        conns.remove(&addr);
        true
    } else {
        false
    }
}

async fn disconnect(
    client_manager: &ClientManager,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: &Arc<dyn Conn + Send + Sync>,
    conns: &Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>>,
) {
    // an old connection ending (or one already forgotten) leaves the state
    // of the newer one alone
    if !forget(conns, addr, conn).await {
        log::debug!("client ({handle}) @ {addr}: an older connection ended");
        return;
    }
    log::warn!("client ({handle}) @ {addr} connection closed");
    client_manager.set_active_addr(handle, None);
    client_manager.set_peer_commit(handle, None);
    client_manager.set_peer_capabilities(handle, 0);
    client_manager.set_paused(handle, false);
    client_manager.set_switched_off(handle, false);
    let active: Vec<SocketAddr> = conns.lock().await.keys().copied().collect();
    log::info!("active connections: {active:?}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::any::Any;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// a connection that does nothing, remembering whether it was closed
    #[derive(Default)]
    struct FakeConn {
        closed: AtomicBool,
    }

    #[async_trait]
    impl Conn for FakeConn {
        async fn connect(&self, _: SocketAddr) -> webrtc_util::Result<()> {
            Ok(())
        }
        async fn recv(&self, _: &mut [u8]) -> webrtc_util::Result<usize> {
            Ok(0)
        }
        async fn recv_from(&self, _: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
            Err(webrtc_util::Error::ErrClosedListener)
        }
        async fn send(&self, buf: &[u8]) -> webrtc_util::Result<usize> {
            Ok(buf.len())
        }
        async fn send_to(&self, buf: &[u8], _: SocketAddr) -> webrtc_util::Result<usize> {
            Ok(buf.len())
        }
        fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
            Err(webrtc_util::Error::ErrAddrNotUdpAddr)
        }
        fn remote_addr(&self) -> Option<SocketAddr> {
            None
        }
        async fn close(&self) -> webrtc_util::Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn as_any(&self) -> &(dyn Any + Send + Sync) {
            self
        }
    }

    fn fake() -> Arc<dyn Conn + Send + Sync> {
        Arc::new(FakeConn::default())
    }

    fn addr() -> SocketAddr {
        "192.168.1.5:4242".parse().unwrap()
    }

    #[tokio::test]
    async fn the_end_of_an_old_connection_leaves_the_new_one() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let conns: Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>> = Default::default();
        let (old, new) = (fake(), fake());
        // the new connection replaced the old one at the same address
        conns.lock().await.insert(addr(), new.clone());
        manager.set_active_addr(handle, Some(addr()));
        manager.set_peer_capabilities(handle, 7);

        disconnect(&manager, handle, addr(), &old, &conns).await;

        let kept = conns.lock().await.get(&addr()).cloned().expect("kept");
        assert!(Arc::ptr_eq(&kept, &new));
        assert_eq!(manager.active_addr(handle), Some(addr()));
        assert_eq!(manager.peer_capabilities(handle), 7);
    }

    #[tokio::test]
    async fn the_end_of_the_current_connection_resets_the_client() {
        let manager = ClientManager::default();
        let handle = manager.add_client();
        let conns: Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>> = Default::default();
        let conn = fake();
        conns.lock().await.insert(addr(), conn.clone());
        manager.set_active_addr(handle, Some(addr()));
        manager.set_peer_capabilities(handle, 7);

        disconnect(&manager, handle, addr(), &conn, &conns).await;

        assert!(conns.lock().await.is_empty());
        assert_eq!(manager.active_addr(handle), None);
        assert_eq!(manager.peer_capabilities(handle), 0);
        // a second end of the same connection changes nothing
        let again = fake();
        conns.lock().await.insert(addr(), again.clone());
        disconnect(&manager, handle, addr(), &conn, &conns).await;
        assert_eq!(conns.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn forget_only_takes_the_same_connection() {
        let conns: Mutex<HashMap<SocketAddr, Arc<dyn Conn + Send + Sync>>> = Default::default();
        let (a, b) = (fake(), fake());
        conns.lock().await.insert(addr(), a.clone());
        assert!(!forget(&conns, addr(), &b).await);
        assert!(forget(&conns, addr(), &a).await);
        assert!(!forget(&conns, addr(), &a).await);
    }

    #[test]
    fn the_capabilities_of_this_build() {
        let flags = capability_flags(0x100);
        assert_ne!(flags & CAP_PAUSE, 0);
        assert_ne!(flags & 0x100, 0);
    }
}
