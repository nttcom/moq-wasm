// A model of `OutletSendTask`
// (crates/moqt/src/modules/moqt/domains/original_publisher/outlet_send_task.rs).
//
// One action is one caller command (`send`, `leave_group`, `end_group`, `end`,
// `cancel`), the handle drop that closes the channel, or one stretch of `serve`
// between two awaits (pick a command, complete or abort a send, leave the
// group, end the group, finish `end`, cancel the writer). FIFO commands are
// queued with the state lock held by OriginalPublisher; `end` queues `End`
// before the outlet handle drops, and `release` cancels a task it does not
// also end. The writer is abstracted to an open-group flag: a send opens it,
// `leave_group` abandons it or, for an object of a later group, finishes it,
// `end_group` and `end` finish it, and cancellation resets it. Placements,
// group IDs, stream failures and stream priorities are not modeled; at most
// MAX_QUEUE commands and send IDs 0..3.
//
// Switches:
// - DRAIN_ON_CLOSE: `recv` drains commands buffered before the sender
//   dropped (true in the code's mpsc channel). Off, closing drops them.
// - CANCEL_INTERRUPTS_SEND: cancellation drops queued sends and no send
//   starts after the token is cancelled (true in the code): `recv()` is raced
//   by `run_until_cancelled`, which checks the token before polling. An
//   in-flight send may still complete and reply Ok(true) if the stream is
//   ready, racing `abortSend`, since `run_until_cancelled` is biased towards
//   the future. Off, queued sends still run after cancel.
// - CLOSE_WRITER_ON_EXIT: the loop calls `writer.cancel().await` after exiting
//   without `End` (true in the code). Off, an open group is left open.
//
// Check (from docs/architecture/moqt/models, Java 21+):
//   npx -y @informalsystems/quint@0.34.0 typecheck outlet_send_task.qnt
//   npx -y @informalsystems/quint@0.34.0 test --main=outlet_send_task_tests outlet_send_task.qnt
//   npx -y @informalsystems/quint@0.34.0 run --main=outlet_send_task_current --invariant=safety --max-samples=10000 --seed=1 outlet_send_task.qnt
//   ./check.sh outlet_send_task.qnt
//
// models: crates/moqt/src/modules/moqt/domains/original_publisher/outlet_send_task.rs
module outlet_send_task {
  const DRAIN_ON_CLOSE: bool
  const CANCEL_INTERRUPTS_SEND: bool
  const CLOSE_WRITER_ON_EXIT: bool

  pure val MAX_QUEUE = 2
  pure val SEND_IDS = Set(0, 1, 2, 3)

  type Cmd = Send(int) | LeaveGroup | EndGroup | End
  type Phase = Idle | Sending(int) | Ending | Cancelling | Exited
  type Writer = NoGroup | Open | Abandoned
  type SendState = Unissued | Pending | SendTrue | SendFalse
  type EndState = NoEnd | EndPending | EndOk | EndErr | DefaultOk

  type State = {
    channelOpen: bool,
    cancelled: bool,
    phase: Phase,
    queue: List[Cmd],
    writer: Writer,
    sends: int -> SendState,
    endState: EndState,
    written: Set[int],
    publishDone: bool,
    startedAfterCancel: bool,
    wroteAfterDone: bool,
  }

  var s: State

  pure def inList(xs: List[Cmd], x: Cmd): bool =
    xs.indices().exists(i => xs[i] == x)

  pure def hasEnd(q: List[Cmd]): bool = inList(q, End)

  pure def abandon(w: Writer): Writer = match w {
    | Open => Abandoned
    | _ => w
  }

