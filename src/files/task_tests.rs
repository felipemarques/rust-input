//! `Task` logic, built with channels that go nowhere.

use super::*;

/// a task with no network, no journal and no clipboard
fn task() -> (Task, Receiver<Vec<TransferInfo>>) {
    let (internal_tx, internal_rx) = channel();
    let (_, requests) = channel();
    let (reports, reports_rx) = channel();
    let (asks, _) = channel();
    let (pairing_events, _) = channel();
    let (arrangement_events, _) = channel();
    let task = Task {
        requests,
        internal_rx,
        internal_tx,
        reports,
        asks,
        ask_above: Default::default(),
        clipboard: ClipboardHandle::new(false, false).0,
        cert: Certificate::generate_self_signed(["test".to_owned()]).expect("certificate"),
        authorized: Default::default(),
        acceptor: None,
        listener: None,
        pairing: Pairing::new("test".into(), pairing_events),
        arrangement: Arrangement::new("test".into(), 0, arrangement_events),
        enabled: true,
        received_dir: None,
        journal: Journal::none(),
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
    (task, reports_rx)
}

const FINGERPRINT: &str = "aa:bb";

fn peer() -> Peer {
    Peer::Incoming("127.0.0.1:1".parse().unwrap())
}

/// a connection (not opened by this device) with room for `room` frames
fn connection(task: &mut Task, conn: u64, room: usize) -> mpsc::Receiver<Frame> {
    let (writer, frames) = mpsc::channel(room);
    let idle = || spawn_local(async {});
    task.conns.insert(
        conn,
        Conn {
            fingerprint: FINGERPRINT.into(),
            initiated: false,
            addr: None,
            writer,
            receiving: Default::default(),
            tasks: [idle(), idle()],
        },
    );
    frames
}

fn entry(path: &str) -> wire::Entry {
    wire::Entry {
        path: path.into(),
        dir: false,
        size: 1,
        modified: None,
    }
}

/// a transfer of one file that waits for a connection
fn waiting(task: &mut Task, id: u32, key: Option<&str>) {
    task.outgoing.push(Outgoing {
        uid: u64::from(id) + 100,
        id,
        peer: peer(),
        fingerprint: FINGERPRINT.into(),
        initiated: false,
        manifest: Some(Rc::new(Manifest {
            entries: vec![entry("a.txt")],
            sources: vec!["/nonexistent/a.txt".into()],
            left_out: Vec::new(),
        })),
        listing: Vec::new(),
        started_ms: 0,
        progress: Default::default(),
        state: OutState::Waiting,
        resume: key.is_some(),
        key: key.map(str::to_owned),
        interrupted: false,
        automatic: false,
    });
}

async fn nothing_in(rx: &mut Receiver<Vec<TransferInfo>>) -> bool {
    tokio::time::timeout(Duration::from_millis(20), rx.recv())
        .await
        .is_err()
}

fn local<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(tokio::task::LocalSet::new().run_until(f))
}

#[test]
fn report_sends_only_what_changed() {
    local(async {
        let (mut task, mut rx) = task();
        task.report();
        assert_eq!(rx.recv().await.expect("first report"), Vec::new());
        // nothing happened: nothing is sent, however often it is asked
        for _ in 0..3 {
            task.report();
        }
        assert!(nothing_in(&mut rx).await);
        // something was marked as changed, but the transfers are the same
        task.dirty = true;
        task.report();
        assert!(nothing_in(&mut rx).await);
        assert!(!task.dirty);
        // a transfer is waiting
        waiting(&mut task, 1, None);
        task.dirty = true;
        task.report();
        let sent = rx.recv().await.expect("a transfer");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].state, TransferState::Waiting);
        task.report();
        assert!(nothing_in(&mut rx).await);
        // it finished: it moves to the history, which is sent after the rest
        let outgoing = task.outgoing.remove(0);
        task.finished(Finished {
            uid: outgoing.uid,
            sending: true,
            peer: "x".into(),
            progress: Progress::default(),
            state: TransferState::Done,
            started_ms: 0,
            listing: Vec::new(),
            paths: Vec::new(),
        });
        task.dirty = true;
        task.report();
        let sent = rx.recv().await.expect("the history");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].state, TransferState::Done);
    });
}

#[test]
fn a_transfer_moving_data_is_reported_without_other_changes() {
    local(async {
        let (mut task, mut rx) = task();
        let _frames = connection(&mut task, 1, 8);
        task.report();
        rx.recv().await.expect("first report");
        waiting(&mut task, 1, None);
        let progress = task.outgoing[0].progress.clone();
        task.outgoing[0].state = OutState::Streaming(1, spawn_local(async {}));
        task.dirty = true;
        task.report();
        rx.recv().await.expect("running");
        // only the bytes change, nobody marked anything
        progress.borrow_mut().bytes_done = 5;
        task.report();
        let sent = rx.recv().await.expect("progress");
        assert_eq!(sent[0].bytes_done, 5);
        task.report();
        assert!(nothing_in(&mut rx).await);
    });
}

