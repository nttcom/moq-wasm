# Relay ideas

Paths are relative to `services/relay/src/modules/`.

## Fix the start of a forwarded PUBLISH when the PUBLISH arrives

- **Now**: `DownstreamPublish::send_to` (`control_plane/sequences/downstream_publish.rs`) reads the track's Largest Object when it sends the offer, for a local namespace subscriber and for a remote relay alike. The offer to a remote relay is sent after the dial, and that relay then makes its own offers with the largest location it knows: the one the PUBLISH stated, or a later object it received.
- **Cost**: where a viewer starts depends on how long the hop took. To hide this, the relay dials every remote relay before it answers PUBLISH_OK (`docs/todos/medium/relay-publish-waits-for-remote-dial.md`). How far local and remote viewers differ in practice is *unverified*.
- **Cleaner**: take the Largest Object once, when the PUBLISH is accepted, and carry it in `PublishOffer`.
- **Size and risk**: S for the value. An offer with an old start makes egress send cached objects, so it needs a test with a slow dial.

## Let the directory own the cache store

- **Now**: `publisher_left`, `pending_producer_ended`, `attempt_overdue` and `publish_handled` of `InMemoryLocalPubSubDirectory` (`directory.rs`) take a `&TrackCacheStore`, so that a track without a publisher is forgotten in the cache too.
- **Cost**: each caller passes the same store, and a caller that ends a publisher must know to call `publisher_left` after it.
- **Cleaner**: the directory holds an `Arc<TrackCacheStore>` and does it itself when the last producer goes.
- **Size and risk**: S. `publisher_left` takes the track's lock again, so it must still run after the lock is released.

## Return nothing where only tests read the result

- **Now**: `InMemoryLocalPubSubDirectory::pending_producer_ended` (`directory.rs`) returns whether the track ended. Its two callers outside tests ignore it.
- **Cost**: a reader looks for the caller that acts on the result.
- **Cleaner**: return nothing, as `attempt_overdue` and `publish_handled` already do, and let the tests look at the directory.
- **Size and risk**: XS.

## One type for what the publisher said of an object

- **Now**: `CachedObject` (`data_plane/cache/cached_object.rs`) and `PartialObject` (`data_plane/cache/track_cache/partial_object.rs`) both hold `object`, `received_at`, `starts_subgroup` and `follows`. `OpenSubgroupGuard` sets the last two once in `insert` and once in `begin_object`.
- **Cost**: a new fact about an object goes into two types, two constructors, and a match in `NextObject`.
- **Cleaner**: an `ObjectFacts` struct that both hold, made by one method of the guard.
- **Size and risk**: S.

## One struct for what a stream has covered

- **Now**: `GroupSender::send_stream` (`data_plane/egress/group_sender.rs`) keeps what the subscriber was given in `given_until` and `sent.unsent`, and the gaps the stream jumped over in `OpenStream.gaps`, in step by hand across many arms.
- **Cost**: whether a stream may end with a FIN follows from all three, and an arm that forgets one gives a wrong answer. `docs/todos/high/relay-fin-past-an-object-of-an-earlier-run.md` is an open case.
- **Cleaner**: a `Coverage` struct with methods such as `written`, `skipped` and `may_finish`. It can be property-tested without a stream.
- **Size and risk**: M. Most egress fixes end in this loop, so do it when none is open.

## One record per subgroup in the ledger

- **Now**: `Ledger` (`data_plane/cache/track_cache/ledger.rs`) spreads the history of a subgroup over `live_groups`, `aborted_subgroups`, `finished_subgroups`, `fin_first_object_ids`, `evicted_ranges`, `reopened_run_first_object_ids`, `reopened_lost_from` and `datagram_runs`. `forget_runs_of_groups` clears them one by one. A run has a generation, and an opening also has a `SubgroupEpoch`.
- **Cost**: "open, finished or aborted" is the combination of three collections, a new map must be added to the forgetting code, and a reader must learn two numberings.
- **Cleaner**: one map from subgroup to a record with its state and a list of runs, and a run number in place of the epoch.
- **Size and risk**: L. It is the core of the cache and its lookups are range scans. That a run number can replace the epoch is *unverified*: a subgroup that reopens without an abort gets a new epoch but may keep its run.

## One way to remove a track

