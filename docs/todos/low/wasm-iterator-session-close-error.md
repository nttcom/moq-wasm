# [M] Decide whether JS subscription and namespace-watch iterators throw on session close

Next: decide whether breaking `MoqSubscription` (`sdk/js/js/src/core/session.ts:337-372`) and `MoqNamespaceWatch` (`:436-448`) iteration semantics is warranted to distinguish session close from a normal end.

## Goal

Callers iterating a `MoqSubscription` or `MoqNamespaceWatch` know without guesswork whether iteration stopped because the track/watch ended normally or because the session closed.
Today `[Symbol.asyncIterator]` (`session.ts:337-339`), `events()` (`:342-356`), `groups()` (`:359-372`), and `MoqNamespaceWatch[Symbol.asyncIterator]` (`:436-448`) return silently on session close, indistinguishable from a normal end unless callers separately check `session.closed` / `subscription.done`.
By contrast, Python subscription reads (`sdk/python/python/moq_wasm/_subscription.py:34-48`) raise `ConnectionLost`, `TokenExpired`, or `SessionClosed`.

## Plan

Open decision (breaking change for JS callers whose `for await` loops do not catch session-end errors): align with Python or keep clean termination.
Options: (1) throw a typed `SessionEnded` error (e.g. `ConnectionLost`/`SessionClosed`) from `MoqSubscription` and `MoqNamespaceWatch` iterators when the session ends (requires major/breaking release and updating internal/example loops), (2) throw only on abnormal close (not local `session.close()`), or (3) keep returning cleanly and document checking `session.closed` / `subscription.done`.
