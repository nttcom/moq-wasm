import { useState } from 'react'
import type { LiveStats } from 'moq-wasm/media'
import type { RemoteVideoSource } from '../media/remotePlayers'
import type { RemoteStatsSample } from '../types/stats'
import { t } from '../../../../utils/i18n'

type ChartYAxisPadding = {
  topRatio: number
  bottomRatio: number
}
type ChartScale = {
  yTicks?: number[]
  yTickStep?: number
  adaptiveMaxTickCount?: number
  adaptiveTickRangeMode?: 'zeroBased' | 'dataFocused'
  yPadding: ChartYAxisPadding
  unit: 'kbps' | 'ms' | 'KB' | ''
}
type ChartPoint = { timestamp: number; value: number }
/// A series keeps the same `key` in every chart of a list, so hiding it hides it everywhere.
type ChartSeries = { key: string; label: string; colorClass: string; points: ChartPoint[] }
type StatsChart = { key: string; title: string; scale: ChartScale; series: ChartSeries[] }
type TimeRange = { start: number; end: number }

type SampleSeriesConfig<S> = {
  label: string
  accessor: (sample: S) => number | null | undefined
  colorClass: string
}
type SampleChartConfig<S> = { key: string; title: string; scale: ChartScale; series: SampleSeriesConfig<S>[] }

const CHART_HEIGHT_CLASS = 'h-64'
const CHART_VIEWBOX_WIDTH = 108
const CHART_VIEWBOX_HEIGHT = 48
const CHART_LINE_STROKE_WIDTH = 0.8
const ADAPTIVE_TICK_HEADROOM_RATIO = 0.25
const BITRATE_Y_PADDING: ChartYAxisPadding = { topRatio: 0.14, bottomRatio: 0.1 }
const LATENCY_Y_PADDING: ChartYAxisPadding = { topRatio: 0.12, bottomRatio: 0.1 }

const VIDEO_BITRATE_SCALE: ChartScale = { yTickStep: 250, yPadding: BITRATE_Y_PADDING, unit: 'kbps' }
const AUDIO_BITRATE_SCALE: ChartScale = {
  yTicks: [30, 60, 90, 120, 160, 200],
  yPadding: BITRATE_Y_PADDING,
  unit: 'kbps'
}
const PLAYOUT_SCALE: ChartScale = { yTickStep: 100, yPadding: LATENCY_Y_PADDING, unit: 'ms' }
const AV_OFFSET_SCALE: ChartScale = {
  yTickStep: 20,
  adaptiveTickRangeMode: 'dataFocused',
  yPadding: LATENCY_Y_PADDING,
  unit: 'ms'
}

const SERIES_COLOR_CLASSES = [
  'text-chart-cyan',
  'text-chart-orange',
  'text-chart-emerald',
  'text-chart-fuchsia',
  'text-chart-yellow',
  'text-chart-sky',
  'text-chart-rose',
  'text-chart-lime',
  'text-chart-violet',
  'text-chart-amber'
]

const primaryStats = (sample: RemoteStatsSample) => sample.camera ?? sample.screenshare

