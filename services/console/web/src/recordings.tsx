import { lazy, Suspense, useCallback, useEffect, useRef, useState, type FormEvent } from 'react'

import {
  ApiError,
  api,
  describeError,
  formatBytes,
  formatUnixTime,
  recordingFileUrl,
  recordingFrameUrl,
  type ConsoleApp,
  type JobState,
  type PassageHit,
  type Recording,
  type RecordingHits,
  type Transcript,
  type TranscriptSegment
} from './api'
import { PageHeading } from './pages'
import { displayName } from './Sidebar'
import { formatClock, formatTranscriptText, formatTranscriptVtt, speakerName } from './transcript'
import { Badge, Button, Card, ErrorText, LazyBoundary } from './ui'

const RecordingPlayer = lazy(() => import('./recordingPlayer'))

const STATE_LABELS: Record<Recording['state'], string> = {
  starting: '開始中',
  recording: '録画中',
  stopping: '停止中',
  finished: '完了',
  failed: '失敗'
}

const TRANSCRIPT_STATE_LABELS: Record<JobState['state'], string> = {
  waiting: '待機中',
  running: '実行中',
  done: '完了',
  skipped: 'スキップ',
  failed: '失敗'
}

type Playback = { recordingId: string; startMs: number; segmentIndex?: number }
type SelectedHit = { hit: RecordingHits; startMs: number }

type ColumnCount = 2 | 3 | 4

const COLUMN_CHOICES: ColumnCount[] = [2, 3, 4]
const DEFAULT_COLUMNS: ColumnCount = 3
const COLUMN_STORAGE_KEY = 'console.recordings.columns'
const COLUMN_GRID: Record<ColumnCount, string> = {
  2: 'grid-cols-1 md:grid-cols-2',
  3: 'grid-cols-1 md:grid-cols-2 lg:grid-cols-3',
  4: 'grid-cols-1 md:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4'
}

function readColumns(): ColumnCount {
  try {
    const stored = Number(window.localStorage.getItem(COLUMN_STORAGE_KEY))
    if (stored === 2 || stored === 3 || stored === 4) {
      return stored
    }
  } catch {
    // localStorage can be unavailable; fall back to the default.
  }
  return DEFAULT_COLUMNS
}

function storeColumns(columns: ColumnCount) {
  try {
    window.localStorage.setItem(COLUMN_STORAGE_KEY, String(columns))
  } catch {
    // Ignore storage failures; the chosen count still applies for this visit.
  }
}

