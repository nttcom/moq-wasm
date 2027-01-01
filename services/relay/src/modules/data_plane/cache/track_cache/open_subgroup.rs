use std::{
    ops::Range,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use tokio::time::Instant;

use bytes::Bytes;

use crate::modules::{
    data_plane::{
        cache::subgroup_key::SubgroupKey,
        cache::{
            cached_object::CachedObject,
            track_cache::{
                ledger::{Ledger, OpenSubgroup, SubgroupEpoch},
                partial_object::{PartialEnd, PartialObject},
            },
        },
    },
    domain::{
        location_cursor::LocationCursor, object_cursor::ObjectCursor, session_peer::SessionPeer,
    },
};

use super::{FetchInterrupted, TrackCache, TrackMalformed, location};

/// Only `finish` marks the subgroup complete (upstream FIN or End of Group); a
/// plain drop — reset, stop, decode error, task abort — leaves its tail unknown
/// (draft-14 §10.4.3). Every publisher of a track sends the same objects
/// (§2.1), so the FIN of a stream that delivered the subgroup from its earliest
/// object seen completes it for all streams. Unless that is Object ID 0, an
/// open stream that has delivered nothing may still bring an earlier one, so
/// each close decides again from the FINs so far.
pub(crate) struct OpenSubgroupGuard<'a> {
    cache: &'a TrackCache,
    key: SubgroupKey,
    publisher_peer: SessionPeer,
    epoch: SubgroupEpoch,
    first_object_id: OnceLock<u64>,
    /// The stream's header said its first object is the subgroup's first.
    from_first_object: bool,
    last_object_id: Mutex<Option<u64>>,
    finished: bool,
}

impl<'a> OpenSubgroupGuard<'a> {
    pub(crate) fn with_first_object(mut self, from_first_object: bool) -> Self {
        self.from_first_object = from_first_object;
        self
    }

    fn starts_subgroup(&self, object_id: u64) -> bool {
        self.from_first_object
            && self
                .first_object_id
                .get()
                .is_none_or(|&first| first == object_id)
    }

    pub(crate) fn insert(&self, mut object: CachedObject) -> Result<(), TrackMalformed> {
        let object_id = object.object.location.object_id;
        object.starts_subgroup = self.starts_subgroup(object_id);
        object.follows = self.last_object_id().replace(object_id);
        if self.first_object_id.set(object_id).is_ok() {
            self.cache
                .record_stream_start(self.key, self.epoch, object_id);
        }
        self.cache.insert_live(object)
    }

    pub(crate) fn finish(mut self) {
        self.finished = true;
    }

    fn last_object_id(&self) -> std::sync::MutexGuard<'_, Option<u64>> {
        self.last_object_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn begin_object(
        &self,
        object: moqt::object::Object,
        payload_len: usize,
    ) -> PartialObjectWriter<'a> {
        let starts_subgroup = self.starts_subgroup(object.location.object_id);
        let follows = *self.last_object_id();
        let partial = Arc::new(PartialObject::new(
            object,
            payload_len,
            starts_subgroup,
            follows,
        ));
        let published = self.cache.publish_partial(&partial);
        PartialObjectWriter {
            cache: self.cache,
            partial,
            published,
            finished: false,
        }
    }
}

pub(crate) struct PartialObjectWriter<'a> {
    cache: &'a TrackCache,
    partial: Arc<PartialObject>,
    published: bool,
    finished: bool,
}

impl PartialObjectWriter<'_> {
    pub(crate) fn append(&self, data: Bytes) {
        self.partial.append(data);
    }

    pub(crate) fn assemble(&self) -> moqt::object::Object {
        self.partial.assemble()
    }

    pub(crate) fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for PartialObjectWriter<'_> {
    fn drop(&mut self) {
        // Withdrawn first, so a reader that sees the abort does not find the
        // object here again.
        if self.published {
            self.cache.withdraw_partial(&self.partial);
        }
        self.partial.end(if self.finished {
            PartialEnd::Complete
        } else {
            PartialEnd::Aborted
        });
    }
}