- **Now**: `directory.rs` removes a track's entry in `apply` (on a `Decision` from `directory/publisher_search.rs`), `release_unwanted_producers` and `release_unwatched_published_subscriptions`, each with its own condition, and in `remove_upstream_track` for a malformed track. Only `release_unwatched_published_subscriptions` looks at pending consumers and rendezvous holds.
- **Cost**: a new kind of waiter must be added to each condition, and it is unclear whether a difference is meant.
- **Cleaner**: one function says what keeps a track alive, and one removes the entry and ends the consumers that are left.
- **Size and risk**: M. First find out for each difference whether it is meant. `track_route.qnt` describes part of this.

## Keep a NEW_GROUP_REQUEST with the publisher it went to

- **Now**: `Track.new_group_requests` is one `NewGroupRequestGate` (`domain/new_group_request_gate.rs`) for all publishers of a track.
- **Cost**: the gate cannot tell who was asked, so a publisher can be asked twice (`docs/todos/low/relay-new-group-request-sent-twice.md`), and its record cannot end with one publisher.
- **Cleaner**: each `Producer` holds its own outstanding request, which goes when the producer does.
- **Size and risk**: S. A second publisher that joins later must learn of a request still wanted.

## One way to open an egress stream

- **Now**: `GroupSender::open_stream` opens a subgroup's stream with a delivery deadline, a credit timeout, an end on pause, and preemption. `send_datagrams_on_streams` in the same file opens one per converted datagram straight from the factory, with none of these.
- **Cost**: the two drifted. `docs/todos/low/relay-preempt-for-datagrams-on-streams.md` records it, and the next change to opening has to remember both.
- **Cleaner**: both call one function that takes the subgroup's start, the priority and the deadline.
- **Size and risk**: S to M. Take all of it together: in an attempt that added only preemption, without a delivery deadline, the datagrams reset live streams of other subscriptions.

## A header write that can be cancelled

- **Now**: `StreamSender::send_object` (`session/data_sender/stream_sender.rs`) takes the header sender out of its `Option`, and `StreamDataSender::start` in `moqt` consumes `self`. `open_stream` awaits this write outside its deadline.
- **Cost**: if the write is cancelled there is no stream left to reset, so it can be neither timed out nor preempted (`docs/todos/medium/relay-preempt-stream-blocked-in-header.md`).
- **Cleaner**: write the header through `&mut self` and change the state after the write, so the sender survives a cancelled write and can be reset.
- **Size and risk**: S in the relay, M in `moqt`, where the header state is a type parameter and part of the public API.

## Follow the priority one way

- **Now**: an egress task learns of a priority change in two ways. `SubgroupSource::next` waits on `position_moved` and compares in `interruption`, while `drained`, `open_stream` and the preemption wait on `LivePriority::changed`. All are in `data_plane/egress/group_sender.rs`.
- **Cost**: a fix to one is not a fix to the other, and a reader must find out which one applies at each wait.
- **Cleaner**: every wait selects on `LivePriority::changed`, and `interruption` is left with the range and the pause.
- **Size and risk**: S to M. Fits the plan of `docs/todos/medium/relay-one-owner-of-the-subscription-range.md`.

## Split group_sender.rs

- **Now**: `data_plane/egress/group_sender.rs` has about 4,400 lines, of which about 1,950 are code. It holds the stream task, two datagram tasks, the datagrams sent on streams, the preemption and the forwarding of partial objects. `send_stream` is one loop of several hundred lines.
- **Cost**: it is hard to see what an arm of the loop may assume.
- **Cleaner**: one module each for the stream task, the datagram tasks and the partial objects, with the tests beside them.
- **Size and risk**: M, with no behaviour change. Do the coverage struct first, so that the loop is shorter when it moves.

## Track what the receiver can have

*Unverified proposal: nobody has designed or tried it.*

- **Now**: `GroupSender` counts an object as given once it is written (`given_until`). A reset can still drop written data that the transport has not delivered.
- **Cost**: two questions have no exact answer: may this stream end with a FIN, and was this object already delivered? Several fixes on 2027-01-01 failed on this. Open TODOs are `docs/todos/high/relay-fin-past-a-loss-after-the-old-stream-reset.md`, `docs/todos/high/relay-fin-past-an-object-of-an-earlier-run.md`, `docs/todos/low/relay-superseded-run-reset-discards-data.md` and `docs/todos/medium/relay-late-duplicate-datagram-after-eviction.md`.
- **Cleaner**: per stream, either its FIN was acknowledged and the receiver has all of it, or nothing is known. The rules for FIN, reset and duplicates then use only that.
- **Size and risk**: L. Objects would be sent again more often after a reset, and a datagram is never acknowledged to the relay. Start with a Quint model.
