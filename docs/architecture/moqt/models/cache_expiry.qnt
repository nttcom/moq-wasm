// A model of `CacheExpiryTask`
// (crates/moqt/src/modules/moqt/domains/original_publisher/cache_expiry_task.rs)
// and the `ObjectCache` expiry calls it makes
// (crates/moqt/src/modules/moqt/domains/original_publisher/object_cache.rs).
//
// One action is one lock hold of `store` (`write`), `ObjectCache::resolve`
// (`fetch`) or the task's wake (`taskEvict`), or one tick of the clock. Time
// is integer ticks; retention is 2 ticks; `nextId` bounds writes to ids 0..3.
// `ObjectCache::insert` clears old entries for `NewestOnly`; for `For` it
// evicts before appending, and `next_expiry` is the front's `cached_at +
// retention` (or none). `CacheExpiryTask` sleeps until its armed deadline,
// evicts at `now`, and either re-arms at the next expiry or clears
// `cache_expiry` and exits. The spawned task is represented by the
// `cache_expiry` field's value: `NoTask` is `None`, `Armed(d)` is `Some` and
// sleeping/woken at d, and `Exited(d)` models an uncleared dead task.
//
// Switches:
// - ARM_ON_STORE: `store` starts the task when `cache_expiry` is `None` and
//   `next_expiry` is `Some` (true in the code). Off, no task is ever armed.
// - CLEAR_WHEN_DONE: the task clears `cache_expiry` before returning when no
//   expiry remains (true in the code). Off, the field keeps a dead task, so a
//   later write sees `Some` and never arms a task again.
// - KEEP_TASK_FOR_NEXT: after evicting at a wake, the task loops at the next
//   expiry instead of exiting (true in the code). Off, remaining entries are
//   left with no task.
// - EVICT_BEFORE_SERVE: `resolve` evicts expired entries before choosing what
//   to serve (true in the code). Off, an expired entry can be served.
//
// Limits: only one track; writes are bounded to four objects and time to
// MAX_TIME; a wake is one action when `now >= deadline` (no separate token
// between sleep and lock acquisition); `Retention::NewestOnly` is modeled by
// the separate instance `cache_expiry_newest_only`.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck cache_expiry.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=cache_expiry_tests cache_expiry.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=cache_expiry_current --invariant=safety --max-samples=10000 --seed=1 cache_expiry.qnt
//   ./check.sh cache_expiry.qnt
//
// models: crates/moqt/src/modules/moqt/domains/original_publisher/cache_expiry_task.rs
// models: crates/moqt/src/modules/moqt/domains/original_publisher/object_cache.rs
module cache_expiry {
  const NEWEST_ONLY: bool
  const ARM_ON_STORE: bool
  const CLEAR_WHEN_DONE: bool
  const KEEP_TASK_FOR_NEXT: bool
  const EVICT_BEFORE_SERVE: bool

  pure val RETENTION = 2
  pure val MAX_TIME = 4
  pure val MAX_WRITES = 4

  type Retention = For | NewestOnly
  type Entry = { id: int, at: int }
  type Expiry = NoExpiry | At(int)
  type Task = NoTask | Armed(int) | Exited(int)

  type State = {
    retention: Retention,
    now: int,
    entries: List[Entry],
    task: Task,
    nextId: int,
    servedExpired: bool,
    lastServed: Set[int],
  }

  var s: State

  pure def expired(e: Entry, now: int): bool =
    now - e.at >= RETENTION

  pure def evictFor(r: Retention, es: List[Entry], now: int): List[Entry] =
    if (r == For) es.select(e => not(expired(e, now))) else es

  pure def nextExpiry(r: Retention, es: List[Entry]): Expiry =
    if (r == For and es.length() > 0) At(es[0].at + RETENTION) else NoExpiry

  pure def taskDue(st: State): bool =
    match st.task {
    | Armed(deadline) => st.now >= deadline
    | _ => false
    }

  pure def idsOf(es: List[Entry]): Set[int] =
    es.indices().fold(Set(), (acc, i) => acc.union(Set(es[i].id)))

