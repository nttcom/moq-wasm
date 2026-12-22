import { useEffect, useRef, useState } from 'react'

import { MoqSession, type MoqNamespaceWatch } from 'moq-wasm'
import 'moq-wasm/element'
import type { MoqPlayerElement } from 'moq-wasm/element'
import 'moq-wasm/media/player.css'

import { api, describeError, type ConsoleApp, type StreamKey } from './api'
import { Badge, Button, Card } from './ui'

const PREVIEW_TOKEN_TTL_SECONDS = 300

type Status = 'connecting' | 'ready' | 'error'

type LiveBroadcast = {
  key: string
  namespace: string[]
  version: number
}

type Props = {
  app: ConsoleApp
  relayUrl: string | null
  streamKeys: StreamKey[]
}

export default function BroadcastPreview({ app, relayUrl, streamKeys }: Props) {
  const [status, setStatus] = useState<Status>('connecting')
  const [error, setError] = useState<string | null>(null)
  const [session, setSession] = useState<MoqSession | null>(null)
  const [live, setLive] = useState<LiveBroadcast[]>([])

  useEffect(() => {
    setStatus('connecting')
    setError(null)
    setSession(null)
    setLive([])
    if (!relayUrl) {
      setError('配信をプレビューする relay の URL が設定されていません。')
      setStatus('error')
      return
    }
    if (!('WebTransport' in window)) {
      setError('このブラウザは WebTransport に対応していないため、配信をプレビューできません。')
      setStatus('error')
      return
    }

    let stopped = false
    let connectedSession: MoqSession | undefined
    let watch: MoqNamespaceWatch | undefined
    let tokenError: string | null = null

    const run = async () => {
      try {
        const token = async () => {
          try {
            return (await api.issueToken(app.appId, { subscribe: '', ttlSeconds: PREVIEW_TOKEN_TTL_SECONDS })).token
          } catch (caught) {
            tokenError = describeError(caught)
            throw caught
          }
        }
        connectedSession = await MoqSession.connect(relayUrl, { token })
        if (stopped) {
          connectedSession.close()
          return
        }
        const connected = connectedSession
        setSession(connected)
        void connected.closed.then(() => {
          if (stopped) return
          setSession(null)
          setLive([])
          setError('relay との接続が切れました。')
          setStatus('error')
        })
        watch = await connected.watchNamespaces([app.appId])
        if (stopped) {
          await watch.close()
          connected.close()
          return
        }
        setStatus('ready')
        try {
          for await (const event of watch) {
            if (stopped) break
            const key = event.namespace.join('/')
            if (event.kind === 'withdrawn') {
              setLive((current) => current.filter((entry) => entry.key !== key))
              continue
            }
            if (!isLiveBroadcast(app.appId, event.namespace)) continue
            setLive((current) => {
              const previous = current.find((entry) => entry.key === key)
              const next: LiveBroadcast = {
                key,
                namespace: event.namespace,
                version: (previous?.version ?? 0) + 1
              }
              return [...current.filter((entry) => entry.key !== key), next].sort((left, right) =>
                left.key.localeCompare(right.key)
              )
            })
          }
        } catch (caught) {
          if (stopped || !connected.isOpen) return
          setSession(null)
          setLive([])
          setError(`relay から配信一覧を取得できませんでした。${errorDetail(caught)}`)
          setStatus('error')
        }
      } catch (caught) {
        if (stopped) return
        connectedSession?.close()
        setSession(null)
        setLive([])
        if (tokenError) {
          setError(`プレビュー用のトークンを発行できませんでした。${tokenError}`)
        } else {
          setError(`relay に接続できませんでした。${errorDetail(caught)}`)
        }
        setStatus('error')
      }
    }
    void run()

    return () => {
      stopped = true
      void watch?.close().catch(() => undefined)
      connectedSession?.close()
    }
  }, [app.appId, relayUrl])

  return (
    <Card title="配信中" aside={live.length > 0 ? <Badge tone="success" dot>{`${live.length} 件`}</Badge> : undefined}>
      {error && <p className="text-[13px] text-danger">{error}</p>}
      {!error && status === 'connecting' && (
        <p className="py-4 text-center text-sm text-muted">配信中のストリームを確認しています…</p>
      )}
      {!error && status === 'ready' && live.length === 0 && (
        <p className="py-4 text-center text-sm text-muted">現在配信中のストリームはありません。</p>
      )}
      {session && live.length > 0 && (
        <div className="grid grid-cols-[repeat(auto-fit,minmax(280px,1fr))] gap-4">
          {live.map((entry) => {
            const path = entry.namespace.slice(1).join('/')
            const streamKey = streamKeys.find((key) => key.namespace === path)
            return (
              <LivePreviewCard
                key={`${entry.key}:${entry.version}`}
                session={session}
                namespace={entry.namespace}
                path={path}
                streamKeyName={streamKey ? (streamKey.name ?? streamKey.keyId) : null}
              />
            )
          })}
        </div>
      )}
    </Card>
  )
}

function LivePreviewCard({
  session,
  namespace,
  path,
  streamKeyName
}: {
  session: MoqSession
  namespace: string[]
  path: string
  streamKeyName: string | null
}) {
  const stage = useRef<HTMLDivElement>(null)
  const playerElement = useRef<MoqPlayerElement | undefined>(undefined)
  const mutedRef = useRef(true)
  const [muted, setMuted] = useState(true)
  const namespaceKey = namespace.join('/')

  useEffect(() => {
    const element = document.createElement('moq-player') as MoqPlayerElement
    const applyVolume = () => element.player?.setVolume(mutedRef.current ? 0 : 1)
    element.setAttribute('namespace', namespaceKey)
    element.addEventListener('statechange', applyVolume)
    element.addEventListener('liveframe', applyVolume)
    element.session = session
    stage.current?.append(element)
    playerElement.current = element
    applyVolume()
    return () => {
      element.removeEventListener('statechange', applyVolume)
      element.removeEventListener('liveframe', applyVolume)
      element.session = undefined
      element.remove()
      playerElement.current = undefined
    }
  }, [session, namespaceKey])

  const toggleMuted = () => {
    mutedRef.current = !mutedRef.current
    setMuted(mutedRef.current)
    playerElement.current?.player?.setVolume(mutedRef.current ? 0 : 1)
  }

  return (
    <div className="overflow-hidden rounded-lg border border-line">
      <div ref={stage} className="broadcast-preview-stage" />
      <div className="flex items-center justify-between gap-3 border-t border-line bg-white px-3.5 py-2.5">
        <div className="min-w-0">
          <p className="truncate font-mono text-[13px] text-strong">{path}</p>
          {streamKeyName && <p className="truncate text-xs text-muted">ストリームキー: {streamKeyName}</p>}
        </div>
        <Button variant="secondary" size="sm" onClick={toggleMuted} aria-pressed={!muted}>
          {muted ? '音声を出す' : 'ミュート'}
        </Button>
      </div>
    </div>
  )
}

/// Recorder replays (`<room>/recordings/<id>/...`) and bot namespaces
/// (`<room>/bots/<type>`) are announced under the app but are not live broadcasts.
function isLiveBroadcast(appId: string, namespace: string[]): boolean {
  if (namespace.length < 2 || namespace[0] !== appId) return false
  if (namespace.some((part, index) => part === 'recordings' && index + 1 < namespace.length)) return false
  if (namespace.length >= 3 && namespace[namespace.length - 2] === 'bots') return false
  return true
}

function errorDetail(error: unknown): string {
  const message = error instanceof Error ? error.message : String(error)
  return message ? `（${message}）` : ''
}