const REMOTE_MEMBER_CHART_CONFIGS: SampleChartConfig<RemoteStatsSample>[] = [
  {
    key: 'video-bitrate',
    title: t('映像ビットレート (kbps)', 'Video Bitrate (kbps)'),
    scale: VIDEO_BITRATE_SCALE,
    series: [
      {
        label: t('カメラ', 'Camera'),
        accessor: (sample) => sample.camera?.receivedKbps.video,
        colorClass: 'text-chart-cyan'
      },
      {
        label: t('画面共有', 'Screen'),
        accessor: (sample) => sample.screenshare?.receivedKbps.video,
        colorClass: 'text-chart-orange'
      }
    ]
  },
  {
    key: 'audio-bitrate',
    title: t('音声ビットレート (kbps)', 'Audio Bitrate (kbps)'),
    scale: AUDIO_BITRATE_SCALE,
    series: [
      {
        label: t('音声', 'Audio'),
        accessor: (sample) => sample.camera?.receivedKbps.audio,
        colorClass: 'text-chart-emerald'
      }
    ]
  },
  {
    key: 'playout-buffer',
    title: t('再生バッファ (ms)', 'Playout Buffer (ms)'),
    scale: PLAYOUT_SCALE,
    series: [
      {
        label: t('バッファ', 'Buffer'),
        accessor: (sample) => primaryStats(sample)?.bufferMs,
        colorClass: 'text-chart-emerald'
      },
      {
        label: t('目標', 'Target'),
        accessor: (sample) => primaryStats(sample)?.targetBufferMs,
        colorClass: 'text-chart-orange'
      },
      {
        label: t('出力遅延', 'Output latency'),
        accessor: (sample) => primaryStats(sample)?.outputLatencyMs,
        colorClass: 'text-chart-sky'
      },
      {
        label: t('ジッター (p95)', 'Jitter (p95)'),
        accessor: (sample) => primaryStats(sample)?.arrivalSpreadMs,
        colorClass: 'text-chart-rose'
      }
    ]
  },
  {
    key: 'viewer-delay',
    title: t('pub→sub 遅延 (ms)', 'Pub to sub delay (ms)'),
    scale: PLAYOUT_SCALE,
    series: [
      {
        label: t('pub→sub 遅延', 'Pub to sub delay'),
        accessor: (sample) => primaryStats(sample)?.viewerDelayMs,
        colorClass: 'text-chart-cyan'
      }
    ]
  },
  {
    key: 'av-offset',
    title: t('A/V ずれ (映像 − 音声, ms)', 'A/V Offset (video − audio, ms)'),
    scale: AV_OFFSET_SCALE,
    series: [
      {
        label: t('ずれ', 'Offset'),
        accessor: (sample) => primaryStats(sample)?.syncOffsetMs,
        colorClass: 'text-chart-violet'
      }
    ]
  }
]

type ReceiveMetric = {
  key: string
  title: string
  scale: ChartScale
  value: (stats: LiveStats) => number | undefined
  cameraOnly?: true
}

const BOTH_SOURCES: RemoteVideoSource[] = ['camera', 'screenshare']

const RECEIVE_METRICS: ReceiveMetric[] = [
  {
    key: 'video-bitrate',
    title: t('映像ビットレート (kbps)', 'Video Bitrate (kbps)'),
    scale: VIDEO_BITRATE_SCALE,
    value: (stats) => stats.receivedKbps.video
  },
  {
    key: 'audio-bitrate',
    title: t('音声ビットレート (kbps)', 'Audio Bitrate (kbps)'),
    scale: AUDIO_BITRATE_SCALE,
    value: (stats) => stats.receivedKbps.audio,
    cameraOnly: true
  },
  {
    key: 'playout-buffer',
    title: t('再生バッファ (ms)', 'Playout Buffer (ms)'),
    scale: PLAYOUT_SCALE,
    value: (stats) => stats.bufferMs
  },
  {
    key: 'target-buffer',
    title: t('目標バッファ (ms)', 'Target Buffer (ms)'),
    scale: PLAYOUT_SCALE,
    value: (stats) => stats.targetBufferMs
  },
  {
    key: 'output-latency',
    title: t('出力遅延 (ms)', 'Output Latency (ms)'),
    scale: PLAYOUT_SCALE,
    value: (stats) => stats.outputLatencyMs
  },
  {
    key: 'jitter',
    title: t('ジッター (p95, ms)', 'Jitter (p95, ms)'),
    scale: PLAYOUT_SCALE,
    value: (stats) => stats.arrivalSpreadMs
  },
  {
    key: 'viewer-delay',
    title: t('pub→sub 遅延 (ms)', 'Pub to sub delay (ms)'),
    scale: PLAYOUT_SCALE,
    value: (stats) => stats.viewerDelayMs
  },
  {
    key: 'av-offset',
    title: t('A/V ずれ (映像 − 音声, ms)', 'A/V Offset (video − audio, ms)'),
    scale: AV_OFFSET_SCALE,
    value: (stats) => stats.syncOffsetMs
  }
]

