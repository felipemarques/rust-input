//! Small conversions and helpers shared by `capture` and `emulation`.

use input_event::edge::Edge;
use local_channel::mpsc::Sender;

pub(crate) fn to_capture_pos(pos: rustinput_ipc::Position) -> input_capture::Position {
    match pos {
        rustinput_ipc::Position::Left => input_capture::Position::Left,
        rustinput_ipc::Position::Right => input_capture::Position::Right,
        rustinput_ipc::Position::Top => input_capture::Position::Top,
        rustinput_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

pub(crate) fn to_proto_pos(pos: input_capture::Position) -> rustinput_proto::Position {
    match pos {
        input_capture::Position::Left => rustinput_proto::Position::Left,
        input_capture::Position::Right => rustinput_proto::Position::Right,
        input_capture::Position::Top => rustinput_proto::Position::Top,
        input_capture::Position::Bottom => rustinput_proto::Position::Bottom,
    }
}

pub(crate) fn to_edge(pos: rustinput_proto::Position) -> Edge {
    match pos {
        rustinput_proto::Position::Left => Edge::Left,
        rustinput_proto::Position::Right => Edge::Right,
        rustinput_proto::Position::Top => Edge::Top,
        rustinput_proto::Position::Bottom => Edge::Bottom,
    }
}

pub(crate) fn to_ipc_pos(pos: rustinput_proto::Position) -> rustinput_ipc::Position {
    match pos {
        rustinput_proto::Position::Left => rustinput_ipc::Position::Left,
        rustinput_proto::Position::Right => rustinput_ipc::Position::Right,
        rustinput_proto::Position::Top => rustinput_ipc::Position::Top,
        rustinput_proto::Position::Bottom => rustinput_ipc::Position::Bottom,
    }
}

/// sends `on_new` now and `on_drop` when it is dropped
pub(crate) struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    pub(crate) fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).expect("channel closed");
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        // the receiver may be gone already, at shutdown
        if let Some(item) = self.on_drop.take() {
            let _ = self.tx.send(item);
        }
    }
}
