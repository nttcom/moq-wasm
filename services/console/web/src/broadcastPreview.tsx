import { useEffect, useRef, useState } from 'react'

import { MoqSession, type MoqNamespaceWatch } from 'moq-wasm'
import 'moq-wasm/element'
import type { MoqPlayerElement } from 'moq-wasm/element'
import 'moq-wasm/media/player.css'

import { ApiError, api, describeError, type ConsoleApp, type StreamKey } from './api'
import { Badge, Button, Card } from './ui'

const PREVIEW_TOKEN_TTL_SECONDS = 300
const RECONNECT_INITIAL_DELAY_MS = 1000
const RECONNECT_MAX_DELAY_MS = 30000
const RECONNECT_STABLE_MS = 30000

type Status = 'connecting' | 'ready' | 'reconnecting' | 'error'

type LiveBroadcast = {
  id: number
  key: string
  namespace: string[]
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
  const nextLiveId = useRef(0)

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
    let activeWatch: MoqNamespaceWatch | undefined
    let retryTimer: ReturnType<typeof setTimeout> | undefined
    let retryWake: (() => void) | undefined

    const wait = (delay: number) =>
      new Promise<void>((resolve) => {
        retryWake = resolve
        retryTimer = setTimeout(() => {
          retryTimer = undefined
          retryWake = undefined
          resolve()
        }, delay)
      })

    const run = async () => {
      let backoff = RECONNECT_INITIAL_DELAY_MS
      let reconnecting = false

      while (!stopped) {
        let tokenError: string | null = null
        let tokenRejected = false
        let session: MoqSession | undefined
        try {
          const token = async () => {
            try {
              return (await api.issueToken(app.appId, { subscribe: '', ttlSeconds: PREVIEW_TOKEN_TTL_SECONDS })).token
            } catch (caught) {
              tokenError = describeError(caught)
              tokenRejected = caught instanceof ApiError && caught.status >= 400 && caught.status < 500
              throw caught
            }
          }
          session = await MoqSession.connect(relayUrl, { token })
        } catch (caught) {
          if (stopped) return
          if (tokenRejected) {
            setError(`プレビュー用のトークンを発行できませんでした。${tokenError}`)
            setStatus('error')
            return
          }
          if (reconnecting) {
            await wait(backoff)
            backoff = Math.min(backoff * 2, RECONNECT_MAX_DELAY_MS)
            continue
          }
          if (tokenError) {
            setError(`プレビュー用のトークンを発行できませんでした。${tokenError}`)
          } else {
            setError(`relay に接続できませんでした。${errorDetail(caught)}`)
          }
          setStatus('error')
          return
        }
        if (stopped) {
          session.close()
          return
        }
        connectedSession = session
        setSession(session)

        let watch: MoqNamespaceWatch | undefined
        let watchError: unknown
        let watchFailed = false
        try {
          watch = await session.watchNamespaces([app.appId])
        } catch (caught) {
          watchFailed = true
          watchError = caught
        }
        if (stopped) {
          void watch?.close().catch(() => undefined)
          session.close()
          return
        }
        if (watch) {
          activeWatch = watch
          setStatus('ready')
          setError(null)
          reconnecting = false
          const stableTimer = setTimeout(() => {
            backoff = RECONNECT_INITIAL_DELAY_MS
          }, RECONNECT_STABLE_MS)
          try {
            for await (const event of watch) {
              if (stopped) break
              const key = event.namespace.join('/')
              if (event.kind === 'withdrawn') {
                setLive((current) => current.filter((entry) => entry.key !== key))
                continue
              }
              if (!isLiveBroadcast(app.appId, event.namespace)) continue
              nextLiveId.current += 1
              const id = nextLiveId.current
              setLive((current) => {
                const next: LiveBroadcast = { id, key, namespace: event.namespace }
                return [...current.filter((entry) => entry.key !== key), next].sort((left, right) =>
                  left.key.localeCompare(right.key)
                )
              })
            }
          } catch (caught) {
            watchFailed = true
            watchError = caught
          } finally {
            clearTimeout(stableTimer)
          }
        }
        if (stopped) return
        if (watchFailed && session.isOpen) {
          // The relay rejected the watch while the session stayed open.
          activeWatch = undefined
          void watch?.close().catch(() => undefined)
          connectedSession = undefined
          setSession(null)
          setLive([])
          session.close()
          setError(`配信中のストリームを確認できませんでした。${errorDetail(watchError)}`)
          setStatus('error')
          return
        }
        activeWatch = undefined
        void watch?.close().catch(() => undefined)
        connectedSession = undefined
        setSession(null)
        setLive([])
        session.close()
        reconnecting = true
        setStatus('reconnecting')
        setError(null)
        await wait(backoff)
        backoff = Math.min(backoff * 2, RECONNECT_MAX_DELAY_MS)
      }
    }
    void run()

    return () => {
      stopped = true
      if (retryTimer !== undefined) clearTimeout(retryTimer)
      retryWake?.()
      void activeWatch?.close().catch(() => undefined)
      connectedSession?.close()
    }
  }, [app.appId, relayUrl])

  return (
    <Card title="配信中" aside={live.length > 0 ? <Badge tone="success" dot>{`${live.length} 件`}</Badge> : undefined}>
      {error && <p className="text-[13px] text-danger">{error}</p>}
      {!error && status === 'connecting' && (
        <p className="py-4 text-center text-sm text-muted">配信中のストリームを確認しています…</p>
      )}
      {!error && status === 'reconnecting' && <p className="py-4 text-center text-sm text-muted">再接続中…</p>}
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
                key={`${entry.key}:${entry.id}`}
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
  const [playerError, setPlayerError] = useState(false)
  const namespaceKey = namespace.join('/')

  useEffect(() => {
    setPlayerError(false)
    const element = document.createElement('moq-player') as MoqPlayerElement
    const applyVolume = () => element.player?.setVolume(mutedRef.current ? 0 : 1)
    const onError = () => setPlayerError(true)
    element.setAttribute('namespace', namespaceKey)
    element.addEventListener('statechange', applyVolume)
    element.addEventListener('liveframe', applyVolume)
    element.addEventListener('error', onError)
    element.session = session
    stage.current?.append(element)
    playerElement.current = element
    applyVolume()
    return () => {
      element.removeEventListener('statechange', applyVolume)
      element.removeEventListener('liveframe', applyVolume)
      element.removeEventListener('error', onError)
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
      <div className="relative">
        <div ref={stage} className="broadcast-preview-stage" />
        {playerError && (
          <p className="absolute inset-0 grid place-items-center bg-navy-deep px-4 text-center text-sm text-white">
            この配信を再生できませんでした。
          </p>
        )}
      </div>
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
/// (`.../bots/...`) are announced under the app but are not live broadcasts.
function isLiveBroadcast(appId: string, namespace: string[]): boolean {
  if (namespace.length < 2 || namespace[0] !== appId) return false
  return !namespace.some((part, index) => index + 1 < namespace.length && (part === 'recordings' || part === 'bots'))
}

function errorDetail(error: unknown): string {
  const message = error instanceof Error ? error.message : String(error)
  return message ? `（${message}）` : ''
}
