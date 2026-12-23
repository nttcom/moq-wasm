// A model of the client session event loop in `Routes`
// (crates/moqt/src/modules/client/routes.rs) and `EventLoopTask`
// (crates/moqt/src/modules/client/event_loop_task.rs).
//
// One action is one stretch of `Routes::route` between awaits, or one
// synchronous table/cleanup operation:
// - `receive(e)`: `session.receive_event().await` returns event `e`.
//   `pass_handlers` snapshots the current handler list before the first
//   await, so later adds/removes do not affect the event in flight.
// - `callHandler(consume, serves)`: one custom `EventHandler::handle(event).await`
//   call, in `add_handler` order. Returning `None` (`consume`) stops dispatch;
//   returning `Some(event)` passes it to the next handler. `serves` marks a
//   consuming handler that accepted a SUBSCRIBE through the origin
//   (`accept_subscribe`), so `Routes` still calls `notify_subscribed` after
//   the handler returns.
// - `originStep`: `OriginalPublisher::handle` answers a registered
//   `SUBSCRIBE` (`None`, then `Routes` calls `notify_subscribed`) and returns
//   every other event, including an unregistered SUBSCRIBE, for the next
//   stages.
// - `watchersStep`: `NamespaceWatchers::handle` consumes
//   PUBLISH_NAMESPACE / PUBLISH_NAMESPACE_DONE (notifying watchers) and
//   returns every other event.
// - `answerStep`: `Routes::answer` acknowledges SUBSCRIBE_NAMESPACE, rejects
//   an unknown SUBSCRIBE with TRACK_DOES_NOT_EXIST and PUBLISH with
//   UNINTERESTED, logs other events, and returns false on Disconnected /
//   ProtocolViolation, ending the loop.
// - `abortTask`: `EventLoopTask::stop` aborts the route task without running
//   `Routes::end` (`Session::close` then calls `end`).
// - `closeSession`: `Session::close` / `close_with_error` calls
//   `event_loop.stop()`, then `routes.end()`, then closes the session.
// - `dropSession`: dropping the client `Session` runs `EventLoopTask`'s
//   `Drop`, which aborts the route task and calls `Routes::end`
//   (`DROP_RUNS_END` off models the old drop without `end`).
// - `applyEnd` (`Routes::end`): closes namespace watchers, clears handlers,
//   closes and drains subscriber watchers, and signals `ended`.
// - `watchTrack`, `dropWriter`, `nextSubscriber`: the subscriber watcher
//   (`TrackWriter`'s semaphore) lifecycle and `next_subscriber` result.
//   Permits are collapsed to a pending-wake boolean.
// - `watchNamespaces`: `Session::watch_namespaces` registers a namespace
//   watcher; after `Routes::end` it is born closed and left unregistered, so
//   no open watcher is created.
// - `addHandler`, `removeHandler`: handler table changes. `watch_tracks` also
//   registers through `add_handler` (track_watch.rs:46);
//   `noHandlersAfterEnd` stands in for `TrackWatch::next`.
// - `registerTrack`, `endTrack`: published-track changes. `publish_track`
//   after `Routes::end` still calls `origin.ensure_track` in the code, which
//   no caller can observe, so `registerTrack` has no end guard.
//
// The model starts with one registered custom handler `h1`, a live
// published track, one `TrackWriter` subscriber watcher and one open
// namespace watcher. Multiple namespace watchers are not modeled;
// Disconnected stands for Disconnected and ProtocolViolation. In Rust
// `Connection::close_with_error(ProtocolViolation)` sends ProtocolViolation
// and the transport close watcher then sends Disconnected
// (disconnect_watch_task.rs, migration_task.rs::finish); `Routes` stops at
// ProtocolViolation and never reads the trailing Disconnected. One client
// `Session` is modeled. `Routes::route`'s `receive_event` Err branch is not
// reachable while the route task holds the session (its `SessionContext`
// keeps the sender alive), so a handler that consumes a real Disconnected
// leaves the loop waiting with no further events until `Session::close`
// aborts it. (A consumed ProtocolViolation is different in Rust: the route
// would read the trailing Disconnected and break; the model does not
// distinguish the two.)
//
// Registrations after `Routes::end` are closed or dropped at once
// (`Routes::add_handler`, `Routes::watch_subscribers`, and the sticky closed
// flag in `NamespaceWatchers`), and dropping the client `Session` runs
// `Routes::end`. `CLOSE_REGISTRATIONS_AFTER_END` and `DROP_RUNS_END` model
// those fixes (both true in the code the model follows).
//
// Switches:
// - `HANDLER_ADD_ORDER`: handlers run in `add_handler` order (true in the
//   code). Off, the snapshot is run in reverse.
// - `CONSUME_STOPS`: returning `None` stops dispatch (true in the code).
//   Off, the event still reaches the later stages.
// - `WATCHERS_CONSUME`: `NamespaceWatchers::handle` consumes and notifies
//   namespace announcements (true in the code). Off, it passes them to
//   `Routes::answer` without notifying.
// - `NOTIFY_SUBSCRIBED`: a SUBSCRIBE the origin accepted wakes the track's
//   subscriber watcher (true in the code), whether the origin was reached
//   directly or through a handler. Off, it does not.
// - `END_CLOSES_WATCHERS`, `END_CLEARS_HANDLERS`, `END_CLOSES_SUBSCRIBERS`,
//   `END_SIGNALS_ENDED`: the four effects of `Routes::end` (all true in the
//   code).
// - `CLOSE_REGISTRATIONS_AFTER_END`: a registration after `Routes::end` is
//   closed or ignored at once (true in the code). Off, it stays open.
// - `DROP_RUNS_END`: dropping the client `Session` runs `Routes::end` (true
//   in the code). Off, the task aborts without ending routes.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck client_routes.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=client_routes_current client_routes.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=client_routes_current --invariant=safety --max-samples=10000 --max-steps=20 --seed=1 client_routes.qnt
//   ./check.sh client_routes.qnt
//
module client_routes {
  const HANDLER_ADD_ORDER: bool
  const CONSUME_STOPS: bool
  const WATCHERS_CONSUME: bool
  const NOTIFY_SUBSCRIBED: bool
  const END_CLOSES_WATCHERS: bool
  const END_CLEARS_HANDLERS: bool
  const END_CLOSES_SUBSCRIBERS: bool
  const END_SIGNALS_ENDED: bool
  const CLOSE_REGISTRATIONS_AFTER_END: bool
  const DROP_RUNS_END: bool

