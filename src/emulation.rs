use crate::config::local_commit;
use crate::listen::{ListenEvent, ListenerCreationError, RustInputListener, SwitchedOff};
use futures::StreamExt;
use input_emulation::{EmulationHandle, InputEmulation, InputEmulationError};
use input_event::{
    Event,
    edge::{Edge, Span},
};
use local_channel::mpsc::{Receiver, Sender, channel};
use rustinput_proto::{CAP_CURSOR_POSITION, CAP_PAUSE, CAP_SWITCHED_OFF, ProtoEvent};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{
    select,
    task::{JoinHandle, spawn_local},
};

/// how often, while controlled, whether the lock screen refuses the input is
/// looked at ([`crate::lock::input_refused`])
const LOCK_LOOK: Duration = Duration::from_millis(500);

/// emulation handling events received from a listener
pub(crate) struct Emulation {
    task: JoinHandle<()>,
    request_tx: Sender<EmulationRequest>,
    event_rx: Receiver<EmulationEvent>,
}

pub(crate) enum EmulationEvent {
    Connected {
        addr: SocketAddr,
        fingerprint: String,
    },
    ConnectionAttempt {
        fingerprint: String,
    },
    /// new connection
    Entered {
        /// address of the connection
        addr: SocketAddr,
        /// position of the connection
        pos: rustinput_ipc::Position,
        /// certificate fingerprint of the connection
        fingerprint: String,
        /// the part of the edge at `pos` that leads back to it
        span: Span,
    },
    /// connection closed
    Disconnected {
        addr: SocketAddr,
    },
    /// the port of the listener has changed
    PortChanged(Result<u16, ListenerCreationError>),
    /// emulation was disabled
    EmulationDisabled,
    /// emulation was enabled
    EmulationEnabled,
    /// Another device entered this one: the capture must be released. When
    /// that device said where, the pointer goes to that position along the
    /// edge, but only once the capture is released: placed while the
    /// pointer is still grabbed, the capture would take the jump for a motion,
    /// forward it and park the pointer again.
    ReleaseNotify {
        at: Option<(Edge, f64)>,
    },
    /// peer sent us a Hello with its build commit hash. Used to
    /// populate `client_manager.peer_commit` from the listen side
    /// too — without this, peer-version visibility silently fails
    /// whenever the outgoing connection in the *other* direction is
    /// broken (one-way setups, asymmetric NAT, peer's TCP listener
    /// down). The connect-side path stays as the primary source;
    /// this is the defensive fallback.
    PeerHello {
        addr: SocketAddr,
        commit: [u8; 8],
    },
}

enum EmulationRequest {
    Reenable,
    /// the pointer leaves this device for the one at the address, at the
    /// given position along the edge if known
    Release(SocketAddr, Option<f64>),
    /// place the pointer at a position along an edge
    Warp(Edge, f64),
    ChangePort(u16),
    /// paused, no other device controls this one
    Pause(bool),
    /// the computers switched off in the list of this one
    SwitchedOff(SwitchedOff),
    Terminate,
}

impl Emulation {
    pub(crate) fn new(
        backend: Option<input_emulation::Backend>,
        listener: RustInputListener,
    ) -> Self {
        let emulation_proxy = EmulationProxy::new(backend);
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_task = ListenTask {
            listener,
            emulation_proxy,
            request_rx,
            event_tx,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            task,
            request_tx,
            event_rx,
        }
    }

    pub(crate) fn send_leave_event(&self, addr: SocketAddr, fraction: Option<f64>) {
        self.request_tx
            .send(EmulationRequest::Release(addr, fraction))
            .expect("channel closed");
    }

    /// places the pointer at `fraction` along `edge`
    pub(crate) fn warp(&self, edge: Edge, fraction: f64) {
        self.request_tx
            .send(EmulationRequest::Warp(edge, fraction))
            .expect("channel closed");
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(EmulationRequest::Reenable)
            .expect("channel closed");
    }

    /// Paused, no other device controls this one: one that does lets go of
    /// it, and the others hear that this one is paused (`Pong(false)`, and
    /// `Paused` for those that know it) and keep their pointer.
    pub(crate) fn pause(&self, paused: bool) {
        self.request_tx
            .send(EmulationRequest::Pause(paused))
            .expect("channel closed");
    }

