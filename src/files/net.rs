//! The TCP port, connecting, and the writing of frames.

use super::*;

/// what the TCP port needs to answer connections
#[derive(Clone)]
pub(super) struct Accept {
    pub(super) acceptor: TlsAcceptor,
    pub(super) internal: Sender<Internal>,
    pub(super) pairing: Pairing,
    pub(super) arrangement: Arrangement,
    pub(super) authorized: AuthorizedKeys,
    /// fingerprint of this device
    pub(super) own: String,
    /// file channels are taken
    pub(super) enabled: bool,
}

impl Accept {
    /// answers one connection: a file channel from an authorized device, or
    /// pairing
    pub(super) async fn connection(self, tcp: TcpStream, addr: SocketAddr) {
        let handshake = async {
            let mut stream = self.acceptor.accept(tcp).await?;
            let magic = wire::read_any_magic(&mut stream).await?;
            Ok::<_, io::Error>((stream, magic))
        };
        let (mut stream, magic) = match timeout(HANDSHAKE_TIMEOUT, handshake).await {
            Ok(Ok(accepted)) => accepted,
            Ok(Err(e)) => {
                return crate::ratelog::stranger(
                    addr.ip(),
                    format_args!("connection from {addr} on the TCP port: {e}"),
                );
            }
            Err(_) => {
                return crate::ratelog::stranger(
                    addr.ip(),
                    format_args!("connection from {addr}: handshake timed out"),
                );
            }
        };
        let certs = stream.get_ref().1.peer_certificates();
        let Some(fingerprint) = tls::peer_fingerprint(certs) else {
            return;
        };
        if magic == pairing::MAGIC {
            let answer = async {
                stream.write_all(&pairing::MAGIC).await?;
                stream.flush().await?;
                self.pairing
                    .serve(&mut stream, &fingerprint, &self.own)
                    .await
            };
            if let Err(e) = timeout(HANDSHAKE_TIMEOUT, answer)
                .await
                .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "timed out")))
            {
                log::info!("pairing with {addr}: {e}");
            }
            return;
        }
        let authorized = self
            .authorized
            .read()
            .expect("lock")
            .contains_key(&fingerprint);
        if magic == arrangement::MAGIC {
            let answer = async {
                stream.write_all(&arrangement::MAGIC).await?;
                stream.flush().await?;
                self.arrangement
                    .serve(&mut stream, &fingerprint, authorized, addr)
                    .await
            };
            if let Err(e) = timeout(arrangement::SERVE_TIMEOUT, answer)
                .await
                .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "timed out")))
            {
                log::info!("arrangement with {addr}: {e}");
            }
            return;
        }
        if magic != wire::MAGIC {
            return crate::ratelog::stranger(
                addr.ip(),
                format_args!("connection from {addr}: not RustInput"),
            );
        }
        if !authorized || !self.enabled {
            let why = if authorized {
                "file transfers are off"
            } else {
                "not authorized"
            };
            return crate::ratelog::stranger(
                addr.ip(),
                format_args!("file channel from {addr} refused: {why}"),
            );
        }
        if wire::write_magic(&mut stream).await.is_ok() && stream.flush().await.is_ok() {
            let _ = self.internal.send(Internal::Connected {
                fingerprint,
                initiated: false,
                addr: None,
                stream: Box::new(stream.into()),
            });
        }
    }
}