  pure val HANDLERS = Set("h1", "h2")

  type Event =
    | Subscribe
    | Publish
    | SubscribeNamespace
    | NamespaceAnnounce(bool) // PublishNamespace (true) / PublishNamespaceDone (false)
    | Other
    | Disconnected

  type Stage =
    | Waiting   // blocked in `session.receive_event().await`
    | AtHandlers
    | AtOrigin
    | AtWatchers
    | AtAnswer
    | Finished  // `Routes::route` returned and ran `Routes::end`
    | Aborted   // `EventLoopTask` aborted; `Routes::end` may not have run

  type Answer = AckSubscribeNamespace | RejectTrackDoesNotExist | RejectUninterested

  type Outcome =
    | ConsumedBy(str)
    | ServedSubscribe({ writer: bool })
    | WatchNotified(bool)
    | Answered(Answer)
    | Ignored
    | Broke

  type Consumed = NotConsumed | ConsumedAt(str)

  type Last =
    | NoEvent
    | Done({
        event: Event,
        snapshot: List[str],
        called: List[str],
        consumedAt: Consumed,
        outcome: Outcome,
      })

  type NextResult = NoNextCall | NextTrue | NextFalse

  type State = {
    handlers: List[str],
    originTracks: bool,
    writer: bool,
    subscriberClosed: bool,
    wakePending: bool,
    watchersOpen: bool,
    endedSignal: bool,
    routesEnded: bool,
    sessionEnded: bool,
    sessionDropped: bool,
    wakeOwed: bool,
    badNext: bool,
    stage: Stage,
    current: Event,
    snapshot: List[str],
    remaining: List[str],
    called: List[str],
    consumedAt: Consumed,
    last: Last,
    nextResult: NextResult,
  }

  var s: State

