use super::*;
use rustinput_ipc::layout::MAX_REVISION_JUMP;

/// The arrangement of the computers (see [`crate::arrangement`] and
/// `rustinput_ipc::layout`): shown and changed in the window, sent to the
/// other computers of it, and taken from them.
impl Service {
    /// this computer as a machine of the arrangement, at its place in it
    pub(super) fn own_machine(&self) -> Machine {
        let (monitors, width, height) =
            arrangement::own_monitors().unwrap_or_else(|| (Vec::new(), 1920, 1080));
        let placed = self.layout.machine(&self.public_key_fingerprint);
        Machine {
            id: self.public_key_fingerprint.clone(),
            name: self.name.clone(),
            x: placed.map_or(0, |m| m.x),
            y: placed.map_or(0, |m| m.y),
            width,
            height,
            monitors,
            os: std::env::consts::OS.to_owned(),
            hostname: Some(self.name.clone()),
            ips: Vec::new(),
            port: self.port,
        }
    }

    /// the id of a client in the arrangement: its fingerprint once it
    /// described itself, else a stand-in for it on this computer
    pub(super) fn client_id(&self, handle: ClientHandle) -> String {
        match self.descriptions.get(&handle) {
            Some(Ok((fingerprint, _))) => fingerprint.clone(),
            _ => self
                .layout
                .machines
                .iter()
                .find(|m| self.client_for(m, None) == Some(handle))
                .map(|m| m.id.clone())
                .unwrap_or_else(|| format!("client-{handle}")),
        }
    }

    /// where a client listens: where it was reached, then its addresses
    pub(super) fn client_addrs(&self, handle: ClientHandle) -> Vec<SocketAddr> {
        let port = self.client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
        let mut addrs: Vec<SocketAddr> = self
            .client_manager
            .active_addr(handle)
            .into_iter()
            .collect();
        for ip in self.client_manager.get_ips(handle).unwrap_or_default() {
            let addr = SocketAddr::new(ip, port);
            if !addrs.contains(&addr) {
                addrs.push(addr);
            }
        }
        addrs
    }

    /// The window shows the arrangement; with `describe`, the clients are
    /// asked about their monitors, and it is shown again as they answer.
    pub(super) fn show_arrangement(&mut self, describe: bool) {
        let own = self.own_machine();
        let mut peers = Vec::new();
        for handle in self.client_manager.registered_clients() {
            let Some((config, state)) = self.client_manager.get_state(handle) else {
                continue;
            };
            let id = self.client_id(handle);
            let placed = self.layout.machine(&id);
            let (described, error, name, monitors, os) = match self.descriptions.get(&handle) {
                Some(Ok((_, d))) => (true, None, d.name.clone(), d.monitors.clone(), d.os.clone()),
                Some(Err(e)) => (
                    false,
                    Some(e.clone()),
                    String::new(),
                    Vec::new(),
                    String::new(),
                ),
                None => (false, None, String::new(), Vec::new(), String::new()),
            };
            let os = if os.is_empty() {
                placed.map(|m| m.os.clone()).unwrap_or_default()
            } else {
                os
            };
            let name = Some(name)
                .filter(|n| !n.is_empty())
                .or_else(|| config.hostname.clone())
                .or_else(|| config.fix_ips.first().map(|ip| ip.to_string()))
                .unwrap_or_else(|| format!("client {handle}"));
            let (width, height) = bounds(&monitors)
                .or_else(|| placed.map(|m| (m.width, m.height)))
                .unwrap_or((0, 0));
            let monitors = if monitors.is_empty() {
                placed.map(|m| m.monitors.clone()).unwrap_or_default()
            } else {
                monitors
            };
            peers.push(ArrangedPeer {
                handle,
                machine: Machine {
                    id,
                    name,
                    x: placed.map_or(0, |m| m.x),
                    y: placed.map_or(0, |m| m.y),
                    width,
                    height,
                    monitors,
                    os,
                    hostname: config.hostname.clone(),
                    ips: config.fix_ips.clone(),
                    port: config.port,
                },
                described,
                error,
                pos: config.pos,
                active: state.active,
                alive: state.alive,
                paused: state.paused,
                switched_off: state.switched_off,
                version: match self.descriptions.get(&handle) {
                    Some(Ok((_, d))) => d.version.clone(),
                    _ => String::new(),
                },
            });
        }
        self.notify_frontend(FrontendEvent::Arrangement(ArrangementView {
            own,
            layout: self.layout.clone(),
            peers,
        }));
        if !describe {
            return;
        }
        for handle in self.client_manager.registered_clients() {
            let addrs = self.client_addrs(handle);
            let (cert, results) = (self.cert.clone(), self.arrange_results_tx.clone());
            tokio::task::spawn_local(async move {
                let result = arrangement::describe(cert, addrs, None).await;
                let _ = results.send(ArrangeResult::Described(handle, result));
            });
        }
    }