export function RecordingsPage({ app, relayUrl }: { app: ConsoleApp; relayUrl: string | null }) {
  const [recordings, setRecordings] = useState<Recording[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [loading, setLoading] = useState(false)
  const [query, setQuery] = useState('')
  const [searchedQuery, setSearchedQuery] = useState('')
  const [searchResults, setSearchResults] = useState<RecordingHits[] | null>(null)
  const [searchError, setSearchError] = useState<string | null>(null)
  const [searching, setSearching] = useState(false)
  const [searchSlow, setSearchSlow] = useState(false)
  const [playback, setPlayback] = useState<Playback | null>(null)
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [selectedHit, setSelectedHit] = useState<SelectedHit | null>(null)
  const [columns, setColumns] = useState<ColumnCount>(readColumns)
  const pendingFocusRef = useRef<string | null>(null)

  const load = useCallback(() => {
    let stopped = false
    setLoading(true)
    setError(null)
    api
      .recordings(app.appId)
      .then((answer) => {
        if (!stopped) setRecordings(answer.recordings)
      })
      .catch((reason: unknown) => {
        if (!stopped) setError(describeError(reason))
      })
      .finally(() => {
        if (!stopped) setLoading(false)
      })
    return () => {
      stopped = true
    }
  }, [app.appId])

  useEffect(load, [load])

  const warmUpSearch = useCallback(() => {
    void api.warmUpSearch(app.appId).catch(() => {})
  }, [app.appId])

  useEffect(warmUpSearch, [warmUpSearch])

  useEffect(() => {
    if (!searching) {
      return
    }
    const timer = window.setTimeout(() => setSearchSlow(true), 2000)
    return () => {
      window.clearTimeout(timer)
      setSearchSlow(false)
    }
  }, [searching])

  const selectedRecording = recordings?.find((recording) => recording.id === selectedId) ?? null

  useEffect(() => {
    if (selectedId !== null) {
      return
    }
    const id = pendingFocusRef.current
    if (id === null) {
      return
    }
    pendingFocusRef.current = null
    document.getElementById(`recording-tile-${id}`)?.focus()
  }, [selectedId])

  const closeDetail = () => {
    pendingFocusRef.current = selectedId
    setSelectedId(null)
    setSelectedHit(null)
    setPlayback(null)
  }

  const selectRecording = (id: string) => {
    setSelectedHit(null)
    setPlayback(null)
    setSelectedId(id)
  }

  const changeColumns = (next: ColumnCount) => {
    setColumns(next)
    storeColumns(next)
  }

  const submitSearch = (event: FormEvent) => {
    event.preventDefault()
    const text = query.trim()
    if (text === '' || searching) {
      return
    }
    setSearching(true)
    setSearchError(null)
    setSelectedHit(null)
    setPlayback(null)
    api
      .searchRecordings(app.appId, text)
      .then((answer) => {
        setSearchResults(answer.results)
        setSearchedQuery(text)
      })
      .catch((reason: unknown) => {
        setSearchResults(null)
        setSearchError(describeError(reason))
      })
      .finally(() => {
        setSearching(false)
      })
  }

  const openPassage = (hit: RecordingHits, startMs: number) => {
    const recording = recordings?.find((each) => each.id === hit.recording_id)
    if (!recording) {
      setSelectedId(null)
      setPlayback(null)
      setSelectedHit({ hit, startMs })
      return
    }
    setSelectedHit(null)
    setSelectedId(recording.id)
    setPlayback({ recordingId: recording.id, startMs })
  }

  return (
    <>
      <PageHeading
        title="録画"
        subtitle="この app の room を recorder で録画した MP4 と MoQ の録画"
        aside={
          <Button variant="secondary" size="sm" onClick={load} disabled={loading}>
            再読み込み
          </Button>
        }
      />
      <div className="mb-4 flex items-center gap-2">
        <Badge tone="info">app: {displayName(app)}</Badge>
      </div>
      <Card title="録画を検索" className="mb-4.5">
        <form onSubmit={submitSearch} className="flex gap-2">
          <input
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            onFocus={warmUpSearch}
            placeholder="話された内容や映像で検索"
            aria-label="録画を検索"
            className="flex-1 rounded-lg border border-line px-3 py-2 text-sm focus-visible:outline-2 focus-visible:outline-primary"
          />
          <Button type="submit" variant="secondary" disabled={searching || query.trim() === ''}>
            検索
          </Button>
        </form>
        {searchSlow && (
          <p role="status" className="mt-3 text-sm text-muted">
            検索の準備をしています
          </p>
        )}
        {searchError && (
          <div className="mt-3">
            <ErrorText message={searchError} />
          </div>
        )}
        {searchResults !== null && searchResults.length === 0 && (
          <p className="mt-3 text-sm text-muted">「{searchedQuery}」に一致する発言や映像はありませんでした。</p>
        )}
      </Card>
      {selectedHit && <SearchTranscript appId={app.appId} hit={selectedHit.hit} startMs={selectedHit.startMs} />}
      {searchResults && searchResults.length > 0 && (
        <div className="mb-4.5 flex flex-col gap-4">
          {searchResults.map((hit) => (
            <Card
              key={hit.recording_id}
              title={roomName(hit.room)}
              aside={<span className="text-xs text-muted">{formatUnixTime(hit.recorded_at_ms / 1000)}</span>}
            >
              <ol className="flex flex-col gap-1 text-[13px]">
                {hit.passages.map((passage, index) => (
                  <li key={`${passage.start_ms}-${index}`}>
                    <button
                      type="button"
                      onClick={() => openPassage(hit, passage.start_ms)}
                      className="w-full rounded-md px-2 py-1 text-left hover:bg-brand-50"
                    >
                      <PassageContent appId={app.appId} recordingId={hit.recording_id} passage={passage} />
                    </button>
                  </li>
                ))}
              </ol>
            </Card>
          ))}
        </div>
      )}
      <ErrorText message={error} />
      {recordings && recordings.length === 0 && (
        <p className="py-8 text-center text-sm text-muted">
          録画はまだありません。この app の token で開いた meeting から録画すると、ここに表示されます。
        </p>
      )}
      {selectedRecording && (
        <RecordingDetail
          key={selectedRecording.id}
          appId={app.appId}
          relayUrl={relayUrl}
          recording={selectedRecording}
          playback={playback?.recordingId === selectedRecording.id ? playback : null}
          onSeek={(startMs, segmentIndex) => setPlayback({ recordingId: selectedRecording.id, startMs, segmentIndex })}
          onClose={closeDetail}
        />
      )}
      {recordings && recordings.length > 0 && (
        <>
          <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <span className="text-xs text-muted">列数</span>
              <div
                role="group"
                aria-label="録画の列数"
                className="inline-flex rounded-lg border border-line bg-white p-0.5"
              >
                {COLUMN_CHOICES.map((count) => (
                  <button
                    key={count}
                    type="button"
                    aria-pressed={columns === count}
                    onClick={() => changeColumns(count)}
                    className={`rounded-md px-3 py-1 text-xs font-bold transition-colors focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-primary ${columns === count ? 'bg-brand-50 text-primary' : 'text-muted hover:bg-surface'}`}
                  >
                    {count} 列
                  </button>
                ))}
              </div>
            </div>
            <span className="text-xs text-muted">{recordings.length} 件</span>
          </div>
          <div className={`grid gap-4.5 ${COLUMN_GRID[columns]}`}>
            {recordings.map((recording) => (
              <RecordingTile
                key={recording.id}
                appId={app.appId}
                recording={recording}
                selected={selectedId === recording.id}
                onSelect={() => selectRecording(recording.id)}
              />
            ))}
          </div>
        </>
      )}
    </>
  )
}

function RecordingTile({
  appId,
  recording,
  selected,
  onSelect
}: {
  appId: string
  recording: Recording
  selected: boolean
  onSelect: () => void
}) {
  const [failedCover, setFailedCover] = useState<Recording | null>(null)
  const coverFrame = recording.cover_frame
  const room = roomName(recording.namespace_prefix)
  const summary = recordingSummary(recording)
  const isMoq = recording.format === 'moq'
  return (
    <button
      type="button"
      id={`recording-tile-${recording.id}`}
      aria-current={selected ? 'true' : undefined}
      onClick={onSelect}
      className={`flex h-full w-full flex-col gap-2 rounded-xl border bg-white p-4 text-left shadow-card transition-colors focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary ${selected ? 'border-primary ring-2 ring-primary' : 'border-line hover:border-brand-300 hover:bg-brand-50'}`}
    >
      <span className="block aspect-video w-full shrink-0 overflow-hidden rounded-lg bg-surface">
        {coverFrame !== null && failedCover !== recording && (
          <img
            src={recordingFrameUrl(appId, recording.id, coverFrame)}
            alt=""
            loading="lazy"
            onError={() => setFailedCover(recording)}
            className="h-full w-full object-cover"
          />
        )}
      </span>
      <span className="flex items-start justify-between gap-2">
        <span className="min-w-0 flex-1 text-sm font-bold break-words text-strong">{room}</span>
        <span className="flex shrink-0 items-center gap-1.5">
          {isMoq && <Badge tone="outline">MoQ</Badge>}
          <Badge tone={stateTone(recording.state)}>{STATE_LABELS[recording.state]}</Badge>
        </span>
      </span>
      <span className="text-xs text-muted">
        {formatUnixTime(recording.requested_at_ms === null ? null : recording.requested_at_ms / 1000)}
      </span>
      {recording.transcript && (
        <span className="flex items-center gap-1.5 text-xs text-muted">
          <span>文字起こし</span>
          <Badge tone={transcriptTone(recording.transcript.state)}>
            {TRANSCRIPT_STATE_LABELS[recording.transcript.state]}
          </Badge>
        </span>
      )}
      <span className="mt-auto text-xs text-muted">{summary}</span>
    </button>
  )
}

function RecordingDetail({
  appId,
  relayUrl,
  recording,
  playback,
  onSeek,
  onClose
}: {
  appId: string
  relayUrl: string | null
  recording: Recording
  playback: Playback | null
  onSeek: (startMs: number, segmentIndex: number) => void
  onClose: () => void
}) {
  const [playing, setPlaying] = useState<string | null>(null)
  const [moqOpen, setMoqOpen] = useState(false)
  const [vttUrl, setVttUrl] = useState<string | null>(null)
  const [pendingSeekMs, setPendingSeekMs] = useState<number | null>(null)
  const videoRef = useRef<HTMLVideoElement | null>(null)
  const panelRef = useRef<HTMLDivElement | null>(null)
  const room = roomName(recording.namespace_prefix)
  const summary = recordingSummary(recording)
  const transcriptDone = recording.transcript?.state === 'done'
  const { transcript, failure } = useTranscript(appId, recording.id, transcriptDone)
  const playingComposite = playing === 'composite.mp4'
  const hasComposite = recording.files.some((file) => file.name === 'composite.mp4')
  const isMoq = recording.format === 'moq'

  useEffect(() => {
    const panel = panelRef.current
    if (!panel) {
      return
    }
    panel.focus({ preventScroll: true })
    panel.scrollIntoView({ behavior: 'smooth', block: 'start' })
  }, [])

  useEffect(() => {
    if (!playback || !hasComposite) {
      return
    }
    setPendingSeekMs(playback.startMs)
    setPlaying('composite.mp4')
  }, [playback, hasComposite])

  useEffect(() => {
    if (playback && isMoq) {
      setMoqOpen(true)
    }
  }, [playback, isMoq])

  useEffect(() => {
    if (pendingSeekMs === null || !playingComposite) {
      return
    }
    const video = videoRef.current
    if (!video) {
      return
    }
    const seek = () => {
      video.currentTime = pendingSeekMs / 1000
      setPendingSeekMs(null)
    }
    if (video.readyState >= 1) {
      seek()
      return
    }
    video.addEventListener('loadedmetadata', seek, { once: true })
    return () => video.removeEventListener('loadedmetadata', seek)
  }, [pendingSeekMs, playingComposite])

  useEffect(() => {
    if (!playingComposite || !transcript) {
      setVttUrl(null)
      return
    }
    const url = URL.createObjectURL(
      new Blob([formatTranscriptVtt(transcript.segments, recording.namespace_prefix)], {
        type: 'text/vtt;charset=utf-8'
      })
    )
    setVttUrl(url)
    return () => URL.revokeObjectURL(url)
  }, [playingComposite, recording.namespace_prefix, transcript])

  const highlightedIndex =
    playback && transcript ? (playback.segmentIndex ?? passageSegmentIndex(transcript.segments, playback.startMs)) : -1

  return (
    <div ref={panelRef} id={`recording-${recording.id}`} tabIndex={-1} className="scroll-mt-7 focus:outline-none">
      <Card
        title={room}
        className="mb-4.5"
        aside={
          <div className="flex flex-wrap items-center gap-2 text-xs text-muted">
            <span>{formatUnixTime(recording.requested_at_ms === null ? null : recording.requested_at_ms / 1000)}</span>
            {isMoq && <Badge tone="outline">MoQ</Badge>}
            <Badge tone={stateTone(recording.state)}>{STATE_LABELS[recording.state]}</Badge>
            <Button variant="secondary" size="sm" onClick={onClose}>
              閉じる
            </Button>
          </div>
        }
      >
        {recording.error && <ErrorText message={recording.error} />}
        {recording.members
          .filter((member) => member.error)
          .map((member) => (
            <ErrorText
              key={`${member.namespace}-${member.started_at_ms}`}
              message={`${member.namespace}: ${member.error}`}
            />
          ))}
        <p className="mb-2 text-xs text-muted">
          {summary} · <span className="font-mono">{recording.id}</span>
        </p>
        {recording.transcript && (
          <p className="mb-2 flex items-center gap-2 text-xs text-muted">
            <span>文字起こし</span>
            <Badge tone={transcriptTone(recording.transcript.state)}>
              {TRANSCRIPT_STATE_LABELS[recording.transcript.state]}
            </Badge>
          </p>
        )}
        {isMoq ? (
          <div>
            {moqOpen ? (
              <LazyBoundary
                fallback={
                  <div className="rounded-lg border border-line bg-surface px-4 py-3 text-center text-[13px] text-muted">
                    <p>録画プレーヤーを読み込めませんでした。ページを再読み込みしてください。</p>
                    <div className="mt-2 flex justify-center">
                      <Button variant="secondary" size="sm" onClick={() => window.location.reload()}>
                        再読み込み
                      </Button>
                    </div>
                  </div>
                }
              >
                <Suspense fallback={<p className="py-4 text-center text-sm text-muted">読み込んでいます…</p>}>
                  <RecordingPlayer appId={appId} relayUrl={relayUrl} recordingId={recording.id} playback={playback} />
                </Suspense>
              </LazyBoundary>
            ) : recording.state === 'finished' ? (
              <Button variant="secondary" size="sm" onClick={() => setMoqOpen(true)}>
                再生
              </Button>
            ) : (
              <p className="text-xs text-muted">録画が完了すると再生できます。</p>
            )}
          </div>
        ) : (
          <table className="w-full text-left text-[13px]">
            <tbody>
              {recording.files.map((file) => {
                const url = recordingFileUrl(appId, recording.id, file.name)
                return (
                  <tr key={file.name} className="border-b border-divider align-top last:border-0">
                    <td className="py-2 pr-4">
                      <p className="font-mono text-xs break-all text-strong">{fileLabel(recording, file.name)}</p>
                      {playing === file.name && (
                        <video
                          ref={videoRef}
                          className="mt-2 w-full max-w-[640px] rounded-lg bg-black"
                          src={url}
                          controls
                          autoPlay
                        >
                          {file.name === 'composite.mp4' && vttUrl && (
                            <track kind="subtitles" src={vttUrl} label="文字起こし" srcLang="ja" default />
                          )}
                        </video>
                      )}
                    </td>
                    <td className="w-20 py-2 pr-4 text-right text-xs text-body tabular-nums">
                      {formatBytes(file.size_bytes)}
                    </td>
                    <td className="w-40 py-2 text-right whitespace-nowrap">
                      <Button
                        variant="ghost"
                        size="sm"
                        onClick={() => {
                          const next = playing === file.name ? null : file.name
                          setPlaying(next)
                          if (next !== 'composite.mp4') {
                            setPendingSeekMs(null)
                          }
                        }}
                      >
                        {playing === file.name ? '閉じる' : '再生'}
                      </Button>
                      <a className="px-2 text-[13px] text-primary hover:underline" href={url}>
                        開く
                      </a>
                    </td>
                  </tr>
                )
              })}
            </tbody>
          </table>
        )}
        {transcriptDone && (
          <section className="mt-4 border-t border-divider pt-4">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h3 className="text-sm font-bold text-strong">文字起こし</h3>
              {transcript && (
                <div className="flex items-center gap-2">
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() =>
                      downloadText(
                        `transcript-${recording.id}.txt`,
                        formatTranscriptText(transcript.segments, recording.namespace_prefix),
                        'text/plain;charset=utf-8'
                      )
                    }
                  >
                    テキスト（.txt）
                  </Button>
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() =>
                      downloadText(
                        `transcript-${recording.id}.vtt`,
                        formatTranscriptVtt(transcript.segments, recording.namespace_prefix),
                        'text/vtt;charset=utf-8'
                      )
                    }
                  >
                    字幕（.vtt）
                  </Button>
                </div>
              )}
            </div>
            <ErrorText message={failure ? describeError(failure) : null} />
            {transcript && transcript.segments.length > 0 && (
              <TranscriptList
                segments={transcript.segments}
                room={recording.namespace_prefix}
                highlightedIndex={highlightedIndex}
                onSeek={isMoq || hasComposite ? onSeek : undefined}
              />
            )}
            {transcriptDone && !transcript && !failure && <p className="mt-2 text-xs text-muted">読み込み中…</p>}
          </section>
        )}
      </Card>
    </div>
  )
}

