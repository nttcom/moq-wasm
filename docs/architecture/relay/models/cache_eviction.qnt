// One Stream subgroup in services/relay/src/modules/data_plane/cache/track_cache/.
// A GroupRunsToken pins the ledger. One guard at a time, one reader per run,
// three ordered Object IDs (3 is past the end), at most one reopen. Each
// action holds the ledger lock or advances an object's expiry clock.
// Complete, consistent payloads only. Omit partial objects, datagrams, disk,
// malformed tracks, concurrent guards, group cleanup and wakeup scheduling.
// Expiry deadlines are independent. Removal abstracts a successful eviction
// (e.g. elapsed Max Cache Duration); retention policy is outside the model.
//
// npx -y @informalsystems/quint test --main relay_cache_eviction cache_eviction.qnt
// npx -y @informalsystems/quint run --main relay_cache_eviction --invariant safety --max-steps 24 --max-samples 100000 --seed=0x105f348a167fd9e7 cache_eviction.qnt
// Check every run up to N steps (Apalache, Java 21+):
// npx -y @informalsystems/quint verify --main relay_cache_eviction --server-endpoint localhost:19102 --invariant safety --max-steps N cache_eviction.qnt
//
// Model-based test: mbt.sh replays `traceStep` traces on a TrackCache
// (track_cache/model_based_tests.rs). Each action maps to:
//   insert: OpenSubgroupGuard::insert
//   refill: TrackCache::insert
//   finish: OpenSubgroupGuard::finish
//   reset: drop the guard unfinished
//   reopen: TrackCache::open_subgroup
//   poll: one poll of next_subgroup_object_or_wait
//   expire: advance the paused clock to the Max Cache Duration deadline the
//     test gives the object
//   removeObject: TrackCache::evict's removal of that object alone
// expect: ok
// mbt: modules::data_plane::cache::track_cache::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep --max-steps 30
module relay_cache_eviction {
  pure val ids = Set(0, 1, 2)
  pure def larger(a: int, b: int): int = if (a > b) a else b
  type Phase = Open | Fin | Reset
  type Result = Waiting | Object | Evicted | Finished | Aborted
  type Reader = { cursor: int, result: Result }
  type State = {
    phase: Phase, gen: int, boundary: int, nextId: int,
    cached: Set[int], expired: Set[int], evicted: Set[(int, int)],
    readers: int -> Reader,
    // Unread objects remain pending until read or covered by an explicit reset.
    atReopen: Set[int], unread: Set[(int, int)], leaked: bool
  }
  var st: State
  pure def reader(start: int): Reader = { cursor: start, result: Waiting }
  action init = st' = {
    phase: Open, gen: 0, boundary: 0, nextId: 0,
    cached: Set(), expired: Set(), evicted: Set(),
    readers: Map(0 -> reader(0), 1 -> reader(0)),
    atReopen: Set(), unread: Set(), leaked: false
  }

  // OpenSubgroupGuard::insert, then optional restoration of an evicted
  // payload by an identical FETCH fill (TrackCache::insert_copy).
  action insert = all {
    st.phase == Open, st.nextId < 3,
    st' = { ...st, nextId: st.nextId + 1, cached: st.cached.union(Set(st.nextId)),
      unread: st.unread.union(Set((st.gen, st.nextId))) }
  }
  action refill(i: int): bool = all {
    i < st.nextId, not(st.cached.contains(i)),
    // As in open_subgroup/tests/subgroup_sequences.rs, a fill belongs
    // to the latest run starting at or before i. Derive that independently
    // from the snapshot, including a reopened run with an empty cache.
    val g = if (st.atReopen.exists(j => j >= i)) 0 else st.gen
    val r = st.readers.get(g)
    val pending = i >= r.cursor and r.result != Finished and r.result != Aborted
    st' = { ...st, cached: st.cached.union(Set(i)),
      unread: if (pending) st.unread.union(Set((g, i))) else st.unread }
  }
  action expire(i: int): bool = all {
    st.cached.contains(i), not(st.expired.contains(i)),
    st' = { ...st, expired: st.expired.union(Set(i)) }
  }

  // Ledger::record_evicted attributes even a late removal by run start.
  action removeObject(i: int): bool = {
    val g = if (i < st.boundary) 0 else st.gen
    all {
      st.expired.contains(i),
      st' = { ...st, cached: st.cached.exclude(Set(i)), expired: st.expired.exclude(Set(i)),
        evicted: st.evicted.union(Set((g, i))) }
    }
  }
  // close_subgroup and Ledger::start_run_if_reopening_aborted. The new
  // boundary follows the last resident object, even if the tail was lost.
  action close(p: Phase): bool = all { st.phase == Open, st' = { ...st, phase: p } }
  action reopen = {
    val start = st.cached.fold(0, (a, i) => larger(a, i + 1))
    all {
      st.phase == Reset, st.gen == 0,
      st' = { ...st, phase: Open, gen: 1, boundary: start, atReopen: st.cached,
        readers: st.readers.set(1, reader(start)) }
    }
  }

  // TrackCache::next_subgroup_object_or_wait. The egress sender resets
  // after Evicted and resumes at lost + 1. A terminal reader stops polling.
  action poll(g: int): bool = {
    val r = st.readers.get(g)
    val old = g < st.gen
    val candidates = st.cached.filter(i => i >= r.cursor and (not(old) or i < st.boundary))
    val first = candidates.fold(3, (a, i) => if (i < a) i else a)
    // The ledger compresses adjacent evictions into inclusive ranges.
    // A resident object (including a refill) bounds the search.
    val gap = ids.filter(i => i >= r.cursor and i < first and st.evicted.contains((g, i)))
    val lost = if (gap != Set()) gap.fold(-1, (a, i) => larger(a, i))
      else if (st.expired.contains(first)) first else -1
    val result = if (lost >= 0) Evicted else if (first < 3) Object
      else if (old or st.phase == Reset) Aborted
      else if (st.phase == Open) Waiting else Finished
    val cursor = if (result == Evicted) lost + 1
      else if (result == Object) first + 1 else r.cursor
    val remaining = st.unread.filter(pair =>
      pair._1 != g or not((result == Object and pair._2 == first)
        or (result == Evicted and pair._2 < cursor)))
    all {
      g <= st.gen, r.result != Finished, r.result != Aborted,
      st' = { ...st, readers: st.readers.set(g, { cursor: cursor, result: result }),
        unread: remaining,
        leaked: st.leaked or (result == Object and not(st.unread.contains((g, first))))
          or (result == Evicted and not(st.unread.contains((g, lost)))) }
    }
  }
  action finish = close(Fin)
  action reset = close(Reset)
  action stay = st' = st
  action step = {
    nondet i = ids.oneOf()
    nondet g = Set(0, 1).oneOf()
    any { insert, refill(i), expire(i), removeObject(i), finish, reset, reopen, poll(g), stay }
  }
  // `step` for the model-based test, weighted by repeating actions: otherwise
  // a subgroup closed before its objects arrive leaves most random traces
  // stuttering.
  action traceStep = {
    nondet i = ids.oneOf()
    nondet g = Set(0, 1).oneOf()
    any {
      insert, insert, insert, insert, refill(i), refill(i),
      expire(i), expire(i), expire(i), removeObject(i), removeObject(i), removeObject(i),
      finish, reset, reopen, reopen, poll(g), poll(g), poll(g), poll(g), stay,
    }
  }

  val generationsIsolated = not(st.leaked) and
    (st.gen == 1 implies st.readers.get(0).result != Finished)
  val noSilentFinish = st.unread.forall(pair => st.readers.get(pair._1).result != Finished)
  val safety = generationsIsolated and noSilentFinish

  run expiryTest = init.then(insert).then(expire(0)).then(close(Fin)).then(poll(0))
    .expect(st.readers.get(0).result == Evicted)
    .then(poll(0)).expect(st.readers.get(0).result == Finished and safety)

  run reopenTest = init.then(insert).then(close(Reset)).then(reopen).then(insert)
    .then(expire(0)).then(removeObject(0)).then(close(Fin)).then(poll(0))
    .expect(st.readers.get(0).result == Evicted)
    .then(poll(0)).expect(st.readers.get(0).result == Aborted)
    .then(poll(1)).expect(st.readers.get(1).result == Object and safety)

  run silentFinishTest = init.then(insert).then(insert)
    .then(expire(0)).then(removeObject(0)).then(expire(1)).then(removeObject(1))
    .then(refill(1)).then(close(Fin)).then(poll(0))
    .expect(st.readers.get(0) == { cursor: 1, result: Evicted } and safety)
    .then(poll(0)).expect(st.readers.get(0) == { cursor: 2, result: Object } and safety)
    .then(poll(0)).expect(st.readers.get(0).result == Finished and safety)
}
