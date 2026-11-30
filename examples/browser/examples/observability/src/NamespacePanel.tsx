import { useEffect, useState } from 'react'
import { type NamespaceSummary, type PublishedNamespaces, fetchNamespaces } from './api'
import { relativeNamespace } from './topology'
import { t } from '../../../utils/i18n'

export const NAMESPACE_PANEL_WIDTH = 420
const LIVE_REFRESH_MS = 10_000
const LIVE_TOLERANCE_MS = 3_000

interface Props {
  spanMs: number
  toMs: number
  live: boolean
  onPick: (summary: NamespaceSummary, stillPublished: boolean) => void
  onClose: () => void
}

function timeOf(ms: number, withDate: boolean): string {
  return new Date(ms).toLocaleString([], {
    ...(withDate ? { month: '2-digit', day: '2-digit' } : {}),
    hour: '2-digit',
    minute: '2-digit'
  })
}

export function NamespacePanel({ spanMs, toMs, live, onPick, onClose }: Props) {
  const [result, setResult] = useState<PublishedNamespaces | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [search, setSearch] = useState('')
  const queryToMs = live ? Math.floor(toMs / LIVE_REFRESH_MS) * LIVE_REFRESH_MS : toMs
  const queryFromMs = queryToMs - spanMs

  useEffect(() => {
    let cancelled = false
    fetchNamespaces(queryFromMs, queryToMs)
      .then((next) => {
        if (cancelled) return
        setResult(next)
        setError(null)
      })
      .catch((reason: unknown) => {
        if (!cancelled) setError(String(reason))
      })
    return () => {
      cancelled = true
    }
  }, [queryFromMs, queryToMs])

  const spansDays = spanMs > 86_400_000
  const needle = search.trim().toLowerCase()
  const rows = (result?.namespaces ?? []).filter((summary) => summary.namespace.toLowerCase().includes(needle))
  const stillPublished = (summary: NamespaceSummary) => live && summary.last_seen_ms >= queryToMs - LIVE_TOLERANCE_MS

  return (
    <section
      className="namespace-panel"
      style={{ width: NAMESPACE_PANEL_WIDTH }}
      aria-label={t('Publish された Track Namespace', 'Published Track Namespaces')}
    >
      <div className="panel-head">
        <b>{t('Namespace 一覧', 'Namespaces')}</b>
        <button
          className="close"
          aria-label={t('Namespace 一覧を閉じる', 'Close the Namespace list')}
          onClick={onClose}
        >
          ×
        </button>
      </div>
      <div className="panel-counts">
        {result
          ? t(
              `Namespace ${result.namespaces.length} 件 · 購読 ${result.subscriptions} 件 · クライアント ${result.clients} 件`,
              `${result.namespaces.length} namespaces · ${result.subscriptions} subscriptions · ${result.clients} clients`
            )
          : t('読み込み中', 'loading')}
        {error && <span className="error"> {error}</span>}
      </div>
      <input
        className="panel-search"
        placeholder={t('検索（例: room1）', 'Search (e.g. room1)')}
        value={search}
        onChange={(event) => setSearch(event.target.value)}
      />
      <div className="panel-rows">
        {rows.map((summary) => {
          const published = stillPublished(summary)
          return (
            <button key={summary.namespace} className="namespace-row" onClick={() => onPick(summary, published)}>
              <span className="namespace-name">{relativeNamespace(summary.namespace) || '(app root)'}</span>
              <span className="namespace-tracks">{summary.tracks.join(', ')}</span>
              <span className="namespace-meta">
                {summary.relays.join(', ')} · {summary.subscriptions} subscriptions
              </span>
              <span className={`namespace-time${published ? ' live-now' : ''}`}>
                {timeOf(summary.first_seen_ms, spansDays)} –{' '}
                {published ? t('ライブ', 'Live') : timeOf(summary.last_seen_ms, spansDays)}
              </span>
            </button>
          )
        })}
        {result && rows.length === 0 && (
          <div className="note">{t('該当する Namespace なし', 'No matching Namespace')}</div>
        )}
      </div>
    </section>
  )
}