  action init = s' = {
    retention: if (NEWEST_ONLY) NewestOnly else For,
    now: 0,
    entries: List(),
    task: NoTask,
    nextId: 0,
    servedExpired: false,
    lastServed: Set(),
  }

  action tick = all {
    s.now < MAX_TIME,
    s' = { ...s, now: s.now + 1 },
  }

  // `OriginTrack::store`: `cache.insert` then arm the task if none.
  action write = all {
    s.nextId < MAX_WRITES,
    val id = s.nextId
    val at = s.now
    val before = if (s.retention == NewestOnly) List() else s.entries
    val inserted = before.append({ id: id, at: at })
    val kept = evictFor(s.retention, inserted, at)
    val expiry = nextExpiry(s.retention, kept)
    val armed =
      if (ARM_ON_STORE and s.task == NoTask)
        match expiry {
        | At(deadline) => Armed(deadline)
        | NoExpiry => s.task
        }
      else s.task
    s' = {
      ...s,
      entries: kept,
      nextId: id + 1,
      task: armed,
    },
  }

  // `ObjectCache::resolve`: evict expired entries, then serve the remainder.
  action fetch = all {
    val before = if (EVICT_BEFORE_SERVE) evictFor(s.retention, s.entries, s.now)
                 else s.entries
    val keptAfter = evictFor(s.retention, s.entries, s.now)
    val expiredServed =
      s.retention == For and
        before.indices().exists(i => expired(before[i], s.now))
    s' = {
      ...s,
      entries: keptAfter,
      servedExpired: s.servedExpired or expiredServed,
      lastServed: idsOf(before),
    },
  }

  // `CacheExpiryTask`: wake at its armed deadline, evict at `now`, and loop
  // at the next expiry or clear `cache_expiry` when none remains.
  action taskEvict = all {
    taskDue(s),
    val kept = evictFor(s.retention, s.entries, s.now)
    val expiry = nextExpiry(s.retention, kept)
    val nextTask = match expiry {
      | At(deadline) =>
          if (KEEP_TASK_FOR_NEXT) Armed(deadline) else NoTask
      | NoExpiry =>
          if (CLEAR_WHEN_DONE)
            NoTask
          else
            match s.task {
            | Armed(deadline) => Exited(deadline)
            | _ => s.task
            }
      }
    s' = { ...s, entries: kept, task: nextTask },
  }

  action step = any {
    tick,
    write,
    fetch,
    taskEvict,
  }

  // A FETCH never serves an object at or past its retention.
  val servesOnlyUnexpired: bool = not(s.servedExpired)

  // While an expiring entry is cached, an expiry task is armed.
  val expiringEntriesHaveArmedTask: bool =
    not(s.retention == For and s.entries.length() > 0) or
      match s.task {
      | Armed(_) => true
      | _ => false
      }

  // An armed task never sleeps past the earliest entry's expiry.
  val deadlineNotAfterEarliest: bool =
    match s.task {
    | Armed(deadline) =>
        s.retention != For or s.entries.length() == 0 or
          deadline <= s.entries[0].at + RETENTION
    | _ => true
    }

  // NewestOnly entries never have expiry state.
  val newestOnlyNeverArmed: bool =
    s.retention != NewestOnly or s.task == NoTask

  // Cached entries are unique, already written, and both lists/bounds are
  // within the model's limits.
  val entriesWellFormed: bool =
    s.entries.length() <= MAX_WRITES and
      s.now <= MAX_TIME and
      s.entries.indices().forall(i =>
        s.entries[i].at <= s.now and
        s.entries.indices().forall(j =>
          i != j implies s.entries[i].id != s.entries[j].id))

  val safety: bool = and {
    servesOnlyUnexpired,
    expiringEntriesHaveArmedTask,
    deadlineNotAfterEarliest,
    newestOnlyNeverArmed,
    entriesWellFormed,
  }
}

// expect: ok
module cache_expiry_current {
  import cache_expiry(
    NEWEST_ONLY = false,
    ARM_ON_STORE = true,
    CLEAR_WHEN_DONE = true,
    KEEP_TASK_FOR_NEXT = true,
    EVICT_BEFORE_SERVE = true,
  ).*
}

// expect: ok
module cache_expiry_newest_only {
  import cache_expiry(
    NEWEST_ONLY = true,
    ARM_ON_STORE = true,
    CLEAR_WHEN_DONE = true,
    KEEP_TASK_FOR_NEXT = true,
    EVICT_BEFORE_SERVE = true,
  ).*
}