function TranscriptList({
  segments,
  room,
  highlightedIndex = -1,
  onSeek
}: {
  segments: TranscriptSegment[]
  room: string
  highlightedIndex?: number
  onSeek?: (startMs: number, segmentIndex: number) => void
}) {
  const highlightedRef = useRef<HTMLLIElement | null>(null)
  const clickedIndexRef = useRef(-1)

  useEffect(() => {
    // A clicked line is already in view; scrolling to it would move the page under the pointer.
    if (highlightedIndex !== clickedIndexRef.current) {
      highlightedRef.current?.scrollIntoView({ behavior: 'smooth', block: 'center' })
    }
    clickedIndexRef.current = -1
  }, [highlightedIndex, segments])

  return (
    <ol className="mt-2 flex flex-col gap-1 text-[13px]">
      {segments.map((segment, index) => {
        const line = (
          <>
            <span className="shrink-0 font-mono text-xs text-muted tabular-nums">{formatClock(segment.start_ms)}</span>
            <span className="shrink-0 font-bold text-strong">{speakerName(segment.speaker, room)}</span>
            <span className="text-body">{segment.text}</span>
          </>
        )
        return (
          <li
            key={`${segment.start_ms}-${index}`}
            ref={index === highlightedIndex ? highlightedRef : undefined}
            className={`flex gap-2${index === highlightedIndex ? ' -mx-2 rounded-md bg-brand-50 px-2' : ''}`}
          >
            {onSeek ? (
              <button
                type="button"
                onMouseDown={(event) => {
                  // A button keeps an earlier selection on click, so drop it: what is selected at the click
                  // is then this gesture's own. Shift extends a selection and keeps it.
                  if (!event.shiftKey) {
                    window.getSelection()?.removeAllRanges()
                  }
                }}
                onClick={(event) => {
                  // A mouse drag that selected text also ends in a click; a key press (detail 0) never does.
                  if (event.detail > 0 && window.getSelection()?.toString()) {
                    return
                  }
                  clickedIndexRef.current = index
                  onSeek(segment.start_ms, index)
                }}
                className="flex flex-1 gap-2 rounded-md text-left select-text hover:bg-brand-50"
              >
                {line}
              </button>
            ) : (
              line
            )}
          </li>
        )
      })}
    </ol>
  )
}