  // Drop every queued command as the task exits or aborts: send replies are
  // lost (the caller resolves `unwrap_or(Ok(false))`) and a queued `End` reply
  // similarly resolves `unwrap_or(Ok(()))`.
  pure def dropQueue(st: State): State = {
    val nextSends = st.queue.indices().fold(st.sends, (m, i) =>
      match st.queue[i] {
      | Send(id) => m.set(id, SendFalse)
      | _ => m
      })
    {
      ...st,
      sends: nextSends,
      endState:
        if (hasEnd(st.queue) and st.endState == EndPending) DefaultOk else st.endState,
      queue: List(),
    }
  }

  action init = s' = {
    channelOpen: true,
    cancelled: false,
    phase: Idle,
    queue: List(),
    writer: NoGroup,
    sends: SEND_IDS.mapBy(_ => Unissued),
    endState: NoEnd,
    written: Set(),
    publishDone: false,
    startedAfterCancel: false,
    wroteAfterDone: false,
  }

  // `OutletSendTask::send`: queues a Send and awaits its reply.
  action queueSend(id) = all {
    SEND_IDS.contains(id),
    s.channelOpen,
    s.sends.get(id) == Unissued,
    s.queue.length() < MAX_QUEUE,
    not(s.cancelled),
    s.endState == NoEnd,
    s.phase != Exited,
    s' = {
      ...s,
      queue: s.queue.append(Send(id)),
      sends: s.sends.set(id, Pending),
    },
  }

  // `OutletSendTask::leave_group`.
  action queueLeave = all {
    s.channelOpen,
    s.queue.length() < MAX_QUEUE,
    not(s.cancelled),
    s.endState == NoEnd,
    s.phase != Exited,
    s' = { ...s, queue: s.queue.append(LeaveGroup) },
  }

  // `OutletSendTask::end_group`.
  action queueEndGroup = all {
    s.channelOpen,
    s.queue.length() < MAX_QUEUE,
    not(s.cancelled),
    s.endState == NoEnd,
    s.phase != Exited,
    s' = { ...s, queue: s.queue.append(EndGroup) },
  }

  // `OutletSendTask::end`: queues End and awaits its reply.
  action queueEnd = all {
    s.channelOpen,
    s.queue.length() < MAX_QUEUE,
    not(s.cancelled),
    s.endState == NoEnd,
    s.phase != Exited,
    s.phase != Ending,
    s' = {
      ...s,
      queue: s.queue.append(End),
      endState: EndPending,
    },
  }

  // Dropping the outlet's `OutletSendTask` closes the command channel.
  action closeChannel = all {
    s.channelOpen,
    s' = { ...s, channelOpen: false },
  }

  // `OutletSendTask::cancel`.
  action cancel = all {
    s.channelOpen,
    not(s.cancelled),
    s.endState == NoEnd,
    s.phase != Exited,
    s' = { ...s, cancelled: true },
  }

  // `run_until_cancelled(recv())` returns None and the loop exits.
  action taskExitOnCancel = all {
    s.phase == Idle,
    s.cancelled,
    s.queue.length() == 0 or CANCEL_INTERRUPTS_SEND,
    s' = { ...dropQueue(s), phase: Cancelling },
  }

  // `recv()` returns None after the channel closed and its buffered commands
  // were consumed, and the loop exits.
  action taskExitOnClosed = all {
    s.phase == Idle,
    not(s.channelOpen),
    s.queue.length() == 0 or not(DRAIN_ON_CLOSE),
    s' = { ...dropQueue(s), phase: Cancelling },
  }

  // `recv()` yields a Send; `run_until_cancelled(send)` starts.
  action taskBeginSend(id) = all {
    s.phase == Idle,
    s.queue.length() > 0,
    s.queue.head() == Send(id),
    s.sends.get(id) == Pending,
    s.channelOpen or DRAIN_ON_CLOSE,
    not(s.cancelled) or not(CANCEL_INTERRUPTS_SEND),
    s' = {
      ...s,
      queue: s.queue.tail(),
      phase: Sending(id),
      startedAfterCancel: s.startedAfterCancel or s.cancelled,
    },
  }

  // `recv()` yields End; `done.send(end(...).await)` starts.
  action taskBeginEnd = all {
    s.phase == Idle,
    s.queue.length() > 0,
    s.queue.head() == End,
    s.channelOpen or DRAIN_ON_CLOSE,
    not(s.cancelled),
    s' = { ...s, queue: s.queue.tail(), phase: Ending },
  }

  // `LeaveGroup => writer.leave_group(group_id).await`, for an object of the
  // open group or with no group open.
  action taskLeave = all {
    s.phase == Idle,
    s.queue.length() > 0,
    s.queue.head() == LeaveGroup,
    s.channelOpen or DRAIN_ON_CLOSE,
    not(s.cancelled) or not(CANCEL_INTERRUPTS_SEND),
    s' = { ...s, queue: s.queue.tail(), writer: abandon(s.writer) },
  }

  // `writer.leave_group` for an object of a later group: the open group got
  // every object of its own, so it is finished.
  action taskLeaveEnds = all {
    s.phase == Idle,
    s.queue.length() > 0,
    s.queue.head() == LeaveGroup,
    s.writer == Open,
    s.channelOpen or DRAIN_ON_CLOSE,
    not(s.cancelled) or not(CANCEL_INTERRUPTS_SEND),
    s' = { ...s, queue: s.queue.tail(), writer: NoGroup },
  }

  // `EndGroup => writer.end_group().await`: resets any abandoned group and
  // finishes an open group with End of Group.
  action taskEndGroup = all {
    s.phase == Idle,
    s.queue.length() > 0,
    s.queue.head() == EndGroup,
    s.channelOpen or DRAIN_ON_CLOSE,
    not(s.cancelled) or not(CANCEL_INTERRUPTS_SEND),
    s' = { ...s, queue: s.queue.tail(), writer: NoGroup },
  }

  // The in-flight `send` returns Ok(true) and replies it. This races
  // `abortSend` after cancellation: `run_until_cancelled` polls the future
  // before the cancellation future, so a ready stream still completes.
  action completeSend(id) = all {
    s.phase == Sending(id),
    s' = {
      ...s,
      phase: Idle,
      writer: Open,
      sends: s.sends.set(id, SendTrue),
      written: s.written.union(Set(id)),
      wroteAfterDone: s.wroteAfterDone or s.publishDone,
    },
  }

  // Cancellation wins the select; the reply drops (caller resolves false).
  action abortSend(id) = all {
    s.phase == Sending(id),
    s.cancelled,
    CANCEL_INTERRUPTS_SEND,
    val dropped = dropQueue(s)
    s' = {
      ...dropped,
      sends: dropped.sends.set(id, SendFalse),
      phase: Cancelling,
    },
  }

  // After the loop, `writer.cancel().await` resets the open/abandoned group.
  action finishCancel = all {
    s.phase == Cancelling,
    s' = {
      ...s,
      phase: Exited,
      writer: if (CLOSE_WRITER_ON_EXIT) NoGroup else s.writer,
    },
  }

  // `end(writer, ...)`: finish closes the writer, then PUBLISH_DONE resolves
  // `done` (true = Ok) and the task returns.
  action finishEnd(ok) = all {
    s.phase == Ending,
    s.endState == EndPending,
    val dropped = dropQueue(s)
    s' = {
      ...dropped,
      phase: Exited,
      writer: NoGroup,
      publishDone: s.publishDone or ok,
      endState: if (ok) EndOk else EndErr,
    },
  }

  action step = {
    nondet id = SEND_IDS.oneOf()
    nondet ok = Set(true, false).oneOf()
    any {
      queueSend(id),
      queueLeave,
      queueEndGroup,
      queueEnd,
      closeChannel,
      cancel,
      taskExitOnCancel,
      taskExitOnClosed,
      taskBeginSend(id),
      taskBeginEnd,
      taskLeave,
      taskLeaveEnds,
      taskEndGroup,
      completeSend(id),
      abortSend(id),
      finishCancel,
      finishEnd(ok),
    }
  }

  // An `end()` that resolves Ok ran PUBLISH_DONE; `unwrap_or(Ok(()))` may
  // hide a dropped reply only when no PUBLISH_DONE was ever sent.
  val okEndWasPublished: bool =
    (s.endState == EndOk or s.endState == DefaultOk) implies s.publishDone

  // No send starts after the task saw cancellation: `run_until_cancelled`
  // checks the token before polling `recv()`, and before starting `send`.
  val sendsNeverStartAfterCancel: bool = not(s.startedAfterCancel)

  // No object is written after the task sent PUBLISH_DONE, and a true send
  // reply means the object was written.
  val writesNeverAfterDone: bool = not(s.wroteAfterDone)

  val sendTrueWasWritten: bool =
    SEND_IDS.forall(id => s.sends.get(id) != SendTrue or s.written.contains(id))

  // The task leaves the writer with no open or abandoned group.
  val writerClosedOnExit: bool = s.phase != Exited or s.writer == NoGroup

  val queueBound: bool = s.queue.length() <= MAX_QUEUE

  val safety: bool = and {
    okEndWasPublished,
    sendsNeverStartAfterCancel,
    writesNeverAfterDone,
    sendTrueWasWritten,
    writerClosedOnExit,
    queueBound,
  }
}