  action init = s' = {
    handlers: List("h1"),
    originTracks: true,
    writer: true,
    subscriberClosed: false,
    wakePending: false,
    watchersOpen: true,
    endedSignal: false,
    routesEnded: false,
    sessionEnded: false,
    sessionDropped: false,
    wakeOwed: false,
    badNext: false,
    stage: Waiting,
    current: Other,
    snapshot: List(),
    remaining: List(),
    called: List(),
    consumedAt: NotConsumed,
    last: NoEvent,
    nextResult: NoNextCall,
  }

  pure def inList(xs: List[str], x: str): bool =
    xs.indices().exists(i => xs[i] == x)

  pure def announceActive(e: Event): bool = match e {
    | NamespaceAnnounce(active) => active
    | _ => false
  }

  pure def isNamespaceAnnounce(e: Event): bool = match e {
    | NamespaceAnnounce(_) => true
    | _ => false
  }

  pure def isDisconnected(e: Event): bool = match e {
    | Disconnected => true
    | _ => false
  }

  pure def clearDispatch(st: State): State = {
    ...st,
    current: Other,
    snapshot: List(),
    remaining: List(),
    called: List(),
    consumedAt: NotConsumed,
  }

  pure def completed(st: State, outcome: Outcome): State = {
    ...st,
    stage: Waiting,
    current: Other,
    snapshot: List(),
    remaining: List(),
    called: List(),
    consumedAt: NotConsumed,
    last: Done({
      event: st.current,
      snapshot: st.snapshot,
      called: st.called,
      consumedAt: st.consumedAt,
      outcome: outcome,
    }),
  }

  // `Routes::end`.
  pure def applyEnd(st: State): State = {
    ...st,
    routesEnded: true,
    handlers: if (END_CLEARS_HANDLERS) List() else st.handlers,
    watchersOpen: if (END_CLOSES_WATCHERS) false else st.watchersOpen,
    subscriberClosed: if (END_CLOSES_SUBSCRIBERS and st.writer) true else st.subscriberClosed,
    wakePending: if (END_CLOSES_SUBSCRIBERS) false else st.wakePending,
    wakeOwed: if (END_CLOSES_SUBSCRIBERS) false else st.wakeOwed,
    endedSignal: if (END_SIGNALS_ENDED) true else st.endedSignal,
  }

  pure def routeEnds(st: State, outcome: Outcome): State = {
    val done = completed(st, outcome)
    { ...applyEnd(done), stage: Finished, sessionEnded: true }
  }

  action receive(e: Event): bool = all {
    s.stage == Waiting,
    not(s.sessionEnded),
    s' = {
      ...s,
      current: e,
      snapshot: s.handlers,
      remaining: s.handlers,
      called: List(),
      consumedAt: NotConsumed,
      sessionEnded: s.sessionEnded or isDisconnected(e),
      stage: if (s.handlers.length() == 0) AtOrigin else AtHandlers,
    },
  }

  // One `EventHandler::handle(event).await`, taking the next handler from
  // the snapshot in add order (or its end when the order switch is off).
  action callHandler(consume: bool, serves: bool): bool = {
    val chosen =
      if (HANDLER_ADD_ORDER) s.remaining.head()
      else s.remaining[s.remaining.length() - 1]
    val rest =
      if (HANDLER_ADD_ORDER) s.remaining.tail()
      else s.remaining.slice(0, s.remaining.length() - 1)
    val nextCalled = s.called.append(chosen)
    val nextConsumed =
      if (consume and s.consumedAt == NotConsumed) ConsumedAt(chosen)
      else s.consumedAt
    val after = { ...s, remaining: rest, called: nextCalled, consumedAt: nextConsumed }
    val nextStage = if (rest.length() == 0) AtOrigin else AtHandlers
    val servedInHandler =
      consume and serves and CONSUME_STOPS and s.current == Subscribe and s.originTracks
    val woke = servedInHandler and s.writer and NOTIFY_SUBSCRIBED
    val owesWake = servedInHandler and s.writer and not(s.subscriberClosed)
    all {
      s.stage == AtHandlers,
      s.remaining.length() > 0,
      if (consume and CONSUME_STOPS)
        if (servedInHandler)
          s' = {
            ...completed(after, ConsumedBy(chosen)),
            wakePending: s.wakePending or woke,
            wakeOwed: s.wakeOwed or owesWake,
          }
        else
          s' = completed(after, ConsumedBy(chosen))
      else
        s' = { ...after, stage: nextStage },
    }
  }

  // `OriginalPublisher::handle`.
  action originStep = {
    val serves = s.current == Subscribe and s.originTracks
    val woke = s.writer and NOTIFY_SUBSCRIBED
    all {
      s.stage == AtOrigin,
      if (serves)
        s' = {
          ...completed(s, ServedSubscribe({ writer: s.writer })),
          wakePending: s.wakePending or woke,
          wakeOwed: s.wakeOwed or (s.writer and not(s.subscriberClosed)),
        }
      else
        s' = { ...s, stage: AtWatchers },
    }
  }

  // `NamespaceWatchers::handle`.
  action watchersStep = all {
    s.stage == AtWatchers,
    if (isNamespaceAnnounce(s.current) and WATCHERS_CONSUME)
      s' = completed(s, WatchNotified(announceActive(s.current)))
    else
      s' = { ...s, stage: AtAnswer },
  }

  // `Routes::answer`.
  action answerStep = all {
    s.stage == AtAnswer,
    if (isDisconnected(s.current))
      s' = routeEnds(s, Broke)
    else
      s' = match s.current {
      | SubscribeNamespace => completed(s, Answered(AckSubscribeNamespace))
      | Subscribe => completed(s, Answered(RejectTrackDoesNotExist))
      | Publish => completed(s, Answered(RejectUninterested))
      | _ => completed(s, Ignored)
      }
  }

  // `EventLoopTask::stop` or `Drop` aborts the route future.
  action abortTask = all {
    s.stage != Finished,
    s.stage != Aborted,
    s' = { ...clearDispatch(s), stage: Aborted },
  }

  // `Session::close` / `close_with_error`: stop, then `routes.end()`.
  action closeSession = all {
    not(s.sessionDropped),
    s' = {
      ...applyEnd(clearDispatch(s)),
      stage: if (s.stage == Finished) Finished else Aborted,
      sessionEnded: true,
    },
  }

  // Dropping the client `Session`: `EventLoopTask`'s `Drop` aborts the route
  // task and `Routes::end` is not called unless `DROP_RUNS_END`.
  action dropSession = all {
    not(s.sessionDropped),
    s.stage != Finished,
    if (DROP_RUNS_END)
      s' = {
        ...applyEnd(clearDispatch(s)),
        stage: Aborted,
        sessionEnded: true,
        sessionDropped: true,
      }
    else
      s' = {
        ...clearDispatch(s),
        stage: Aborted,
        sessionEnded: true,
        sessionDropped: true,
      },
  }

  // `Session::watch_namespaces` registers a namespace watcher.
  action watchNamespaces = all {
    not(s.watchersOpen),
    not(s.sessionDropped),
    not(s.routesEnded and CLOSE_REGISTRATIONS_AFTER_END),
    s' = { ...s, watchersOpen: true },
  }

  // A `TrackWriter` registers its subscriber semaphore.
  action watchTrack = all {
    not(s.writer),
    not(s.sessionDropped),
    s' = {
      ...s,
      writer: true,
      subscriberClosed: s.routesEnded and CLOSE_REGISTRATIONS_AFTER_END,
      wakePending: false,
      wakeOwed: false,
    },
  }

  // `TrackWriter::drop` unwatches its semaphore.
  action dropWriter = all {
    s.writer,
    s' = {
      ...s,
      writer: false,
      subscriberClosed: false,
      wakePending: false,
      wakeOwed: false,
    },
  }

  // `TrackWriter::next_subscriber`: returns false once closed, true on a
  // pending wake, and otherwise waits (no transition).
  action nextSubscriber = all {
    s.writer,
    s.subscriberClosed or s.wakePending,
    val result = if (s.subscriberClosed) NextFalse else NextTrue
    s' = {
      ...s,
      nextResult: result,
      wakePending: false,
      wakeOwed: false,
      badNext: s.badNext or
        (result == NextTrue and (s.routesEnded or s.subscriberClosed)) or
        (s.wakeOwed and not(s.subscriberClosed) and result != NextTrue),
    },
  }

  action registerTrack = all {
    not(s.originTracks),
    not(s.sessionDropped),
    s' = { ...s, originTracks: true },
  }

  action endTrack = all {
    s.originTracks,
    not(s.routesEnded),
    s.stage != Finished,
    s.stage != Aborted,
    s' = { ...s, originTracks: false },
  }

  action addHandler(h: str): bool = all {
    HANDLERS.contains(h),
    not(inList(s.handlers, h)),
    not(s.sessionDropped),
    not(s.routesEnded and CLOSE_REGISTRATIONS_AFTER_END),
    s' = { ...s, handlers: s.handlers.append(h) },
  }

  action removeHandler(h: str): bool = all {
    HANDLERS.contains(h),
    inList(s.handlers, h),
    s' = { ...s, handlers: s.handlers.select(x => x != h) },
  }

  action step = {
    nondet h = HANDLERS.oneOf()
    nondet consume = Set(true, false).oneOf()
    nondet serves = Set(true, false).oneOf()
    any {
      receive(Subscribe),
      receive(Publish),
      receive(SubscribeNamespace),
      receive(NamespaceAnnounce(true)),
      receive(NamespaceAnnounce(false)),
      receive(Other),
      receive(Disconnected),
      callHandler(consume, serves),
      originStep,
      watchersStep,
      answerStep,
      abortTask,
      closeSession,
      dropSession,
      watchNamespaces,
      watchTrack,
      dropWriter,
      nextSubscriber,
      registerTrack,
      endTrack,
      addHandler(h),
      removeHandler(h),
    }
  }

  // `step` for the model-based test: terminal actions and writer churn end a
  // trace or loop after the route ends, so they have low weight; event
  // handling (handlers, origin, watchers, answer) is repeated to reach the
  // deep stages. A served SUBSCRIBE is not repeated while a wake is pending
  // because the model collapses subscriber permits to one flag.
  action traceStep = {
    nondet h = HANDLERS.oneOf()
    nondet consume = Set(true, false).oneOf()
    nondet serves = Set(true, false).oneOf()
    any {
      all { not(s.writer and s.wakePending), receive(Subscribe) },
      all { not(s.writer and s.wakePending), receive(Subscribe) },
      all { not(s.writer and s.wakePending), receive(Subscribe) },
      all { not(s.writer and s.wakePending), receive(Subscribe) },
      receive(Publish), receive(Publish), receive(Publish), receive(Publish),
      receive(SubscribeNamespace), receive(SubscribeNamespace),
      receive(SubscribeNamespace), receive(SubscribeNamespace),
      receive(NamespaceAnnounce(true)), receive(NamespaceAnnounce(true)),
      receive(NamespaceAnnounce(true)), receive(NamespaceAnnounce(true)),
      receive(NamespaceAnnounce(false)), receive(NamespaceAnnounce(false)),
      receive(NamespaceAnnounce(false)),
      receive(Other), receive(Other), receive(Other),
      receive(Disconnected),
      callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves),
      callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves),
      callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves),
      callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves),
      callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves),
      callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves),
      callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves),
      callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves),
      callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves), callHandler(consume, serves),
      originStep, originStep, originStep, originStep, originStep, originStep, originStep,
      originStep, originStep, originStep, originStep, originStep, originStep, originStep,
      originStep, originStep, originStep, originStep, originStep, originStep, originStep,
      originStep, originStep, originStep, originStep, originStep, originStep, originStep,
      originStep, originStep, originStep, originStep,
      watchersStep, watchersStep, watchersStep, watchersStep, watchersStep, watchersStep,
      watchersStep, watchersStep, watchersStep, watchersStep, watchersStep, watchersStep,
      watchersStep, watchersStep, watchersStep, watchersStep, watchersStep, watchersStep,
      watchersStep, watchersStep, watchersStep, watchersStep, watchersStep, watchersStep,
      watchersStep, watchersStep, watchersStep, watchersStep, watchersStep, watchersStep,
      watchersStep, watchersStep,
      answerStep, answerStep, answerStep, answerStep, answerStep, answerStep, answerStep,
      answerStep, answerStep, answerStep, answerStep, answerStep, answerStep, answerStep,
      answerStep, answerStep, answerStep, answerStep, answerStep, answerStep, answerStep,
      answerStep, answerStep, answerStep, answerStep, answerStep, answerStep, answerStep,
      answerStep, answerStep, answerStep, answerStep,
      all { s.last != NoEvent, abortTask },
      all { s.last != NoEvent, not(s.routesEnded), closeSession },
      all { s.last != NoEvent, dropSession },
      all { s.stage != Finished and s.stage != Aborted, watchNamespaces },
      all { s.stage != Finished and s.stage != Aborted, watchTrack },
      all { s.stage != Finished and s.stage != Aborted, dropWriter },
      all {
        s.nextResult != NextFalse or not(s.subscriberClosed),
        nextSubscriber,
      },
      all { s.stage != Finished and s.stage != Aborted, registerTrack },
      all { s.stage != Finished and s.stage != Aborted, endTrack },
      all { s.stage != Finished and s.stage != Aborted, addHandler(h) },
      all { s.stage != Finished and s.stage != Aborted, addHandler(h) },
      all { s.stage != Finished and s.stage != Aborted, removeHandler(h) },
      all { s.stage != Finished and s.stage != Aborted, removeHandler(h) },
    }
  }

  // Observable assertions on the last completed event.
  pure def calledPrefixOfSnapshot(l: Last): bool = match l {
    | NoEvent => true
    | Done(d) =>
        d.called.length() <= d.snapshot.length() and
        d.called.indices().forall(i => d.called[i] == d.snapshot[i])
  }

  pure def outcomeAfterHandlers(o: Outcome): bool = match o {
    | ConsumedBy(_) => false
    | _ => true
  }

  pure def handlersPassedBeforeOrigin(l: Last): bool = match l {
    | NoEvent => true
    | Done(d) =>
        not(outcomeAfterHandlers(d.outcome)) or
        (d.called == d.snapshot and d.consumedAt == NotConsumed)
  }

  pure def consumedStopsDispatch(l: Last): bool = match l {
    | NoEvent => true
    | Done(d) => match d.outcome {
      | ConsumedBy(h) =>
          d.consumedAt == ConsumedAt(h) and
          d.called.length() > 0 and
          d.called.indices().exists(i =>
            i == d.called.length() - 1 and d.called[i] == h)
      | _ => d.consumedAt == NotConsumed
      }
  }

  pure def namespaceAnnounceHandled(l: Last): bool = match l {
    | NoEvent => true
    | Done(d) => match d.event {
      | NamespaceAnnounce(active) => match d.outcome {
        | ConsumedBy(_) => true
        | WatchNotified(a) => a == active
        | _ => false
        }
      | _ => true
      }
  }

  pure def answersClassifyEvents(l: Last): bool = match l {
    | NoEvent => true
    | Done(d) => match d.outcome {
      | Answered(a) => match d.event {
        | SubscribeNamespace => a == AckSubscribeNamespace
        | Subscribe => a == RejectTrackDoesNotExist
        | Publish => a == RejectUninterested
        | _ => false
        }
      | Ignored => d.event == Other
      | Broke => d.event == Disconnected
      | _ => true
      }
  }

  pure def disconnectedHandled(l: Last): bool = match l {
    | NoEvent => true
    | Done(d) => match d.event {
      | Disconnected => match d.outcome {
        | ConsumedBy(_) => true
        | Broke => true
        | _ => false
        }
      | _ => true
      }
  }

  // A served SUBSCRIBE with a writer owes next_subscriber a true result.
  val servedSubscribeOwed: bool =
    not(s.wakeOwed) or (s.wakePending and not(s.subscriberClosed))

  // Terminal cleanup and caller-observable assertions.
  val finishedEndsRoutes: bool = s.stage != Finished or s.routesEnded

  val finishedSessionEnded: bool = s.stage != Finished or s.sessionEnded

  val endedNotRunning: bool =
    not(s.routesEnded) or s.stage == Finished or s.stage == Aborted

  val noHandlersAfterEnd: bool =
    not(s.routesEnded) or s.handlers.length() == 0

  val noOpenWatchersAfterEnd: bool =
    not(s.routesEnded) or not(s.watchersOpen)

  // After Routes::end a live subscriber watcher is closed, so
  // next_subscriber returns false instead of waiting or yielding true.
  val nextSubscriberFalseAfterEnd: bool =
    not(s.routesEnded) or not(s.writer) or s.subscriberClosed

  val endedSignalsEnded: bool =
    not(s.routesEnded) or s.endedSignal

  val droppedSessionEnded: bool =
    not(s.sessionDropped) or
      (not(s.watchersOpen) and s.handlers.length() == 0 and s.endedSignal and
       (not(s.writer) or s.subscriberClosed))

  val nextResultSafe: bool = not(s.badNext)

  val safety: bool = and {
    calledPrefixOfSnapshot(s.last),
    handlersPassedBeforeOrigin(s.last),
    consumedStopsDispatch(s.last),
    servedSubscribeOwed,
    namespaceAnnounceHandled(s.last),
    answersClassifyEvents(s.last),
    disconnectedHandled(s.last),
    finishedEndsRoutes,
    finishedSessionEnded,
    endedNotRunning,
    noHandlersAfterEnd,
    noOpenWatchersAfterEnd,
    nextSubscriberFalseAfterEnd,
    endedSignalsEnded,
    droppedSessionEnded,
    nextResultSafe,
  }

  // A consuming handler ends dispatch before the origin sees the SUBSCRIBE.
  run handlerConsumesBeforeOriginTest = init
    .then(receive(Subscribe))
    .expect(s.stage == AtHandlers and s.remaining == List("h1") and safety)
    .then(callHandler(true, false))
    .expect(s.stage == Waiting and not(s.wakePending) and
      match s.last {
      | Done(d) =>
          d.outcome == ConsumedBy("h1") and
          d.called == List("h1") and
          d.consumedAt == ConsumedAt("h1")
      | NoEvent => false
      } and safety)

  // Handlers run in add order; once all pass, the origin answers a
  // registered SUBSCRIBE and wakes the track's subscriber watcher.
  run handlersInOrderAndOriginWakesTest = init
    .then(addHandler("h2"))
    .then(receive(Subscribe))
    .expect(s.stage == AtHandlers and s.snapshot == List("h1", "h2") and
            s.remaining == List("h1", "h2") and safety)
    .then(callHandler(false, false))
    .expect(s.stage == AtHandlers and s.called == List("h1") and
            s.remaining == List("h2") and safety)
    .then(callHandler(false, false))
    .expect(s.stage == AtOrigin and s.called == List("h1", "h2") and
            s.remaining == List() and safety)
    .then(originStep)
    .expect(s.stage == Waiting and s.wakePending and
      match s.last {
      | Done(d) => d.outcome == ServedSubscribe({ writer: true })
      | NoEvent => false
      } and s.wakeOwed and safety)
    .then(nextSubscriber)
    .expect(s.nextResult == NextTrue and not(s.wakePending) and safety)

  // A handler that accepts a SUBSCRIBE through the origin and consumes the
  // event still wakes the track's subscriber watcher.
  run handlerServesSubscribeTest = init
    .then(receive(Subscribe))
    .expect(s.stage == AtHandlers and safety)
    .then(callHandler(true, true))
    .expect(s.stage == Waiting and s.wakePending and s.wakeOwed and
      match s.last {
      | Done(d) =>
          d.outcome == ConsumedBy("h1") and
          d.called == List("h1") and
          d.consumedAt == ConsumedAt("h1")
      | NoEvent => false
      } and safety)
    .then(nextSubscriber)
    .expect(s.nextResult == NextTrue and not(s.wakePending) and safety)

  // A handler that consumes a SUBSCRIBE for a track the origin does not
  // publish wakes nobody.
  run handlerServesUnknownTrackTest = init
    .then(endTrack)
    .then(receive(Subscribe))
    .then(callHandler(true, true))
    .expect(s.stage == Waiting and not(s.wakePending) and not(s.wakeOwed) and
      match s.last {
      | Done(d) => d.outcome == ConsumedBy("h1")
      | NoEvent => false
      } and safety)

  // A handler removed while the event is in flight still runs: the snapshot
  // was taken before the first await.
  run snapshotSurvivesRemovalTest = init
    .then(receive(Publish))
    .expect(s.stage == AtHandlers and s.snapshot == List("h1") and safety)
    .then(removeHandler("h1"))
    .expect(s.handlers == List() and s.remaining == List("h1") and safety)
    .then(callHandler(false, false))
    .expect(s.stage == AtOrigin and s.called == List("h1") and safety)
    .then(originStep)
    .expect(s.stage == AtWatchers and safety)
    .then(watchersStep)
    .expect(s.stage == AtAnswer and safety)
    .then(answerStep)
    .expect(s.stage == Waiting and s.snapshot == List() and
      match s.last {
      | Done(d) => d.outcome == Answered(RejectUninterested) and
          d.called == List("h1") and d.snapshot == List("h1")
      | NoEvent => false
      } and safety)

  // A SUBSCRIBE to a track the origin does not publish passes the origin
  // and the watchers to `Routes::answer`, which rejects it.
  run unknownSubscribeRejectedTest = init
    .then(removeHandler("h1"))
    .then(endTrack)
    .then(receive(Subscribe))
    .expect(s.stage == AtOrigin and not(s.originTracks) and safety)
    .then(originStep)
    .expect(s.stage == AtWatchers and safety)
    .then(watchersStep)
    .expect(s.stage == AtAnswer and safety)
    .then(answerStep)
    .expect(s.stage == Waiting and
      match s.last {
      | Done(d) => d.outcome == Answered(RejectTrackDoesNotExist)
      | NoEvent => false
      } and safety)

  // SUBSCRIBE_NAMESPACE is acknowledged by `Routes::answer`.
  run subscribeNamespaceAckedTest = init
    .then(removeHandler("h1"))
    .then(receive(SubscribeNamespace))
    .then(originStep)
    .then(watchersStep)
    .then(answerStep)
    .expect(s.stage == Waiting and
      match s.last {
      | Done(d) => d.outcome == Answered(AckSubscribeNamespace)
      | NoEvent => false
      } and safety)

  // A namespace announcement is consumed by `NamespaceWatchers` and never
  // reaches `Routes::answer`.
  run namespaceAnnounceConsumedTest = init
    .then(removeHandler("h1"))
    .then(receive(NamespaceAnnounce(true)))
    .expect(s.stage == AtOrigin and safety)
    .then(originStep)
    .expect(s.stage == AtWatchers and safety)
    .then(watchersStep)
    .expect(s.stage == Waiting and
      match s.last {
      | Done(d) => d.outcome == WatchNotified(true)
      | NoEvent => false
      } and safety)
    .then(receive(NamespaceAnnounce(false)))
    .then(originStep)
    .then(watchersStep)
    .expect(s.stage == Waiting and
      match s.last {
      | Done(d) => d.outcome == WatchNotified(false)
      | NoEvent => false
      } and safety)

  // Disconnected breaks the loop and `Routes::end` clears handlers, closes
  // watchers and subscribers, and signals ended; next_subscriber returns
  // false.
  run disconnectedEndsAndCleansTest = init
    .then(receive(Disconnected))
    .expect(s.sessionEnded and s.stage == AtHandlers and safety)
    .then(callHandler(false, false))
    .expect(s.stage == AtOrigin and safety)
    .then(originStep)
    .expect(s.stage == AtWatchers and safety)
    .then(watchersStep)
    .expect(s.stage == AtAnswer and safety)
    .then(answerStep)
    .expect(s.stage == Finished and s.routesEnded and
            s.handlers == List() and not(s.watchersOpen) and
            s.writer and s.subscriberClosed and s.endedSignal and
            match s.last {
            | Done(d) => d.outcome == Broke
            | NoEvent => false
            } and safety)
    .then(nextSubscriber)
    .expect(s.nextResult == NextFalse and safety)

  // A handler that consumes Disconnected leaves the loop waiting with no
  // further events; `Session::close` then aborts it and runs `Routes::end`.
  run consumedDisconnectWaitsUntilCloseTest = init
    .then(receive(Disconnected))
    .then(callHandler(true, false))
    .expect(s.stage == Waiting and s.sessionEnded and not(s.routesEnded) and
            s.handlers == List("h1") and s.watchersOpen and
            not(s.endedSignal) and safety)
    .then(closeSession)
    .expect(s.stage == Aborted and s.routesEnded and
            s.handlers == List() and not(s.watchersOpen) and
            s.subscriberClosed and s.endedSignal and safety)

  // `Session::close` aborts the task and runs `Routes::end`.
  run closeAbortsAndCleansTest = init
    .then(receive(Publish))
    .expect(s.stage == AtHandlers and safety)
    .then(closeSession)
    .expect(s.stage == Aborted and s.routesEnded and
            s.handlers == List() and not(s.watchersOpen) and
            s.subscriberClosed and s.endedSignal and safety)
    .then(nextSubscriber)
    .expect(s.nextResult == NextFalse and safety)

  // A stopped task alone does not run `Routes::end`; a following close does.
  run abortWithoutEndTest = init
    .then(abortTask)
    .expect(s.stage == Aborted and not(s.routesEnded) and s.handlers == List("h1") and
            s.watchersOpen and not(s.endedSignal) and safety)
    .then(closeSession)
    .expect(s.stage == Aborted and s.routesEnded and s.handlers == List() and
            not(s.watchersOpen) and s.subscriberClosed and s.endedSignal and safety)
}

