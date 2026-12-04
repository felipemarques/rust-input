//! Sending: the transfers this device offers, and streaming their files.

use super::*;

#[derive(Debug)]
pub(super) enum OutState {
    /// the copied files are being listed
    Scanning,
    Waiting,
    /// offered on the connection, waiting for the answer
    Offered(u64),
    Streaming(u64, JoinHandle<()>),
    /// everything was sent, waiting for the receiver to confirm
    Streamed(u64),
}

pub(super) struct Outgoing {
    /// id reported to the user, the same from start to end
    pub(super) uid: u64,
    /// id on the connection
    pub(super) id: u32,
    pub(super) peer: Peer,
    pub(super) fingerprint: String,
    pub(super) initiated: bool,
    pub(super) manifest: Option<Rc<Manifest>>,
    pub(super) listing: Listing,
    pub(super) started_ms: u64,
    pub(super) progress: Rc<RefCell<Progress>>,
    pub(super) state: OutState,
    /// the device goes on with transfers where they stopped
    pub(super) resume: bool,
    /// resumable: what identifies these files to the receiver
    pub(super) key: Option<String>,
    /// resumable: its connection was lost, it goes on once there is one
    pub(super) interrupted: bool,
    /// sent by itself, see [`FilesHandle::send`]
    pub(super) automatic: bool,
}

impl Outgoing {
    pub(super) fn conn(&self) -> Option<u64> {
        match self.state {
            OutState::Offered(c) | OutState::Streaming(c, _) | OutState::Streamed(c) => Some(c),
            OutState::Scanning | OutState::Waiting => None,
        }
    }
}

/// the name of the file of `entry`, without its folders
pub(super) fn file_name(entry: &Entry) -> String {
    entry
        .path
        .rsplit('/')
        .next()
        .unwrap_or(&entry.path)
        .to_owned()
}

/// Where a resumable transfer goes on, from where the receiver asks (`at`):
/// there, if the last bytes it has of that file are those of this file, else
/// at the start of that file. A file that changed since it was copied ends
/// the transfer.
pub(super) async fn resume_at(manifest: &Manifest, at: Position) -> Result<Position, String> {
    let files: Vec<(&Entry, &PathBuf)> = manifest
        .entries
        .iter()
        .filter(|e| !e.dir)
        .zip(&manifest.sources)
        .collect();
    let index = at.file as usize;
    let start = Position {
        file: at.file,
        ..Default::default()
    };
    if index > files.len() {
        return Err("the receiver asked for a file the transfer does not have".into());
    }
    let Some(&(entry, source)) = files.get(index) else {
        // everything arrived
        return Ok(start);
    };
    if at.offset == 0 || at.offset > entry.size {
        return Ok(start);
    }
    let name = file_name(entry);
    let (path, size, modified) = (source.clone(), entry.size, entry.modified);
    let same = tokio::task::spawn_blocking(move || {
        as_user(|| {
            let mut file = fs::File::open(&path)?;
            let metadata = file.metadata()?;
            if metadata.len() != size
                || (modified.is_some() && manifest::modified(&metadata) != modified)
            {
                return Ok(None);
            }
            Ok(Some(store::tail_hash(&mut file, at.offset)? == at.tail))
        })
    })
    .await
    .map_err(|e| e.to_string())?;
    match same {
        Ok(Some(true)) => Ok(Position {
            offset: at.offset,
            ..start
        }),
        Ok(Some(false)) => {
            log::info!("{name}: what the receiver has is not this file, it is sent again");
            Ok(start)
        }
        // from its start: sending it finds that it changed, and skips it
        Ok(None) => {
            log::info!("{name} changed since it was copied");
            Ok(start)
        }
        Err(e) => Err(format!("{name}: {e}")),
    }
}

/// why a file is not sent after all: a word of [`LeftOut`] and the error
pub(super) fn why_not(e: &io::Error) -> (&'static str, String) {
    match e.kind() {
        io::ErrorKind::NotFound => (LEFT_OUT_GONE, String::new()),
        io::ErrorKind::UnexpectedEof => (LEFT_OUT_CHANGED, String::new()),
        _ => (LEFT_OUT_UNREADABLE, e.to_string()),
    }
}

