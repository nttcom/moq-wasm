// A model of the `OriginState.fetches` entry of `OriginalPublisher`
// (crates/moqt/src/modules/moqt/domains/original_publisher.rs `serve_fetch`,
// `cancel_fetch`; `serve_fill` also starts the task) and its `FetchServeTask`
// (crates/moqt/src/modules/moqt/domains/original_publisher/fetch_serve_task.rs).
//
// One action is one state-lock hold (`serveStart`, `serveInsert`, `cancel`,
// `cleanup`) or one stretch of the spawned task between awaits (`sendObject`,
// `respondDone`). The request key's entry is `Absent` or `Serving`; a spawned
// task is `NoTask`, `Responding`, or `Cleanup` (the cleanup lock hold that
// removes the entry). `serve_fetch` holds `state` from spawning the task
// through `fetches.insert`, so `inserting` is the window before insertion while
// the lock is held; `cancel_fetch` removes the entry and drops the task
// (`AbortOnDrop` aborts it); a finished task locks `state` and removes its key.
//
// A key reused by a later FETCH replaces the `fetches` entry and drops the old
// task (`AbortOnDrop` aborts it); the model folds that into `serveStart`, which
// overwrites the previous task and entry state rather than keeping two tasks
// per key (with `CANCEL_ABORTS_TASK` off it still assumes the replacement drops
// the old task).
//
// Limits: ranges, cache contents, batch objects/sent payloads, fetch stream
// failures and errors after `ok` are abstracted to `sendObject` / `respondDone`;
// aborting a task during a non-yielding stretch takes effect at its next await.
//
// Switches:
// - SERVE_HOLDS_LOCK: `serve_fetch` keeps the state lock across spawning and
//   inserting the task (true in the code). Off, cleanup can run before insert.
// - CANCEL_ABORTS_TASK: removing the map entry on FETCH_CANCEL drops the
//   `FetchServeTask`, whose `AbortOnDrop` aborts the response task (true in the
//   code). Off, the task keeps running after its entry is removed.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck fetch_serve_task.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=fetch_serve_task_tests fetch_serve_task.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=fetch_serve_task_current --invariant=safety --max-samples=10000 --seed=1 fetch_serve_task.qnt
//   ./check.sh fetch_serve_task.qnt
//
// models: crates/moqt/src/modules/moqt/domains/original_publisher/fetch_serve_task.rs
module fetch_serve_task {
  const SERVE_HOLDS_LOCK: bool
  const CANCEL_ABORTS_TASK: bool

  pure val KEYS = Set(0, 1, 2, 3)
  pure val MAX_SENT = 1

  type EntryState = Absent | Serving
  type TaskState = NoTask | Responding | Cleanup
  type LockState = Free | ServeLock(int)

  type State = {
    entries: int -> EntryState,
    tasks: int -> TaskState,
    inserting: int -> bool,
    lock: LockState,
    sent: int -> int,
    sentAtCancel: int -> int,
  }

  var s: State

  action init = s' = {
    entries: KEYS.mapBy(_ => Absent),
    tasks: KEYS.mapBy(_ => NoTask),
    inserting: KEYS.mapBy(_ => false),
    lock: Free,
    sent: KEYS.mapBy(_ => 0),
    sentAtCancel: KEYS.mapBy(_ => -1),
  }

  // `serve_fetch`: under the state lock, spawn `FetchServeTask` for key `k`.
  // A key still holding an old task or entry is replaced: the old task is
  // overwritten (dropped and aborted by `fetches.insert`).
  action serveStart(k) = all {
    KEYS.contains(k),
    s.lock == Free,
    not(KEYS.exists(j => s.inserting.get(j))),
    s' = {
      ...s,
      tasks: s.tasks.set(k, Responding),
      inserting: s.inserting.set(k, true),
      sent: s.sent.set(k, 0),
      sentAtCancel: s.sentAtCancel.set(k, -1),
      lock: if (SERVE_HOLDS_LOCK) ServeLock(k) else Free,
    },
  }

  // `serve_fetch`: insert the task into `fetches` and release the lock.
  action serveInsert(k) = all {
    KEYS.contains(k),
    s.inserting.get(k),
    not(SERVE_HOLDS_LOCK) or s.lock == ServeLock(k),
    s' = {
      ...s,
      entries: s.entries.set(k, Serving),
      inserting: s.inserting.set(k, false),
      lock: if (SERVE_HOLDS_LOCK) Free else s.lock,
    },
  }

  // `respond`: write one object on the fetch response stream.
  action sendObject(k) = all {
    KEYS.contains(k),
    s.tasks.get(k) == Responding,
    s.sent.get(k) < MAX_SENT,
    s' = { ...s, sent: s.sent.set(k, s.sent.get(k) + 1) },
  }

  // `respond` returns (Ok or Err, which is logged); the task cleans up next.
  action respondDone(k) = all {
    KEYS.contains(k),
    s.tasks.get(k) == Responding,
    s' = { ...s, tasks: s.tasks.set(k, Cleanup) },
  }

  // `FetchServeTask` end: lock `state` and `fetches.remove(&request_key)`.
  action cleanup(k) = all {
    KEYS.contains(k),
    s.tasks.get(k) == Cleanup,
    s.lock == Free,
    s' = {
      ...s,
      entries: s.entries.set(k, Absent),
      tasks: s.tasks.set(k, NoTask),
    },
  }

  // `cancel_fetch`: remove the entry and drop the task (aborting it).
  action cancel(k) = all {
    KEYS.contains(k),
    s.lock == Free,
    s.entries.get(k) == Serving,
    s' = {
      ...s,
      entries: s.entries.set(k, Absent),
      tasks: if (CANCEL_ABORTS_TASK) s.tasks.set(k, NoTask) else s.tasks,
      sentAtCancel: s.sentAtCancel.set(k, s.sent.get(k)),
    },
  }

  action step = {
    nondet k = KEYS.oneOf()
    any {
      serveStart(k),
      serveInsert(k),
      sendObject(k),
      respondDone(k),
      cleanup(k),
      cancel(k),
    }
  }

  // No object goes out for a key after FETCH_CANCEL removed its entry.
  val noObjectAfterCancel: bool =
    KEYS.forall(k =>
      s.sentAtCancel.get(k) < 0 or s.sent.get(k) == s.sentAtCancel.get(k))

  // A present entry always belongs to a task that has not finished.
  val entryRequiresTask: bool =
    KEYS.forall(k =>
      s.entries.get(k) != Serving or s.tasks.get(k) != NoTask)

  // A task runs only for an inserted entry, unless it is still in the spawn
  // window that holds the state lock before insertion.
  val activeTaskHasEntryOrInserting: bool =
    KEYS.forall(k =>
      s.tasks.get(k) == NoTask or
        s.entries.get(k) == Serving or s.inserting.get(k))

  val sentBound: bool =
    KEYS.forall(k => s.sent.get(k) >= 0 and s.sent.get(k) <= MAX_SENT)

  val safety: bool = and {
    noObjectAfterCancel,
    entryRequiresTask,
    activeTaskHasEntryOrInserting,
    sentBound,
  }
}

