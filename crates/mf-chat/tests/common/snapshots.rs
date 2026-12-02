use mf_runtime::{ExecutionContext, SnapshotEvent, SnapshotRecorder};
use std::sync::mpsc::{self, Receiver};

pub fn record_snapshots(context: &mut ExecutionContext) -> Receiver<SnapshotEvent> {
    let (sender, events) = mpsc::channel();
    context.set_snapshot_recorder(SnapshotRecorder::new(move |event| {
        sender.send(event).unwrap()
    }));
    events
}