/// whether `file` is still what `entry` says: its size and modification time
pub(super) fn unchanged(file: &std::fs::File, entry: &Entry) -> bool {
    file.metadata().is_ok_and(|m| {
        m.len() == entry.size
            && (entry.modified.is_none() || manifest::modified(&m) == entry.modified)
    })
}

/// What one blocking read of a chunk gives back.
pub(super) struct Chunk {
    pub(super) file: std::fs::File,
    pub(super) bytes: io::Result<Vec<u8>>,
    /// the file is not what it was when copied (only asked for the last chunk)
    pub(super) changed: bool,
}

/// Reads `length` bytes straight into the buffer of the frame, on a thread
/// that may block. With `check`, also whether the file changed.
pub(super) async fn read_chunk(
    mut file: std::fs::File,
    length: usize,
    check: Option<Entry>,
) -> Result<Chunk, String> {
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        // no zeroing: the bytes are read into spare capacity
        let mut bytes = Vec::with_capacity(length);
        let read = (&mut file)
            .take(length as u64)
            .read_to_end(&mut bytes)
            .and_then(|n| {
                if n == length {
                    Ok(())
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                }
            });
        let changed = read.is_ok() && check.is_some_and(|entry| !unchanged(&file, &entry));
        Chunk {
            file,
            bytes: read.map(|()| bytes),
            changed,
        }
    })
    .await
    .map_err(|e| e.to_string())
}

/// Sends the contents of the files of a transfer, one file after the
/// other, from `from` on (the start, unless a resumable transfer goes on).
/// In a `resumable` one a file that can not be sent as it was copied (it
/// changed, went away, can not be read) is skipped with [`Frame::Skip`];
/// otherwise that ends the transfer.
pub(super) async fn stream(
    id: u32,
    manifest: &Manifest,
    from: Position,
    resumable: bool,
    writer: mpsc::Sender<Frame>,
    progress: Rc<RefCell<Progress>>,
) -> Result<(), String> {
    let files = manifest.entries.iter().filter(|e| !e.dir);
    let before = files
        .clone()
        .take(from.file as usize)
        .map(|e| e.size)
        .sum::<u64>()
        + from.offset;
    {
        let mut progress = progress.borrow_mut();
        progress.files_done = from.file;
        progress.bytes_done = before;
        progress.resumed = (before > 0).then(|| (before, now_ms()));
    }
    for (index, (entry, source)) in files.zip(&manifest.sources).enumerate() {
        if index < from.file as usize {
            continue;
        }
        let skip = if index == from.file as usize {
            from.offset
        } else {
            0
        };
        let name = file_name(entry);
        progress.borrow_mut().current = Some(name.clone());
        let mut remaining = entry.size - skip;
        // skips the rest of this file, if the receiver can
        let skipped = |why: &str, detail: String, remaining: u64| {
            let writer = writer.clone();
            let progress = progress.clone();
            let (why, path) = (why.to_owned(), entry.path.clone());
            async move {
                log::info!(
                    "{path}: not sent ({why}{})",
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    }
                );
                let frame = Frame::Skip {
                    id,
                    file: index as u32,
                    why: why.clone(),
                    detail: detail.clone(),
                };
                writer.send(frame).await.map_err(|_| LOST.to_owned())?;
                let mut progress = progress.borrow_mut();
                progress.bytes_done += remaining;
                progress.files_done += 1;
                progress.left_out.push(LeftOut::new(path, &why, detail));
                Ok::<_, String>(())
            }
        };
        let path = source.clone();
        let opened = tokio::task::spawn_blocking(move || as_user(|| std::fs::File::open(&path)))
            .await
            .map_err(|e| e.to_string())?;
        let mut file = match opened {
            Ok(file) => file,
            Err(e) if resumable => {
                let (why, detail) = why_not(&e);
                skipped(why, detail, remaining).await?;
                continue;
            }
            Err(e) => return Err(format!("{name}: {e}")),
        };
        if skip > 0 {
            use std::io::Seek;
            file.seek(io::SeekFrom::Start(skip))
                .map_err(|e| format!("{name}: {e}"))?;
        }
        let mut gave_up = false;
        while remaining > 0 {
            let length = remaining.min(CHUNK_SIZE as u64);
            // before its last bytes: a file that changed meanwhile is not
            // sent as if it had not
            let check = (resumable && length == remaining).then(|| entry.clone());
            let Chunk {
                file: back,
                bytes,
                changed,
            } = read_chunk(file, length as usize, check).await?;
            file = back;
            let chunk = match bytes {
                Ok(chunk) => chunk,
                Err(e) => {
                    if resumable {
                        let (why, detail) = why_not(&e);
                        skipped(why, detail, remaining).await?;
                        gave_up = true;
                        break;
                    }
                    return Err(if e.kind() == io::ErrorKind::UnexpectedEof {
                        format!("{name} got smaller while it was sent")
                    } else {
                        format!("{name}: {e}")
                    });
                }
            };
            if changed {
                skipped(LEFT_OUT_CHANGED, String::new(), remaining).await?;
                gave_up = true;
                break;
            }
            writer
                .send(Frame::Data { id, bytes: chunk })
                .await
                .map_err(|_| LOST.to_owned())?;
            remaining -= length;
            progress.borrow_mut().bytes_done += length;
        }
        if !gave_up {
            progress.borrow_mut().files_done += 1;
        }
    }
    progress.borrow_mut().current = None;
    Ok(())
}