// expect: violation
// Negative control: `store` does not start an expiry task, leaving expiring
// entries with no task.
module cache_expiry_without_arm_on_store {
  import cache_expiry(
    NEWEST_ONLY = false,
    ARM_ON_STORE = false,
    CLEAR_WHEN_DONE = true,
    KEEP_TASK_FOR_NEXT = true,
    EVICT_BEFORE_SERVE = true,
  ).*
}

// expect: violation
// Negative control: the task returns without clearing `cache_expiry`, so a
// later write sees the dead field marked `Some` and never arms a task again.
module cache_expiry_without_clear_when_done {
  import cache_expiry(
    NEWEST_ONLY = false,
    ARM_ON_STORE = true,
    CLEAR_WHEN_DONE = false,
    KEEP_TASK_FOR_NEXT = true,
    EVICT_BEFORE_SERVE = true,
  ).*
}

// expect: violation
// Negative control: the task exits after one eviction instead of re-arming at
// the next entry's expiry, leaving later entries without a task.
module cache_expiry_without_keep_task_for_next {
  import cache_expiry(
    NEWEST_ONLY = false,
    ARM_ON_STORE = true,
    CLEAR_WHEN_DONE = true,
    KEEP_TASK_FOR_NEXT = false,
    EVICT_BEFORE_SERVE = true,
  ).*
}

// expect: violation
// Negative control: `resolve` selects objects before evicting expired ones,
// and serves an expired object.
module cache_expiry_without_evict_before_serve {
  import cache_expiry(
    NEWEST_ONLY = false,
    ARM_ON_STORE = true,
    CLEAR_WHEN_DONE = true,
    KEEP_TASK_FOR_NEXT = true,
    EVICT_BEFORE_SERVE = false,
  ).*
}

module cache_expiry_tests {
  import cache_expiry(
    NEWEST_ONLY = false,
    ARM_ON_STORE = true,
    CLEAR_WHEN_DONE = true,
    KEEP_TASK_FOR_NEXT = true,
    EVICT_BEFORE_SERVE = true,
  ).*

  run writeArmsAndEvictsAtExpiryTest = init
    .expect(s.entries == List() and s.task == NoTask and safety)
    .then(write)
    .expect(s.entries.length() == 1 and s.task == Armed(2) and s.nextId == 1 and safety)
    .then(tick)
    .then(tick)
    .expect(s.now == 2 and safety)
    .then(taskEvict)
    .expect(s.entries == List() and s.task == NoTask and safety)

  run evictRearmsForLaterEntryTest = init
    .then(write)
    .then(tick)
    .then(write)
    .expect(s.entries.length() == 2 and s.task == Armed(2) and safety)
    .then(tick)
    .then(taskEvict)
    .expect(s.entries == List({ id: 1, at: 1 }) and s.task == Armed(3) and safety)
    .then(tick)
    .then(taskEvict)
    .expect(s.entries == List() and s.task == NoTask and safety)

  run fetchEvictsExpiredBeforeServingTest = init
    .then(write)
    .then(tick)
    .then(tick)
    .expect(s.now == 2 and safety)
    .then(fetch)
    .expect(s.lastServed == Set() and not(s.servedExpired) and
            s.entries == List() and s.task == Armed(2) and safety)
    .then(taskEvict)
    .expect(s.task == NoTask and s.entries == List() and safety)
}

module cache_expiry_newest_only_tests {
  import cache_expiry(
    NEWEST_ONLY = true,
    ARM_ON_STORE = true,
    CLEAR_WHEN_DONE = true,
    KEEP_TASK_FOR_NEXT = true,
    EVICT_BEFORE_SERVE = true,
  ).*

  run newestOnlyKeepsNewestWithoutTaskTest = init
    .then(write)
    .expect(s.retention == NewestOnly and s.task == NoTask and
            s.entries.length() == 1 and safety)
    .then(tick)
    .then(tick)
    .then(tick)
    .then(fetch)
    .expect(s.lastServed == Set(0) and not(s.servedExpired) and safety)
    .then(write)
    .expect(s.entries == List({ id: 1, at: 3 }) and s.task == NoTask and safety)
}
