import { type ReactNode, useEffect, useRef, useState } from 'react'
import {
  BarChart3,
  Check,
  ChevronUp,
  CircleStop,
  LayoutGrid,
  MessageSquare,
  Mic,
  MicOff,
  Monitor,
  PhoneOff,
  Settings2,
  Shapes,
  User,
  Video,
  VideoOff
} from 'lucide-react'
import type { CaptionsControls } from '../hooks/useCaptions'
import { RECORDING_CHOICES, type RoomRecordingControls, pendingRecordingLabel } from '../hooks/useRoomRecording'
import type { StageView } from '../utils/stageLayout'
import { t } from '../../../../utils/i18n'

interface ControlBarProps {
  cameraEnabled: boolean
  microphoneEnabled: boolean
  screenShareEnabled: boolean
  cameraBusy: boolean
  microphoneBusy: boolean
  onToggleCamera: () => void
  onToggleMicrophone: () => void
  onToggleScreenShare: () => void
  videoDevices: MediaDeviceInfo[]
  audioDevices: MediaDeviceInfo[]
  selectedVideoDeviceId: string | null
  selectedAudioDeviceId: string | null
  onSelectVideoDevice: (deviceId: string) => void
  onSelectAudioDevice: (deviceId: string) => void
  onOpenDevices: () => void
  onOpenStats: () => void
  view: StageView
  onToggleView: () => void
  chatOpen: boolean
  unreadChatMessageCount: number
  onToggleChat: () => void
  onLeave: () => void
  recording: RoomRecordingControls | null
  captions: CaptionsControls | null
  e2ee: boolean
}

export function ControlBar(props: ControlBarProps) {
  return (
    <div className="flex flex-wrap items-center justify-center gap-x-3 gap-y-2 border-t border-line bg-surface px-4 py-3 sm:justify-between">
      <div className="flex items-center gap-2">
        <BarButton label={t('統計を表示', 'Show stats')} onClick={props.onOpenStats}>
          <BarChart3 className="h-5 w-5" />
        </BarButton>
      </div>
      <div className="flex items-center gap-3">
        <DeviceToggle
          label={t('マイク', 'Microphone')}
          testId="microphone-options-button"
          devices={props.audioDevices}
          selectedDeviceId={props.selectedAudioDeviceId}
          onSelectDevice={props.onSelectAudioDevice}
          onOpenSettings={props.onOpenDevices}
        >
          <BarButton
            label={
              props.microphoneEnabled
                ? t('マイクをオフ', 'Turn off microphone')
                : t('マイクをオン', 'Turn on microphone')
            }
            testId="toggle-microphone-button"
            off={!props.microphoneEnabled}
            disabled={props.microphoneBusy}
            onClick={props.onToggleMicrophone}
          >
            {props.microphoneEnabled ? <Mic className="h-5 w-5" /> : <MicOff className="h-5 w-5" />}
          </BarButton>
        </DeviceToggle>
        <DeviceToggle
          label={t('カメラ', 'Camera')}
          testId="camera-options-button"
          devices={props.videoDevices}
          selectedDeviceId={props.selectedVideoDeviceId}
          onSelectDevice={props.onSelectVideoDevice}
          onOpenSettings={props.onOpenDevices}
        >
          <BarButton
            label={props.cameraEnabled ? t('カメラをオフ', 'Turn off camera') : t('カメラをオン', 'Turn on camera')}
            testId="toggle-camera-button"
            off={!props.cameraEnabled}
            disabled={props.cameraBusy}
            onClick={props.onToggleCamera}
          >
            {props.cameraEnabled ? <Video className="h-5 w-5" /> : <VideoOff className="h-5 w-5" />}
          </BarButton>
        </DeviceToggle>
        <BarButton
          label={
            props.screenShareEnabled
              ? t('画面共有を停止', 'Stop screen share')
              : t('画面共有を開始', 'Start screen share')
          }
          testId="screen-share-button"
          active={props.screenShareEnabled}
          disabled={props.cameraBusy}
          onClick={props.onToggleScreenShare}
        >
          <Monitor className="h-5 w-5" />
        </BarButton>
        <button
          type="button"
          data-testid="room-leave-button"
          onClick={props.onLeave}
          className="inline-flex h-11 cursor-pointer items-center gap-2 rounded-full bg-red-600 px-5 text-sm font-semibold text-white shadow-sm transition hover:bg-red-700"
        >
          <PhoneOff className="h-5 w-5" />
          {t('退出', 'Leave')}
        </button>
      </div>
      <div className="flex items-center gap-2">
        {(props.recording || props.captions) && (
          <ActivitiesButton recording={props.recording} captions={props.captions} e2ee={props.e2ee} />
        )}
        <BarButton
          label={props.view === 'gallery' ? t('スピーカー表示', 'Speaker view') : t('ギャラリー表示', 'Gallery view')}
          testId="stage-view-button"
          onClick={props.onToggleView}
        >
          {props.view === 'gallery' ? <User className="h-5 w-5" /> : <LayoutGrid className="h-5 w-5" />}
        </BarButton>
        <BarButton
          label={props.chatOpen ? t('チャットを閉じる', 'Close chat') : t('チャットを開く', 'Open chat')}
          testId="chat-toggle-button"
          active={props.chatOpen}
          onClick={props.onToggleChat}
        >
          <MessageSquare className="h-5 w-5" />
          {props.unreadChatMessageCount > 0 && (
            <span className="absolute -right-1 -top-1 flex h-5 min-w-5 items-center justify-center rounded-full bg-red-600 px-1 text-xs font-semibold text-white ring-2 ring-surface">
              {props.unreadChatMessageCount}
            </span>
          )}
        </BarButton>
      </div>
    </div>
  )
}