// expect: ok
// mbt: modules::client::routes::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep
// Today's code: registrations after `Routes::end` are closed or dropped at
// once, and dropping the client `Session` runs `Routes::end`.
module client_routes_current {
  import client_routes(
    HANDLER_ADD_ORDER = true,
    CONSUME_STOPS = true,
    WATCHERS_CONSUME = true,
    NOTIFY_SUBSCRIBED = true,
    END_CLOSES_WATCHERS = true,
    END_CLEARS_HANDLERS = true,
    END_CLOSES_SUBSCRIBERS = true,
    END_SIGNALS_ENDED = true,
    CLOSE_REGISTRATIONS_AFTER_END = true,
    DROP_RUNS_END = true,
  ).*
}

// expect: violation
// Negative control: a registration after `Routes::end` stays open.
module client_routes_without_close_registrations_after_end {
  import client_routes(
    HANDLER_ADD_ORDER = true,
    CONSUME_STOPS = true,
    WATCHERS_CONSUME = true,
    NOTIFY_SUBSCRIBED = true,
    END_CLOSES_WATCHERS = true,
    END_CLEARS_HANDLERS = true,
    END_CLOSES_SUBSCRIBERS = true,
    END_SIGNALS_ENDED = true,
    CLOSE_REGISTRATIONS_AFTER_END = false,
    DROP_RUNS_END = true,
  ).*
}