// expect: ok
module outlet_send_task_current {
  import outlet_send_task(
    DRAIN_ON_CLOSE = true,
    CANCEL_INTERRUPTS_SEND = true,
    CLOSE_WRITER_ON_EXIT = true,
  ).*
}

// expect: violation
// Negative control: closing the channel drops commands buffered before the
// handle dropped, so a queued `End` never runs and `end()` resolves Ok through
// `unwrap_or(Ok(()))` without PUBLISH_DONE.
module outlet_send_task_without_drain_on_close {
  import outlet_send_task(
    DRAIN_ON_CLOSE = false,
    CANCEL_INTERRUPTS_SEND = true,
    CLOSE_WRITER_ON_EXIT = true,
  ).*
}

// expect: violation
// Negative control: cancellation does not drop queued sends, so a send starts
// after the token was cancelled.
module outlet_send_task_without_cancel_interrupts_send {
  import outlet_send_task(
    DRAIN_ON_CLOSE = true,
    CANCEL_INTERRUPTS_SEND = false,
    CLOSE_WRITER_ON_EXIT = true,
  ).*
}

// expect: violation
// Negative control: cancelling the task exits without `writer.cancel()`,
// leaving the open group open.
module outlet_send_task_without_close_writer_on_exit {
  import outlet_send_task(
    DRAIN_ON_CLOSE = true,
    CANCEL_INTERRUPTS_SEND = true,
    CLOSE_WRITER_ON_EXIT = false,
  ).*
}