/// Adds a chevron-opened device menu to the on/off button passed as `children`.
function DeviceToggle({
  label,
  testId,
  devices,
  selectedDeviceId,
  onSelectDevice,
  onOpenSettings,
  children
}: {
  label: string
  testId: string
  devices: MediaDeviceInfo[]
  selectedDeviceId: string | null
  onSelectDevice: (deviceId: string) => void
  onOpenSettings: () => void
  children: ReactNode
}) {
  const menu = useMenu()
  return (
    <div ref={menu.ref} className="relative flex items-center rounded-full bg-sunken ring-1 ring-inset ring-line">
      <button
        type="button"
        aria-label={t(`${label}の設定`, `${label} settings`)}
        title={t(`${label}の設定`, `${label} settings`)}
        data-testid={testId}
        onClick={menu.toggle}
        className="inline-flex h-11 w-8 cursor-pointer items-center justify-center rounded-l-full pl-1 text-muted transition hover:text-fg"
      >
        <ChevronUp className="h-4 w-4" />
      </button>
      {children}
      {menu.open && (
        <MenuPanel align="left">
          <MenuHeading>{label}</MenuHeading>
          {devices.length === 0 ? (
            <MenuNote>{t(`${label}が見つかりません`, `No ${label.toLowerCase()} found`)}</MenuNote>
          ) : (
            devices.map((device) => (
              <MenuItem
                key={device.deviceId}
                checked={device.deviceId === selectedDeviceId}
                onClick={() => {
                  menu.close()
                  onSelectDevice(device.deviceId)
                }}
              >
                {device.label || `${label} ${device.deviceId.slice(0, 6)}`}
              </MenuItem>
            ))
          )}
          <MenuDivider />
          <MenuItem
            onClick={() => {
              menu.close()
              onOpenSettings()
            }}
          >
            <Settings2 className="h-4 w-4" />
            {t('設定', 'Settings')}
          </MenuItem>
        </MenuPanel>
      )}
    </div>
  )
}

function ActivitiesButton({
  recording,
  captions,
  e2ee
}: {
  recording: RoomRecordingControls | null
  captions: CaptionsControls | null
  e2ee: boolean
}) {
  const menu = useMenu()
  const recordingLive = recording?.active !== undefined
  return (
    <div ref={menu.ref} className="relative">
      <BarButton
        label={t('アクティビティ', 'Activities')}
        testId="activities-button"
        active={menu.open}
        onClick={menu.toggle}
      >
        <Shapes className="h-5 w-5" />
        {recordingLive && (
          <span className="absolute right-0 top-0 h-3 w-3 rounded-full bg-red-600 ring-2 ring-surface" />
        )}
      </BarButton>
      {menu.open && (
        <MenuPanel align="right">
          {recording && (
            <>
              <ReplaySection recording={recording} onChoose={menu.close} />
              {e2ee && !recordingLive ? (
                <>
                  <MenuDivider />
                  <MenuNote testId="record-e2ee-unavailable">
                    {t('E2EE ルームでは録画は利用できません', 'Recording is not available in E2EE rooms')}
                  </MenuNote>
                </>
              ) : recording.canRecord ? (
                <>
                  <MenuDivider />
                  <RecordSection recording={recording} onChoose={menu.close} />
                </>
              ) : null}
            </>
          )}
          {recording && captions && <MenuDivider />}
          {captions && <TranscriptionSection captions={captions} e2ee={e2ee} onChoose={menu.close} />}
        </MenuPanel>
      )}
    </div>
  )
}