impl Task {
    /// sends what was chosen in a file manager to every connected device
    pub(super) fn send_explicit(&mut self) {
        self.explicit_at = None;
        let mut seen = HashSet::new();
        let paths: Vec<PathBuf> = std::mem::take(&mut self.explicit)
            .into_iter()
            .filter(|p| seen.insert(p.clone()))
            .collect();
        if paths.is_empty() {
            return;
        }
        // Two devices listing each other are peers twice: once in each
        // direction. Send once per device, preferably over an open channel.
        let mut peers: Vec<&PeerInfo> = self.peers.values().collect();
        peers.sort_by_key(|p| self.conn_for(&p.fingerprint, p.initiated()).is_none());
        let mut devices = HashSet::new();
        let targets: Vec<Peer> = peers
            .into_iter()
            .filter(|p| devices.insert(p.fingerprint.clone()))
            .map(|p| p.peer)
            .collect();
        if targets.is_empty() {
            let reason = "no connected computer takes files".to_owned();
            log::warn!("{reason}, {} item(s) not sent", paths.len());
            let uid = self.uid();
            let progress = Progress {
                files: paths.len() as u32,
                ..Default::default()
            };
            self.finished(Finished {
                uid,
                sending: true,
                peer: "RustInput".into(),
                progress,
                state: TransferState::Failed(reason),
                started_ms: now_ms(),
                listing: Vec::new(),
                paths: Vec::new(),
            });
            return;
        }
        log::info!("sending {} item(s) chosen in a file manager", paths.len());
        for peer in targets {
            self.send(peer, paths.clone(), false);
        }
    }

    pub(super) fn send(&mut self, peer: Peer, paths: Vec<PathBuf>, automatic: bool) {
        let Some(info) = self.peers.get(&peer) else {
            log::info!("{peer} does not take file transfers, the copied files stay here");
            return;
        };
        let (fingerprint, initiated, resume) =
            (info.fingerprint.clone(), info.initiated(), info.resume);
        let id = self.next_transfer;
        self.next_transfer = self.next_transfer.wrapping_add(1);
        let uid = self.uid();
        log::info!("sending {} copied item(s) to {peer}", paths.len());
        self.outgoing.push(Outgoing {
            uid,
            id,
            peer,
            fingerprint,
            initiated,
            manifest: None,
            listing: Vec::new(),
            started_ms: now_ms(),
            progress: Default::default(),
            state: OutState::Scanning,
            resume,
            key: None,
            interrupted: false,
            automatic,
        });
        // listing large folders takes a while, the input must not wait for it
        let internal = self.internal_tx.clone();
        spawn_local(async move {
            let manifest = tokio::task::spawn_blocking(move || as_user(|| manifest::scan(&paths)))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            let _ = internal.send(Internal::Scanned { id, manifest });
        });
    }