function passageSegmentIndex(segments: TranscriptSegment[], startMs: number): number {
  let found = -1
  for (let index = 0; index < segments.length; index += 1) {
    if (segments[index].start_ms <= startMs) {
      found = index
    }
  }
  return found
}

function visualSourceName(source: string): string {
  const segments = source.split('/')
  if (segments.length < 2) {
    return source
  }
  return `${segments[segments.length - 2]} (${segments[segments.length - 1]})`
}

function PassageContent({ appId, recordingId, passage }: { appId: string; recordingId: string; passage: PassageHit }) {
  if (passage.kind === 'visual') {
    return (
      <span className="flex items-center gap-3">
        {passage.thumbnail !== undefined && (
          <img
            src={recordingFrameUrl(appId, recordingId, passage.thumbnail)}
            alt=""
            loading="lazy"
            onError={(event) => {
              event.currentTarget.hidden = true
            }}
            className="aspect-video w-40 shrink-0 rounded-md border border-divider bg-black object-cover"
          />
        )}
        <span>
          <span className="font-mono text-xs text-muted tabular-nums">[{formatClock(passage.start_ms)}]</span>{' '}
          <span className="font-bold text-strong">映像</span>
          {passage.source !== undefined && (
            <>
              {' '}
              <span className="text-body">{visualSourceName(passage.source)}</span>
            </>
          )}
        </span>
      </span>
    )
  }
  return (
    <>
      <span className="font-mono text-xs text-muted tabular-nums">[{formatClock(passage.start_ms)}]</span>
      {passage.speaker !== undefined && (
        <>
          {' '}
          <span className="font-bold text-strong">{passage.speaker}:</span>
        </>
      )}
      {passage.text !== undefined && (
        <>
          {' '}
          <span className="text-body">{passage.text}</span>
        </>
      )}
    </>
  )
}

