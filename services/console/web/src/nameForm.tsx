import { useState, type FormEvent } from 'react'

import { describeError } from './api'
import { Button, ErrorText } from './ui'

const maxNameChars = 64

type Props = {
  id: string
  label: string
  initialName: string
  onRename: (name: string) => Promise<void>
}

export function NameForm({ id, label, initialName, onRename }: Props) {
  const [name, setName] = useState(initialName)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const trimmed = name.trim()

  const submit = async (event: FormEvent) => {
    event.preventDefault()
    setBusy(true)
    setError(null)
    try {
      await onRename(trimmed)
    } catch (caught) {
      setError(describeError(caught))
    } finally {
      setBusy(false)
    }
  }

  return (
    <form onSubmit={submit} className="flex flex-col gap-1.5">
      <label htmlFor={id} className="text-xs text-muted">
        {label}
      </label>
      <div className="flex gap-2">
        <input
          id={id}
          value={name}
          onChange={(event) => setName(event.target.value)}
          maxLength={maxNameChars}
          className="flex-1 rounded-lg border border-line px-3 py-2 text-sm focus-visible:outline-2 focus-visible:outline-primary"
        />
        <Button
          type="submit"
          variant="secondary"
          disabled={busy || trimmed === '' || trimmed === initialName || [...trimmed].length > maxNameChars}
        >
          保存
        </Button>
      </div>
      <ErrorText message={error} />
    </form>
  )
}