    /// a frame from the receiver of one of our transfers
    pub(super) async fn frame(&mut self, conn: u64, frame: Frame) {
        let id = frame.id();
        let Some(index) = self
            .outgoing
            .iter()
            .position(|o| o.id == id && o.conn() == Some(conn))
        else {
            log::debug!("file channel: {frame:?} for no transfer");
            return;
        };
        match frame {
            Frame::Accept { .. } | Frame::AcceptAt { .. } => {
                let at = match frame {
                    Frame::AcceptAt { at, .. } => Some(at),
                    _ => None,
                };
                let Some(writer) = self.conns.get(&conn).map(|c| c.writer.clone()) else {
                    return;
                };
                let outgoing = &mut self.outgoing[index];
                // a second answer would start a second stream, which a
                // cancel would not stop
                if !matches!(outgoing.state, OutState::Offered(_)) {
                    log::debug!("file channel: {frame:?} answers no offer waiting");
                    return;
                }
                let Some(manifest) = outgoing.manifest.clone() else {
                    return;
                };
                if at.is_some() != outgoing.key.is_some() {
                    log::debug!("file channel: {frame:?} does not answer the offer");
                    return;
                }
                let (progress, internal) = (outgoing.progress.clone(), self.internal_tx.clone());
                let task = spawn_local(async move {
                    let result = async {
                        let mut from = Position::default();
                        if let Some(at) = at {
                            from = resume_at(&manifest, at).await?;
                            if from != Position::default() {
                                log::info!(
                                    "sending files: going on at file {}, byte {}",
                                    from.file,
                                    from.offset
                                );
                            }
                            writer
                                .send(Frame::Start {
                                    id,
                                    file: from.file,
                                    offset: from.offset,
                                })
                                .await
                                .map_err(|_| LOST.to_owned())?;
                        }
                        stream(id, &manifest, from, at.is_some(), writer, progress).await
                    };
                    let result = result.await;
                    let _ = internal.send(Internal::Streamed { id, result });
                });
                outgoing.state = OutState::Streaming(conn, task);
            }
            Frame::Decline { reason, .. }
                if reason == ALREADY_RECEIVED && self.outgoing[index].key.is_some() =>
            {
                self.delivered(index);
            }
            Frame::Decline { reason, .. } => {
                let peer = self.name(&self.outgoing[index].fingerprint);
                self.fail_outgoing(id, format!("{peer} refused the files: {reason}"));
            }
            Frame::Abort { .. } => {
                self.send_frame(id, |id| Frame::Cancel { id }).await;
                let peer = self.name(&self.outgoing[index].fingerprint);
                self.fail_outgoing(id, format!("cancelled on {peer}"));
            }
            Frame::Complete { .. } => self.delivered(index),
            frame => log::debug!("file channel: unexpected {frame:?}"),
        }
    }

    /// the receiver has everything of the outgoing transfer at `index`
    pub(super) fn delivered(&mut self, index: usize) {
        let outgoing = self.outgoing.remove(index);
        if let OutState::Streaming(_, task) = &outgoing.state {
            task.abort();
        }
        let peer = self.name(&outgoing.fingerprint);
        let mut progress = outgoing.progress.borrow().clone();
        progress.files_done = progress.files;
        progress.bytes_done = progress.bytes;
        progress.current = None;
        log::info!("{} file(s) delivered to {peer}", progress.files);
        self.finished(Finished {
            uid: outgoing.uid,
            sending: true,
            peer,
            progress,
            state: TransferState::Done,
            started_ms: outgoing.started_ms,
            listing: outgoing.listing,
            paths: Vec::new(),
        });
        self.start_next();
    }

    /// writes a frame about the outgoing transfer `id` on its connection
    pub(super) async fn send_frame(&self, id: u32, frame: impl FnOnce(u32) -> Frame) {
        let writer = self
            .outgoing
            .iter()
            .find(|o| o.id == id)
            .and_then(Outgoing::conn)
            .and_then(|c| self.conns.get(&c))
            .map(|c| c.writer.clone());
        if let Some(writer) = writer {
            let _ = writer.send(frame(id)).await;
        }
    }

    pub(super) fn fail_outgoing(&mut self, id: u32, reason: String) {
        let Some(index) = self.outgoing.iter().position(|o| o.id == id) else {
            return;
        };
        let outgoing = self.outgoing.remove(index);
        if let OutState::Streaming(_, task) = &outgoing.state {
            task.abort();
        }
        let peer = self.name(&outgoing.fingerprint);
        log::warn!("sending files to {peer} failed: {reason}");
        let progress = outgoing.progress.borrow().clone();
        self.finished(Finished {
            uid: outgoing.uid,
            sending: true,
            peer,
            progress,
            state: TransferState::Failed(reason),
            started_ms: outgoing.started_ms,
            listing: Vec::new(),
            paths: Vec::new(),
        });
        self.start_next();
    }