function useTranscript(appId: string, id: string, enabled = true) {
  const [transcript, setTranscript] = useState<Transcript | null>(null)
  const [failure, setFailure] = useState<unknown>(null)

  useEffect(() => {
    setTranscript(null)
    setFailure(null)
    if (!enabled) {
      return
    }
    let stopped = false
    api
      .transcript(appId, id)
      .then((answer) => {
        if (!stopped) setTranscript(answer)
      })
      .catch((reason: unknown) => {
        if (!stopped) setFailure(reason)
      })
    return () => {
      stopped = true
    }
  }, [appId, id, enabled])

  return { transcript, failure }
}

function SearchTranscript({ appId, hit, startMs }: { appId: string; hit: RecordingHits; startMs: number }) {
  const { transcript, failure } = useTranscript(appId, hit.recording_id)
  const missing = failure instanceof ApiError && failure.code === 'no_transcript'

  const highlightedIndex = transcript ? passageSegmentIndex(transcript.segments, startMs) : -1

  return (
    <Card
      title={`${roomName(hit.room)} の文字起こし`}
      aside={<span className="text-xs text-muted">{formatUnixTime(hit.recorded_at_ms / 1000)}</span>}
      className="mb-4.5"
    >
      <ErrorText message={failure && !missing ? describeError(failure) : null} />
      {transcript && transcript.segments.length > 0 && (
        <TranscriptList segments={transcript.segments} room={hit.room} highlightedIndex={highlightedIndex} />
      )}
      {transcript && transcript.segments.length === 0 && <p className="text-xs text-muted">文字起こしはありません。</p>}
      {missing && (
        <>
          <p className="text-xs text-muted">全文の文字起こしはまだありません。検索に一致した箇所だけ表示します。</p>
          <ol className="mt-2 flex flex-col gap-1 text-[13px]">
            {hit.passages.map((passage, index) => (
              <li key={`${passage.start_ms}-${index}`}>
                <PassageContent appId={appId} recordingId={hit.recording_id} passage={passage} />
              </li>
            ))}
          </ol>
        </>
      )}
      {!transcript && !failure && <p className="text-xs text-muted">読み込み中…</p>}
    </Card>
  )
}

