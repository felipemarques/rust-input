//! Receiving: what the reader of a connection takes in.

use super::*;

/// a transfer the reader of a connection is receiving
pub(super) struct Incoming {
    pub(super) id: u32,
    pub(super) started_ms: u64,
    pub(super) receiving: store::Receiving,
    /// resumable: its key, taken while it is received
    pub(super) busy: Option<Busy>,
    /// went on where it stopped: the bytes there already, and when
    pub(super) resumed: Option<(u64, u64)>,
    /// what the sender left out, what was renamed here, what was skipped
    pub(super) left_out: Vec<LeftOut>,
}

impl Incoming {
    pub(super) fn progress(&self) -> Receive {
        let r = &self.receiving;
        Receive {
            id: self.id,
            started_ms: self.started_ms,
            progress: Progress {
                files: r.files as u32,
                files_done: r.files_done as u32,
                bytes: r.bytes,
                bytes_done: r.bytes_done,
                current: r.current_name(),
                resumed: self.resumed,
                left_out: self.left_out.clone(),
            },
            kept: self
                .busy
                .as_ref()
                .map(|b| (b.tag.clone(), self.receiving.partial())),
        }
    }

    /// Brings the counters of `receive` up to date after data came in, with
    /// no copy of the lists in it (those only change with other frames).
    /// False when it is another transfer, which needs the whole snapshot.
    pub(super) fn update_counters(&self, receive: &mut Receive) -> bool {
        if receive.id != self.id {
            return false;
        }
        let r = &self.receiving;
        let progress = &mut receive.progress;
        progress.files_done = r.files_done as u32;
        progress.bytes_done = r.bytes_done;
        progress.current = r.current_name();
        true
    }

    /// gives the transfer up: removes what arrived
    pub(super) async fn discard(self) {
        self.receiving.discard().await;
    }
}

/// what the reader of a connection needs besides the connection
pub(super) struct Reader {
    pub(super) conn: u64,
    /// fingerprint of the peer
    pub(super) fingerprint: String,
    /// the devices authorized here: one the user no longer authorizes sends
    /// nothing more (its channel closes at its next frame)
    pub(super) authorized: AuthorizedKeys,
    pub(super) writer: mpsc::Sender<Frame>,
    pub(super) receiving: Rc<RefCell<Option<Receive>>>,
    pub(super) received_dir: Option<PathBuf>,
    pub(super) internal: Sender<Internal>,
    pub(super) busy: Rc<RefCell<HashSet<String>>>,
    pub(super) refused: Rc<RefCell<Recent>>,
    /// resumable transfers received in this run, see [`ALREADY_RECEIVED`]
    pub(super) received: Rc<RefCell<Recent>>,
    /// see [`FilesHandle::set_ask_above`]
    pub(super) ask_above: Rc<Cell<u64>>,
}

impl Reader {
    /// Whether an offer has to ask the user first: sent by itself, the
    /// first time (not going on after its connection was lost), and larger
    /// than what is received without asking. Then the user is asked.
    pub(super) fn ask(
        &self,
        automatic: bool,
        continued: bool,
        entries: &[Entry],
    ) -> Option<Asking> {
        let limit = self.ask_above.get();
        // the sizes add up: checked as the offer was read (`wire::total`)
        let bytes = wire::total(entries).unwrap_or(u64::MAX);
        if !automatic || continued || limit == 0 || bytes <= limit {
            return None;
        }
        let (reply, answer) = oneshot::channel();
        let files = entries.iter().filter(|e| !e.dir).count() as u32;
        let _ = self.internal.send(Internal::Ask {
            conn: self.conn,
            files,
            bytes,
            reply,
        });
        let until =
            tokio::time::Instant::now() + Duration::from_secs(rustinput_ipc::ASK_TRANSFER_SECONDS);
        Some(Asking {
            answer,
            until,
            limit,
        })
    }

