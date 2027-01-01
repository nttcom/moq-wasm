import { useState, type FormEvent } from 'react'

import { describeError } from './api'

/// Calls one handler with how `answer` settles, unless the returned function ran first.
export function whileMounted<T>(
  answer: Promise<T>,
  onAnswer: (value: T) => void,
  onError: (reason: unknown) => void
): () => void {
  let stopped = false
  answer
    .then((value) => {
      if (!stopped) onAnswer(value)
    })
    .catch((reason: unknown) => {
      if (!stopped) onError(reason)
    })
  return () => {
    stopped = true
  }
}

/// Runs `action` on submit: `busy` until it settles, `error` when it failed.
/// A dialog's button is outside its form, so Enter still submits while it is
/// disabled: a submit while busy is ignored.
export function useSubmit(action: () => Promise<void>) {
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const submit = async (event?: FormEvent) => {
    event?.preventDefault()
    if (busy) return
    setBusy(true)
    setError(null)
    try {
      await action()
    } catch (caught) {
      setError(describeError(caught))
    } finally {
      setBusy(false)
    }
  }
  return { busy, error, submit }
}