    /// arranges the computers as the window says, here and on the others
    pub(super) fn arrange(&mut self, mut layout: Layout) {
        layout.revision = layout.revision.max(self.layout.revision).saturating_add(1);
        // this computer as it is now
        let own = self.own_machine();
        if let Some(me) = layout
            .machines
            .iter_mut()
            .find(|m| m.id == self.public_key_fingerprint)
        {
            me.name = own.name;
            me.hostname = own.hostname;
            me.port = own.port;
        }
        let me = self.public_key_fingerprint.clone();
        log::info!("arrangement {} from the window", layout.revision);
        self.apply_layout(layout.clone(), &me, None);
        for machine in layout.machines.iter().filter(|m| m.id != me) {
            let handle = self.client_for(machine, None);
            let mut addrs = handle.map(|h| self.client_addrs(h)).unwrap_or_default();
            for ip in &machine.ips {
                let addr = SocketAddr::new(*ip, machine.port);
                if !addrs.contains(&addr) {
                    addrs.push(addr);
                }
            }
            let expected = (is_fingerprint(&machine.id)
                && self
                    .authorized_keys
                    .read()
                    .expect("lock")
                    .contains_key(&machine.id))
            .then(|| machine.id.clone());
            let (cert, results) = (self.cert.clone(), self.arrange_results_tx.clone());
            let (layout, you, name) = (layout.clone(), machine.id.clone(), machine.name.clone());
            tokio::task::spawn_local(async move {
                let result = arrangement::arrange(cert, addrs, expected, layout, you).await;
                let _ = results.send(ArrangeResult::Sent(name, result));
            });
        }
    }

    /// shows the numbers of the monitors here and on the other computers
    pub(super) fn identify_monitors(&mut self) {
        crate::identify::show(self.name.clone());
        for handle in self.client_manager.registered_clients() {
            let addrs = self.client_addrs(handle);
            if addrs.is_empty() {
                continue;
            }
            let name = self.peer(handle).1;
            let pinned = self.pinned_peer(handle, addrs.clone());
            let (cert, results) = (self.cert.clone(), self.arrange_results_tx.clone());
            tokio::task::spawn_local(async move {
                let expected = pinned.await;
                let result = arrangement::identify(cert, addrs, expected).await;
                let _ = results.send(ArrangeResult::Identified(name, result));
            });
        }
    }

    /// Locks the screens of the computers of `clients`, and of this one if
    /// `here`. Locking only ever protects a computer: it is asked even of
    /// one paused, and done here even when paused.
    pub(super) fn lock_screens(&mut self, clients: Vec<ClientHandle>, here: bool) {
        for handle in clients {
            let addrs = self.client_addrs(handle);
            let name = self.peer(handle).1;
            log::info!("asking {name} to lock its screen");
            let pinned = self.pinned_peer(handle, addrs.clone());
            let (cert, results) = (self.cert.clone(), self.arrange_results_tx.clone());
            tokio::task::spawn_local(async move {
                let expected = pinned.await;
                let result = arrangement::lock(cert, addrs, expected).await;
                let _ = results.send(ArrangeResult::Locked(name, result));
            });
        }
        if here {
            let locking = self.lock_here();
            let (name, results) = (self.name.clone(), self.arrange_results_tx.clone());
            tokio::task::spawn_local(async move {
                let result = locking.await.map_err(ArrangeError::Failed);
                let _ = results.send(ArrangeResult::Locked(name, result));
            });
        }
    }