impl Drop for OpenSubgroupGuard<'_> {
    fn drop(&mut self) {
        self.cache.close_subgroup(
            self.key,
            self.publisher_peer,
            self.epoch,
            self.first_object_id.get().copied(),
            *self.last_object_id(),
            self.finished,
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubgroupRun {
    pub(crate) key: SubgroupKey,
    pub(crate) generation: usize,
    pub(crate) first_object_id: ObjectCursor,
}

#[derive(Debug)]
pub(crate) enum NextObject {
    Object(Arc<CachedObject>),
    Partial(Arc<PartialObject>),
    /// The cache lost objects of the subgroup before `resume_from`.
    Evicted {
        resume_from: ObjectCursor,
    },
    Finished,
    Aborted,
}

#[derive(Debug)]
pub(crate) enum NextDatagram {
    Object { seq: u64, object: Arc<CachedObject> },
    Skipped { next_seq: u64 },
    Finished,
    Aborted,
}

/// Keeps a group's run records in the ledger while an egress reader holds it.
pub(crate) struct GroupRunsToken {
    _token: Arc<()>,
}

impl NextObject {
    /// See `CachedObject::starts_subgroup`.
    pub(crate) fn starts_subgroup(&self) -> bool {
        match self {
            Self::Object(object) => object.starts_subgroup,
            Self::Partial(partial) => partial.starts_subgroup,
            Self::Evicted { .. } | Self::Finished | Self::Aborted => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn unwrap(self) -> Arc<CachedObject> {
        match self {
            Self::Object(object) => object,
            other => panic!("expected an object, got {other:?}"),
        }
    }
}

fn open_in(ledger: &mut Ledger, key: SubgroupKey, publisher_peer: SessionPeer) -> Opened {
    if ledger.finished_subgroups.contains(&key) {
        return Opened::Finished;
    }
    ledger.number_runs_of(key.group_id());
    if matches!(key, SubgroupKey::Datagram { .. }) {
        ledger.record_reopening_if_aborted(key);
        if !ledger.is_open(key) {
            ledger.open_datagram_run(key);
        }
    } else {
        ledger.start_run_if_reopening_aborted(key);
    }
    let last_open_epoch = &mut ledger.last_open_epoch;
    let open = ledger
        .live_groups
        .entry(key.group_id())
        .or_default()
        .open_subgroups
        .entry(key)
        .or_insert_with(|| {
            *last_open_epoch = last_open_epoch.next();
            OpenSubgroup {
                guards: 0,
                client_guards: 0,
                silent_guards: 0,
                epoch: *last_open_epoch,
                earliest_first_object_id: None,
                any_finished: false,
                lost_from: None,
            }
        });
    open.guards += 1;
    open.client_guards += usize::from(publisher_peer == SessionPeer::Client);
    open.silent_guards += 1;
    let epoch = open.epoch;
    Opened::Run {
        run: ledger.latest_run(key),
        epoch,
    }
}

enum Opened {
    Finished,
    Run {
        run: SubgroupRun,
        epoch: SubgroupEpoch,
    },
}

impl TrackCache {
    pub(crate) fn has_opened(&self, key: SubgroupKey) -> bool {
        self.read().has_opened(key)
    }

    pub(crate) fn hold_group_runs(&self, group_id: u64) -> GroupRunsToken {
        GroupRunsToken {
            _token: self.write().hold_group_runs(group_id),
        }
    }

    #[cfg(test)]
    pub(crate) fn open_subgroup(&self, key: SubgroupKey) -> OpenSubgroupGuard<'_> {
        self.open_subgroup_from(key, SessionPeer::Client)
    }

    pub(crate) fn open_subgroup_from(
        &self,
        key: SubgroupKey,
        publisher_peer: SessionPeer,
    ) -> OpenSubgroupGuard<'_> {
        let opened = open_in(&mut self.write(), key, publisher_peer);
        self.guard_for(key, publisher_peer, opened)
    }

    pub(crate) fn open_stream_subgroup(
        &self,
        key: SubgroupKey,
        publisher_peer: SessionPeer,
    ) -> Option<OpenSubgroupGuard<'_>> {
        let opened = {
            let mut ledger = self.write();
            if ledger.refuses_new_subgroup(key) {
                return None;
            }
            open_in(&mut ledger, key, publisher_peer)
        };
        Some(self.guard_for(key, publisher_peer, opened))
    }

    fn guard_for(
        &self,
        key: SubgroupKey,
        publisher_peer: SessionPeer,
        opened: Opened,
    ) -> OpenSubgroupGuard<'_> {
        let epoch = match opened {
            Opened::Finished => SubgroupEpoch::FINISHED,
            Opened::Run { run, epoch } => {
                self.notify.notify_waiters();
                let _ = self.subgroup_opened_sender.send(run);
                epoch
            }
        };
        OpenSubgroupGuard {
            cache: self,
            key,
            publisher_peer,
            epoch,
            first_object_id: OnceLock::new(),
            from_first_object: false,
            last_object_id: Mutex::new(None),
            finished: false,
        }
    }

    fn publish_partial(&self, partial: &Arc<PartialObject>) -> bool {
        let at = partial.object.location;
        {
            let mut ledger = self.write();
            if self.is_malformed()
                || ledger.objects().contains_key(&at)
                || ledger.partial_objects.contains_key(&at)
            {
                return false;
            }
            ledger.record_forwarding(&partial.object);
            ledger.partial_objects.insert(at, partial.clone());
        }
        self.notify.notify_waiters();
        true
    }

    fn withdraw_partial(&self, partial: &Arc<PartialObject>) {
        {
            let mut ledger = self.write();
            let at = partial.object.location;
            if ledger
                .partial_objects
                .get(&at)
                .is_some_and(|published| Arc::ptr_eq(published, partial))
            {
                ledger.partial_objects.remove(&at);
            }
        }
        self.notify.notify_waiters();
    }

    fn record_stream_start(&self, key: SubgroupKey, epoch: SubgroupEpoch, first_object_id: u64) {
        let mut ledger = self.write();
        let Some(open) = ledger
            .live_groups
            .get_mut(&key.group_id())
            .and_then(|live| live.open_subgroups.get_mut(&key))
            .filter(|open| open.epoch == epoch)
        else {
            return;
        };
        open.silent_guards -= 1;
        open.earliest_first_object_id = Some(
            open.earliest_first_object_id
                .map_or(first_object_id, |earliest| earliest.min(first_object_id)),
        );
    }

    fn close_subgroup(
        &self,
        key: SubgroupKey,
        publisher_peer: SessionPeer,
        epoch: SubgroupEpoch,
        first_object_id: Option<u64>,
        last_object_id: Option<u64>,
        finished: bool,
    ) {
        {
            let mut guard = self.write();
            let ledger: &mut Ledger = &mut guard;
            let group_id = key.group_id();
            let Some(live) = ledger.live_groups.get_mut(&group_id) else {
                return;
            };
            let Some(open) = live
                .open_subgroups
                .get_mut(&key)
                .filter(|open| open.epoch == epoch)
            else {
                return;
            };
            open.guards -= 1;
            open.client_guards -= usize::from(publisher_peer == SessionPeer::Client);
            open.silent_guards -= usize::from(first_object_id.is_none());
            let is_stream = matches!(key, SubgroupKey::Stream { .. });
            open.any_finished |= finished;
            if !finished {
                // A datagram run may have lost any ID.
                let from = last_object_id
                    .filter(|_| is_stream)
                    .map_or(ObjectCursor::At(0), ObjectCursor::after);
                open.lost_from = Some(open.lost_from.map_or(from, |earlier| earlier.min(from)));
            }
            if finished
                && is_stream
                && let Some(first) = first_object_id
            {
                ledger
                    .fin_first_object_ids
                    .entry(key)
                    .and_modify(|earliest| *earliest = first.min(*earliest))
                    .or_insert(first);
            }
            let fin_first = ledger.fin_first_object_ids.get(&key).copied();
            let covers_earliest_object = fin_first == Some(0)
                || open.silent_guards == 0
                    && open
                        .earliest_first_object_id
                        .is_none_or(|earliest| fin_first.is_some_and(|first| first <= earliest));
            let finishes_every_stream = is_stream && open.any_finished && covers_earliest_object;
            if open.guards > 0 && !finishes_every_stream {
                let left_to_relays = open.client_guards == 0;
                drop(guard);
                if left_to_relays {
                    self.notify.notify_waiters();
                }
                return;
            }
            let completed = finishes_every_stream || !is_stream && open.any_finished;
            // Without such a stream the head of the run is missing.
            let lost_from = open.lost_from.unwrap_or(ObjectCursor::At(0));
            live.open_subgroups.remove(&key);
            let stream_group_closed = is_stream && !live.has_open_stream();
            let knowledge_frontier = live.knowledge_frontier;
            if live.open_subgroups.is_empty() {
                ledger.live_groups.remove(&group_id);
                ledger.groups_pending_forget.push(group_id);
            }
            if !is_stream {
                ledger.close_datagram_run(key);
            }
            if finishes_every_stream {
                ledger.finished_subgroups.insert(key);
            }
            if !completed {
                ledger.aborted_subgroups.insert(key, lost_from);
            }
            let group_complete = stream_group_closed && !ledger.is_group_aborted(group_id);
            // A group closed without a live object says nothing about its objects:
            // the subscription's filter may have left them out.
            if group_complete
                && let Some(frontier) = knowledge_frontier.object_id()
                && frontier > 0
            {
                ledger
                    .known_ranges
                    .insert(location(group_id, frontier), location(group_id, 0));
            }
        }
        self.notify.notify_waiters();
    }

    /// `enable()` registers the waiter before the ledger is read, so a
    /// `notify_waiters` firing between the check and the await cannot be lost.
    async fn wait_until<T>(
        &self,
        mut decide: impl FnMut(&Ledger) -> Option<T>,
    ) -> Result<T, TrackMalformed> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_malformed() {
                return Err(TrackMalformed);
            }
            if let Some(decision) = decide(&self.read()) {
                return Ok(decision);
            }
            tokio::select! {
                _ = notified => {}
                _ = self.malformed_track_detected() => return Err(TrackMalformed),
            }
        }
    }

    pub(crate) async fn next_subgroup_object_or_wait(
        &self,
        key: SubgroupKey,
        generation: usize,
        from: ObjectCursor,
    ) -> Result<NextObject, TrackMalformed> {
        self.next_subgroup_object_for(key, generation, from, SessionPeer::Client)
            .await
    }

    /// For a relay, a subgroup that only relays still send ends as `Aborted`
    /// once what is cached was read.
    pub(crate) async fn next_subgroup_object_for(
        &self,
        key: SubgroupKey,
        generation: usize,
        from: ObjectCursor,
        subscriber_peer: SessionPeer,
    ) -> Result<NextObject, TrackMalformed> {
        self.wait_until(|ledger| {
            let run_end = ledger.superseded_run_end(key, generation);
            let in_run =
                |object_id: u64| run_end.is_none_or(|end| ObjectCursor::At(object_id) < end);
            let next_object = ledger
                .next_subgroup_object(key, from)
                .filter(|object| in_run(object.object.location.object_id));
            let next_partial = ledger
                .next_subgroup_partial(key, from)
                .filter(|partial| in_run(partial.object.location.object_id))
                .filter(|partial| {
                    next_object.as_ref().is_none_or(|object| {
                        partial.object.location.object_id < object.object.location.object_id
                    })
                });
            let next_object_id = match (&next_object, &next_partial) {
                (_, Some(partial)) => Some(partial.object.location.object_id),
                (Some(object), None) => Some(object.object.location.object_id),
                (None, None) => None,
            };
            let evicted_before_next = ledger
                .last_eviction_before(key, generation, next_object_id)
                .filter(|evicted| ObjectCursor::At(*evicted) >= from);
            let expired_next = next_object
                .as_ref()
                .filter(|object| next_partial.is_none() && object.is_expired(Instant::now()))
                .map(|object| object.object.location.object_id);
            if let Some(lost) = evicted_before_next.or(expired_next) {
                return Some(NextObject::Evicted {
                    resume_from: ObjectCursor::after(lost),
                });
            }
            match (next_object, next_partial) {
                (_, Some(partial)) => Some(NextObject::Partial(partial)),
                (Some(object), None) => Some(NextObject::Object(object)),
                (None, None) if run_end.is_some() => Some(NextObject::Aborted),
                (None, None) if ledger.is_open_for(key, subscriber_peer) => None,
                (None, None)
                    if ledger.is_open(key) || ledger.aborted_subgroups.contains_key(&key) =>
                {
                    Some(NextObject::Aborted)
                }
                (None, None) => Some(NextObject::Finished),
            }
        })
        .await
    }

    /// The object at `at`, also past its MAX_CACHE_DURATION: that only keeps
    /// forwarding from starting (draft-14 §9.2.1.3), and this one's began.
    pub(crate) fn begun_object(&self, at: moqt::object::Location) -> Option<Arc<CachedObject>> {
        self.read().objects().get(&at).cloned()
    }

    /// Whether the cache knows of every Object ID from `from` up to `until`
    /// that it is an object it holds or does not exist (`KnownRanges`).
    pub(crate) fn positions_decided(&self, group_id: u64, from: u64, until: u64) -> bool {
        self.read().positions_decided(
            group_id,
            ObjectCursor::At(from),
            LocationCursor::At(location(group_id, until)),
        )
    }

    /// Whether a reader that read an aborted run to its end and missed no
    /// object before `given_until`, its next one, still got all of the
    /// subgroup from where it started or last resumed: a stream that ended
    /// with a FIN covers the rest (draft-14 §10.4.3, draft-18 §11.4.3).
    pub(crate) fn reached_fin(
        &self,
        key: SubgroupKey,
        generation: usize,
        given_until: ObjectCursor,
    ) -> bool {
        let ledger = self.read();
        ledger.superseded_run_end(key, generation).is_none()
            && ledger
                .fin_first_object_ids
                .get(&key)
                .is_some_and(|&first| ObjectCursor::At(first) <= given_until)
    }

    /// Whether an object of `key` was received in one of these Object ID
    /// ranges of its group: it is cached, was evicted, or is still arriving.
    pub(crate) fn received_object_in(
        &self,
        key: SubgroupKey,
        ranges: impl IntoIterator<Item = Range<u64>>,
    ) -> bool {
        let ledger = self.read();
        ranges.into_iter().any(|range| {
            let from = ObjectCursor::At(range.start);
            ledger
                .group_objects(key.group_id(), from)
                .take_while(|object| object.object.location.object_id < range.end)
                .any(|object| object.subgroup_key() == key)
                || ledger
                    .next_subgroup_partial(key, from)
                    .is_some_and(|partial| partial.object.location.object_id < range.end)
                || ledger.evicted_in(key, &range)
        })
    }

    #[cfg(test)]
    pub(crate) async fn next_datagram_or_wait(
        &self,
        key: SubgroupKey,
        generation: usize,
        from_seq: u64,
    ) -> Result<NextDatagram, TrackMalformed> {
        self.next_datagram_for(key, generation, from_seq, SessionPeer::Client)
            .await
    }

    /// For a relay, a run that only relays still feed is `Finished` once what
    /// is cached was read.
    pub(crate) async fn next_datagram_for(
        &self,
        key: SubgroupKey,
        generation: usize,
        from_seq: u64,
        subscriber_peer: SessionPeer,
    ) -> Result<NextDatagram, TrackMalformed> {
        self.wait_until(|ledger| {
            let group_id = key.group_id();
            let (start, end, closed) = if let Some(runs) = ledger.datagram_runs.get(&key) {
                let Some(index) = runs.iter().position(|run| run.generation == generation) else {
                    return Some(NextDatagram::Finished);
                };
                let run = runs[index];
                (
                    run.first_arrival,
                    runs.get(index + 1).map(|next| next.first_arrival),
                    run.closed,
                )
            } else if generation == 0 {
                let start = match ledger.first_datagram_arrival(group_id) {
                    Some(seq) => seq,
                    None => return Some(NextDatagram::Finished),
                };
                (start, None, !ledger.is_open(key))
            } else {
                return Some(NextDatagram::Finished);
            };
            let from = from_seq.max(start);
            if let Some(((_, seq), at)) = ledger
                .datagram_arrivals
                .range((group_id, from)..)
                .take_while(|((group, _), _)| *group == group_id)
                .find(|((_, seq), _)| end.is_none_or(|end| *seq < end))
            {
                let next_seq = seq.saturating_add(1);
                return Some(match ledger.objects().get(at) {
                    Some(object) if !object.is_expired(Instant::now()) => NextDatagram::Object {
                        seq: *seq,
                        object: object.clone(),
                    },
                    _ => NextDatagram::Skipped { next_seq },
                });
            }
            if end.is_some() {
                Some(NextDatagram::Aborted)
            } else {
                (closed || !ledger.is_open_for(key, subscriber_peer))
                    .then_some(NextDatagram::Finished)
            }
        })
        .await
    }

    pub(crate) async fn datagram_run_ended_or_wait(
        &self,
        key: SubgroupKey,
        generation: usize,
    ) -> Result<(), TrackMalformed> {
        self.wait_until(|ledger| {
            match ledger
                .datagram_runs
                .get(&key)
                .and_then(|runs| runs.iter().find(|run| run.generation == generation))
            {
                Some(run) => run.closed.then_some(()),
                None => Some(()),
            }
        })
        .await
    }

    pub(super) async fn next_group_object_or_wait(
        &self,
        group_id: u64,
        reopen_count: usize,
        from: ObjectCursor,
        end_exclusive: Option<u64>,
    ) -> Result<Option<Arc<CachedObject>>, FetchInterrupted> {
        self.wait_until(|ledger| {
            if ledger.reopen_count_in_group(group_id, end_exclusive) != reopen_count {
                return Some(Err(FetchInterrupted::Incomplete));
            }
            let range_end = end_exclusive.map_or_else(
                || LocationCursor::after_group(group_id),
                |object_id| LocationCursor::At(location(group_id, object_id)),
            );
            let next = ledger.next_group_object(group_id, from).filter(|object| {
                end_exclusive.is_none_or(|end| object.object.location.object_id < end)
            });
            let until = next.as_ref().map_or(range_end, |object| {
                LocationCursor::At(object.object.location)
            });
            if ledger.positions_decided(group_id, from, until) {
                return Some(Ok(next));
            }
            if ledger.has_open_subgroup_in_group(group_id) {
                None
            } else {
                // draft-18 §10.12.3: an undecided position before the next
                // object or the range end cannot be claimed non-existent.
                Some(Err(FetchInterrupted::Incomplete))
            }
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    mod subgroup_sequences;

    use std::{
        pin::pin,
        task::{Context, Wake, Waker},
        time::Duration,
    };

    use super::*;
    use crate::modules::{
        data_plane::cache::{cached_object::CacheStamp, track_cache::MAX_SUBGROUPS_PER_GROUP},
        test_support::relay_harness::fixtures::cached_object::{
            arriving_object, datagram_object, fill_group_with_subgroups, insert_aborted_group,
            next_subgroup_object, open_group, stream_key, stream_object, stream_object_in_subgroup,
            subgroup_key,
        },
    };

    fn expiring_after(object: CachedObject, duration: Duration) -> CachedObject {
        CacheStamp {
            max_cache_duration: Some(duration),
            ..CacheStamp::default()
        }
        .apply(object)
    }

    async fn next_at(cache: &TrackCache, object_id: u64) -> NextObject {
        next_subgroup_object(cache, stream_key(0), 0, ObjectCursor::At(object_id))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn next_subgroup_object_or_wait_returns_exact_match() {
        // Arrange
        let cache = TrackCache::new();
        let _open = open_group(&cache, 0, &[0, 3, 5]);
        // Act
        let object = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(3))
            .await
            .unwrap()
            .unwrap();
        // Assert
        assert_eq!(object.object.location.object_id, 3);
    }

    #[tokio::test]
    async fn next_subgroup_object_or_wait_skips_gap_to_next_id() {
        // Arrange
        let cache = TrackCache::new();
        let _open = open_group(&cache, 0, &[0, 3, 5]);
        // Act
        let object = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(4))
            .await
            .unwrap()
            .unwrap();
        // Assert
        assert_eq!(object.object.location.object_id, 5);
    }

    #[tokio::test]
    async fn next_subgroup_object_or_wait_is_finished_when_closed_and_exhausted() {
        // Arrange
        let cache = TrackCache::new();
        open_group(&cache, 0, &[0]).finish();
        // Act / Assert
        assert!(matches!(
            next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1)).await,
            Ok(NextObject::Finished)
        ));
    }

    #[tokio::test]
    async fn next_subgroup_object_or_wait_is_finished_for_never_opened_subgroup() {
        // Arrange: a fetch fill wrote the object without any live stream
        let cache = TrackCache::new();
        let _ = cache.insert(stream_object(0, 0));
        // Act / Assert: nothing will ever close it, so waiting would hang
        assert!(matches!(
            next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1)).await,
            Ok(NextObject::Finished)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn next_subgroup_object_or_wait_reports_an_evicted_tail_then_finishes() {
        // Arrange: closed subgroup with objects 0, 1, 2; tail object 2 expired and evicted
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(stream_object(0, 0));
        let _ = open.insert(stream_object(0, 1));
        let _ = open.insert(expiring_after(stream_object(0, 2), Duration::from_secs(1)));
        open.finish();
        tokio::time::advance(Duration::from_secs(2)).await;
        cache.evict(Duration::from_secs(10));
        // Act
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(2)).await;
        let after = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::after(2)).await;
        // Assert: the sender resets for the lost object, then closes with FIN
        assert!(
            matches!(
                next,
                Ok(NextObject::Evicted { resume_from }) if resume_from == ObjectCursor::after(2)
            ),
            "{next:?}"
        );
        assert!(matches!(after, Ok(NextObject::Finished)), "{after:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn next_subgroup_object_or_wait_reports_a_middle_eviction_before_later_objects() {
        // Arrange: object 1 expired and evicted while object 2 remains cached
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(stream_object(0, 0));
        let _ = open.insert(expiring_after(stream_object(0, 1), Duration::from_secs(1)));
        let _ = open.insert(stream_object(0, 2));
        open.finish();
        tokio::time::advance(Duration::from_secs(2)).await;
        cache.evict(Duration::from_secs(10));
        // Act
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1)).await;
        let after = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(2)).await;
        // Assert: object 2 waits for the reset that follows lost object 1
        assert!(
            matches!(
                next,
                Ok(NextObject::Evicted { resume_from }) if resume_from == ObjectCursor::after(1)
            ),
            "{next:?}"
        );
        assert_eq!(
            after.unwrap().unwrap().object.location.object_id,
            2,
            "object 2 is sent on the new stream"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn next_subgroup_object_or_wait_treats_an_expired_object_as_lost_before_eviction() {
        // Arrange: object 0 expired, not evicted yet; object 1 is still readable
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(expiring_after(stream_object(0, 0), Duration::from_secs(1)));
        let _ = open.insert(stream_object(0, 1));
        tokio::time::advance(Duration::from_secs(2)).await;
        // Act
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0)).await;
        // Assert: the sender must not step over the expired object silently
        assert!(
            matches!(
                next,
                Ok(NextObject::Evicted { resume_from }) if resume_from == ObjectCursor::after(0)
            ),
            "{next:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn next_subgroup_object_or_wait_ignores_an_eviction_below_from() {
        // Arrange: object 0 expired and evicted; object 1 remains cached
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(expiring_after(stream_object(0, 0), Duration::from_secs(1)));
        let _ = open.insert(stream_object(0, 1));
        open.finish();
        tokio::time::advance(Duration::from_secs(2)).await;
        cache.evict(Duration::from_secs(10));
        // Act
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1)).await;
        // Assert: no object in [from, M], as M is below from
        assert_eq!(
            next.unwrap().unwrap().object.location.object_id,
            1,
            "object 1 is not blocked by an eviction below the cursor"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn next_subgroup_object_or_wait_reports_eviction_in_an_open_subgroup() {
        // Arrange: the subgroup stays open after object 0 expired and evicted
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        let _ = open.insert(expiring_after(stream_object(0, 0), Duration::from_secs(1)));
        let _ = open.insert(stream_object(0, 1));
        tokio::time::advance(Duration::from_secs(2)).await;
        cache.evict(Duration::from_secs(10));
        // Act
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0)).await;
        let after = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1)).await;
        // Assert
        assert!(
            matches!(
                next,
                Ok(NextObject::Evicted { resume_from }) if resume_from == ObjectCursor::after(0)
            ),
            "{next:?}"
        );
        assert_eq!(
            after.unwrap().unwrap().object.location.object_id,
            1,
            "the open subgroup continues with its cached object"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn next_subgroup_object_or_wait_is_finished_when_a_vanished_group_was_forgotten() {
        // Arrange: the finished subgroup's only object expired and was evicted
        // with no reader holding the group
        let cache = TrackCache::new();
        open_group(&cache, 0, &[0]).finish();
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(Duration::from_secs(10));
        // Act
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0)).await;
        // Assert: nothing is open and no run record remains to report a reset
        assert!(matches!(next, Ok(NextObject::Finished)), "{next:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn next_subgroup_object_or_wait_is_finished_when_an_aborted_group_vanished() {
        // Arrange: the aborted subgroup's only object expired and was evicted
        // with no reader holding the group
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0]);
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(Duration::from_secs(10));
        // Act
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0)).await;
        // Assert
        assert!(matches!(next, Ok(NextObject::Finished)), "{next:?}");
    }

    #[tokio::test]
    async fn next_subgroup_object_or_wait_is_finished_after_a_finished_subgroup_was_sent() {
        // Arrange: every object is sent and still cached
        let cache = TrackCache::new();
        open_group(&cache, 0, &[0, 1]).finish();
        // Act
        let next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(2)).await;
        // Assert
        assert!(matches!(next, Ok(NextObject::Finished)), "{next:?}");
    }

    #[tokio::test]
    async fn eviction_of_an_aborted_run_does_not_report_a_loss_in_a_reopened_run() {
        // Arrange: subgroup 1 keeps the group live; run 0 writes 0, 1, 2 and aborts,
        // all three are evicted, and run 1 starts with object 0
        let cache = TrackCache::new();
        let _other_subgroup = cache.open_subgroup(subgroup_key(0, 1));
        let aborted = cache.open_subgroup(stream_key(0));
        for object_id in 0..=2 {
            let _ = aborted.insert(stream_object(0, object_id));
        }
        drop(aborted);
        tokio::time::sleep(Duration::from_millis(1)).await;
        cache.evict(Duration::ZERO);
        let reopened = cache.open_subgroup(stream_key(0));
        let _ = reopened.insert(stream_object(0, 0));

        // Act: run 1 has not missed anything, so it must wait for its next object
        let next = tokio::time::timeout(
            Duration::from_millis(50),
            cache.next_subgroup_object_or_wait(stream_key(0), 1, ObjectCursor::At(1)),
        )
        .await;

        // Assert: the old run's eviction is not inherited by the reopened run
        assert!(
            next.is_err(),
            "the reopened run must wait, not reset: {next:?}"
        );
        for object_id in 1..=3 {
            let _ = reopened.insert(stream_object(0, object_id));
        }
        reopened.finish();
        let mut read = Vec::new();
        let mut cursor = ObjectCursor::At(1);
        loop {
            match next_subgroup_object(&cache, stream_key(0), 1, cursor)
                .await
                .unwrap()
            {
                NextObject::Object(object) => {
                    let object_id = object.object.location.object_id;
                    read.push(object_id);
                    cursor = ObjectCursor::after(object_id);
                }
                NextObject::Finished => break,
                other => panic!("the reopened run must continue on one stream: {other:?}"),
            }
        }
        assert_eq!(read, vec![1, 2, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_run_reports_a_gap_in_its_own_run() {
        // Arrange: both runs lose one object; run 0 still holds object 2 and is
        // superseded by run 1 starting at object 3
        let cache = TrackCache::new();
        let run = cache.open_subgroup(stream_key(0));
        let _ = run.insert(stream_object(0, 0));
        let _ = run.insert(expiring_after(stream_object(0, 1), Duration::from_secs(1)));
        let _ = run.insert(stream_object(0, 2));
        tokio::time::advance(Duration::from_secs(2)).await;
        cache.evict(Duration::from_secs(10));
        drop(run);
        let reopened = cache.open_subgroup(stream_key(0));
        let _ = reopened.insert(stream_object(0, 3));
        let _ = reopened.insert(expiring_after(stream_object(0, 4), Duration::from_secs(1)));
        let _ = reopened.insert(stream_object(0, 5));
        tokio::time::advance(Duration::from_secs(2)).await;
        cache.evict(Duration::from_secs(10));

        // Act
        let old_next = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1)).await;

        // Assert: run 0 reports its own gap, not run 1's larger eviction
        assert!(
            matches!(
                old_next,
                Ok(NextObject::Evicted { resume_from })
                    if resume_from == ObjectCursor::after(1)
            ),
            "{old_next:?}"
        );
    }

    #[tokio::test]
    async fn next_subgroup_object_or_wait_only_returns_objects_of_its_subgroup() {
        // Arrange: object 1 belongs to subgroup 1, objects 0 and 2 to subgroup 0
        let cache = TrackCache::new();
        let _open = open_group(&cache, 0, &[0, 2]);
        let _ = cache.insert_live(stream_object_in_subgroup(0, 1, 1));
        // Act
        let object = next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1))
            .await
            .unwrap()
            .unwrap();
        // Assert
        assert_eq!(object.object.location.object_id, 2);
    }

    #[tokio::test]
    async fn waiter_receives_object_inserted_while_waiting() {
        // Arrange
        let cache = Arc::new(TrackCache::new());
        let live_cache = cache.clone();
        let waiter = tokio::spawn({
            let cache = cache.clone();
            async move {
                cache
                    .next_subgroup_object_or_wait(stream_key(0), 0, ObjectCursor::At(0))
                    .await
            }
        });
        let open = live_cache.open_subgroup(stream_key(0));
        tokio::task::yield_now().await;
        // Act
        let _ = open.insert(stream_object(0, 0));
        // Assert
        let object = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter must wake on insert")
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(object.object.location.object_id, 0);
    }

    #[tokio::test]
    async fn waiter_ends_when_the_subgroup_closes() {
        // Arrange: the subgroup is open with no objects yet
        let cache = Arc::new(TrackCache::new());
        let open = cache.open_subgroup(stream_key(0));
        let waiter = tokio::spawn({
            let cache = cache.clone();
            async move {
                cache
                    .next_subgroup_object_or_wait(stream_key(0), 0, ObjectCursor::At(0))
                    .await
            }
        });
        tokio::task::yield_now().await;
        // Act
        open.finish();
        // Assert
        let result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter must wake on close")
            .unwrap();
        assert!(matches!(result, Ok(NextObject::Finished)));
    }

    #[tokio::test]
    async fn waiter_learns_that_a_dropped_subgroup_was_aborted() {
        // Arrange: the reader ends without a FIN (reset, stop, decode error, task abort)
        let cache = Arc::new(TrackCache::new());
        let open = cache.open_subgroup(stream_key(0));
        let waiter = tokio::spawn({
            let cache = cache.clone();
            async move {
                cache
                    .next_subgroup_object_or_wait(stream_key(0), 0, ObjectCursor::At(0))
                    .await
            }
        });
        tokio::task::yield_now().await;
        // Act
        drop(open);
        // Assert
        let result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter must wake on close")
            .unwrap();
        assert!(matches!(result, Ok(NextObject::Aborted)));
    }

    #[test]
    fn reopening_an_aborted_subgroup_starts_a_run_after_its_cached_objects() {
        // Arrange
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0, 1, 2]);
        let mut subgroup_opened_receiver = cache.subscribe_subgroup_opened();
        // Act
        let _reopened = cache.open_subgroup(stream_key(0));
        // Assert
        assert_eq!(
            subgroup_opened_receiver.try_recv(),
            Ok(SubgroupRun {
                key: stream_key(0),
                generation: 1,
                first_object_id: ObjectCursor::At(3),
            })
        );
    }

    #[tokio::test]
    async fn a_stream_opening_a_finished_subgroup_leaves_it_finished() {
        // Arrange
        let cache = TrackCache::new();
        open_group(&cache, 0, &[0]).finish();
        let mut subgroup_opened_receiver = cache.subscribe_subgroup_opened();
        // Act
        let late = cache.open_subgroup(stream_key(0));
        drop(late);
        // Assert
        assert!(subgroup_opened_receiver.try_recv().is_err());
        assert!(matches!(
            next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1)).await,
            Ok(NextObject::Finished)
        ));
    }

    #[tokio::test]
    async fn superseded_run_is_aborted_at_the_first_object_of_the_reopened_run() {
        // Arrange
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0, 1, 2]);
        let reopened = cache.open_subgroup(stream_key(0));
        let _ = reopened.insert(stream_object(0, 3));
        // Act
        let superseded_last =
            next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(2)).await;
        let superseded_end =
            next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(3)).await;
        let reopened_first =
            next_subgroup_object(&cache, stream_key(0), 1, ObjectCursor::At(3)).await;
        // Assert
        assert_eq!(
            superseded_last.unwrap().unwrap().object.location.object_id,
            2
        );
        assert!(matches!(superseded_end, Ok(NextObject::Aborted)));
        assert_eq!(
            reopened_first.unwrap().unwrap().object.location.object_id,
            3
        );
    }

    #[tokio::test]
    async fn the_last_client_stream_closing_ends_the_wait_of_a_relay() {
        // Arrange: a relay's stream keeps the subgroup open
        let cache = TrackCache::new();
        let key = stream_key(0);
        let client_stream = open_group(&cache, 0, &[0]);
        let _relay_stream = cache.open_subgroup_from(key, SessionPeer::Relay);
        let next = cache.next_subgroup_object_for(key, 0, ObjectCursor::At(1), SessionPeer::Relay);
        tokio::pin!(next);
        tokio::select! {
            biased;
            next = &mut next => panic!("the client may still send: {next:?}"),
            () = std::future::ready(()) => {}
        }

        // Act
        drop(client_stream);

        // Assert
        let next = tokio::time::timeout(Duration::from_secs(3), next).await;
        assert!(matches!(next, Ok(Ok(NextObject::Aborted))), "{next:?}");
    }

    #[test]
    fn a_reader_reaches_the_fin_of_the_earliest_stream_that_finished_in_its_run() {
        // Arrange: the reopening stream repeats object 0, and two others finish past it
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0]);
        let reopened = open_group(&cache, 0, &[0, 1, 2, 3]);
        open_group(&cache, 0, &[1, 2, 3]).finish();
        open_group(&cache, 0, &[3]).finish();
        // Act
        drop(reopened);
        // Assert
        let reached = |generation, until| {
            cache.reached_fin(stream_key(0), generation, ObjectCursor::At(until))
        };
        assert!(reached(1, 1));
        assert!(!reached(1, 0));
        assert!(!reached(0, 1), "object 1 belongs to the reopened run");
    }

    #[tokio::test]
    async fn reopened_run_that_finishes_is_finished_and_completes_its_group() {
        // Arrange: object 1 was lost with the aborted run
        let cache = TrackCache::new();
        insert_aborted_group(&cache, 0, &[0]);
        let reopened = cache.open_subgroup(stream_key(0));
        let _ = reopened.insert(stream_object(0, 2));
        // Act
        reopened.finish();
        // Assert
        assert!(matches!(
            next_subgroup_object(&cache, stream_key(0), 1, ObjectCursor::At(3)).await,
            Ok(NextObject::Finished)
        ));
        assert!(cache.covers(location(0, 2), location(0, 0)));
        assert!(!cache.covers(location(0, 1), location(0, 2)));
    }

    #[tokio::test]
    async fn the_first_publisher_to_finish_a_subgroup_finishes_it_for_all() {
        // Arrange: two publishers deliver the same subgroup (§8.2)
        let cache = TrackCache::new();
        let first = open_group(&cache, 0, &[0]);
        let _second = cache.open_subgroup(stream_key(0));
        // Act
        first.finish();
        // Assert
        assert!(matches!(
            next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1)).await,
            Ok(NextObject::Finished)
        ));
        assert!(cache.covers(location(0, 0), location(0, 1)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_left_from_a_finished_subgroup_does_not_close_it_once_reopened() {
        // Arrange: the finished group is forgotten once empty, so the subgroup opens again
        let cache = TrackCache::new();
        let first = open_group(&cache, 0, &[0]);
        let left_behind = cache.open_subgroup(stream_key(0));
        first.finish();
        tokio::time::advance(Duration::from_secs(11)).await;
        cache.evict(Duration::from_secs(10));
        let _reopened = cache.open_subgroup(stream_key(0));
        // Act
        drop(left_behind);
        // Assert: still open, so a waiter keeps waiting
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                cache.next_subgroup_object_or_wait(stream_key(0), 1, ObjectCursor::At(0))
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn a_publisher_resetting_a_subgroup_another_still_delivers_does_not_abort_it() {
        // Arrange
        let cache = TrackCache::new();
        let reset = cache.open_subgroup(stream_key(0));
        let remaining = cache.open_subgroup(stream_key(0));
        // Act
        drop(reset);
        // Assert: still open, so a waiter keeps waiting
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                cache.next_subgroup_object_or_wait(stream_key(0), 0, ObjectCursor::At(0))
            )
            .await
            .is_err()
        );
        remaining.finish();
        assert!(matches!(
            next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(0)).await,
            Ok(NextObject::Finished)
        ));
    }

    #[tokio::test]
    async fn a_stream_for_a_finished_subgroup_still_caches_its_objects() {
        // Arrange
        let cache = TrackCache::new();
        open_group(&cache, 0, &[0]).finish();
        let late = cache.open_subgroup(stream_key(0));
        // Act
        let _ = late.insert(stream_object(0, 1));
        // Assert
        assert_eq!(
            next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1))
                .await
                .unwrap()
                .unwrap()
                .object
                .location
                .object_id,
            1
        );
    }

    #[tokio::test]
    async fn a_lagging_publisher_resetting_a_finished_subgroup_does_not_abort_it() {
        // Arrange
        let cache = TrackCache::new();
        let finishing = open_group(&cache, 0, &[0]);
        let lagging = cache.open_subgroup(stream_key(0));
        finishing.finish();
        // Act
        drop(lagging);
        // Assert
        assert!(matches!(
            next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(1)).await,
            Ok(NextObject::Finished)
        ));
    }

    #[tokio::test]
    async fn a_stream_that_joined_mid_subgroup_does_not_finish_it_for_an_earlier_stream() {
        // Arrange
        let cache = TrackCache::new();
        let earlier = cache.open_subgroup(stream_key(0));
        let _ = earlier.insert(stream_object(0, 0));
        let _ = earlier.insert(stream_object(0, 1));
        let joined_later = cache.open_subgroup(stream_key(0));
        let _ = joined_later.insert(stream_object(0, 3));
        // Act
        joined_later.finish();
        // Assert: the earlier stream is still delivering, so the subgroup is not finished
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                cache.next_subgroup_object_or_wait(stream_key(0), 0, ObjectCursor::At(4))
            )
            .await
            .is_err()
        );
        drop(earlier);
    }

    #[tokio::test]
    async fn a_mid_subgroup_fin_after_the_earlier_stream_reset_leaves_the_subgroup_aborted() {
        // Arrange
        let cache = TrackCache::new();
        let earlier = cache.open_subgroup(stream_key(0));
        let _ = earlier.insert(stream_object(0, 0));
        let joined_later = cache.open_subgroup(stream_key(0));
        let _ = joined_later.insert(stream_object(0, 3));
        drop(earlier);
        // Act
        joined_later.finish();
        // Assert: object 2 was never received by any stream
        assert!(matches!(
            next_subgroup_object(&cache, stream_key(0), 0, ObjectCursor::At(4)).await,
            Ok(NextObject::Aborted)
        ));
    }

    #[tokio::test]
    async fn a_datagram_group_one_publisher_finished_is_not_aborted_by_another_leaving() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let moved_on = cache.open_subgroup(key);
        let leaving = cache.open_subgroup(key);
        moved_on.finish();
        // Act
        drop(leaving);
        // Assert
        assert!(matches!(
            next_subgroup_object(&cache, key, 0, ObjectCursor::At(0)).await,
            Ok(NextObject::Finished)
        ));
    }

    #[tokio::test]
    async fn a_datagram_group_stays_open_until_every_publisher_moves_on() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let first = cache.open_subgroup(key);
        let _second = cache.open_subgroup(key);
        // Act
        first.finish();
        // Assert
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                cache.next_subgroup_object_or_wait(key, 0, ObjectCursor::At(0))
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn closing_the_last_stream_subgroup_of_a_group_makes_the_group_known() {
        // Arrange
        let cache = TrackCache::new();
        let first = open_group(&cache, 0, &[0]);
        let second = cache.open_subgroup(SubgroupKey::Stream {
            group_id: 0,
            subgroup_id: 1,
        });
        // Act / Assert: one subgroup finishing leaves the group open
        first.finish();
        assert!(!cache.covers(location(0, 0), location(0, 0)));
        // Act / Assert: the last one finishing completes the group
        second.finish();
        assert!(cache.covers(location(0, 0), location(0, 0)));
    }

    #[test]
    fn an_aborted_subgroup_keeps_the_group_from_completing() {
        // Arrange: subgroup 1 is reset upstream while subgroup 0 finishes cleanly
        let cache = TrackCache::new();
        let finished = open_group(&cache, 0, &[0]);
        let aborted = cache.open_subgroup(SubgroupKey::Stream {
            group_id: 0,
            subgroup_id: 1,
        });
        // Act
        drop(aborted);
        finished.finish();
        // Assert: the tail of the group stays unknown (§10.4.3)
        assert!(!cache.covers(location(0, 1), location(0, 0)));
        assert!(cache.covers(location(0, 0), location(0, 1)));
    }

    #[test]
    fn a_group_tracking_the_limit_refuses_a_new_stream_subgroup() {
        // Arrange
        let cache = TrackCache::new();
        fill_group_with_subgroups(&cache, 0);

        // Act
        let opened = cache.open_stream_subgroup(
            subgroup_key(0, MAX_SUBGROUPS_PER_GROUP as u64),
            SessionPeer::Client,
        );

        // Assert
        assert!(opened.is_none());
    }

    #[test]
    fn a_full_group_still_opens_the_subgroups_it_tracks() {
        // Arrange
        let cache = TrackCache::new();
        fill_group_with_subgroups(&cache, 0);

        // Act
        let aborted = cache.open_stream_subgroup(subgroup_key(0, 0), SessionPeer::Client);
        let finished = cache.open_stream_subgroup(subgroup_key(0, 1), SessionPeer::Client);

        // Assert
        assert!(aborted.is_some());
        assert!(finished.is_some());
    }

    #[test]
    fn the_subgroup_limit_counts_per_group() {
        // Arrange
        let cache = TrackCache::new();
        fill_group_with_subgroups(&cache, 0);

        // Act
        let opened = cache.open_stream_subgroup(subgroup_key(1, 0), SessionPeer::Client);

        // Assert
        assert!(opened.is_some());
    }

    #[test]
    fn closing_a_datagram_group_does_not_register_knowledge() {
        // Arrange
        let cache = TrackCache::new();
        let key = SubgroupKey::Datagram { group_id: 0 };
        let open = cache.open_subgroup(key);
        let _ = open.insert(datagram_object(0, 0));
        // Act
        drop(open);
        // Assert: datagrams cannot prove gaps are non-existence
        assert!(!cache.covers(location(0, 0), location(0, 1)));
    }

    #[tokio::test]
    async fn an_object_still_arriving_is_the_next_object() {
        // Arrange
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        let _writer = open.begin_object(arriving_object(0, 0), 8);

        // Act
        let next = next_at(&cache, 0).await;

        // Assert
        assert!(
            matches!(&next, NextObject::Partial(partial) if partial.object.location == location(0, 0)),
            "{next:?}"
        );
    }

    #[tokio::test]
    async fn a_cached_object_before_an_arriving_one_is_the_next_object() {
        // Arrange
        let cache = TrackCache::new();
        let open = open_group(&cache, 0, &[0]);
        let _writer = open.begin_object(arriving_object(0, 1), 8);

        // Act
        let next = next_at(&cache, 0).await;

        // Assert
        assert!(
            matches!(&next, NextObject::Object(object) if object.object.location == location(0, 0)),
            "{next:?}"
        );
    }

    #[tokio::test]
    async fn an_object_arriving_before_a_cached_one_is_the_next_object() {
        // Arrange: one stream cached object 2 while another still receives object 1
        let cache = TrackCache::new();
        let _first = open_group(&cache, 0, &[2]);
        let second = cache.open_subgroup(stream_key(0));
        let _writer = second.begin_object(arriving_object(0, 1), 8);

        // Act
        let next = next_at(&cache, 1).await;

        // Assert
        assert!(
            matches!(&next, NextObject::Partial(partial) if partial.object.location == location(0, 1)),
            "{next:?}"
        );
    }

    #[tokio::test]
    async fn an_object_another_stream_completed_is_read_from_the_cache_while_still_arriving() {
        // Arrange: the first stream still receives object 0, the second cached it whole
        let cache = TrackCache::new();
        let first = cache.open_subgroup(stream_key(0));
        let _writer = first.begin_object(arriving_object(0, 0), 8);
        let _second = open_group(&cache, 0, &[0]);

        // Act
        let next = next_at(&cache, 0).await;

        // Assert
        assert!(
            matches!(&next, NextObject::Object(object) if object.object.location == location(0, 0)),
            "{next:?}"
        );
    }

    #[tokio::test]
    async fn a_completed_object_is_read_from_the_cache_instead() {
        // Arrange
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        let writer = open.begin_object(arriving_object(0, 0), 8);
        writer.append(bytes::Bytes::from_static(b"keyframe"));
        open.insert(CachedObject::from_object(writer.assemble()))
            .unwrap();
        writer.finish();

        // Act
        let next = next_at(&cache, 0).await;

        // Assert
        assert_eq!(&next.unwrap().object.payload[..], b"keyframe");
        assert!(cache.read().partial_objects.is_empty());
    }

    #[tokio::test]
    async fn an_object_the_cache_holds_is_not_published_while_arriving_again() {
        // Arrange: one stream cached the object, another stream starts it
        let cache = TrackCache::new();
        let _first = open_group(&cache, 0, &[0]);
        let second = cache.open_subgroup(stream_key(0));
        let _writer = second.begin_object(arriving_object(0, 0), 8);

        // Act
        let next = next_at(&cache, 0).await;

        // Assert
        assert!(matches!(next, NextObject::Object(_)), "{next:?}");
        assert!(cache.read().partial_objects.is_empty());
    }

    #[tokio::test]
    async fn only_the_first_stream_starting_an_object_publishes_it() {
        // Arrange
        let cache = TrackCache::new();
        let first = cache.open_subgroup(stream_key(0));
        let second = cache.open_subgroup(stream_key(0));
        let first_writer = first.begin_object(arriving_object(0, 0), 8);
        first_writer.append(bytes::Bytes::from_static(b"keyf"));
        let second_writer = second.begin_object(arriving_object(0, 0), 8);

        // Act
        drop(second_writer);
        let next = next_at(&cache, 0).await;

        // Assert: the second stream's abort does not withdraw the first's object
        let NextObject::Partial(partial) = next else {
            panic!("expected the first stream's arriving object, got {next:?}");
        };
        assert_eq!(&partial.assemble().payload[..], b"keyf");
    }

    #[tokio::test]
    async fn dropping_the_writer_aborts_and_withdraws_the_object() {
        // Arrange
        let cache = TrackCache::new();
        let open = cache.open_subgroup(stream_key(0));
        let writer = open.begin_object(arriving_object(0, 0), 8);
        let NextObject::Partial(partial) = next_at(&cache, 0).await else {
            panic!("expected the arriving object");
        };
        let progress = partial.subscribe();

        // Act
        drop(writer);

        // Assert
        assert_eq!(progress.borrow().end, Some(PartialEnd::Aborted));
        assert!(cache.read().partial_objects.is_empty());
    }

    struct LedgerAtWake {
        cache: Arc<TrackCache>,
        still_published: OnceLock<bool>,
    }

    impl Wake for LedgerAtWake {
        fn wake(self: Arc<Self>) {
            let published = !self.cache.read().partial_objects.is_empty();
            let _ = self.still_published.set(published);
        }
    }

    #[test]
    fn an_aborted_object_is_withdrawn_before_its_reader_learns_of_the_abort() {
        // Arrange: the reader looks at the ledger the moment it is woken
        let cache = Arc::new(TrackCache::new());
        let open = cache.open_subgroup(stream_key(0));
        let writer = open.begin_object(arriving_object(0, 0), 8);
        let mut progress = writer.partial.subscribe();
        let observer = Arc::new(LedgerAtWake {
            cache: cache.clone(),
            still_published: OnceLock::new(),
        });
        let waker = Waker::from(observer.clone());
        let mut changed = pin!(progress.changed());
        assert!(
            changed
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );

        // Act
        drop(writer);

        // Assert
        assert_eq!(observer.still_published.get(), Some(&false));
    }

    #[tokio::test]
    async fn an_object_still_arriving_is_not_the_largest_location() {
        // Arrange
        let cache = TrackCache::new();
        let open = open_group(&cache, 0, &[0]);

        // Act
        let _writer = open.begin_object(arriving_object(0, 1), 8);

        // Assert
        assert_eq!(cache.largest_location(), Some(location(0, 0)));
    }
}