// expect: violation
// Negative control: dropping the client `Session` aborts the task without
// running `Routes::end`.
module client_routes_without_drop_runs_end {
  import client_routes(
    HANDLER_ADD_ORDER = true,
    CONSUME_STOPS = true,
    WATCHERS_CONSUME = true,
    NOTIFY_SUBSCRIBED = true,
    END_CLOSES_WATCHERS = true,
    END_CLEARS_HANDLERS = true,
    END_CLOSES_SUBSCRIBERS = true,
    END_SIGNALS_ENDED = true,
    CLOSE_REGISTRATIONS_AFTER_END = true,
    DROP_RUNS_END = false,
  ).*
}
// expect: violation
// Negative control: running the handler snapshot in reverse breaks add order.
module client_routes_without_handler_add_order {
  import client_routes(
    HANDLER_ADD_ORDER = false,
    CONSUME_STOPS = true,
    WATCHERS_CONSUME = true,
    NOTIFY_SUBSCRIBED = true,
    END_CLOSES_WATCHERS = true,
    END_CLEARS_HANDLERS = true,
    END_CLOSES_SUBSCRIBERS = true,
    END_SIGNALS_ENDED = true,
    CLOSE_REGISTRATIONS_AFTER_END = true,
    DROP_RUNS_END = true,
  ).*
}