function ReplaySection({ recording, onChoose }: { recording: RoomRecordingControls; onChoose: () => void }) {
  const latest = recording.replays.at(-1)
  return (
    <>
      <MenuHeading>{t('リプレイ', 'Replay')}</MenuHeading>
      {latest ? (
        <MenuItem
          testId="record-play"
          onClick={() => {
            onChoose()
            window.open(latest.url, '_blank', 'noopener,noreferrer')
          }}
        >
          {t('最新の録画を開く', 'Open latest recording')}
        </MenuItem>
      ) : (
        <MenuNote>{t('録画はまだありません', 'No recordings yet')}</MenuNote>
      )}
    </>
  )
}

function RecordSection({ recording, onChoose }: { recording: RoomRecordingControls; onChoose: () => void }) {
  const active = recording.active
  const pending = pendingRecordingLabel(active)
  return (
    <>
      <MenuHeading>{t('録画', 'Recording')}</MenuHeading>
      {active ? (
        <MenuItem
          testId="record-stop"
          disabled={pending !== null || recording.busy}
          onClick={() => {
            onChoose()
            void recording.stop()
          }}
        >
          <CircleStop className="h-4 w-4 text-danger" />
          {pending ?? t('録画を停止', 'Stop recording')}
        </MenuItem>
      ) : (
        RECORDING_CHOICES.map(({ id, layout, composite, label, format }) => (
          <MenuItem
            key={id}
            testId={`record-${id}`}
            disabled={recording.busy}
            onClick={() => {
              onChoose()
              void recording.start(layout, composite, format)
            }}
          >
            {label}
          </MenuItem>
        ))
      )}
      {recording.error && <MenuNote>{recording.error}</MenuNote>}
    </>
  )
}

function TranscriptionSection({
  captions,
  e2ee,
  onChoose
}: {
  captions: CaptionsControls
  e2ee: boolean
  onChoose: () => void
}) {
  if (e2ee && !captions.active) {
    return (
      <MenuNote testId="transcription-e2ee-unavailable">
        {t('E2EE ルームでは文字起こしは利用できません', 'Transcription is not available in E2EE rooms')}
      </MenuNote>
    )
  }
  // A passphrase room shows no captions, so only stopping the transcriber is offered.
  const captionItems = e2ee
    ? []
    : [
        {
          id: 'show',
          label: t('字幕を表示', 'Show captions'),
          checked: captions.on,
          onClick: () => captions.show(true)
        },
        {
          id: 'hide',
          label: t('字幕を隠す', 'Hide captions'),
          checked: !captions.on,
          onClick: () => captions.show(false)
        }
      ]
  const items: { id: string; label: string; checked?: boolean; onClick: () => void }[] = captions.active
    ? [
        ...captionItems,
        {
          id: 'stop',
          label: t('文字起こしを停止', 'Stop transcription'),
          onClick: () => {
            if (window.confirm(t('全員の文字起こしを停止しますか？', 'Stop transcription for everyone?'))) {
              captions.stop()
            }
          }
        }
      ]
    : captions.choices.state === 'ready'
      ? captions.choices.choices.map(({ id, options, label }) => ({
          id,
          label,
          onClick: () => captions.start(options)
        }))
      : captions.choices.state === 'error'
        ? [{ id: 'retry', label: t('再試行', 'Retry'), onClick: captions.retryChoices }]
        : []
  return (
    <>
      <MenuHeading>{t('文字起こし', 'STT')}</MenuHeading>
      {items.map(({ id, label, checked, onClick }) => (
        <MenuItem
          key={id}
          testId={`captions-${id}`}
          checked={checked}
          onClick={() => {
            onChoose()
            onClick()
          }}
        >
          {label}
        </MenuItem>
      ))}
      {!captions.active && captions.choices.state === 'loading' && (
        <MenuNote testId="captions-choices-loading">{t('選択肢を読み込み中…', 'Loading options…')}</MenuNote>
      )}
      {!captions.active && captions.choices.state === 'ready' && captions.choices.choices.length === 0 && (
        <MenuNote testId="captions-unavailable">
          {t('文字起こしは利用できません', 'Transcription is not available')}
        </MenuNote>
      )}
      {!captions.active && captions.choices.state === 'error' && (
        <MenuNote testId="captions-choices-error">{captions.choices.message}</MenuNote>
      )}
      {!captions.active && captions.error && <MenuNote testId="captions-error">{captions.error}</MenuNote>}
    </>
  )
}

