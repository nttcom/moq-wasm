import {
  type LiveStats,
  type PlayerStatus,
  type PlayerStatusDetail,
  formatLiveStats as formatLiveStatsEn
} from 'moq-wasm/media'
import { lang } from './i18n'

const REWIND_UNAVAILABLE_TEXT = {
  nothingBuffered: 'まだ何もバッファしていません',
  noVideoCodec: '映像トラックに codec がありません',
  noInitSegment: 'CMAF トラックに init segment がありません'
} as const

/// The SDK's own `text` in English.
export function formatPlayerStatus(status: PlayerStatus): string {
  return lang === 'en' ? status.text : japaneseStatus(status)
}

function japaneseStatus(detail: PlayerStatusDetail): string {
  switch (detail.key) {
    case 'catalogNotLoaded':
      return 'catalog は未取得です'
    case 'waitingForPublisher':
      return detail.returning ? '配信者が戻るのを待っています' : '配信者を待っています'
    case 'catalogError':
      return `catalog のエラー: ${detail.message}`
    case 'mediaTimelineNotLoaded':
      return 'media timeline は未取得です'
    case 'mediaTimelineLoaded':
      return 'media timeline を取得しました'
    case 'mediaTimelineError':
      return `media timeline のエラー: ${detail.message}`
    case 'tracksLoaded': {
      const source = detail.source === 'catalog' ? 'catalog を取得しました' : 'トラックを指定しました'
      return `${source}: 映像 ${detail.videoTracks} / 音声 ${detail.audioTracks}`
    }
    case 'playbackIdle':
      return '再生待機中'
    case 'playing':
      return `${detail.trackName} を再生中`
    case 'reviewing':
      return '巻き戻し再生中'
    case 'outOfRange':
      return '再生範囲外です'
    case 'ended':
      return '最後まで再生しました'
    case 'publisherEnded': {
      const reason = detail.reason ? `: ${detail.reason}` : ''
      return `配信者が ${detail.trackName} トラックを終了しました${reason}`
    }
    case 'live':
      return 'ライブ'
    case 'rewound':
      return `${detail.behindSeconds.toFixed(1)} 秒巻き戻し${syncSuffix(detail.syncOffsetMs)}`
    case 'vod':
      return `VOD${syncSuffix(detail.syncOffsetMs)}`
    case 'rewindUnavailable':
      return `巻き戻しできません: ${REWIND_UNAVAILABLE_TEXT[detail.reason]}`
    case 'rewindFailed':
      return `巻き戻しに失敗しました: ${detail.message}`
  }
}

export function showPlayerStatus(target: HTMLElement, status: PlayerStatus): void {
  target.textContent = formatPlayerStatus(status)
  for (const name of Object.keys(target.dataset)) {
    if (name !== 'testid' && name !== 'en') {
      delete target.dataset[name]
    }
  }
  const { key, text: _text, ...values } = status
  target.dataset.status = key
  for (const [name, value] of Object.entries(values)) {
    if (value !== undefined) {
      target.dataset[name] = String(value)
    }
  }
}

/// The SDK's `formatLiveStats` in English.
export function formatLiveStats(stats: LiveStats): string {
  return lang === 'en' ? formatLiveStatsEn(stats) : japaneseLiveStats(stats)
}

function japaneseLiveStats(stats: LiveStats): string {
  const size = stats.frameSize ? `${stats.frameSize.width}x${stats.frameSize.height}` : '映像待ち'
  const delay = stats.viewerDelayMs === undefined ? '' : ` · pub to sub delay ${Math.round(stats.viewerDelayMs)} ms`
  const buffer =
    stats.bufferMs === undefined
      ? ''
      : ` · バッファ ${Math.round(stats.bufferMs)} ms（${stats.fixedBuffer ? '固定' : `目標 ${Math.round(stats.targetBufferMs)}`}）`
  return (
    `${size}${delay}${buffer} · 映像 ${Math.round(stats.receivedKbps.video)} kbps · 音声 ${Math.round(stats.receivedKbps.audio)} kbps` +
    ` · A/V ${formatSyncOffset(stats.syncOffsetMs)} · 音切れ ${stats.audioBreaks} 回` +
    ` · 補間 ${Math.round(stats.audioConcealedMs)} ms · DRED 復元 ${Math.round(stats.audioRecoveredMs)} ms · 映像の欠落 ${stats.videoDroppedFrames} / 遅れ ${stats.videoLateFrames} フレーム` +
    ` · 間引き ${Math.round(stats.shedMs)} ms` +
    ` · 到着間隔 A ${formatMs(stats.maxArrivalGapMs.audio)} / V ${formatMs(stats.maxArrivalGapMs.video)} ms` +
    ` · 到着遅延 A ${formatMs(stats.arrivalDelayMs.audio)} / V ${formatMs(stats.arrivalDelayMs.video)} ms`
  )
}

const LIVE_STATS_DATA: Record<string, (stats: LiveStats) => number | undefined> = {
  'data-viewer-delay-ms': (stats) => stats.viewerDelayMs,
  'data-sync-offset-ms': (stats) => stats.syncOffsetMs,
  'data-buffer-ms': (stats) => stats.bufferMs,
  'data-audio-kbps': (stats) => stats.receivedKbps.audio,
  'data-audio-recovered-ms': (stats) => stats.audioRecoveredMs,
  'data-arrival-delay-audio-ms': (stats) => stats.arrivalDelayMs.audio,
  'data-arrival-delay-video-ms': (stats) => stats.arrivalDelayMs.video,
  'data-audio-capture-ms': (stats) =>
    stats.audioCaptureMicros === undefined ? undefined : stats.audioCaptureMicros / 1000
}

/// The `data-*` attributes the E2E tests read from a stats line, as React props.
export function liveStatsData(stats: LiveStats | undefined): Record<string, string> {
  const data: Record<string, string> = {}
  for (const [name, read] of Object.entries(LIVE_STATS_DATA)) {
    const value = stats && read(stats)
    if (value !== undefined) {
      data[name] = String(Math.round(value))
    }
  }
  return data
}

export function showLiveStats(target: HTMLElement, stats: LiveStats, suffix = ''): void {
  target.textContent = `${formatLiveStats(stats)}${suffix}`
  const data = liveStatsData(stats)
  for (const name of Object.keys(LIVE_STATS_DATA)) {
    if (data[name] === undefined) {
      target.removeAttribute(name)
    } else {
      target.setAttribute(name, data[name])
    }
  }
}

function syncSuffix(offsetMs: number | undefined): string {
  return offsetMs === undefined ? '' : ` · A/V ${formatSyncOffset(offsetMs)}`
}

function formatSyncOffset(offsetMs: number | undefined): string {
  if (offsetMs === undefined) {
    return '--'
  }
  const rounded = Math.round(offsetMs)
  return `${rounded < 0 ? '-' : '+'}${Math.abs(rounded)} ms`
}

function formatMs(ms: number | undefined): string {
  return ms === undefined ? '--' : String(Math.round(ms))
}