// expect: violation
// Negative control: a handler that returns None no longer stops dispatch.
module client_routes_without_consume_stops {
  import client_routes(
    HANDLER_ADD_ORDER = true,
    CONSUME_STOPS = false,
    WATCHERS_CONSUME = true,
    NOTIFY_SUBSCRIBED = true,
    END_CLOSES_WATCHERS = true,
    END_CLEARS_HANDLERS = true,
    END_CLOSES_SUBSCRIBERS = true,
    END_SIGNALS_ENDED = true,
    CLOSE_REGISTRATIONS_AFTER_END = true,
    DROP_RUNS_END = true,
  ).*
}

// expect: violation
// Negative control: `NamespaceWatchers::handle` passes an announcement to
// `Routes::answer` without notifying watchers.
module client_routes_without_watchers_consume {
  import client_routes(
    HANDLER_ADD_ORDER = true,
    CONSUME_STOPS = true,
    WATCHERS_CONSUME = false,
    NOTIFY_SUBSCRIBED = true,
    END_CLOSES_WATCHERS = true,
    END_CLEARS_HANDLERS = true,
    END_CLOSES_SUBSCRIBERS = true,
    END_SIGNALS_ENDED = true,
    CLOSE_REGISTRATIONS_AFTER_END = true,
    DROP_RUNS_END = true,
  ).*
}