    /// The computers switched off in the list of this one (0.53.0): one of
    /// them that controls this one lets go of it, and they hear that this
    /// one has them switched off (`Pong(false)`, and `SwitchedOff` for those
    /// that know it) and keep their pointer.
    pub(crate) fn switched_off(&self, switched_off: SwitchedOff) {
        self.request_tx
            .send(EmulationRequest::SwitchedOff(switched_off))
            .expect("channel closed");
    }

    pub(crate) fn request_port_change(&self, port: u16) {
        self.request_tx
            .send(EmulationRequest::ChangePort(port))
            .expect("channel closed")
    }

    pub(crate) async fn event(&mut self) -> EmulationEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    /// wait for termination
    pub(crate) async fn terminate(&mut self) {
        log::debug!("terminating emulation");
        self.request_tx
            .send(EmulationRequest::Terminate)
            .expect("channel closed");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }
}

/// A peer that sent nothing for this long is taken as gone and its keys are
/// let go. Peers ping every 500 ms: a second was too short for a stall of
/// the network or of this device.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);

/// forgets the peers that sent nothing since `limit` before `now`, and
/// returns them
fn silent_peers(
    last_response: &mut HashMap<SocketAddr, Instant>,
    now: Instant,
    limit: Duration,
) -> Vec<SocketAddr> {
    let mut gone = Vec::new();
    last_response.retain(|&addr, at| {
        if now.saturating_duration_since(*at) > limit {
            gone.push(addr);
            false
        } else {
            true
        }
    });
    gone
}

struct ListenTask {
    listener: RustInputListener,
    emulation_proxy: EmulationProxy,
    request_rx: Receiver<EmulationRequest>,
    event_tx: Sender<EmulationEvent>,
}

