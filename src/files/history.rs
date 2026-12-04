//! What finished, and what is reported to the user.

use super::*;

/// a finished transfer
pub(super) struct Record {
    pub(super) info: TransferInfo,
    /// received: its top level items, which the clipboard points at
    pub(super) paths: Vec<PathBuf>,
    /// received: the folder holding them, until it is removed
    pub(super) dir: Option<PathBuf>,
    /// received: when a newer transfer replaced it on the clipboard
    pub(super) replaced: Option<Instant>,
    /// received and interrupted: "<fingerprint>/<key>" and the folder kept
    /// to go on with
    pub(super) kept: Option<(String, PathBuf)>,
}

impl Record {
    /// received files waiting in the temporary folder to be pasted
    pub(super) fn ready(&self) -> bool {
        !self.info.sending && self.info.state == TransferState::Done && self.dir.is_some()
    }
}

/// a transfer that ended
pub(super) struct Finished {
    pub(super) uid: u64,
    pub(super) sending: bool,
    pub(super) peer: String,
    pub(super) progress: Progress,
    pub(super) state: TransferState,
    pub(super) started_ms: u64,
    pub(super) listing: Listing,
    /// received: the top level items
    pub(super) paths: Vec<PathBuf>,
}

pub(super) fn info(
    id: u64,
    sending: bool,
    peer: String,
    progress: &Progress,
    state: TransferState,
    started_ms: u64,
) -> TransferInfo {
    TransferInfo {
        id,
        sending,
        peer,
        files: progress.files,
        files_done: progress.files_done,
        bytes: progress.bytes,
        bytes_done: progress.bytes_done,
        current: progress.current.clone(),
        state,
        started_ms: progress.resumed.map_or(started_ms, |(_, at)| at),
        finished_ms: None,
        location: None,
        resumed_bytes: progress.resumed.map(|(bytes, _)| bytes),
        left_out: progress.left_out.clone(),
    }
}

impl Task {
    /// Removes what was kept of a transfer, on a thread that may block: the
    /// folder can hold a million files, and this one also forwards the input.
    pub(super) fn remove_partial_blocking(&self, root: PathBuf) {
        let what = format!("{root:?}");
        self.remove_blocking(what, move || {
            store::remove_partial(&root);
            None
        });
    }

    /// Runs `work`, which removes files, on a thread that may block, and
    /// tells the result with [`Internal::Removed`]: `Some` is the error.
    pub(super) fn remove_blocking(
        &self,
        what: String,
        work: impl FnOnce() -> Option<String> + Send + 'static,
    ) {
        let internal = self.internal_tx.clone();
        spawn_local(async move {
            let error = match tokio::task::spawn_blocking(work).await {
                Ok(error) => error,
                Err(e) => Some(e.to_string()),
            };
            let _ = internal.send(Internal::Removed { what, error });
        });
    }