    /// Locks the screen of this computer: the pointer comes back here first,
    /// as the screen locker can not take a mouse RustInput holds.
    pub(super) fn lock_here(
        &self,
    ) -> impl std::future::Future<Output = Result<(), String>> + 'static {
        self.capture.release();
        async {
            tokio::time::sleep(LOCK_DELAY).await;
            tokio::task::spawn_blocking(crate::lock::lock_screen)
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        }
    }

    /// the fingerprint of a client, when it described itself, and its name
    pub(super) fn peer(&self, handle: ClientHandle) -> (Option<String>, String) {
        match self.descriptions.get(&handle) {
            Some(Ok((fingerprint, d))) => (Some(fingerprint.clone()), d.name.clone()),
            _ => (None, self.client_name(handle)),
        }
    }

    /// The certificate a request that gives something away (locking,
    /// identifying) must reach at `addrs`: the one the client described
    /// itself with, else the one that describes itself now, and only if it
    /// is authorized here. None: the request is refused without asking
    /// (0.72.0), so whoever answers at that address learns nothing.
    pub(super) fn pinned_peer(
        &self,
        handle: ClientHandle,
        addrs: Vec<SocketAddr>,
    ) -> impl std::future::Future<Output = Option<String>> + 'static {
        let known = self.peer(handle).0;
        let (cert, authorized) = (self.cert.clone(), self.authorized_keys.clone());
        async move {
            let fingerprint = match known {
                Some(fingerprint) => fingerprint,
                None => arrangement::describe(cert, addrs, None).await.ok()?.0,
            };
            let ok = authorized.read().expect("lock").contains_key(&fingerprint);
            ok.then_some(fingerprint)
        }
    }

    /// what a client is called before it described itself
    pub(super) fn client_name(&self, handle: ClientHandle) -> String {
        let config = self.client_manager.get_state(handle).map(|(c, _)| c);
        config
            .as_ref()
            .and_then(|c| c.hostname.clone())
            .or_else(|| {
                config
                    .as_ref()
                    .and_then(|c| c.fix_ips.first().map(|ip| ip.to_string()))
            })
            .unwrap_or_else(|| format!("client {handle}"))
    }

    pub(super) fn handle_arrangement_event(&mut self, event: ArrangementEvent) {
        // A computer switched off in the list neither controls this one nor
        // is controlled by it (0.53.0): it does not arrange it either (it
        // could put itself next to this one again, which switched it back
        // on), lock it, make it show its monitors, look at or take its
        // clipboard, or tell it about other computers.
        if let Some((from, addr)) = asker(&event) {
            if self.switched_off.refuses(from, addr.ip()) {
                log::info!("{addr} is switched off in the list: its request is refused");
                refuse(event, "this computer has it switched off in its list");
                return;
            }
        }
        let (layout, you, from, addr) = match event {
            ArrangementEvent::Received {
                layout,
                you,
                from,
                addr,
            } => (layout, you, from, addr),
            ArrangementEvent::Introduce {
                from,
                name,
                fingerprint,
            } => {
                self.introduced(from, name, fingerprint);
                return;
            }
            ArrangementEvent::Sound {
                from,
                addr,
                port,
                stream,
                key,
                microphone,
                done,
            } => {
                let name = self
                    .authorized_keys
                    .read()
                    .expect("lock")
                    .get(&from)
                    .cloned()
                    .unwrap_or_else(|| addr.ip().to_string());
                let result = if self.switched_off.refuses(&from, addr.ip()) {
                    Err("it has this computer switched off in its list".to_owned())
                } else {
                    self.sound
                        .incoming(&from, &name, addr, port, &stream, &key, microphone)
                };
                if let Err(e) = &result {
                    log::info!("sound: {name} listens; not sending: {e}");
                }
                let _ = done.send(result);
                self.show_sound();
                return;
            }
            ArrangementEvent::SoundStop { from } => {
                self.sound.stopped(&from);
                self.show_sound();
                return;
            }
            ArrangementEvent::Identify { addr, .. } => {
                log::info!("{addr} asks to show the numbers of the monitors");
                crate::identify::show(self.name.clone());
                return;
            }
            event @ (ArrangementEvent::Peek { .. } | ArrangementEvent::Fetch { .. }) => {
                self.clipboard_asked(event);
                return;
            }
            ArrangementEvent::Lock { addr, done, .. } => {
                log::info!("{addr} asks to lock the screen");
                let locking = self.lock_here();
                tokio::task::spawn_local(async move {
                    let result = locking.await;
                    match &result {
                        Ok(()) => log::info!("screen locked, as {addr} asked"),
                        Err(e) => log::warn!("screen not locked, as {addr} asked: {e}"),
                    }
                    let _ = done.send(result);
                });
                return;
            }
        };
        // a revision far ahead would make every later arrangement "older"
        if layout.revision > self.layout.revision.saturating_add(MAX_REVISION_JUMP) {
            log::warn!(
                "arrangement {} from {addr} is too far ahead of this one ({}), ignored",
                layout.revision,
                self.layout.revision
            );
            return;
        }
        if layout.revision < self.layout.revision {
            log::info!(
                "arrangement {} from {addr} is older than this one ({}), kept this one",
                layout.revision,
                self.layout.revision
            );
            return;
        }
        let by = layout
            .machine(&from)
            .map(|m| m.name.clone())
            .or_else(|| {
                self.authorized_keys
                    .read()
                    .expect("lock")
                    .get(&from)
                    .cloned()
            })
            .unwrap_or_else(|| addr.ip().to_string());
        self.apply_layout(layout, &you, Some((from, addr)));
        self.notify_frontend(FrontendEvent::ArrangementChanged { by });
        self.show_arrangement(false);
    }

    pub(super) fn arrange_done(&mut self, result: ArrangeResult) {
        match result {
            ArrangeResult::Described(handle, result) => {
                // Only a computer whose certificate is authorized here: its
                // fingerprint becomes the one Lock, Identify and Arrange are
                // sent to, and whoever answered at the address of the client
                // could be another one (that took the address of one that is
                // off), which would get the arrangement and could answer
                // that its screen locked.
                let result = result.and_then(|(fingerprint, description)| {
                    match self
                        .authorized_keys
                        .read()
                        .expect("lock")
                        .contains_key(&fingerprint)
                    {
                        true => Ok((fingerprint, description)),
                        false => Err(ArrangeError::Refused(format!(
                            "its certificate {fingerprint} is not authorized here"
                        ))),
                    }
                });
                if let Err(e) = &result {
                    log::info!("client {handle} did not describe itself: {e}");
                }
                self.descriptions
                    .insert(handle, result.map_err(|e| e.to_string()));
                self.update_switched_off();
                self.show_arrangement(false);
            }
            ArrangeResult::Sent(name, result) => {
                let error = result.err().map(|e| e.to_string());
                match &error {
                    None => log::info!("arrangement sent to {name}"),
                    Some(e) => log::warn!("arrangement not sent to {name}: {e}"),
                }
                self.notify_frontend(FrontendEvent::ArrangementSent { name, error });
            }
            ArrangeResult::Locked(name, result) => match result {
                Ok(()) => log::info!("the screen of {name} is locked"),
                Err(e) => {
                    log::warn!("the screen of {name} did not lock: {e}");
                    self.notify_frontend(FrontendEvent::ScreenNotLocked {
                        name,
                        error: e.to_string(),
                    });
                }
            },
            ArrangeResult::Identified(name, result) => match result {
                Ok(()) => log::info!("{name} shows the numbers of its monitors"),
                Err(e) => {
                    log::warn!("{name} did not show the numbers of its monitors: {e}");
                    self.notify_frontend(FrontendEvent::MonitorsNotIdentified {
                        name,
                        error: e.to_string(),
                    });
                }
            },
        }
    }

    /// The client of `machine`: by the fingerprint it described itself
    /// with, by the stand-in id of this computer, by name, by address, or
    /// (`sender`) by the address an arrangement came from.
    pub(super) fn client_for(
        &self,
        machine: &Machine,
        sender: Option<&(String, SocketAddr)>,
    ) -> Option<ClientHandle> {
        let clients = self.client_manager.get_client_states();
        let by_fingerprint = clients.iter().find(
            |(h, ..)| matches!(self.descriptions.get(h), Some(Ok((fp, _))) if *fp == machine.id),
        );
        let by_stand_in = || {
            clients
                .iter()
                .find(|(h, ..)| machine.id == format!("client-{h}"))
        };
        let same_name = |name: &Option<String>| {
            name.as_ref().is_some_and(|n| {
                machine
                    .hostname
                    .iter()
                    .chain(std::iter::once(&machine.name))
                    .any(|m| m.eq_ignore_ascii_case(n))
            })
        };
        let by_name = || clients.iter().find(|(_, c, _)| same_name(&c.hostname));
        let by_address = || {
            clients.iter().find(|(_, c, s)| {
                let sent_from = sender
                    .filter(|(fp, _)| *fp == machine.id)
                    .map(|(_, addr)| addr.ip());
                c.fix_ips
                    .iter()
                    .chain(s.ips.iter())
                    .any(|ip| machine.ips.contains(ip) || Some(*ip) == sent_from)
            })
        };
        by_fingerprint
            .or_else(by_stand_in)
            .or_else(by_name)
            .or_else(by_address)
            .map(|(h, ..)| *h)
    }

    /// Takes `layout`, in which this computer is `me`: each computer next to
    /// it becomes an active client at its edge and part of it, a computer of
    /// the arrangement that does not touch it is not reached any more.
    /// `sender` is the computer the arrangement came from.
    pub(super) fn apply_layout(
        &mut self,
        layout: Layout,
        me: &str,
        sender: Option<(String, SocketAddr)>,
    ) {
        let neighbors = layout.neighbors(me);
        for machine in layout.machines.iter().filter(|m| m.id != me) {
            let handle = self.client_for(machine, sender.as_ref());
            let neighbor = neighbors.iter().find(|n| n.id == machine.id);
            match (handle, neighbor) {
                (Some(handle), Some(n)) => self.place_client(handle, n.pos, n.link),
                (None, Some(n)) => {
                    // only a computer whose certificate is authorized here
                    // becomes a client: not whatever an arrangement names
                    let authorized = is_fingerprint(&machine.id)
                        && self
                            .authorized_keys
                            .read()
                            .expect("lock")
                            .contains_key(&machine.id);
                    if !authorized {
                        log::info!(
                            "arrangement: {} is not an authorized computer, not added",
                            machine.name
                        );
                        continue;
                    }
                    // a computer this one did not know: reached at its name,
                    // its addresses, or where the arrangement came from
                    let handle = self.client_manager.add_client();
                    let mut ips: Vec<IpAddr> = machine
                        .ips
                        .iter()
                        .copied()
                        .filter(|ip| usable_ip(*ip))
                        .collect();
                    if let Some((fp, addr)) = &sender {
                        if *fp == machine.id && !ips.contains(&addr.ip()) {
                            ips.push(addr.ip());
                        }
                    }
                    let hostname = machine.hostname.clone().filter(|_| ips.is_empty());
                    log::info!(
                        "arrangement: new client {handle} for {} ({hostname:?}, {ips:?})",
                        machine.name
                    );
                    self.client_manager.set_hostname(handle, hostname);
                    self.client_manager.set_fix_ips(handle, ips);
                    self.client_manager.set_port(handle, machine.port);
                    self.notify_frontend(FrontendEvent::Created(
                        handle,
                        self.client_manager.get_state(handle).expect("client").0,
                        self.client_manager.get_state(handle).expect("client").1,
                    ));
                    self.place_client(handle, n.pos, n.link);
                }
                (Some(handle), None) => {
                    // in the arrangement, not next to this computer
                    if self.client_manager.active_clients().contains(&handle) {
                        log::info!("arrangement: client {handle} is not next to this computer");
                        self.deactivate_client(handle);
                        self.broadcast_client(handle);
                    }
                }
                (None, None) => {}
            }
        }
        self.layout = layout;
        self.arrangement.set_revision(self.layout.revision);
        self.save_config();
        self.update_switched_off();
    }

    /// puts the client at `pos`, on the parts of the edges in `link`, active
    pub(super) fn place_client(&mut self, handle: ClientHandle, pos: Position, link: EdgeLink) {
        let active = self.client_manager.active_clients().contains(&handle);
        if active {
            self.deactivate_client(handle);
        }
        self.client_manager.set_pos(handle, pos);
        self.client_manager.set_link(handle, link);
        self.activate_client(handle);
        self.broadcast_client(handle);
        log::info!("arrangement: client {handle} at {pos}, {link:?}");
    }
}