impl ListenTask {
    async fn run(mut self) {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        let mut last_response = HashMap::new();
        let mut rejected_connections = HashMap::new();
        // devices currently controlling this one, the pointer is only placed
        // on the first of the (repeated) Enter events
        let mut entered = HashSet::new();
        // paused by the user: nobody controls this device
        let mut paused = false;
        // Windows refuses the input of RustInput on its lock screen, unless
        // it runs as SYSTEM: then nobody enters, and whoever controls this
        // device gets its pointer back, rather than lose it here (looked at
        // now and then)
        let mut lock_looked = Instant::now();
        loop {
            select! {
                e = self.listener.next() => {match e {
                    Some(ListenEvent::Msg { event, addr }) => {
                        log::trace!("{event} <-<-<-<-<- {addr}");
                        last_response.insert(addr, Instant::now());
                        match event {
                            ProtoEvent::Enter(..) | ProtoEvent::EnterAt(..) | ProtoEvent::EnterSpan { .. } if paused || crate::lock::input_refused() => {
                                // the other device keeps its pointer
                                log::debug!("{addr} does not enter: paused or the screen is locked");
                                self.listener.reply(addr, ProtoEvent::Leave(0)).await;
                            }
                            ProtoEvent::Enter(..) | ProtoEvent::EnterAt(..) | ProtoEvent::EnterSpan { .. } if self.listener.switched_off(addr).await => {
                                // the other device keeps its pointer
                                log::debug!("{addr} does not enter: it is switched off in the list");
                                self.listener.reply(addr, ProtoEvent::Leave(0)).await;
                            }
                            ProtoEvent::Enter(pos) | ProtoEvent::EnterAt(pos, _) | ProtoEvent::EnterSpan { pos, .. } => {
                                // the pointer is only placed on the first of
                                // the (repeated) Enter events
                                let first = entered.insert(addr);
                                let at = match event {
                                    ProtoEvent::EnterAt(_, fraction) | ProtoEvent::EnterSpan { at: fraction, .. } if first => {
                                        log::debug!("{addr} entered at {fraction:.3} along the {pos} edge");
                                        Some((crate::convert::to_edge(pos), fraction))
                                    }
                                    _ => None,
                                };
                                // the way back: a part of that edge, or all of it
                                let span = match event {
                                    ProtoEvent::EnterSpan { lo, hi, .. } => Span::new(lo.into(), hi.into()),
                                    _ => Span::FULL,
                                };
                                if let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await {
                                    log::info!("releasing capture: {addr} entered this device");
                                    self.event_tx.send(EmulationEvent::ReleaseNotify { at }).expect("channel closed");
                                    self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                                    self.event_tx.send(EmulationEvent::Entered{addr, pos: crate::convert::to_ipc_pos(pos), fingerprint, span}).expect("channel closed");
                                }
                            }
                            ProtoEvent::Leave(_) => {
                                // The peer stopped controlling this device:
                                // whatever was copied here in the meantime
                                // goes back with it. Only then, and only
                                // when it was let in: a Leave at any time
                                // would let it pull every new copy (a
                                // password from a password manager).
                                if entered.remove(&addr) {
                                    self.listener.clipboard_back(addr);
                                }
                                self.emulation_proxy.remove(addr);
                                self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                            }
                            // input only from a device that entered (and was
                            // let in): not around Enter, paused or locked
                            ProtoEvent::Input(_) if paused || !entered.contains(&addr) => {}
                            ProtoEvent::Input(event) => {
                                let locked = lock_looked.elapsed() >= LOCK_LOOK && {
                                    lock_looked = Instant::now();
                                    crate::lock::input_refused()
                                };
                                if locked {
                                    for addr in entered.drain() {
                                        log::info!("the screen is locked: {addr} no longer controls this device");
                                        self.emulation_proxy.remove(addr);
                                        self.listener.reply(addr, ProtoEvent::Leave(0)).await;
                                    }
                                } else {
                                    self.emulation_proxy.consume(event, addr)
                                }
                            }
                            ProtoEvent::Ping => {
                                let off = self.listener.switched_off(addr).await;
                                let available = self.emulation_proxy.emulation_active.get() && !paused && !off;
                                self.listener.reply(addr, ProtoEvent::Pong(available)).await;
                                let capabilities = self.listener.peer_capabilities(addr);
                                if paused && capabilities & CAP_PAUSE != 0 {
                                    self.listener.reply(addr, ProtoEvent::Paused(true)).await;
                                } else if off && capabilities & CAP_SWITCHED_OFF != 0 {
                                    self.listener.reply(addr, ProtoEvent::SwitchedOff(true)).await;
                                }
                            }
                            // Peer's version handshake. Echo our own
                            // commit back so the peer's connect-side
                            // receive_loop populates its `peer_commit`,
                            // AND publish a PeerHello upward so our
                            // service can populate ours from the listen
                            // side too — the connect side is the primary
                            // path, but if the outbound direction is
                            // broken (one-way setup, NAT, peer's TCP
                            // listener down) the version display would
                            // otherwise silently say "unknown" while
                            // the peer is in fact happily talking to us.
                            ProtoEvent::Hello { commit } => {
                                self.listener.reply(addr, ProtoEvent::Hello { commit: local_commit() }).await;
                                self.event_tx.send(EmulationEvent::PeerHello { addr, commit }).expect("channel closed");
                            }
                            _ => {}
                        }
                    }
                    Some(ListenEvent::Accept { addr, fingerprint }) => {
                        self.event_tx.send(EmulationEvent::Connected { addr, fingerprint }).expect("channel closed");
                    }
                    Some(ListenEvent::Rejected { fingerprint }) => {
                        // one entry per stranger certificate: the old ones go (0.59.0)
                        if rejected_connections.len() >= 256 {
                            rejected_connections.retain(|_, at: &mut Instant| at.elapsed() < Duration::from_secs(2));
                        }
                        if rejected_connections.insert(fingerprint.clone(), Instant::now())
                            .is_none_or(|i| i.elapsed() >= Duration::from_secs(2)) {
                                self.event_tx.send(EmulationEvent::ConnectionAttempt { fingerprint }).expect("channel closed");
                            }
                    }
                    None => break
                }}
                event = self.emulation_proxy.event() => {
                    self.event_tx.send(event).expect("channel closed");
                }
                request = self.request_rx.recv() => match request.expect("channel closed") {
                    // reenable emulation
                    EmulationRequest::Reenable => self.emulation_proxy.reenable(),
                    // notify the other end that we hit a barrier (should release capture)
                    EmulationRequest::Release(addr, fraction) => {
                        entered.remove(&addr);
                        let leave = match fraction {
                            Some(fraction) if self.listener.peer_capabilities(addr) & CAP_CURSOR_POSITION != 0 => ProtoEvent::LeaveAt(fraction),
                            _ => ProtoEvent::Leave(0),
                        };
                        self.listener.reply(addr, leave).await
                    }
                    EmulationRequest::Warp(edge, fraction) => self.emulation_proxy.warp(edge, fraction),
                    EmulationRequest::Pause(pause) => {
                        paused = pause;
                        if paused {
                            // the devices controlling this one let go of it,
                            // and the keys they hold are let go here
                            for addr in entered.drain() {
                                log::info!("paused: {addr} no longer controls this device");
                                self.emulation_proxy.remove(addr);
                                self.listener.reply(addr, ProtoEvent::Leave(0)).await;
                            }
                        }
                    }
                    EmulationRequest::SwitchedOff(switched_off) => {
                        self.listener.set_switched_off(switched_off);
                        // the devices controlling this one that were
                        // switched off let go of it, and the keys they hold
                        // are let go here
                        for addr in entered.clone() {
                            if self.listener.switched_off(addr).await {
                                log::info!("{addr} no longer controls this device: it was switched off in the list");
                                entered.remove(&addr);
                                self.emulation_proxy.remove(addr);
                                self.listener.reply(addr, ProtoEvent::Leave(0)).await;
                                // nor comes back through the edge it left from
                                self.event_tx.send(EmulationEvent::Disconnected { addr }).expect("channel closed");
                            }
                        }
                    }
                    EmulationRequest::ChangePort(port) => {
                        self.listener.request_port_change(port);
                        let result = self.listener.port_changed().await;
                        self.event_tx.send(EmulationEvent::PortChanged(result)).expect("channel closed");
                    }
                    EmulationRequest::Terminate => break,
                },
                _ = interval.tick() => {
                    for addr in silent_peers(&mut last_response, Instant::now(), RESPONSE_TIMEOUT) {
                        log::warn!("releasing keys: {addr} not responding!");
                        entered.remove(&addr);
                        self.emulation_proxy.remove(addr);
                        self.event_tx.send(EmulationEvent::Disconnected { addr }).expect("channel closed");
                    }
                }
            }
        }
        self.listener.terminate().await;
        self.emulation_proxy.terminate().await;
    }
}