    /// offers the next waiting transfer on every idle connection
    pub(super) fn start_next(&mut self) {
        let busy: HashSet<u64> = self.outgoing.iter().filter_map(Outgoing::conn).collect();
        // the same files to the same device go one after the other: the
        // receiver would take a second offer of them for the first one
        // going on over another connection
        let mut moving: HashSet<(String, String)> = self
            .outgoing
            .iter()
            .filter(|o| o.conn().is_some())
            .filter_map(|o| Some((o.fingerprint.clone(), o.key.clone()?)))
            .collect();
        let mut started = HashSet::new();
        let peers = &self.peers;
        for outgoing in &mut self.outgoing {
            if !matches!(outgoing.state, OutState::Waiting) {
                continue;
            }
            // the device came back without going on where transfers stopped
            // (an older RustInput): a plain offer, from the start
            let mut known = peers
                .values()
                .filter(|p| p.fingerprint == outgoing.fingerprint)
                .peekable();
            if outgoing.key.is_some() && known.peek().is_some() && !known.all(|p| p.resume) {
                outgoing.key = None;
            }
            if let Some(key) = &outgoing.key {
                if moving.contains(&(outgoing.fingerprint.clone(), key.clone())) {
                    continue;
                }
            }
            // a resumable transfer may go on over the connection in the
            // other direction, the same as before is preferred
            let same = |c: &&Conn| c.fingerprint == outgoing.fingerprint;
            let Some(conn) = self
                .conns
                .iter()
                .filter(|(_, c)| same(c))
                .filter(|(_, c)| c.initiated == outgoing.initiated || outgoing.key.is_some())
                .min_by_key(|(_, c)| c.initiated != outgoing.initiated)
                .map(|(&conn, _)| conn)
            else {
                continue;
            };
            let c = &self.conns[&conn];
            if busy.contains(&conn) || !started.insert(conn) {
                continue;
            }
            // room in the queue first: the offer is a copy of the whole
            // list of entries, not made for nothing
            let Ok(permit) = c.writer.try_reserve() else {
                continue;
            };
            let Some(manifest) = &outgoing.manifest else {
                continue;
            };
            let offer = match &outgoing.key {
                Some(key) => Frame::OfferResumable {
                    id: outgoing.id,
                    key: key.clone(),
                    entries: manifest.entries.clone(),
                    continued: outgoing.interrupted,
                    automatic: outgoing.automatic,
                    left_out: manifest.left_out.clone(),
                },
                None => Frame::Offer {
                    id: outgoing.id,
                    entries: manifest.entries.clone(),
                },
            };
            // the queue has room: nothing else is offered on this connection
            permit.send(offer);
            outgoing.state = OutState::Offered(conn);
            if let Some(key) = &outgoing.key {
                moving.insert((outgoing.fingerprint.clone(), key.clone()));
            }
        }
    }

    /// A resumable transfer this device sends lost its connection: it waits
    /// for the device to be connected again, and goes on where it stopped.
    pub(super) fn interrupt(&mut self, id: u32) {
        let Some(outgoing) = self.outgoing.iter_mut().find(|o| o.id == id) else {
            return;
        };
        if outgoing.conn().is_none() {
            // waiting already
            return;
        }
        if let OutState::Streaming(_, task) = &outgoing.state {
            task.abort();
        }
        outgoing.state = OutState::Waiting;
        outgoing.interrupted = true;
        let (p, fingerprint) = (
            outgoing.progress.borrow().clone(),
            outgoing.fingerprint.clone(),
        );
        outgoing.progress.borrow_mut().current = None;
        let peer = self.name(&fingerprint);
        log::info!("sending files to {peer}: {LOST}, it goes on when {peer} is back");
        let text = format!(
            "↑ to {peer}: interrupted after {} of {} files ({} of {}), goes on when {peer} is back",
            p.files_done,
            p.files,
            human_size(p.bytes_done),
            human_size(p.bytes)
        );
        self.journal.write(&text);
        self.start_next();
    }

    pub(super) fn cancel_outgoing(&mut self, id: u32) {
        let conn = self
            .outgoing
            .iter()
            .find(|o| o.id == id)
            .and_then(Outgoing::conn);
        if let Some(c) = conn.and_then(|c| self.conns.get(&c)) {
            let _ = c.writer.try_send(Frame::Cancel { id });
        }
        self.fail_outgoing(id, "cancelled".into());
    }
}
