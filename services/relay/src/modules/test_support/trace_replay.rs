use std::{collections::BTreeMap, io::Write};

use model_traces::{Trace, traces};
use tokio::runtime::{Builder, RngSeed};

pub(crate) fn replay_every_trace(
    seed: &[u8],
    replay: impl AsyncFn(&Trace, &mut BTreeMap<String, usize>),
) {
    let mut replayed = BTreeMap::new();
    for trace in &traces() {
        Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .rng_seed(RngSeed::from_bytes(seed))
            .build()
            .unwrap()
            .block_on(replay(trace, &mut replayed));
    }
    // Not `eprintln!`, which a passing test keeps to itself.
    writeln!(std::io::stderr(), "replayed steps: {replayed:?}").unwrap();
}