/// proxy handling the actual input emulation,
/// discarding events when it is disabled
pub(crate) struct EmulationProxy {
    emulation_active: Rc<Cell<bool>>,
    exit_requested: Rc<Cell<bool>>,
    request_tx: Sender<ProxyRequest>,
    event_rx: Receiver<EmulationEvent>,
    task: JoinHandle<()>,
}

enum ProxyRequest {
    Input(Event, SocketAddr),
    /// place the pointer at a position along an edge
    Warp(Edge, f64),
    Remove(SocketAddr),
    Terminate,
    Reenable,
}

impl EmulationProxy {
    fn new(backend: Option<input_emulation::Backend>) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_active = Rc::new(Cell::new(false));
        let exit_requested = Rc::new(Cell::new(false));
        let emulation_task = EmulationTask {
            backend,
            exit_requested: exit_requested.clone(),
            request_rx,
            event_tx,
            handles: Default::default(),
            next_id: 0,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            emulation_active,
            exit_requested,
            request_tx,
            task,
            event_rx,
        }
    }

    async fn event(&mut self) -> EmulationEvent {
        let event = self.event_rx.recv().await.expect("channel closed");
        if let EmulationEvent::EmulationEnabled = event {
            self.emulation_active.replace(true);
        }
        if let EmulationEvent::EmulationDisabled = event {
            self.emulation_active.replace(false);
        }
        event
    }

    fn consume(&self, event: Event, addr: SocketAddr) {
        // ignore events if emulation is currently disabled
        if self.emulation_active.get() {
            self.request_tx
                .send(ProxyRequest::Input(event, addr))
                .expect("channel closed");
        }
    }

    fn warp(&self, edge: Edge, fraction: f64) {
        if self.emulation_active.get() {
            self.request_tx
                .send(ProxyRequest::Warp(edge, fraction))
                .expect("channel closed");
        }
    }

    fn remove(&self, addr: SocketAddr) {
        self.request_tx
            .send(ProxyRequest::Remove(addr))
            .expect("channel closed");
    }

    fn reenable(&self) {
        self.request_tx
            .send(ProxyRequest::Reenable)
            .expect("channel closed");
    }

    async fn terminate(&mut self) {
        self.exit_requested.replace(true);
        self.request_tx
            .send(ProxyRequest::Terminate)
            .expect("channel closed");
        let _ = (&mut self.task).await;
    }
}

