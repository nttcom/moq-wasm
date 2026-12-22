import { useCallback, useEffect, useRef, useState } from 'react'

import {
  EMPTY_SNAPSHOT,
  RecordingPlayback,
  type PlayerPhase,
  type PlayerSnapshot,
  type SourceSnapshot,
  type TileSnapshot
} from './recordingPlayback'
import { Button } from './ui'

const PHASE_LABELS: Record<PlayerPhase, string> = {
  opening: '録画を開いています…',
  loading: '録画を読み込んでいます…',
  paused: '一時停止中',
  buffering: 'バッファリング中…',
  playing: '再生中',
  finished: '再生終了',
  empty: '再生できる映像がありません',
  error: '再生できませんでした'
}

type Props = {
  appId: string
  relayUrl: string | null
  recordingId: string
  /** Each new object seeks, also to the same position again. */
  playback: { startMs: number } | null
}

export default function RecordingPlayer({ appId, relayUrl, recordingId, playback: requested }: Props) {
  const [attempt, setAttempt] = useState(0)
  const [snapshot, setSnapshot] = useState<PlayerSnapshot>(EMPTY_SNAPSHOT)
  const playbackRef = useRef<RecordingPlayback | null>(null)
  const requestedRef = useRef(requested)

  useEffect(() => {
    setSnapshot(EMPTY_SNAPSHOT)
    const playback = new RecordingPlayback({
      appId,
      relayUrl,
      recordingId,
      startMs: requestedRef.current?.startMs ?? null,
      onChange: setSnapshot
    })
    playbackRef.current = playback
    void playback.open()
    return () => {
      if (playbackRef.current === playback) {
        playbackRef.current = null
      }
      playback.close()
    }
  }, [appId, relayUrl, recordingId, attempt])

  useEffect(() => {
    requestedRef.current = requested
    if (requested) playbackRef.current?.seekToMs(requested.startMs)
  }, [requested])

  const seekFromStart = useCallback((seconds: number) => {
    playbackRef.current?.seekFromStart(seconds)
  }, [])

  const range = snapshot.range
  const totalSeconds = range ? Math.max(0, (range.endMicros - range.startMicros) / 1_000_000) : 0
  const at = snapshot.positionMicros ?? range?.startMicros
  const elapsedSeconds =
    range && at !== undefined ? Math.min(Math.max(0, (at - range.startMicros) / 1_000_000), totalSeconds) : 0
  const controllable = range !== undefined && snapshot.error === null
  const visibleTiles = snapshot.tiles.filter((tile) => !tile.hidden).length
  const columns = Math.max(1, Math.ceil(Math.sqrt(Math.max(1, visibleTiles))))

  return (
    <div className="flex flex-col gap-3">
      {snapshot.tiles.length > 0 && (
        <div className="grid gap-3" style={{ gridTemplateColumns: `repeat(${columns}, minmax(0, 1fr))` }}>
          {snapshot.tiles.map((tile) => (
            <TileView key={tile.key} tile={tile} />
          ))}
        </div>
      )}
      <div className="flex flex-col gap-2 rounded-lg border border-line bg-surface px-3 py-2.5">
        <div className="flex items-center gap-3">
          <Button
            variant="secondary"
            size="sm"
            disabled={!controllable}
            onClick={() => playbackRef.current?.togglePlay()}
          >
            {snapshot.paused ? '再生' : '一時停止'}
          </Button>
          <SeekBar
            max={totalSeconds}
            value={elapsedSeconds}
            disabled={!controllable || totalSeconds <= 0}
            onSeek={seekFromStart}
          />
          <span className="shrink-0 font-mono text-xs text-muted tabular-nums">
            {clock(elapsedSeconds)} / {clock(totalSeconds)}
          </span>
        </div>
        {snapshot.error !== null ? (
          <div className="flex items-center justify-between gap-3">
            <p role="alert" className="text-[13px] text-danger">
              {snapshot.error}
            </p>
            <Button variant="secondary" size="sm" onClick={() => setAttempt((count) => count + 1)}>
              再試行
            </Button>
          </div>
        ) : (
          <p role="status" className="text-xs text-muted">
            {PHASE_LABELS[snapshot.phase]}
          </p>
        )}
      </div>
    </div>
  )
}

function TileView({ tile }: { tile: TileSnapshot }) {
  const label = tile.content === 'camera' ? tile.participant : `${tile.participant} · 画面共有`
  return (
    <div
      hidden={tile.hidden}
      className={`relative aspect-video w-full overflow-hidden rounded-lg bg-navy-deep ${tile.caption ? 'ring-2 ring-success' : ''}`}
    >
      <div className="absolute inset-0 grid place-items-center">
        <span className="grid size-14 place-items-center rounded-full bg-white/15 text-xl font-bold text-white">
          {tile.participant.slice(0, 1).toUpperCase()}
        </span>
      </div>
      {tile.sources.map((source) => (
        <SourceView key={source.key} source={source} />
      ))}
      {tile.caption && (
        <p className="pointer-events-none absolute bottom-9 left-1/2 max-w-[90%] -translate-x-1/2 rounded-md bg-black/70 px-3 py-1 text-center text-sm text-white">
          {tile.caption}
        </p>
      )}
      <span className="pointer-events-none absolute bottom-2 left-2 max-w-[70%] truncate rounded bg-black/60 px-2 py-0.5 text-xs font-medium text-white">
        {label}
      </span>
      {tile.state && (
        <span className="pointer-events-none absolute right-2 bottom-2 max-w-[60%] truncate rounded bg-black/60 px-1.5 py-0.5 text-[11px] text-white">
          {tile.state}
        </span>
      )}
    </div>
  )
}

function SourceView({ source }: { source: SourceSnapshot }) {
  const hostRef = useRef<HTMLDivElement | null>(null)
  useEffect(() => {
    const host = hostRef.current
    if (!host) return
    host.append(source.container)
    return () => {
      if (source.container.parentElement === host) {
        host.removeChild(source.container)
      }
    }
  }, [source.container])
  return <div ref={hostRef} className="absolute inset-0" />
}

function SeekBar({
  max,
  value,
  disabled,
  onSeek
}: {
  max: number
  value: number
  disabled: boolean
  onSeek: (seconds: number) => void
}) {
  const [dragged, setDragged] = useState<number | null>(null)
  const inputRef = useRef<HTMLInputElement | null>(null)

  useEffect(() => {
    const input = inputRef.current
    if (!input) return
    const commit = () => {
      setDragged(null)
      onSeek(input.valueAsNumber)
    }
    input.addEventListener('change', commit)
    return () => input.removeEventListener('change', commit)
  }, [onSeek])

  const shown = dragged ?? value
  return (
    <input
      ref={inputRef}
      type="range"
      min={0}
      max={max}
      step="any"
      value={Math.min(Math.max(shown, 0), max)}
      disabled={disabled}
      aria-label="再生位置"
      aria-valuetext={`${clock(shown)} / ${clock(max)}`}
      onChange={(event) => setDragged(event.target.valueAsNumber)}
      onPointerUp={() => requestAnimationFrame(() => setDragged(null))}
      onPointerCancel={() => setDragged(null)}
      className="min-w-0 flex-1 accent-primary"
    />
  )
}

function clock(seconds: number): string {
  const whole = Math.max(0, Math.floor(seconds))
  const minutes = String(Math.floor(whole / 60) % 60).padStart(2, '0')
  const rest = `${minutes}:${String(whole % 60).padStart(2, '0')}`
  return whole >= 3600 ? `${Math.floor(whole / 3600)}:${rest}` : rest
}