/// `ref` must wrap the trigger as well as the panel: a pointerdown outside it, or Escape, closes the menu.
function useMenu() {
  const [open, setOpen] = useState(false)
  const ref = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (!open) {
      return
    }
    const closeOutside = (event: PointerEvent) => {
      if (!ref.current?.contains(event.target as Node)) {
        setOpen(false)
      }
    }
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        setOpen(false)
      }
    }
    document.addEventListener('pointerdown', closeOutside)
    document.addEventListener('keydown', closeOnEscape)
    return () => {
      document.removeEventListener('pointerdown', closeOutside)
      document.removeEventListener('keydown', closeOnEscape)
    }
  }, [open])
  return { open, ref, toggle: () => setOpen((current) => !current), close: () => setOpen(false) }
}

function MenuPanel({ align, children }: { align: 'left' | 'right'; children: ReactNode }) {
  return (
    <div
      role="menu"
      className={`absolute bottom-14 z-20 w-64 rounded-lg border border-line-strong bg-raised p-1 text-fg shadow-lg ${
        align === 'left' ? 'left-0' : 'right-0'
      }`}
    >
      {children}
    </div>
  )
}

function MenuHeading({ children }: { children: ReactNode }) {
  return <div className="px-3 pb-1 pt-2 text-xs font-semibold uppercase tracking-wide text-muted">{children}</div>
}

function MenuNote({ testId, children }: { testId?: string; children: ReactNode }) {
  return (
    <p data-testid={testId} className="px-3 py-2 text-xs text-muted">
      {children}
    </p>
  )
}

function MenuDivider() {
  return <div className="my-1 border-t border-line" />
}

function MenuItem({
  testId,
  checked,
  disabled = false,
  onClick,
  children
}: {
  testId?: string
  /// `undefined` makes a plain item; `false` still reserves the check column.
  checked?: boolean
  disabled?: boolean
  onClick: () => void
  children: ReactNode
}) {
  return (
    <button
      type="button"
      role={checked === undefined ? 'menuitem' : 'menuitemradio'}
      data-testid={testId}
      aria-checked={checked}
      disabled={disabled}
      onClick={onClick}
      className="flex w-full cursor-pointer items-center gap-2 rounded-md px-3 py-2 text-left text-sm hover:bg-hover disabled:cursor-not-allowed disabled:opacity-60 disabled:hover:bg-transparent"
    >
      {checked !== undefined && <Check className={`h-4 w-4 shrink-0 ${checked ? '' : 'invisible'}`} />}
      <span className="flex min-w-0 items-center gap-2 truncate">{children}</span>
    </button>
  )
}

function BarButton({
  label,
  testId,
  off = false,
  active = false,
  disabled = false,
  onClick,
  children
}: {
  label: string
  testId?: string
  off?: boolean
  active?: boolean
  disabled?: boolean
  onClick: () => void
  children: ReactNode
}) {
  const tone = off
    ? 'bg-red-600 text-white hover:bg-red-700'
    : active
      ? 'bg-accent text-on-accent hover:bg-accent-hover'
      : 'bg-hover text-fg ring-1 ring-inset ring-line-strong hover:bg-line'
  return (
    <button
      type="button"
      aria-label={label}
      title={label}
      data-testid={testId}
      onClick={onClick}
      disabled={disabled}
      className={`relative inline-flex h-11 w-11 cursor-pointer items-center justify-center rounded-full transition ${tone} ${
        disabled ? 'cursor-not-allowed opacity-60' : ''
      }`}
    >
      {children}
    </button>
  )
}