// expect: violation
// Negative control: an origin-answered SUBSCRIBE does not wake the track's
// subscriber watcher.
module client_routes_without_notify_subscribed {
  import client_routes(
    HANDLER_ADD_ORDER = true,
    CONSUME_STOPS = true,
    WATCHERS_CONSUME = true,
    NOTIFY_SUBSCRIBED = false,
    END_CLOSES_WATCHERS = true,
    END_CLEARS_HANDLERS = true,
    END_CLOSES_SUBSCRIBERS = true,
    END_SIGNALS_ENDED = true,
    CLOSE_REGISTRATIONS_AFTER_END = true,
    DROP_RUNS_END = true,
  ).*
}

// expect: violation
// Negative control: `Routes::end` does not close namespace watchers.
module client_routes_without_end_close_watchers {
  import client_routes(
    HANDLER_ADD_ORDER = true,
    CONSUME_STOPS = true,
    WATCHERS_CONSUME = true,
    NOTIFY_SUBSCRIBED = true,
    END_CLOSES_WATCHERS = false,
    END_CLEARS_HANDLERS = true,
    END_CLOSES_SUBSCRIBERS = true,
    END_SIGNALS_ENDED = true,
    CLOSE_REGISTRATIONS_AFTER_END = true,
    DROP_RUNS_END = true,
  ).*
}