/// accepts the file channels of the devices connecting to this one, and
/// pairing
pub(super) async fn listen(port: u16, accept: Accept) {
    let listener = match TcpListener::bind(("0.0.0.0", port)).await {
        Ok(listener) => listener,
        Err(e) => {
            log::warn!("file channel: can not listen on TCP port {port}: {e}");
            return;
        }
    };
    log::info!("file channel listening on TCP port {port}");
    let open: Rc<RefCell<HashMap<IpAddr, usize>>> = Default::default();
    let mut last_warned: Option<Instant> = None;
    loop {
        let (tcp, addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                // a failure that stays would log ten times a second
                if last_warned.is_none_or(|at| at.elapsed() >= ACCEPT_WARN_EVERY) {
                    log::warn!("file channel: {e}");
                    last_warned = Some(Instant::now());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        // anyone may open connections (each one waits up to the handshake
        // timeout before showing a certificate): a few at once from an
        // address, a limited number in all, so the descriptors of the
        // daemon do not run out (0.58.0)
        let ip = addr.ip().to_canonical();
        let (from_ip, all) = {
            let open = open.borrow();
            (
                open.get(&ip).copied().unwrap_or(0),
                open.values().sum::<usize>(),
            )
        };
        if from_ip >= MAX_OPEN_FROM || all >= MAX_OPEN {
            log::debug!("file channel: {addr} refused, {from_ip} from it and {all} open");
            continue;
        }
        *open.borrow_mut().entry(ip).or_default() += 1;
        let _ = tcp.set_nodelay(true);
        let (accept, open) = (accept.clone(), open.clone());
        spawn_local(async move {
            accept.connection(tcp, addr).await;
            let mut open = open.borrow_mut();
            if let Some(n) = open.get_mut(&ip) {
                *n -= 1;
                if *n == 0 {
                    open.remove(&ip);
                }
            }
        });
    }
}

/// how often an accept error is logged, when it persists
pub(super) const ACCEPT_WARN_EVERY: Duration = Duration::from_secs(10);

/// connections open at once on the TCP port from one address, and in all
pub(super) const MAX_OPEN_FROM: usize = 16;

pub(super) const MAX_OPEN: usize = 128;

/// opens the file channel to the device with `fingerprint` at `addr`
pub(super) async fn connect(
    cert: Certificate,
    fingerprint: String,
    addr: SocketAddr,
    internal: Sender<Internal>,
) {
    let attempt = async {
        let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connection timed out"))??;
        tcp.set_nodelay(true)?;
        let config = tls::client_config(&cert, fingerprint.clone()).map_err(io::Error::other)?;
        let handshake = async {
            let mut stream = TlsConnector::from(config)
                .connect(tls::server_name(), tcp)
                .await?;
            wire::write_magic(&mut stream).await?;
            wire::read_magic(&mut stream).await?;
            Ok::<_, io::Error>(stream)
        };
        timeout(HANDSHAKE_TIMEOUT, handshake)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "handshake timed out"))?
    };
    match attempt.await {
        Ok(stream) => {
            let _ = internal.send(Internal::Connected {
                fingerprint,
                initiated: true,
                addr: Some(addr),
                stream: Box::new(stream.into()),
            });
        }
        Err(e) => {
            log::debug!("file channel to {addr}: {e}");
            let _ = internal.send(Internal::ConnectFailed { fingerprint });
        }
    }
}