export type RemoteMemberStats = { id: string; name: string; samples: RemoteStatsSample[] }

export function MeetingStats({ remoteMembers }: { remoteMembers: RemoteMemberStats[] }) {
  return (
    <StatsChartList
      charts={buildReceiveCharts(remoteMembers)}
      emptyMessage={t('受信したメディアはまだありません。', 'No received media yet.')}
    />
  )
}

export function RemoteMemberStatsCharts({ samples }: { samples: RemoteStatsSample[] }) {
  return (
    <StatsChartList
      charts={buildSampleCharts(REMOTE_MEMBER_CHART_CONFIGS, samples)}
      emptyMessage={t(
        'この参加者の Subscribe 中 Track の指標はありません。',
        'No subscribed track metrics for this member.'
      )}
    />
  )
}

function buildSampleCharts<S extends { timestamp: number }>(
  configs: SampleChartConfig<S>[],
  samples: S[]
): StatsChart[] {
  return configs.map((config) => ({
    key: config.key,
    title: config.title,
    scale: config.scale,
    series: config.series.map((series) => ({
      key: series.label,
      label: series.label,
      colorClass: series.colorClass,
      points: toPoints(samples, series.accessor)
    }))
  }))
}

/// Each video keeps the same color in every chart.
function buildReceiveCharts(members: RemoteMemberStats[]): StatsChart[] {
  const videos = members.flatMap((member) =>
    BOTH_SOURCES.filter((source) => member.samples.some((sample) => sample[source])).map((source) => ({
      key: `${member.id}:${source}`,
      label: source === 'camera' ? member.name : `${member.name} · Screen`,
      member,
      source
    }))
  )
  return RECEIVE_METRICS.map((metric) => ({
    key: metric.key,
    title: metric.title,
    scale: metric.scale,
    series: videos.flatMap((video, index) =>
      !metric.cameraOnly || video.source === 'camera'
        ? [
            {
              key: video.key,
              label: video.label,
              colorClass: SERIES_COLOR_CLASSES[index % SERIES_COLOR_CLASSES.length],
              points: toPoints(video.member.samples, (sample) => {
                const stats = sample[video.source]
                return stats && metric.value(stats)
              })
            }
          ]
        : []
    )
  }))
}

function toPoints<S extends { timestamp: number }>(
  samples: S[],
  accessor: (sample: S) => number | null | undefined
): ChartPoint[] {
  return samples.flatMap((sample) => {
    const value = accessor(sample)
    return typeof value === 'number' && Number.isFinite(value) ? [{ timestamp: sample.timestamp, value }] : []
  })
}

function StatsChartList({ charts, emptyMessage }: { charts: StatsChart[]; emptyMessage: string }) {
  const [hiddenSeriesKeys, setHiddenSeriesKeys] = useState<Set<string>>(new Set())
  const visibleCharts = charts
    .map((chart) => ({ ...chart, series: chart.series.filter((series) => series.points.length > 0) }))
    .filter((chart) => chart.series.length > 0)

  if (!visibleCharts.length) {
    return (
      <div className="rounded-lg border border-dashed border-line-strong bg-subtle p-6 text-center text-xs text-muted">
        {emptyMessage}
      </div>
    )
  }

  const timestamps = visibleCharts.flatMap((chart) =>
    chart.series.flatMap((series) => series.points.map((point) => point.timestamp))
  )
  const timeRange = { start: Math.min(...timestamps), end: Math.max(...timestamps) }
  const toggleSeries = (key: string) =>
    setHiddenSeriesKeys((prev) => {
      const next = new Set(prev)
      if (next.has(key)) {
        next.delete(key)
      } else {
        next.add(key)
      }
      return next
    })

  return (
    <div className="space-y-4">
      {visibleCharts.map((chart) => (
        <MetricChart
          key={chart.key}
          chart={chart}
          timeRange={timeRange}
          hiddenSeriesKeys={hiddenSeriesKeys}
          onToggleSeries={toggleSeries}
        />
      ))}
    </div>
  )
}