module outlet_send_task_tests {
  import outlet_send_task(
    DRAIN_ON_CLOSE = true,
    CANCEL_INTERRUPTS_SEND = true,
    CLOSE_WRITER_ON_EXIT = true,
  ).*

  run sendThenEndTest = init
    .then(queueSend(0))
    .expect(s.queue == List(Send(0)) and s.sends.get(0) == Pending and safety)
    .then(taskBeginSend(0))
    .expect(s.phase == Sending(0) and s.queue == List() and safety)
    .then(completeSend(0))
    .expect(s.phase == Idle and s.writer == Open and s.sends.get(0) == SendTrue and
            s.written.contains(0) and safety)
    .then(queueEnd)
    .then(closeChannel)
    .expect(s.endState == EndPending and not(s.channelOpen) and safety)
    .then(taskBeginEnd)
    .expect(s.phase == Ending and safety)
    .then(finishEnd(true))
    .expect(s.phase == Exited and s.endState == EndOk and s.publishDone and
            s.writer == NoGroup and safety)

  // `end_track` queues End and drops the handle; the buffered End still runs.
  run endDrainsQueuedSendAfterCloseTest = init
    .then(queueSend(0))
    .then(queueEnd)
    .then(closeChannel)
    .expect(s.queue == List(Send(0), End) and not(s.channelOpen) and safety)
    .then(taskBeginSend(0))
    .then(completeSend(0))
    .then(taskBeginEnd)
    .then(finishEnd(true))
    .expect(s.sends.get(0) == SendTrue and s.endState == EndOk and
            s.publishDone and safety)