/// writes the frames queued for a connection
pub(super) async fn write_loop(
    conn: u64,
    mut writer: WriteHalf<Stream>,
    mut frames: mpsc::Receiver<Frame>,
    internal: Sender<Internal>,
) {
    while let Some(frame) = frames.recv().await {
        if let Err(e) = wire::write_frame(&mut writer, &frame).await {
            log::debug!("file channel: {e}");
            break;
        }
        // flush once nothing else is waiting
        if frames.is_empty() && writer.flush().await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
    let _ = internal.send(Internal::Closed { conn });
}

impl Task {
    pub(super) fn listen(&mut self, port: u16) {
        if let Some(listener) = self.listener.take() {
            listener.abort();
        }
        let Some(acceptor) = self.acceptor.clone() else {
            return;
        };
        let accept = Accept {
            acceptor,
            internal: self.internal_tx.clone(),
            pairing: self.pairing.clone(),
            arrangement: self.arrangement.clone(),
            authorized: self.authorized.clone(),
            own: crypto::certificate_fingerprint(&self.cert),
            enabled: self.enabled,
        };
        self.listener = Some(spawn_local(listen(port, accept)));
    }

    pub(super) fn connect(&mut self, fingerprint: String) {
        let Some(addr) = self
            .peers
            .values()
            .find(|p| p.fingerprint == fingerprint && p.connect_to.is_some())
            .and_then(|p| p.connect_to)
            .or_else(|| self.standby.get(&fingerprint).map(|(addr, _)| *addr))
        else {
            return;
        };
        if !self.connecting.insert(fingerprint.clone()) {
            return;
        }
        let (cert, internal) = (self.cert.clone(), self.internal_tx.clone());
        spawn_local(connect(cert, fingerprint, addr, internal));
    }

    pub(super) fn connected(
        &mut self,
        fingerprint: String,
        initiated: bool,
        addr: Option<SocketAddr>,
        stream: Stream,
    ) {
        if initiated {
            self.connecting.remove(&fingerprint);
        }
        self.standby.remove(&fingerprint);
        // a newer connection replaces the previous one
        if let Some(old) = self.conn_for(&fingerprint, initiated) {
            self.closed(old);
        }
        let conn = self.next_conn;
        self.next_conn += 1;
        log::info!(
            "file channel {} {}",
            if initiated { "to" } else { "from" },
            self.name(&fingerprint)
        );
        let (reader, writer) = tokio::io::split(stream);
        let (frames_tx, frames_rx) = mpsc::channel(WRITE_QUEUE);
        let receiving: Rc<RefCell<Option<Receive>>> = Default::default();
        let read = spawn_local(read_loop(
            Reader {
                conn,
                fingerprint: fingerprint.clone(),
                authorized: self.authorized.clone(),
                writer: frames_tx.clone(),
                receiving: receiving.clone(),
                received_dir: self.received_dir.clone(),
                internal: self.internal_tx.clone(),
                busy: self.busy.clone(),
                refused: self.refused.clone(),
                received: self.received_tags.clone(),
                ask_above: self.ask_above.clone(),
            },
            reader,
        ));
        let write = spawn_local(write_loop(
            conn,
            writer,
            frames_rx,
            self.internal_tx.clone(),
        ));
        self.conns.insert(
            conn,
            Conn {
                fingerprint,
                initiated,
                addr,
                writer: frames_tx,
                receiving,
                tasks: [read, write],
            },
        );
        self.start_next();
    }

    pub(super) fn closed(&mut self, conn: u64) {
        let Some(closed) = self.conns.remove(&conn) else {
            return;
        };
        let running: Vec<(u32, bool)> = self
            .outgoing
            .iter()
            .filter(|o| o.conn() == Some(conn))
            .map(|o| (o.id, o.key.is_some()))
            .collect();
        for (id, resumable) in running {
            if resumable {
                self.interrupt(id);
            } else {
                self.fail_outgoing(id, LOST.into());
            }
        }
        let receive = closed.receiving.borrow_mut().take();
        if let Some(receive) = receive {
            let peer = self.name(&closed.fingerprint);
            match receive.kept {
                Some(kept) => {
                    self.receive_interrupted(conn, receive.id, peer, receive.progress, kept)
                }
                None => self.receive_failed(conn, receive.id, peer, receive.progress, LOST.into()),
            }
        }
        self.incoming.retain(|(c, _), _| *c != conn);
        if closed.initiated {
            if let Some(addr) = closed.addr {
                if self.waiting_for(&closed.fingerprint) {
                    self.standby
                        .entry(closed.fingerprint.clone())
                        .or_insert((addr, Instant::now()))
                        .0 = addr;
                }
            }
            self.retry_later(closed.fingerprint.clone());
        }
    }

    /// whether a resumable transfer with the device waits to go on
    pub(super) fn waiting_for(&self, fingerprint: &str) -> bool {
        let prefix = format!("{fingerprint}/");
        self.outgoing
            .iter()
            .any(|o| o.fingerprint == fingerprint && o.key.is_some())
            || self.history.iter().any(|r| {
                r.info.state == TransferState::Interrupted
                    && r.kept
                        .as_ref()
                        .is_some_and(|(tag, _)| tag.starts_with(&prefix))
            })
    }

    /// connects again in a while, if the device still takes file transfers
    /// or a resumable transfer with it waits to go on
    pub(super) fn retry_later(&mut self, fingerprint: String) {
        let peer = self
            .peers
            .values()
            .any(|p| p.fingerprint == fingerprint && p.connect_to.is_some());
        if !self.waiting_for(&fingerprint) {
            self.standby.remove(&fingerprint);
        }
        // only for a waiting transfer: more seldom after a while
        let delay = match (peer, self.standby.get(&fingerprint)) {
            (true, _) => RECONNECT_DELAY,
            (false, Some((_, since))) if since.elapsed() < STANDBY_EAGER => RECONNECT_DELAY,
            (false, Some(_)) => STANDBY_DELAY,
            (false, None) => return,
        };
        let internal = self.internal_tx.clone();
        spawn_local(async move {
            tokio::time::sleep(delay).await;
            let _ = internal.send(Internal::Retry { fingerprint });
        });
    }
}