    /// Whether `needed` more bytes fit below the folder of received files,
    /// leaving [`store::margin`] free: why not, if they do not.
    pub(super) fn no_room(dir: &Path, needed: u64) -> Option<String> {
        let (free, total) = store::space(dir)?;
        let margin = store::margin(total);
        (needed.saturating_add(margin) > free).then(|| {
            format!(
                "not enough free space there: {} needed, {} free",
                human_size(needed),
                human_size(free.saturating_sub(margin))
            )
        })
    }

    /// the answer to an offer: the folder to receive it into, or why not;
    /// `resumable`: its key, and whether it goes on by itself after its
    /// connection was lost
    pub(super) async fn offer(
        &self,
        id: u32,
        resumable: Option<(String, bool)>,
        entries: Vec<Entry>,
        left_out: Vec<LeftOut>,
    ) -> (Frame, Option<Incoming>) {
        let decline = |reason: String| Frame::Decline { id, reason };
        let Some(dir) = &self.received_dir else {
            return (decline("no folder to receive files into".into()), None);
        };
        let files = listing(&entries);
        let started_ms = now_ms();
        let Some(bytes) = wire::total(&entries) else {
            return (decline("the sizes of the files do not add up".into()), None);
        };
        if resumable.is_none() {
            if let Some(reason) = Self::no_room(dir, bytes) {
                log::warn!("files from {}: {reason}", self.fingerprint);
                return (decline(reason), None);
            }
        }
        let (incoming, reply, resumed, tag) = match resumable {
            None => match store::Receiving::start(dir, id, entries).await {
                Ok(receiving) => {
                    let mut left_out = left_out;
                    left_out.extend(receiving.renamed.iter().cloned());
                    let incoming = Incoming {
                        id,
                        started_ms,
                        receiving,
                        busy: None,
                        resumed: None,
                        left_out,
                    };
                    (incoming, Frame::Accept { id }, None, None)
                }
                Err(e) => return (decline(e.to_string()), None),
            },
            Some((key, continued)) => {
                let tag = format!("{}/{key}", self.fingerprint);
                // cancelled here while interrupted: not when it goes on by
                // itself, but when the user sends the files again
                if continued && self.refused.borrow().contains(&tag) {
                    return (decline("the transfer was cancelled here".into()), None);
                }
                self.refused.borrow_mut().remove(&tag);
                if continued && self.received.borrow().contains(&tag) {
                    return (decline(ALREADY_RECEIVED.into()), None);
                }
                if self.busy.borrow().contains(&tag) {
                    let _ = self.internal.send(Internal::Preempt {
                        conn: self.conn,
                        tag: tag.clone(),
                    });
                    let until = tokio::time::Instant::now() + PREEMPT_WAIT;
                    while self.busy.borrow().contains(&tag) && tokio::time::Instant::now() < until {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
                if !self.busy.borrow_mut().insert(tag.clone()) {
                    return (
                        decline("these files are coming over another connection".into()),
                        None,
                    );
                }
                let busy = Busy {
                    keys: self.busy.clone(),
                    tag: tag.clone(),
                };
                match store::Receiving::resumable(dir, id, &self.fingerprint, &key, entries).await {
                    Ok((receiving, _))
                        if Self::no_room(dir, bytes - receiving.bytes_done).is_some() =>
                    {
                        let reason =
                            Self::no_room(dir, bytes - receiving.bytes_done).expect("checked");
                        log::warn!("files from {}: {reason}", self.fingerprint);
                        // what arrived before stays, for when there is room
                        if receiving.bytes_done == 0 {
                            receiving.discard().await;
                        }
                        return (decline(reason), None);
                    }
                    Ok((receiving, at)) => {
                        let resumed = (receiving.bytes_done > 0).then_some(receiving.bytes_done);
                        let mut left_out = left_out;
                        left_out.extend(receiving.renamed.iter().cloned());
                        let incoming = Incoming {
                            id,
                            started_ms,
                            receiving,
                            busy: Some(busy),
                            resumed: None,
                            left_out,
                        };
                        (incoming, Frame::AcceptAt { id, at }, resumed, Some(tag))
                    }
                    Err(e) => return (decline(e.to_string()), None),
                }
            }
        };
        let _ = self.internal.send(Internal::Receiving {
            conn: self.conn,
            id,
            started_ms,
            listing: files,
            tag,
            resumed,
        });
        (reply, Some(incoming))
    }

    /// the transfer failed here: it goes, and the sender is told
    pub(super) async fn failed(&self, current: Incoming, reason: String) {
        let progress = current.progress().progress;
        let id = current.id;
        current.discard().await;
        let _ = self.writer.send(Frame::Abort { id }).await;
        let _ = self.internal.send(Internal::ReceiveFailed {
            conn: self.conn,
            id,
            reason,
            progress,
        });
    }
}

/// an offer waiting for the user, see [`Reader::ask`]
pub(super) struct Asking {
    pub(super) answer: oneshot::Receiver<bool>,
    pub(super) until: tokio::time::Instant,
    /// what is received without asking, in bytes
    pub(super) limit: u64,
}

/// an offer waiting for the user, with what it offers
pub(super) struct Pending {
    pub(super) id: u32,
    pub(super) key: String,
    pub(super) entries: Vec<Entry>,
    pub(super) left_out: Vec<LeftOut>,
    pub(super) asking: Asking,
}

/// stops a task when dropped
pub(super) struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// what the reader of a connection waits for
pub(super) enum Read {
    Frame(Frame),
    /// the user answered an offer (`Some(receive)`), or did not in time
    Answer(Pending, Option<bool>),
}

/// reads the frames of a connection: receives the transfers of the peer and
/// passes the answers about our own transfers on
pub(super) async fn read_loop(r: Reader, mut reader: ReadHalf<Stream>) {
    // The frames come from a task of their own, so that an offer can wait
    // for the user while the rest goes on (reading a frame can not be
    // interrupted halfway).
    let (frames_tx, mut frames) = mpsc::channel(4);
    let _forward = AbortOnDrop(spawn_local(async move {
        loop {
            match wire::read_frame(&mut reader).await {
                Ok(frame) => {
                    if frames_tx.send(frame).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    log::debug!("file channel: {e}");
                    break;
                }
            }
        }
    }));
    let mut current: Option<Incoming> = None;
    let mut pending: Option<Pending> = None;
    loop {
        let read = tokio::select! {
            frame = frames.recv() => match frame {
                Some(frame) => Read::Frame(frame),
                None => break,
            },
            answer = async {
                let p = pending.as_mut().expect("pending");
                tokio::time::timeout_at(p.asking.until, &mut p.asking.answer).await
            }, if pending.is_some() => {
                let answer = match answer {
                    Ok(Ok(receive)) => Some(receive),
                    Ok(Err(_)) => Some(false),
                    Err(_) => None,
                };
                Read::Answer(pending.take().expect("pending"), answer)
            }
        };
        let frame = match read {
            Read::Frame(_)
                if !r
                    .authorized
                    .read()
                    .expect("lock")
                    .contains_key(&r.fingerprint) =>
            {
                log::info!(
                    "file channel: {} is no longer authorized here, closed",
                    r.fingerprint
                );
                break;
            }
            Read::Frame(frame) => frame,
            Read::Answer(p, answer) => {
                let reply = match answer {
                    Some(true) => {
                        let (reply, incoming) = r
                            .offer(p.id, Some((p.key, false)), p.entries, p.left_out)
                            .await;
                        current = incoming;
                        reply
                    }
                    Some(false) => Frame::Decline {
                        id: p.id,
                        reason: format!(
                            "refused there: copies larger than {} sent by themselves are \
                            received only when the user says so",
                            human_size(p.asking.limit)
                        ),
                    },
                    None => Frame::Decline {
                        id: p.id,
                        reason: "nobody answered there in time".into(),
                    },
                };
                if r.writer.send(reply).await.is_err() {
                    break;
                }
                *r.receiving.borrow_mut() = current.as_ref().map(Incoming::progress);
                continue;
            }
        };
        let only_data = matches!(frame, Frame::Data { .. });
        match frame {
            Frame::Offer { id, entries } => {
                pending = None;
                if let Some(previous) = current.take() {
                    put_aside(&r, previous).await;
                }
                let (reply, incoming) = r.offer(id, None, entries, Vec::new()).await;
                current = incoming;
                if r.writer.send(reply).await.is_err() {
                    break;
                }
            }
            Frame::OfferResumable {
                id,
                key,
                entries,
                continued,
                automatic,
                left_out,
            } => {
                pending = None;
                if let Some(previous) = current.take() {
                    put_aside(&r, previous).await;
                }
                if let Some(asking) = r.ask(automatic, continued, &entries) {
                    pending = Some(Pending {
                        id,
                        key,
                        entries,
                        left_out,
                        asking,
                    });
                } else {
                    let (reply, incoming) =
                        r.offer(id, Some((key, continued)), entries, left_out).await;
                    current = incoming;
                    if r.writer.send(reply).await.is_err() {
                        break;
                    }
                }
            }
            Frame::Start { id, file, offset } => {
                let Some(c) = current.as_mut().filter(|c| c.id == id) else {
                    continue;
                };
                if offset > 0 {
                    log::info!("file channel: going on at file {file}, byte {offset}");
                }
                match c.receiving.begin(file, offset).await {
                    Ok(()) => {
                        // what was there already, to tell the speed of the rest
                        let there = c.receiving.bytes_done;
                        c.resumed = (there > 0).then_some((there, now_ms()));
                    }
                    Err(e) => {
                        let c = current.take().expect("current transfer");
                        r.failed(c, e.to_string()).await;
                    }
                }
            }
            Frame::Skip {
                id,
                file,
                why,
                detail,
            } => {
                let Some(c) = current.as_mut().filter(|c| c.id == id) else {
                    continue;
                };
                match c.receiving.skip(file).await {
                    Ok(path) => {
                        log::info!(
                            "file channel: {} does not come ({why})",
                            rustinput_ipc::visible_name(&path)
                        );
                        if c.left_out.len() < super::wire::MAX_LEFT_OUT {
                            c.left_out.push(LeftOut::new(path, &why, detail));
                        }
                    }
                    Err(e) => {
                        let c = current.take().expect("current transfer");
                        r.failed(c, e.to_string()).await;
                    }
                }
            }
            Frame::Data { id, bytes } => {
                let Some(c) = current.as_mut().filter(|c| c.id == id) else {
                    continue;
                };
                if let Err(e) = c.receiving.write(&bytes).await {
                    let c = current.take().expect("current transfer");
                    r.failed(c, e.to_string()).await;
                }
            }
            Frame::Cancel { id } => {
                if pending.as_ref().is_some_and(|p| p.id == id) {
                    pending = None;
                }
                if current.as_ref().is_some_and(|c| c.id == id) {
                    let c = current.take().expect("current transfer");
                    let progress = c.progress().progress;
                    c.discard().await;
                    let _ = r.internal.send(Internal::ReceiveFailed {
                        conn: r.conn,
                        id,
                        reason: "cancelled".into(),
                        progress,
                    });
                }
            }
            frame => {
                let _ = r.internal.send(Internal::Frame {
                    conn: r.conn,
                    frame,
                });
            }
        }
        // a transfer is complete once its last byte (or its offer, if it
        // only has empty files) arrived
        if current.as_ref().is_some_and(|c| c.receiving.is_complete()) {
            let c = current.take().expect("current transfer");
            let progress = c.progress().progress;
            let id = c.id;
            if let Some(busy) = &c.busy {
                r.received.borrow_mut().insert(busy.tag.clone());
            }
            let paths = c.receiving.finish().await;
            // here before the answer: also when it does not get there, and
            // before this task can be stopped while it waits to send it
            *r.receiving.borrow_mut() = None;
            let _ = r.internal.send(Internal::Received {
                conn: r.conn,
                id,
                paths,
                progress,
            });
            if r.writer.send(Frame::Complete { id }).await.is_err() {
                break;
            }
        }
        // data only moves the counters
        let updated = only_data
            && match (&current, r.receiving.borrow_mut().as_mut()) {
                (Some(c), Some(receive)) => c.update_counters(receive),
                _ => false,
            };
        if !updated {
            *r.receiving.borrow_mut() = current.as_ref().map(Incoming::progress);
        }
    }
    // a resumable transfer stays for when it goes on
    if let Some(c) = current.take() {
        if !c.receiving.kept() {
            c.discard().await;
        }
    }
    let _ = r.internal.send(Internal::Closed { conn: r.conn });
}

/// A transfer under way that a new offer replaces: removed, or, kept to go
/// on with, told to the user like an interrupted one.
pub(super) async fn put_aside(r: &Reader, previous: Incoming) {
    if previous.receiving.kept() {
        let _ = r.internal.send(Internal::Replaced {
            conn: r.conn,
            receive: previous.progress(),
        });
    } else {
        previous.discard().await;
    }
}

impl Task {
    /// the user visible id and the listing of a transfer coming in
    pub(super) fn incoming_info(
        &mut self,
        conn: u64,
        id: u32,
        started_ms: u64,
    ) -> &mut IncomingInfo {
        if !self.incoming.contains_key(&(conn, id)) {
            let uid = self.uid();
            self.incoming.insert(
                (conn, id),
                IncomingInfo {
                    uid,
                    started_ms,
                    listing: Vec::new(),
                },
            );
        }
        self.incoming.get_mut(&(conn, id)).expect("inserted")
    }

    pub(super) fn receive_failed(
        &mut self,
        conn: u64,
        id: u32,
        peer: String,
        progress: Progress,
        reason: String,
    ) {
        let info = self.incoming_info(conn, id, now_ms());
        let (uid, started_ms) = (info.uid, info.started_ms);
        self.incoming.remove(&(conn, id));
        self.finished(Finished {
            uid,
            sending: false,
            peer,
            progress,
            state: TransferState::Failed(reason),
            started_ms,
            listing: Vec::new(),
            paths: Vec::new(),
        });
    }

    /// A resumable transfer this device receives lost its connection: what
    /// arrived is kept, for when the sender offers the files again.
    pub(super) fn receive_interrupted(
        &mut self,
        conn: u64,
        id: u32,
        peer: String,
        progress: Progress,
        kept: (String, PathBuf),
    ) {
        let incoming = self.incoming_info(conn, id, now_ms());
        let (uid, started_ms) = (incoming.uid, incoming.started_ms);
        self.incoming.remove(&(conn, id));
        log::info!("receiving files from {peer}: {LOST}, what arrived is kept to go on with");
        let text = format!(
            "↓ from {peer}: interrupted after {} of {} files ({} of {}), kept to go on with",
            progress.files_done,
            progress.files,
            human_size(progress.bytes_done),
            human_size(progress.bytes)
        );
        self.journal.write(&text);
        let mut info = info(
            uid,
            false,
            peer,
            &progress,
            TransferState::Interrupted,
            started_ms,
        );
        info.current = None;
        self.history.push(Record {
            info,
            paths: Vec::new(),
            dir: None,
            replaced: None,
            kept: Some(kept),
        });
    }

    pub(super) fn received(&mut self, conn: u64, id: u32, paths: Vec<PathBuf>, progress: Progress) {
        let peer = self.conns.get(&conn).and_then(|c| {
            self.peers
                .values()
                .find(|p| p.fingerprint == c.fingerprint && p.initiated() == c.initiated)
                .map(|p| p.peer)
        });
        let name = self.conn_name(conn);
        log::info!("received {} file(s) from {name}", progress.files);
        let info = self.incoming_info(conn, id, now_ms());
        let (uid, started_ms, listing) =
            (info.uid, info.started_ms, std::mem::take(&mut info.listing));
        self.incoming.remove(&(conn, id));
        // the earlier received files leave the clipboard
        for record in self.history.iter_mut().filter(|r| r.ready()) {
            record.replaced.get_or_insert_with(Instant::now);
        }
        let key = files_key(&paths);
        self.clipboard.notify(ClipboardMsg::FilesReceived {
            peer,
            paths: paths.clone(),
            key,
        });
        self.finished(Finished {
            uid,
            sending: false,
            peer: name,
            progress,
            state: TransferState::Done,
            started_ms,
            listing,
            paths,
        });
    }
}
