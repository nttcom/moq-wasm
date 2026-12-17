use std::sync::Mutex;

use tokio::sync::oneshot;

use crate::TrackEvent;

/// Where the task of `TrackReader::awaiting_new_group` is, as the
/// model-based test of `docs/architecture/moqt/models/track_reader.qnt`
/// sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrackReaderStep {
    Select {
        waiting: bool,
    },
    Fetch,
    /// Stopped before forwarding the next held event, or before going back
    /// to the `select!` once none is left.
    Replay,
}

#[derive(Default)]
struct State {
    holding: bool,
    step: Option<TrackReaderStep>,
    held: Vec<TrackEvent>,
    replays: usize,
    release_sender: Option<oneshot::Sender<()>>,
}

/// Records where the task is and stops it at each `Replay`, which would
/// otherwise forward every held event at once. Does nothing until `hold`.
#[derive(Default)]
pub(crate) struct TrackReaderSteps {
    state: Mutex<State>,
}

impl TrackReaderSteps {
    pub(crate) fn hold(&self) {
        self.state.lock().unwrap().holding = true;
    }

    /// For any step but `Replay`, which `before_replay` records.
    pub(crate) fn reached(&self, step: TrackReaderStep, held: &[TrackEvent]) {
        let mut state = self.state.lock().unwrap();
        if !state.holding {
            return;
        }
        state.step = Some(step);
        state.held = held.to_vec();
        state.replays = 0;
    }

    pub(crate) async fn before_replay(&self) {
        let released_receiver = {
            let mut state = self.state.lock().unwrap();
            if !state.holding {
                return;
            }
            let (release_sender, released_receiver) = oneshot::channel();
            state.step = Some(TrackReaderStep::Replay);
            state.replays += 1;
            state.release_sender = Some(release_sender);
            released_receiver
        };
        let _ = released_receiver.await;
    }

    pub(crate) fn release_replay(&self) {
        let release_sender = self.state.lock().unwrap().release_sender.take();
        let _ = release_sender.expect("the task waits at Replay").send(());
    }

    /// At `Replay`, only the held events not forwarded yet: the task
    /// forwards those it held at `Fetch` in order, one per `Replay` after the
    /// first.
    pub(crate) fn observed(&self) -> Option<(TrackReaderStep, Vec<TrackEvent>)> {
        let state = self.state.lock().unwrap();
        let step = state.step?;
        let forwarded = state.replays.saturating_sub(1);
        let held = state
            .held
            .get(forwarded..)
            .expect("no more Replay stops than held events and the last one");
        Some((step, held.to_vec()))
    }
}