struct EmulationTask {
    backend: Option<input_emulation::Backend>,
    exit_requested: Rc<Cell<bool>>,
    request_rx: Receiver<ProxyRequest>,
    event_tx: Sender<EmulationEvent>,
    handles: HashMap<SocketAddr, EmulationHandle>,
    next_id: EmulationHandle,
}

impl EmulationTask {
    async fn run(mut self) {
        loop {
            if let Err(e) = self.do_emulation().await {
                log::warn!("input emulation exited: {e}");
            }
            if self.exit_requested.get() {
                break;
            }
            // wait for reenable request
            loop {
                match self.request_rx.recv().await.expect("channel closed") {
                    ProxyRequest::Reenable => break,
                    ProxyRequest::Terminate => return,
                    ProxyRequest::Input(..) | ProxyRequest::Warp(..) => { /* emulation inactive => ignore */
                    }
                    ProxyRequest::Remove(..) => { /* emulation inactive => ignore */ }
                }
            }
        }
    }

    async fn do_emulation(&mut self) -> Result<(), InputEmulationError> {
        log::info!("creating input emulation ...");
        let mut emulation = tokio::select! {
            r = InputEmulation::new(self.backend) => r?,
            // allow termination event while requesting input emulation
            _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
        };

        // used to send enabled and disabled events
        let _emulation_guard = crate::convert::DropGuard::new(
            self.event_tx.clone(),
            EmulationEvent::EmulationEnabled,
            EmulationEvent::EmulationDisabled,
        );

        // create active handles
        if let Err(e) = self.create_clients(&mut emulation).await {
            emulation.terminate().await;
            return Err(e);
        }

        let res = self.do_emulation_session(&mut emulation).await;
        // FIXME replace with async drop when stabilized
        emulation.terminate().await;
        res
    }

    async fn create_clients(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        for handle in self.handles.values() {
            tokio::select! {
                _ = emulation.create(*handle) => {},
                _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_emulation_session(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        loop {
            tokio::select! {
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    ProxyRequest::Input(event, addr) => {
                        let handle = match self.handles.get(&addr) {
                            Some(&handle) => handle,
                            None => {
                                let handle = self.next_id;
                                self.next_id += 1;
                                emulation.create(handle).await;
                                self.handles.insert(addr, handle);
                                handle
                            }
                        };
                        emulation.consume(event, handle).await?;
                    },
                    ProxyRequest::Warp(edge, fraction) => emulation.warp(edge, fraction).await,
                    ProxyRequest::Remove(addr) => {
                        if let Some(handle) = self.handles.remove(&addr) {
                            emulation.destroy(handle).await;
                        }
                    }
                    ProxyRequest::Terminate => break Ok(()),
                    ProxyRequest::Reenable => continue,
                },
            }
        }
    }
}

async fn wait_for_termination(rx: &mut Receiver<ProxyRequest>) {
    loop {
        match rx.recv().await.expect("channel closed") {
            ProxyRequest::Terminate => return,
            ProxyRequest::Input(_, _) | ProxyRequest::Warp(..) => continue,
            ProxyRequest::Remove(_) => continue,
            ProxyRequest::Reenable => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_is_gone_only_after_the_timeout() {
        let a: SocketAddr = "192.168.1.5:1".parse().unwrap();
        let b: SocketAddr = "192.168.1.6:1".parse().unwrap();
        let now = Instant::now();
        let mut last = HashMap::new();
        // pinged 1.5 s ago (a stall): kept; 4 s ago: gone
        last.insert(a, now - Duration::from_millis(1500));
        last.insert(b, now - Duration::from_secs(4));
        let gone = silent_peers(&mut last, now, RESPONSE_TIMEOUT);
        assert_eq!(gone, vec![b]);
        assert!(last.contains_key(&a) && !last.contains_key(&b));
        assert!(silent_peers(&mut last, now, RESPONSE_TIMEOUT).is_empty());
    }
}