// expect: ok
module fetch_serve_task_current {
  import fetch_serve_task(
    SERVE_HOLDS_LOCK = true,
    CANCEL_ABORTS_TASK = true,
  ).*
}

// expect: violation
// Negative control: `serve_fetch` spawns the task without holding the state
// lock across insertion, so the task can finish and run cleanup before its
// entry is inserted, leaving a Serving entry whose task is already gone.
module fetch_serve_task_without_serve_lock {
  import fetch_serve_task(
    SERVE_HOLDS_LOCK = false,
    CANCEL_ABORTS_TASK = true,
  ).*
}

// expect: violation
// Negative control: dropping the removed `FetchServeTask` does not abort the
// response task, which keeps sending objects after FETCH_CANCEL removed its
// entry.
module fetch_serve_task_without_cancel_aborts_task {
  import fetch_serve_task(
    SERVE_HOLDS_LOCK = true,
    CANCEL_ABORTS_TASK = false,
  ).*
}

module fetch_serve_task_tests {
  import fetch_serve_task(
    SERVE_HOLDS_LOCK = true,
    CANCEL_ABORTS_TASK = true,
  ).*

  run serveRespondAndCleanupTest = init
    .then(serveStart(0))
    .expect(s.lock == ServeLock(0) and s.tasks.get(0) == Responding and
            s.inserting.get(0) and s.entries.get(0) == Absent and safety)
    .then(serveInsert(0))
    .expect(s.lock == Free and s.entries.get(0) == Serving and
            not(s.inserting.get(0)) and safety)
    .then(sendObject(0))
    .expect(s.sent.get(0) == 1 and safety)
    .then(respondDone(0))
    .expect(s.tasks.get(0) == Cleanup and s.entries.get(0) == Serving and safety)
    .then(cleanup(0))
    .expect(s.entries.get(0) == Absent and s.tasks.get(0) == NoTask and safety)

  // The task finishes while `serve_fetch` still holds the lock and inserts;
  // cleanup waits for the lock, then removes the inserted entry.
  run respondBeforeInsertStillCleansTest = init
    .then(serveStart(0))
    .then(respondDone(0))
    .expect(s.lock == ServeLock(0) and s.tasks.get(0) == Cleanup and
            s.inserting.get(0) and s.entries.get(0) == Absent and safety)
    .then(serveInsert(0))
    .expect(s.lock == Free and s.entries.get(0) == Serving and
            s.tasks.get(0) == Cleanup and safety)
    .then(cleanup(0))
    .expect(s.entries.get(0) == Absent and s.tasks.get(0) == NoTask and safety)

  run cancelDuringResponseTest = init
    .then(serveStart(1))
    .then(serveInsert(1))
    .then(sendObject(1))
    .then(cancel(1))
    .expect(s.entries.get(1) == Absent and s.tasks.get(1) == NoTask and safety)

  run cancelAfterResponseTest = init
    .then(serveStart(2))
    .then(serveInsert(2))
    .then(respondDone(2))
    .then(cancel(2))
    .expect(s.entries.get(2) == Absent and s.tasks.get(2) == NoTask and safety)

  // A later FETCH reusing the key replaces the old task under the lock.
  run reusedKeyReplacesTaskTest = init
    .then(serveStart(1))
    .then(serveInsert(1))
    .then(sendObject(1))
    .then(serveStart(1))
    .expect(s.entries.get(1) == Serving and s.tasks.get(1) == Responding and
            s.inserting.get(1) and s.sent.get(1) == 0 and safety)
    .then(serveInsert(1))
    .then(sendObject(1))
    .expect(s.sent.get(1) == 1 and safety)

  run twoKeysAreIndependentTest = init
    .then(serveStart(0))
    .then(serveInsert(0))
    .then(sendObject(0))
    .then(respondDone(0))
    .then(serveStart(1))
    .then(serveInsert(1))
    .then(cleanup(0))
    .expect(s.entries.get(0) == Absent and s.entries.get(1) == Serving and
            s.tasks.get(1) == Responding and safety)
    .then(cancel(1))
    .expect(s.entries.get(1) == Absent and s.tasks.get(1) == NoTask and safety)
}
