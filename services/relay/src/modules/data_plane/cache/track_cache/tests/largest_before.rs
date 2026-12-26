use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use moqt::object::Location;
use proptest::{collection::vec, prelude::*};

use crate::modules::{
    data_plane::cache::track_cache::{PUBLISHER_GONE_GRACE, TrackCache, location},
    test_support::relay_harness::fixtures::cached_object::{stream_key, stream_object},
};

#[derive(Clone, Debug)]
enum Step {
    LiveArrival(Location),
    Fill(Location),
    EvictOldest,
    PublisherLeft,
    /// Past the grace of a publisher that left, the cache is emptied.
    Purge,
    Stated(Location),
    SubscribeTaken,
}

fn step() -> impl Strategy<Value = Step> {
    let at = || (0..3u64, 0..3u64).prop_map(|(group, object)| location(group, object));
    prop_oneof![
        4 => at().prop_map(Step::LiveArrival),
        2 => at().prop_map(Step::Fill),
        3 => Just(Step::EvictOldest),
        1 => Just(Step::PublisherLeft),
        1 => Just(Step::Purge),
        1 => at().prop_map(Step::Stated),
        2 => Just(Step::SubscribeTaken),
    ]
}

#[derive(Default)]
struct Model {
    /// Arrival number of each object held, and whether it came live.
    held: BTreeMap<Location, (u64, bool)>,
    arrivals: u64,
    forgotten_at: u64,
    stated: Option<Location>,
    evicted: Option<Location>,
    /// The largest of what arrived or was stated since the last leave.
    since_left: Option<Location>,
}

impl Model {
    fn cache(&mut self, at: Location, live: bool) {
        self.since_left = self.since_left.max(Some(at));
        if self
            .held
            .get(&at)
            .is_none_or(|(arrival, _)| *arrival <= self.forgotten_at)
        {
            self.arrivals += 1;
            self.held.insert(at, (self.arrivals, live));
        }
    }

    fn forget_what_left(&mut self, cache: &TrackCache) {
        let kept: Vec<Location> = cache.cached_payloads().iter().map(|(at, _)| *at).collect();
        for (&at, &(arrival, _)) in &self.held {
            if !kept.contains(&at) && arrival > self.forgotten_at {
                self.evicted = self.evicted.max(Some(at));
            }
        }
        self.held.retain(|at, _| kept.contains(at));
    }

    fn largest_before(&self, taken: u64) -> Option<Location> {
        self.held
            .iter()
            .filter(|(_, (arrival, live))| !(*live && *arrival > taken))
            .map(|(at, _)| *at)
            .max()
            .max(self.stated)
            .max(self.evicted)
    }
}

async fn run(steps: Vec<Step>) -> Result<(), TestCaseError> {
    let cache = TrackCache::new();
    let mut open = HashMap::new();
    let mut model = Model::default();
    let mut taken = Vec::new();
    // What was held at each take since the last publisher left.
    let mut held_when_taken: Vec<(u64, Option<Location>)> = Vec::new();
    for step in steps {
        match step {
            Step::LiveArrival(at) => {
                open.entry(at.group_id)
                    .or_insert_with(|| cache.open_subgroup(stream_key(at.group_id)))
                    .insert(stream_object(at.group_id, at.object_id))
                    .expect("copies of an object agree");
                model.cache(at, true);
            }
            Step::Fill(at) => {
                cache
                    .insert(stream_object(at.group_id, at.object_id))
                    .expect("copies of an object agree");
                model.cache(at, false);
            }
            Step::EvictOldest => {
                cache.evict_oldest_payload_for_memory_cap();
            }
            Step::PublisherLeft => {
                cache.publisher_left();
                model.forgotten_at = model.arrivals;
                model.stated = None;
                model.evicted = None;
                model.since_left = None;
                held_when_taken.clear();
            }
            Step::Purge => {
                tokio::time::advance(PUBLISHER_GONE_GRACE).await;
                cache.evict(Duration::MAX);
            }
            Step::Stated(at) => {
                cache.note_largest(at);
                model.stated = model.stated.max(Some(at));
                model.since_left = model.since_left.max(Some(at));
            }
            Step::SubscribeTaken => {
                taken.push(cache.arrivals());
                // Copies from before a publisher left are forgotten with their
                // subscriptions, so no egress holds them.
                let held = model
                    .held
                    .iter()
                    .rev()
                    .find(|(_, (arrival, _))| *arrival > model.forgotten_at);
                held_when_taken.push((cache.arrivals(), held.map(|(at, _)| *at)));
            }
        }
        model.forget_what_left(&cache);

        prop_assert_eq!(cache.arrivals(), model.arrivals);
        prop_assert_eq!(cache.largest_known(), model.largest_before(model.arrivals));
        // Nothing that arrived since the last leave is forgotten with its copy.
        let held = model.held.keys().next_back().copied();
        prop_assert_eq!(cache.largest_known(), model.since_left.max(held));
        for &taken in &taken {
            prop_assert_eq!(cache.largest_before(taken), model.largest_before(taken));
        }
        // A send task that ended before the take holds nothing above what is
        // told for it: egress relies on this when a resume is taken.
        for &(taken, held) in &held_when_taken {
            prop_assert!(cache.largest_before(taken) >= held);
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn the_largest_before_a_subscribe_is_what_did_not_arrive_live_after_it(
        steps in vec(step(), 1..60),
    ) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a runtime")
            .block_on(run(steps))?;
    }
}