function MetricChart({
  chart,
  timeRange,
  hiddenSeriesKeys,
  onToggleSeries
}: {
  chart: StatsChart
  timeRange: TimeRange
  hiddenSeriesKeys: Set<string>
  onToggleSeries: (key: string) => void
}) {
  const { title, scale, series } = chart
  const yTicks = scale.yTickStep
    ? buildAdaptiveTicks(
        series.flatMap((entry) => entry.points.map((point) => point.value)),
        scale.yTickStep,
        scale.adaptiveMaxTickCount,
        scale.adaptiveTickRangeMode
      )
    : scale.yTicks
  const visibleSeries = series.filter((entry) => !hiddenSeriesKeys.has(entry.key))
  const hasRenderableSeries = visibleSeries.some((entry) => entry.points.length >= 2)
  const dataValues = visibleSeries.flatMap((entry) => entry.points.map((point) => point.value))
  const tickValuesAll = (yTicks ?? []).filter((value) => Number.isFinite(value))
  const min = Math.min(...dataValues, ...tickValuesAll)
  const max = Math.max(...dataValues, ...tickValuesAll)
  const rawMin = Number.isFinite(min) ? min : 0
  const rawMax = Number.isFinite(max) ? max : rawMin + 1
  const rawRange = Math.max(1, rawMax - rawMin)
  const axisMin = rawMin - rawRange * scale.yPadding.bottomRatio
  const axisMax = Math.max(axisMin + 1, rawMax + rawRange * scale.yPadding.topRatio)
  const tickValues = tickValuesAll.filter((tick) => tick >= axisMin && tick <= axisMax)
  const duration = Math.max(1, timeRange.end - timeRange.start)
  const toChartX = (point: ChartPoint) =>
    (((point.timestamp - timeRange.start) / duration) * CHART_VIEWBOX_WIDTH).toFixed(2)
  const toChartY = (value: number) => ((axisMax - value) / (axisMax - axisMin)) * CHART_VIEWBOX_HEIGHT
  const toPolylinePoints = (points: ChartPoint[]) =>
    points.map((point) => `${toChartX(point)},${toChartY(point.value).toFixed(2)}`).join(' ')
  const toAreaPoints = (points: ChartPoint[]) => {
    const baselineY = CHART_VIEWBOX_HEIGHT.toFixed(2)
    return `${toChartX(points[0])},${baselineY} ${toPolylinePoints(points)} ${toChartX(points[points.length - 1])},${baselineY}`
  }

  return (
    <section className="rounded-lg border border-line bg-surface p-3 shadow-sm">
      <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
        <h4 className="text-xs font-semibold text-fg">{title}</h4>
        <div className="flex flex-wrap items-center gap-2 text-[10px]">
          {series.map((entry) => {
            const hidden = hiddenSeriesKeys.has(entry.key)
            return (
              <button
                key={entry.key}
                type="button"
                onClick={() => onToggleSeries(entry.key)}
                className={`inline-flex items-center gap-1.5 rounded border px-1.5 py-0.5 text-fg transition ${
                  hidden ? 'border-line opacity-40' : 'border-line-strong bg-fg/[0.04]'
                }`}
                title={hidden ? t('系列を表示', 'Show series') : t('系列を隠す', 'Hide series')}
              >
                <span className={`inline-block h-2 w-2 rounded-sm bg-current ${entry.colorClass}`} />
                <span>{entry.label}</span>
              </button>
            )
          })}
        </div>
      </div>
      {hasRenderableSeries ? (
        <div className={`relative ${CHART_HEIGHT_CLASS} rounded-md bg-sunken`}>
          <svg
            viewBox={`0 0 ${CHART_VIEWBOX_WIDTH} ${CHART_VIEWBOX_HEIGHT}`}
            preserveAspectRatio="none"
            className="block h-full w-full overflow-visible"
            data-testid="stats-chart"
          >
            {tickValues.map((tick) => {
              const y = toChartY(tick)
              return (
                <line
                  key={`${title}-tick-${tick}`}
                  x1={0}
                  y1={y}
                  x2={CHART_VIEWBOX_WIDTH}
                  y2={y}
                  stroke="rgba(148, 163, 184, 0.28)"
                  strokeDasharray="4 4"
                  vectorEffect="non-scaling-stroke"
                />
              )
            })}
            {visibleSeries.map((entry) => {
              if (entry.points.length < 2) {
                return null
              }
              return (
                <g key={entry.key} className={entry.colorClass}>
                  <polygon points={toAreaPoints(entry.points)} fill="currentColor" fillOpacity={0.16} />
                  <polyline
                    points={toPolylinePoints(entry.points)}
                    fill="none"
                    stroke="currentColor"
                    strokeWidth={CHART_LINE_STROKE_WIDTH}
                    vectorEffect="non-scaling-stroke"
                  />
                </g>
              )
            })}
          </svg>
          {/* Outside the SVG so that its non-uniform scaling does not stretch the labels. */}
          {tickValues.map((tick) => (
            <span
              key={`${title}-tick-label-${tick}`}
              className="absolute left-1.5 -translate-y-full text-xs leading-none text-faint"
              style={{ top: `${(Math.max(2.5, toChartY(tick) - 0.6) / CHART_VIEWBOX_HEIGHT) * 100}%` }}
            >
              {formatTickLabel(tick, scale.unit)}
            </span>
          ))}
        </div>
      ) : (
        <div
          className={`flex ${CHART_HEIGHT_CLASS} items-center justify-center rounded-md bg-sunken text-xs text-muted`}
        >
          {t('データなし', 'No data')}
        </div>
      )}
    </section>
  )
}