    /// records a finished transfer, for the user and in the log
    pub(super) fn finished(&mut self, f: Finished) {
        let now = now_ms();
        let p = &f.progress;
        // gone on where it stopped: the speed of what came since then
        let (since, moved) = match p.resumed {
            Some((there, at)) => (at, p.bytes_done.saturating_sub(there)),
            None => (f.started_ms, p.bytes_done),
        };
        let seconds = now.saturating_sub(since) as f64 / 1000.0;
        let rate = || {
            let speed = (moved as f64 / seconds.max(0.001)) as u64;
            match p.resumed {
                Some((there, _)) => format!(
                    "in {seconds:.1} s ({}/s) going on at {}",
                    human_size(speed),
                    human_size(there)
                ),
                None => format!("in {seconds:.1} s ({}/s)", human_size(speed)),
            }
        };
        let dir = f
            .paths
            .first()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf);
        let text = match (&f.state, f.sending) {
            (TransferState::Done, true) => format!(
                "↑ to {}: {}, {} sent {}",
                f.peer,
                files(p.files),
                human_size(p.bytes),
                rate()
            ),
            (TransferState::Done, false) => format!(
                "↓ from {}: {}, {} received {}, ready to paste (in {})",
                f.peer,
                files(p.files),
                human_size(p.bytes),
                rate(),
                dir.as_deref()
                    .map(Path::display)
                    .map(|d| d.to_string())
                    .unwrap_or_default()
            ),
            (TransferState::Failed(reason), sending) => format!(
                "{} {}: failed after {} of {} files: {reason}",
                if sending { "↑ to" } else { "↓ from" },
                f.peer,
                p.files_done,
                p.files
            ),
            _ => String::new(),
        };
        self.journal.write_with_files(&text, &f.listing);
        for item in &p.left_out {
            let text = match (item.came(), item.detail.is_empty()) {
                (true, _) => format!("   {} came as {}", item.path, item.detail),
                (false, true) => format!("   {} left out: {}", item.path, item.why),
                (false, false) => {
                    format!("   {} left out: {}: {}", item.path, item.why, item.detail)
                }
            };
            self.journal.write(&text);
        }
        let mut info = info(f.uid, f.sending, f.peer, p, f.state, f.started_ms);
        info.finished_ms = Some(now);
        info.location = dir.as_ref().map(|d| d.display().to_string());
        self.history.push(Record {
            info,
            paths: f.paths,
            dir,
            replaced: None,
            kept: None,
        });
        // the oldest go first, but not received files waiting to be pasted
        // nor those waiting to go on
        while self.history.len() > MAX_HISTORY {
            match self
                .history
                .iter()
                .position(|r| !r.ready() && r.kept.is_none())
            {
                Some(oldest) => self.history.remove(oldest),
                None => break,
            };
        }
    }

    /// received files that were pasted (moved away) are done with, and so are
    /// those that left the clipboard a while ago
    pub(super) fn watch_received(&mut self) {
        // nothing waits to be pasted: nothing to look at
        if !self.history.iter().any(Record::ready) {
            return;
        }
        let mut retire = Vec::new();
        for (index, record) in self.history.iter().enumerate() {
            if !record.ready() {
                continue;
            }
            if record
                .paths
                .iter()
                .all(|p| fs::symlink_metadata(p).is_err())
            {
                retire.push((index, TransferState::Pasted));
            } else if record
                .replaced
                .is_some_and(|at| at.elapsed() > REPLACED_GRACE)
            {
                retire.push((index, TransferState::Removed));
            }
        }
        self.dirty |= !retire.is_empty();
        for (index, state) in retire {
            self.retire(index, state);
        }
    }

    /// removes the received files that were not pasted, and what arrived
    /// of interrupted transfers
    pub(super) fn remove_received(&mut self) {
        let ready: Vec<usize> = (0..self.history.len())
            .filter(|&i| self.history[i].ready())
            .collect();
        for index in ready {
            self.retire(index, TransferState::Removed);
        }
        let mut partial = Vec::new();
        for record in &mut self.history {
            if let Some((tag, root)) = record.kept.take() {
                partial.push(root);
                // not taken when it comes back by itself
                self.refused.borrow_mut().insert(tag);
                record.info.state = TransferState::Removed;
                record.info.finished_ms = Some(now_ms());
            }
        }
        for root in partial {
            self.remove_partial_blocking(root);
        }
    }

    /// The received transfer is done with: its state changes first, its
    /// temporary folder is removed afterwards, on a thread that may block.
    pub(super) fn retire(&mut self, index: usize, state: TransferState) {
        let record = &mut self.history[index];
        let dir = record.dir.take();
        let what = match state {
            TransferState::Pasted => "pasted, the temporary folder is removed",
            _ => "not pasted, removed from the temporary folder",
        };
        log::info!("files from {}: {what}", record.info.peer);
        let text = format!(
            "↓ from {}: {} {what}",
            record.info.peer,
            files(record.info.files)
        );
        record.info.state = state;
        record.info.location = None;
        self.journal.write(&text);
        if let Some(dir) = dir {
            let name = format!("the received files in {dir:?}");
            self.remove_blocking(name, move || match as_user(|| fs::remove_dir_all(&dir)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Some(e.to_string()),
                _ => None,
            });
        }
    }

    /// A transfer moving data changes with nothing else happening: its
    /// progress is read every time.
    pub(super) fn moving(&self) -> bool {
        self.outgoing
            .iter()
            .any(|o| matches!(o.state, OutState::Streaming(..)))
            || self.conns.values().any(|c| c.receiving.borrow().is_some())
    }

    /// sends the state of the transfers if it changed
    pub(super) fn report(&mut self) {
        // what is finished only changes with events; the live part is looked
        // at while there is one (names, progress), it is small
        if !self.dirty && self.last_live.is_some() && self.outgoing.is_empty() && !self.moving() {
            return;
        }
        let mut history_changed = false;
        if self.dirty {
            self.dirty = false;
            let fresh: Vec<TransferInfo> = self.history.iter().map(|r| r.info.clone()).collect();
            if fresh != self.history_cache {
                self.history_cache = fresh;
                history_changed = true;
            }
        }
        let mut transfers: Vec<TransferInfo> = Vec::new();
        for outgoing in &self.outgoing {
            let state = match outgoing.state {
                OutState::Waiting if outgoing.interrupted => TransferState::Interrupted,
                OutState::Scanning | OutState::Waiting => TransferState::Waiting,
                _ => TransferState::Running,
            };
            transfers.push(info(
                outgoing.uid,
                true,
                self.name(&outgoing.fingerprint),
                &outgoing.progress.borrow(),
                state,
                outgoing.started_ms,
            ));
        }
        let receiving: Vec<(u64, String, Receive)> = self
            .conns
            .iter()
            .filter_map(|(&conn, c)| {
                let receive = c.receiving.borrow().clone()?;
                Some((conn, self.name(&c.fingerprint), receive))
            })
            .collect();
        for (conn, peer, receive) in receiving {
            let uid = self.incoming_info(conn, receive.id, receive.started_ms).uid;
            transfers.push(info(
                uid,
                false,
                peer,
                &receive.progress,
                TransferState::Running,
                receive.started_ms,
            ));
        }
        if !history_changed && self.last_live.as_ref() == Some(&transfers) {
            return;
        }
        self.last_live = Some(transfers.clone());
        transfers.extend(self.history_cache.iter().cloned());
        let _ = self.reports.send(transfers);
    }
}
