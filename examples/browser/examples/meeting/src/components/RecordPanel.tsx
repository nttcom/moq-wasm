import { Circle, CircleStop, ExternalLink } from 'lucide-react'
import { RECORDING_CHOICES, type RoomRecordingControls, pendingRecordingLabel } from '../hooks/useRoomRecording'
import { t } from '../../../../utils/i18n'

export function RecordPanel({ recording, e2ee }: { recording: RoomRecordingControls | null; e2ee: boolean }) {
  const unavailable = e2ee && !recording?.active
  const note = (
    <p data-testid="record-e2ee-unavailable" className="mt-4 text-sm text-muted">
      {t('E2EE ルームでは録画は利用できません', 'Recording is not available in E2EE rooms')}
    </p>
  )
  if (!recording) {
    return unavailable ? (
      note
    ) : (
      <p className="mt-4 text-sm text-muted">{t('録画は利用できません', 'Recording is not available')}</p>
    )
  }
  return (
    <div className="mt-4 flex min-h-0 flex-1 flex-col gap-4">
      {unavailable ? note : recording.canRecord && <RecordControls recording={recording} />}
      <div className="text-xs font-semibold uppercase tracking-wide text-muted">{t('録画', 'Recordings')}</div>
      <div className="min-h-0 flex-1 space-y-2 overflow-y-auto pr-1">
        {recording.replays.length === 0 ? (
          <p className="text-sm text-faint">{t('録画はまだありません', 'No recordings yet')}</p>
        ) : (
          recording.replays.toReversed().map((replay) => (
            <a
              key={replay.id}
              href={replay.url}
              target="_blank"
              rel="noopener noreferrer"
              data-testid="record-replay-link"
              className="flex items-center justify-between gap-2 rounded-lg border border-line bg-sunken px-3 py-2.5 text-sm text-fg transition hover:border-accent-line hover:bg-hover"
            >
              <span className="truncate">
                {replay.startedAtMs === undefined ? replay.id : new Date(replay.startedAtMs).toLocaleString()}
              </span>
              <ExternalLink className="h-4 w-4 shrink-0 text-muted" />
            </a>
          ))
        )}
      </div>
    </div>
  )
}

function RecordControls({ recording }: { recording: RoomRecordingControls }) {
  const active = recording.active
  const pending = pendingRecordingLabel(active)
  return (
    <div className="space-y-2">
      {active ? (
        <button
          type="button"
          data-testid="record-panel-stop"
          disabled={pending !== null || recording.busy}
          onClick={() => void recording.stop()}
          className="flex w-full cursor-pointer items-center gap-2 rounded-lg bg-red-600 px-4 py-2 text-left text-sm font-semibold text-white transition hover:bg-red-700 disabled:cursor-not-allowed disabled:opacity-60"
        >
          <CircleStop className="h-4 w-4" />
          {pending ?? t('録画を停止', 'Stop recording')}
        </button>
      ) : (
        <>
          <div className="text-xs font-semibold uppercase tracking-wide text-muted">
            {t('録画を開始', 'Start recording')}
          </div>
          {RECORDING_CHOICES.map(({ id, layout, composite, label, format }) => (
            <button
              key={id}
              type="button"
              data-testid={`record-panel-${id}`}
              disabled={recording.busy}
              onClick={() => void recording.start(layout, composite, format)}
              className="flex w-full cursor-pointer items-center gap-2 rounded-lg border border-line-strong bg-raised px-4 py-2 text-left text-sm font-semibold text-fg transition hover:bg-hover disabled:cursor-not-allowed disabled:opacity-60"
            >
              <Circle className="h-3.5 w-3.5 shrink-0 fill-red-500 text-red-500" />
              {label}
            </button>
          ))}
        </>
      )}
      {recording.error && <p className="text-xs text-danger">{recording.error}</p>}
    </div>
  )
}
