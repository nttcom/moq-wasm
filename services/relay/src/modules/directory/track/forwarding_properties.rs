//! The Forward State of a paused publisher, over any order of demands, updates,
//! answers and time.

use crate::modules::domain::request_key::DownstreamRequestKey;
use crate::modules::domain::request_key::UpstreamRequestKey;
use std::{sync::Arc, time::Duration};

use proptest::prelude::*;

use super::*;
use crate::modules::{
    directory::{InMemoryLocalPubSubDirectory, ResumeDemand},
    test_support::directory_fixtures::{
        PUBLISHER_SESSION, UPSTREAM_REQUEST_ID, active_upstream, delivery_control,
        downstream_subscription, producer_with, register_downstream, track_key,
    },
};

#[derive(Debug, Clone)]
enum Op {
    Demand,
    DropDemand(usize),
    Subscribe { forward: bool },
    Unsubscribe(usize),
    TakeUpdate,
    Answer(usize),
    Advance(u64),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        Just(Op::Demand),
        (0..4usize).prop_map(Op::DropDemand),
        any::<bool>().prop_map(|forward| Op::Subscribe { forward }),
        (0..4usize).prop_map(Op::Unsubscribe),
        Just(Op::TakeUpdate),
        Just(Op::TakeUpdate),
        (0..4usize).prop_map(Op::Answer),
        prop_oneof![Just(1), Just(999), Just(1000), Just(1001)].prop_map(Op::Advance),
    ]
}

#[derive(Clone, Copy, PartialEq)]
enum Seen {
    Paused,
    Unsent,
    Sent,
    Flowing,
}

struct Observed {
    state: Seen,
    deadline: Option<Instant>,
    told: bool,
    is_sending: bool,
    wanted: bool,
}

fn observe(table: &InMemoryLocalPubSubDirectory) -> Observed {
    let track = table.upstream_tracks.get(&track_key()).unwrap();
    let producer = &track.producers[&PUBLISHER_SESSION];
    let (state, deadline) = match producer.forwarding {
        Forwarding::Paused => (Seen::Paused, None),
        Forwarding::Resuming { deadline, sent, .. } => {
            (if sent { Seen::Sent } else { Seen::Unsent }, Some(deadline))
        }
        Forwarding::Flowing => (Seen::Flowing, None),
    };
    Observed {
        state,
        deadline,
        told: producer.forwarding.told(),
        is_sending: producer.forwarding.is_sending(),
        wanted: track.upstream_forward(&producer.state),
    }
}

async fn run(ops: Vec<Op>) -> Result<(), TestCaseError> {
    // Arrange
    let table = Arc::new(InMemoryLocalPubSubDirectory::new());
    table.register_upstream_subscription(
        track_key(),
        PUBLISHER_SESSION,
        producer_with(ProducerState {
            on_demand: true,
            ..active_upstream(SubscriptionInitiator::Publisher)
        }),
    );
    // What the publisher was last told: its PUBLISH_OK first.
    let mut last_sent = observe(&table).told;
    let mut demands: Vec<ResumeDemand> = Vec::new();
    let mut subscribers: Vec<SessionId> = Vec::new();
    let mut updates = Vec::new();
    let mut next_subscriber = 100;

    // Act / Assert: after every step
    for op in ops {
        let before = observe(&table);
        match op {
            Op::Demand => {
                let now = Instant::now();
                let waits = table
                    .demand_resume(&track_key(), SessionPeer::Client)
                    .map(|(demand, waits)| {
                        demands.push(demand);
                        waits
                    })
                    .unwrap_or_default();
                for (deadline, _) in &waits {
                    prop_assert!(now < *deadline && *deadline <= now + RESUME_ANSWER_WAIT);
                }
                let held = before.state == Seen::Paused
                    || before.deadline.is_some_and(|deadline| now < deadline);
                prop_assert_eq!(!waits.is_empty(), held && !before.is_sending);
            }
            Op::DropDemand(index) => {
                if index < demands.len() {
                    demands.remove(index);
                }
            }
            Op::Subscribe { forward } => {
                register_downstream(
                    &table,
                    SessionId::new(next_subscriber),
                    0,
                    SessionPeer::Client,
                    downstream_subscription(track_key(), None),
                    delivery_control(forward),
                );
                subscribers.push(SessionId::new(next_subscriber));
                next_subscriber += 1;
            }
            Op::Unsubscribe(index) => {
                if index < subscribers.len() {
                    table.remove_downstream_subscription(DownstreamRequestKey::new(
                        subscribers.remove(index),
                        0,
                    ));
                }
            }
            Op::TakeUpdate => {
                if let Some((_, resume)) =
                    table.take_upstream_forward_update(&track_key(), PUBLISHER_SESSION)
                {
                    // An update only when the Forward State told changes.
                    prop_assert_ne!(resume.is_some(), before.told);
                    last_sent = resume.is_some();
                    if let Some(resume) = resume {
                        updates.push(resume);
                        // Just asked: nothing to count on before the wait.
                        prop_assert!(before.state != Seen::Paused || !observe(&table).is_sending);
                    }
                }
            }
            Op::Answer(index) => {
                if index < updates.len() {
                    let resume = updates.remove(index);
                    let live = resume.has_changed().is_ok();
                    table.forward_update_answered(
                        &track_key(),
                        UpstreamRequestKey::new(PUBLISHER_SESSION, UPSTREAM_REQUEST_ID),
                        None,
                        Some(&resume),
                    );
                    prop_assert!(!live || observe(&table).state == Seen::Flowing);
                }
            }
            Op::Advance(millis) => tokio::time::advance(Duration::from_millis(millis)).await,
        }

        let after = observe(&table);
        prop_assert_eq!(after.told, last_sent);
        prop_assert!(!after.is_sending || after.told);
        prop_assert!(after.state != Seen::Unsent || after.wanted);
    }
    Ok(())
}

proptest! {
    #[test]
    fn updates_change_the_forward_state_and_only_an_asked_publisher_counts(ops in prop::collection::vec(op(), 1..40)) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(run(ops))?;
    }
}
