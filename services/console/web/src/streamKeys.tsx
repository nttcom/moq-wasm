import { Component, lazy, Suspense, useEffect, useState, type FormEvent, type ReactNode } from 'react'

import { api, describeError, formatUnixTime, type ConsoleApp, type StreamKey, type StreamKeyWithSecret } from './api'
import { PageHeading } from './pages'
import { Alert, Button, Card, Code, ErrorText } from './ui'

const BroadcastPreview = lazy(() => import('./broadcastPreview'))

class PreviewErrorBoundary extends Component<{ children: ReactNode }, { failed: boolean }> {
  state = { failed: false }

  static getDerivedStateFromError() {
    return { failed: true }
  }

  render() {
    if (!this.state.failed) {
      return this.props.children
    }
    return (
      <Card title="配信中">
        <p className="py-4 text-center text-sm text-muted">
          プレビューを読み込めませんでした。ページを再読み込みしてください。
        </p>
        <div className="flex justify-center">
          <Button onClick={() => window.location.reload()}>再読み込み</Button>
        </div>
      </Card>
    )
  }
}

const maxNameChars = 64
const maxPathChars = 255

type Props = {
  app: ConsoleApp
  relayUrl: string | null
  onCreated: (created: StreamKeyWithSecret) => void
  onDelete: (key: StreamKey, onDeleted: () => void) => void
}

export function StreamKeysPage({ app, relayUrl, onCreated, onDelete }: Props) {
  const [keys, setKeys] = useState<StreamKey[] | null>(null)
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    let stopped = false
    api
      .streamKeys(app.appId)
      .then((answer) => {
        if (stopped) return
        // A key created while the list loaded may be missing from the answer.
        setKeys((current) => [
          ...answer.streamKeys,
          ...(current ?? []).filter((key) => !answer.streamKeys.some((loaded) => loaded.keyId === key.keyId))
        ])
      })
      .catch((reason: unknown) => {
        if (!stopped) setError(describeError(reason))
      })
    return () => {
      stopped = true
    }
  }, [app.appId])

  const created = (result: StreamKeyWithSecret) => {
    setKeys((current) => [...(current ?? []), result.streamKey])
    onCreated(result)
  }
  const removed = (keyId: string) => setKeys((current) => current?.filter((key) => key.keyId !== keyId) ?? null)

  return (
    <>
      <PageHeading
        title="配信"
        subtitle="いま配信中のストリームを確認し、OBS や ffmpeg から RTMPS・SRT でこの app に配信するためのキーを管理します"
      />
      <div className="flex max-w-4xl flex-col gap-4.5">
        <PreviewErrorBoundary>
          <Suspense
            fallback={
              <Card title="配信中">
                <p className="py-4 text-center text-sm text-muted">読み込んでいます…</p>
              </Card>
            }
          >
            <BroadcastPreview key={app.appId} app={app} relayUrl={relayUrl} streamKeys={keys ?? []} />
          </Suspense>
        </PreviewErrorBoundary>
        <CreateStreamKeyCard app={app} onCreated={created} />
        <Card title="発行済みのキー">
          <ErrorText message={error} />
          {keys && keys.length === 0 && (
            <p className="py-4 text-center text-sm text-muted">まだストリームキーはありません。</p>
          )}
          {keys && keys.length > 0 && (
            <table className="w-full border-collapse text-left text-[13px]">
              <thead>
                <tr className="border-b border-line text-[11px] font-bold tracking-[0.06em] whitespace-nowrap text-subtle uppercase">
                  <th className="py-2.5 pr-4">名前</th>
                  <th className="py-2.5 pr-4">配信先</th>
                  <th className="py-2.5 pr-4">キー ID</th>
                  <th className="py-2.5 pr-4">作成日</th>
                  <th className="py-2.5">
                    <span className="sr-only">削除</span>
                  </th>
                </tr>
              </thead>
              <tbody>
                {keys.map((key) => (
                  <tr key={key.keyId} className="border-b border-divider align-middle last:border-b-0">
                    <td className="min-w-28 py-3 pr-4 font-bold text-strong">{key.name ?? '—'}</td>
                    <td className="py-3 pr-4 font-mono text-xs break-all text-body">
                      {app.appId}/{key.namespace}
                    </td>
                    <td className="py-3 pr-4 whitespace-nowrap">
                      <Code>{key.keyId}</Code>
                    </td>
                    <td className="py-3 pr-4 whitespace-nowrap text-muted">{formatUnixTime(key.createdAt)}</td>
                    <td className="py-3 text-right whitespace-nowrap">
                      <Button variant="ghost" size="sm" onClick={() => onDelete(key, () => removed(key.keyId))}>
                        削除
                      </Button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </Card>
      </div>
    </>
  )
}

function CreateStreamKeyCard({
  app,
  onCreated
}: {
  app: ConsoleApp
  onCreated: (created: StreamKeyWithSecret) => void
}) {
  const [namespace, setNamespace] = useState('')
  const [name, setName] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const submit = async (event: FormEvent) => {
    event.preventDefault()
    setBusy(true)
    setError(null)
    try {
      const trimmed = name.trim()
      onCreated(await api.createStreamKey(app.appId, { namespace, name: trimmed === '' ? undefined : trimmed }))
      setNamespace('')
      setName('')
    } catch (caught) {
      setError(describeError(caught))
    } finally {
      setBusy(false)
    }
  }

  return (
    <Card title="ストリームキーを作成">
      <form onSubmit={submit} className="flex flex-col gap-5">
        <label className="flex flex-col gap-1.5">
          <span className="text-[13px] font-bold text-strong">配信先のパス</span>
          <input
            value={namespace}
            onChange={(event) => setNamespace(event.target.value)}
            maxLength={maxPathChars}
            placeholder="live/obs"
            className="rounded-lg border border-line px-3 py-2 font-mono text-sm focus-visible:outline-2 focus-visible:outline-primary"
          />
          <span className="text-xs leading-relaxed text-muted">
            <span className="font-mono">{app.appId}/</span> の下のパスです。このキーの配信はここに届きます。
          </span>
        </label>
        <label className="flex flex-col gap-1.5">
          <span className="text-[13px] font-bold text-strong">名前（任意）</span>
          <input
            value={name}
            onChange={(event) => setName(event.target.value)}
            maxLength={maxNameChars}
            placeholder="studio-obs"
            className="rounded-lg border border-line px-3 py-2 text-sm focus-visible:outline-2 focus-visible:outline-primary"
          />
        </label>
        <ErrorText message={error} />
        <Alert tone="info">
          作成直後に secret を含む設定が一度だけ表示されます。キーに期限はなく、削除するまで使えます。
        </Alert>
        <Button type="submit" block disabled={busy || namespace === ''}>
          作成して設定を表示
        </Button>
      </form>
    </Card>
  )
}