#[test]
fn a_busy_connection_is_not_offered_another_transfer() {
    local(async {
        let (mut task, _rx) = task();
        // room for one frame, already taken
        let mut frames = connection(&mut task, 1, 1);
        task.conns[&1]
            .writer
            .try_send(Frame::Abort { id: 99 })
            .unwrap();
        waiting(&mut task, 1, None);
        task.start_next();
        assert!(matches!(task.outgoing[0].state, OutState::Waiting));
        // the queue drains: the offer goes
        assert!(matches!(frames.recv().await, Some(Frame::Abort { id: 99 })));
        task.start_next();
        assert!(matches!(task.outgoing[0].state, OutState::Offered(1)));
        assert!(matches!(
            frames.recv().await,
            Some(Frame::Offer { id: 1, .. })
        ));
        // a second transfer waits for the first: the connection is busy
        waiting(&mut task, 2, None);
        task.start_next();
        assert!(matches!(task.outgoing[1].state, OutState::Waiting));
    });
}

#[test]
fn a_lost_connection_interrupts_a_resumable_transfer_and_fails_the_other() {
    local(async {
        let (mut task, _rx) = task();
        let _frames = connection(&mut task, 1, 8);
        waiting(&mut task, 1, Some("key"));
        waiting(&mut task, 2, None);
        task.outgoing[0].state = OutState::Offered(1);
        task.outgoing[1].state = OutState::Offered(1);
        task.closed(1);
        // the resumable one waits for the device to be back
        assert_eq!(task.outgoing.len(), 1);
        assert_eq!(task.outgoing[0].id, 1);
        assert!(matches!(task.outgoing[0].state, OutState::Waiting));
        assert!(task.outgoing[0].interrupted);
        // the other one is over, and says why
        assert_eq!(task.history.len(), 1);
        assert_eq!(
            task.history[0].info.state,
            TransferState::Failed(LOST.into())
        );
        assert!(task.conns.is_empty());
    });
}

#[test]
fn the_tags_kept_are_the_last_ones() {
    let mut recent = Recent::default();
    for i in 0..Recent::CAP + 10 {
        recent.insert(format!("k{i}"));
    }
    assert!(!recent.contains("k0"));
    assert!(!recent.contains("k9"));
    assert!(recent.contains("k10"));
    assert!(recent.contains(&format!("k{}", Recent::CAP + 9)));
    recent.remove("k10");
    assert!(!recent.contains("k10"));
    assert_eq!(recent.set.len(), recent.order.len());
}

#[test]
fn what_was_kept_of_a_cancelled_transfer_goes_in_the_background() {
    local(async {
        let (mut task, _rx) = task();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kept");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), b"a").unwrap();
        let mut info = info(
            7,
            false,
            "x".into(),
            &Progress::default(),
            TransferState::Interrupted,
            0,
        );
        info.current = None;
        task.history.push(Record {
            info,
            paths: Vec::new(),
            dir: None,
            replaced: None,
            kept: Some(("fp/key".into(), root.clone())),
        });
        task.cancel(7);
        // the state changed at once, the files go afterwards
        assert_eq!(
            task.history[0].info.state,
            TransferState::Failed("cancelled".into())
        );
        assert!(task.refused.borrow().contains("fp/key"));
        let done = tokio::time::timeout(Duration::from_secs(5), task.internal_rx.recv())
            .await
            .unwrap();
        assert!(matches!(done, Some(Internal::Removed { error: None, .. })));
        assert!(!root.exists());
    });
}

#[test]
fn a_pasted_transfer_changes_state_before_its_folder_is_removed() {
    local(async {
        let (mut task, _rx) = task();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("temp");
        fs::create_dir(&folder).unwrap();
        let mut info = info(
            8,
            false,
            "x".into(),
            &Progress::default(),
            TransferState::Done,
            0,
        );
        info.location = Some("somewhere".into());
        task.history.push(Record {
            info,
            paths: Vec::new(),
            dir: Some(folder.clone()),
            replaced: None,
            kept: None,
        });
        task.retire(0, TransferState::Pasted);
        assert_eq!(task.history[0].info.state, TransferState::Pasted);
        assert!(task.history[0].dir.is_none());
        let done = tokio::time::timeout(Duration::from_secs(5), task.internal_rx.recv())
            .await
            .unwrap();
        assert!(matches!(done, Some(Internal::Removed { error: None, .. })));
        assert!(!folder.exists());
    });
}