  run cancelDuringSendTest = init
    .then(queueSend(1))
    .then(taskBeginSend(1))
    .then(cancel)
    .expect(s.cancelled and s.phase == Sending(1) and safety)
    .then(abortSend(1))
    .expect(s.phase == Cancelling and s.sends.get(1) == SendFalse and
            s.written == Set() and safety)
    .then(finishCancel)
    .expect(s.phase == Exited and s.writer == NoGroup and safety)

  // A ready in-flight send completes after cancellation (the token is only
  // polled after the send future), then the task exits and cancels the writer.
  run cancelRacesInFlightSendTest = init
    .then(queueSend(1))
    .then(taskBeginSend(1))
    .then(cancel)
    .then(completeSend(1))
    .expect(s.phase == Idle and s.cancelled and s.writer == Open and
            s.sends.get(1) == SendTrue and s.written.contains(1) and safety)
    .then(taskExitOnCancel)
    .expect(s.phase == Cancelling and safety)
    .then(finishCancel)
    .expect(s.phase == Exited and s.writer == NoGroup and safety)

  run cancelDropsQueuedSendsTest = init
    .then(queueSend(0))
    .then(queueSend(1))
    .then(cancel)
    .then(taskExitOnCancel)
    .expect(s.phase == Cancelling and s.queue == List() and
            s.sends.get(0) == SendFalse and s.sends.get(1) == SendFalse and safety)
    .then(finishCancel)
    .expect(s.phase == Exited and safety)

  run leaveGroupAbandonsOpenGroupTest = init
    .then(queueSend(0))
    .then(taskBeginSend(0))
    .then(completeSend(0))
    .expect(s.writer == Open and safety)
    .then(queueLeave)
    .then(taskLeave)
    .expect(s.writer == Abandoned and s.queue == List() and safety)
    .then(cancel)
    .then(taskExitOnCancel)
    .then(finishCancel)
    .expect(s.phase == Exited and s.writer == NoGroup and safety)

  run leaveGroupForLaterGroupFinishesOpenGroupTest = init
    .then(queueSend(0))
    .then(taskBeginSend(0))
    .then(completeSend(0))
    .then(queueLeave)
    .then(taskLeaveEnds)
    .expect(s.writer == NoGroup and s.queue == List() and safety)

  run publishDoneFailureStillClosesWriterTest = init
    .then(queueEnd)
    .then(taskBeginEnd)
    .then(finishEnd(false))
    .expect(s.phase == Exited and s.endState == EndErr and
            not(s.publishDone) and s.writer == NoGroup and safety)

  run endGroupClosesOpenWriterTest = init
    .then(queueSend(0))
    .then(taskBeginSend(0))
    .then(completeSend(0))
    .expect(s.writer == Open and safety)
    .then(queueEndGroup)
    .expect(s.queue == List(EndGroup) and safety)
    .then(taskEndGroup)
    .expect(s.queue == List() and s.writer == NoGroup and safety)

  // A queued `end_group` still runs after the outlet handle closes.
  run endGroupDrainsAfterCloseTest = init
    .then(queueSend(0))
    .then(taskBeginSend(0))
    .then(completeSend(0))
    .then(queueEndGroup)
    .then(closeChannel)
    .expect(s.queue == List(EndGroup) and not(s.channelOpen) and safety)
    .then(taskEndGroup)
    .expect(s.writer == NoGroup and s.queue == List() and safety)
}