// expect: violation
// Negative control: `Routes::end` does not clear the handlers.
module client_routes_without_end_clear_handlers {
  import client_routes(
    HANDLER_ADD_ORDER = true,
    CONSUME_STOPS = true,
    WATCHERS_CONSUME = true,
    NOTIFY_SUBSCRIBED = true,
    END_CLOSES_WATCHERS = true,
    END_CLEARS_HANDLERS = false,
    END_CLOSES_SUBSCRIBERS = true,
    END_SIGNALS_ENDED = true,
    CLOSE_REGISTRATIONS_AFTER_END = true,
    DROP_RUNS_END = true,
  ).*
}

// expect: violation
// Negative control: `Routes::end` does not close subscriber watchers.
module client_routes_without_end_close_subscribers {
  import client_routes(
    HANDLER_ADD_ORDER = true,
    CONSUME_STOPS = true,
    WATCHERS_CONSUME = true,
    NOTIFY_SUBSCRIBED = true,
    END_CLOSES_WATCHERS = true,
    END_CLEARS_HANDLERS = true,
    END_CLOSES_SUBSCRIBERS = false,
    END_SIGNALS_ENDED = true,
    CLOSE_REGISTRATIONS_AFTER_END = true,
    DROP_RUNS_END = true,
  ).*
}

// expect: violation
// Negative control: `Routes::end` does not signal ended.
module client_routes_without_end_signal {
  import client_routes(
    HANDLER_ADD_ORDER = true,
    CONSUME_STOPS = true,
    WATCHERS_CONSUME = true,
    NOTIFY_SUBSCRIBED = true,
    END_CLOSES_WATCHERS = true,
    END_CLEARS_HANDLERS = true,
    END_CLOSES_SUBSCRIBERS = true,
    END_SIGNALS_ENDED = false,
    CLOSE_REGISTRATIONS_AFTER_END = true,
    DROP_RUNS_END = true,
  ).*
}