function formatTickLabel(value: number, unit: ChartScale['unit']): string {
  return unit ? `${Math.round(value)} ${unit}` : `${Math.round(value)}`
}

function buildAdaptiveTicks(
  values: number[],
  step: number,
  maxTickCount?: number,
  rangeMode: 'zeroBased' | 'dataFocused' = 'zeroBased'
): number[] {
  if (!values.length) {
    return [step]
  }
  const minValue = Math.min(...values)
  const maxValue = Math.max(...values)
  const minWithMargin = Math.max(0, minValue - step)
  const maxWithHeadroom = maxValue * (1 + ADAPTIVE_TICK_HEADROOM_RATIO)
  const spanForTicks = rangeMode === 'dataFocused' ? Math.max(step, maxWithHeadroom - minWithMargin) : maxWithHeadroom
  const resolvedStep = resolveAdaptiveStep(step, spanForTicks, maxTickCount)
  const startTick =
    rangeMode === 'dataFocused'
      ? Math.max(resolvedStep, Math.floor(minWithMargin / resolvedStep) * resolvedStep)
      : resolvedStep
  const maxTick = Math.max(startTick, Math.ceil(maxWithHeadroom / resolvedStep) * resolvedStep)
  const ticks: number[] = []
  for (let tick = startTick; tick <= maxTick; tick += resolvedStep) {
    ticks.push(tick)
  }
  return ticks
}

function resolveAdaptiveStep(baseStep: number, maxWithHeadroom: number, maxTickCount?: number): number {
  if (!maxTickCount) {
    return baseStep
  }
  const requiredStep = maxWithHeadroom / maxTickCount
  if (requiredStep <= baseStep) {
    return baseStep
  }
  return Math.ceil(requiredStep / baseStep) * baseStep
}