function stateTone(state: Recording['state']): 'success' | 'danger' | 'neutral' {
  if (state === 'finished') {
    return 'success'
  }
  return state === 'failed' ? 'danger' : 'neutral'
}

function transcriptTone(state: JobState['state']): 'success' | 'info' | 'neutral' {
  if (state === 'done') {
    return 'success'
  }
  return state === 'running' ? 'info' : 'neutral'
}

function downloadText(name: string, content: string, type: string) {
  const url = URL.createObjectURL(new Blob([content], { type }))
  const anchor = document.createElement('a')
  anchor.href = url
  anchor.download = name
  anchor.click()
  setTimeout(() => URL.revokeObjectURL(url), 0)
}

function roomName(namespace: string): string {
  return namespace.split('/').slice(1).join('/')
}

function recordingSummary(recording: Recording): string {
  const total = recording.files.reduce((sum, file) => sum + file.size_bytes, 0)
  const files = recording.format === 'moq' ? '' : ` · ${recording.files.length} ファイル · ${formatBytes(total)}`
  return `${recording.members.length} 人${files}`
}

function fileLabel(recording: Recording, name: string): string {
  if (name === 'composite.mp4') {
    return '全員を 1 つにまとめた動画（composite.mp4）'
  }
  return name.startsWith(`${recording.namespace_prefix}/`) ? name.slice(recording.namespace_prefix.length + 1) : name
}