/// the certificate and the address of the device a request of the
/// arrangement channel comes from; `None` for those always taken (Sound is
/// refused with its own reason, and a computer may always stop listening)
pub(super) fn asker(event: &ArrangementEvent) -> Option<(&str, SocketAddr)> {
    match event {
        ArrangementEvent::Received { from, addr, .. }
        | ArrangementEvent::Identify { from, addr }
        | ArrangementEvent::Lock { from, addr, .. }
        | ArrangementEvent::Peek { from, addr, .. }
        | ArrangementEvent::Fetch { from, addr, .. } => Some((from, *addr)),
        // no address: by the certificate alone
        ArrangementEvent::Introduce { .. }
        | ArrangementEvent::Sound { .. }
        | ArrangementEvent::SoundStop { .. } => None,
    }
}

/// answers a request of the arrangement channel with `why`, refused
pub(super) fn refuse(event: ArrangementEvent, why: &str) {
    match event {
        ArrangementEvent::Lock { done, .. } => {
            let _ = done.send(Err(why.to_owned()));
        }
        ArrangementEvent::Peek { done, .. } => {
            let _ = done.send((Some(ClipboardSeen::Hidden), None));
        }
        ArrangementEvent::Fetch { done, .. } => {
            let _ = done.send(Err(why.to_owned()));
        }
        ArrangementEvent::Sound { done, .. } => {
            let _ = done.send(Err(why.to_owned()));
        }
        ArrangementEvent::Received { .. }
        | ArrangementEvent::Identify { .. }
        | ArrangementEvent::Introduce { .. }
        | ArrangementEvent::SoundStop { .. } => {}
    }
}

/// the size of the desktop of `monitors`, none without monitors
pub(super) fn bounds(monitors: &[Monitor]) -> Option<(i32, i32)> {
    let width = monitors.iter().map(|m| m.x + m.width).max()?;
    let height = monitors.iter().map(|m| m.y + m.height).max()?;
    Some((width, height))
}

/// whether a peer may send this computer to `ip`: not loopback, unspecified,
/// multicast or broadcast
pub(super) fn usable_ip(ip: IpAddr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    !matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
}

/// whether `id` is a certificate fingerprint (32 bytes in hex, with colons)
pub(super) fn is_fingerprint(id: &str) -> bool {
    id.len() == 95
        && id
            .split(':')
            .all(|b| b.len() == 2 && b.chars().all(|c| c.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_a_peer_may_not_point_this_computer_to() {
        for ip in [
            "127.0.0.1",
            "::1",
            "0.0.0.0",
            "::",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            assert!(!usable_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["192.168.1.5", "10.0.0.2", "fe80::1"] {
            assert!(usable_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn only_fingerprints_are_ids_of_authorized_computers() {
        let fp = vec!["ab"; 32].join(":");
        assert!(is_fingerprint(&fp));
        assert!(!is_fingerprint("192.168.1.5"));
    }
}
