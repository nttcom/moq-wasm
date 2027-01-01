import { useCallback, useEffect, useState } from 'react'
import { LocalSession } from '../session/localSession'
import type { PlayoutSettings } from '../types/playout'
import {
  DEFAULT_SCREEN_SHARE_ENCODING_SETTINGS,
  DEFAULT_VIDEO_ENCODING_SETTINGS,
  type VideoEncodingSettings
} from '../types/videoEncoding'
import type { CaptureSettingsState } from '../types/captureConstraints'
import { E2E_CAMERA_SETTINGS, INITIAL_CAMERA_ENCODING_SETTINGS } from '../media/meetingCatalog'
import { DominantSpeaker } from '../media/dominantSpeaker'
import { t } from '../../../../utils/i18n'

const SPEAKER_UPDATE_INTERVAL_MS = 250
const NOTICE_DURATION_MS = 4000

function sameMembers(a: Set<string>, b: Set<string>): boolean {
  return a.size === b.size && [...a].every((member) => b.has(member))
}

export type MeetingMedia = ReturnType<typeof useMeetingMedia>

export function useMeetingMedia(session: LocalSession) {
  const [microphoneEnabled, setMicrophoneEnabled] = useState(false)
  const [cameraBusy, setCameraBusy] = useState(false)
  const [microphoneBusy, setMicrophoneBusy] = useState(false)
  const [localVideoStream, setLocalVideoStream] = useState<MediaStream | null>(null)
  const [localScreenShareStream, setLocalScreenShareStream] = useState<MediaStream | null>(null)
  const cameraEnabled = localVideoStream !== null
  const screenShareEnabled = localScreenShareStream !== null
  // Changes whenever a remote member's view on the session's `RemotePlayers` does.
  const [remoteViewVersion, setRemoteViewVersion] = useState(0)
  // The remote member to focus, from the LOC Audio Level of their audio.
  const [activeSpeakerId, setActiveSpeakerId] = useState<string | undefined>(undefined)
  const [speakingMemberIds, setSpeakingMemberIds] = useState<Set<string>>(new Set())
  const [playoutSettings, setPlayoutSettingsState] = useState<Map<string, PlayoutSettings>>(new Map())
  const [videoDevices, setVideoDevices] = useState<MediaDeviceInfo[]>([])
  const [audioDevices, setAudioDevices] = useState<MediaDeviceInfo[]>([])
  const [selectedVideoDeviceId, setSelectedVideoDeviceId] = useState<string | null>(null)
  const [selectedAudioDeviceId, setSelectedAudioDeviceId] = useState<string | null>(null)
  const [selectedVideoEncoding, setSelectedVideoEncoding] = useState<VideoEncodingSettings>(
    INITIAL_CAMERA_ENCODING_SETTINGS
  )
  const [selectedScreenShareEncoding, setSelectedScreenShareEncoding] = useState<VideoEncodingSettings>(
    DEFAULT_SCREEN_SHARE_ENCODING_SETTINGS
  )
  const [captureSettings, setCaptureSettings] = useState<CaptureSettingsState>({
    width: E2E_CAMERA_SETTINGS?.width ?? DEFAULT_VIDEO_ENCODING_SETTINGS.width,
    height: E2E_CAMERA_SETTINGS?.height ?? DEFAULT_VIDEO_ENCODING_SETTINGS.height,
    frameRate: E2E_CAMERA_SETTINGS?.framerate ?? 30,
    echoCancellation: true,
    noiseSuppression: true,
    rnnoise: true,
    autoGainControl: true
  })
  const [notice, setNotice] = useState<string | null>(null)

  const refreshDevices = useCallback(async () => {
    if (!navigator.mediaDevices?.enumerateDevices) {
      return
    }
    const devices = await navigator.mediaDevices.enumerateDevices()
    const videos = devices.filter((d) => d.kind === 'videoinput')
    const audios = devices.filter((d) => d.kind === 'audioinput')
    setVideoDevices(videos)
    setAudioDevices(audios)
    if (!selectedVideoDeviceId && videos[0]) {
      setSelectedVideoDeviceId(videos[0].deviceId)
    }
    if (!selectedAudioDeviceId && audios[0]) {
      setSelectedAudioDeviceId(audios[0].deviceId)
    }
  }, [selectedAudioDeviceId, selectedVideoDeviceId])

  useEffect(() => {
    const { publisher, players } = session
    publisher.setHandlers({
      onLocalCameraStream: setLocalVideoStream,
      onLocalScreenShareStream: setLocalScreenShareStream,
      onLocalAudioStream: (stream) => setMicrophoneEnabled(!!stream),
      onPublishError: (message) => setNotice(message),
      onMicrophoneSwitched: (track) => {
        setSelectedAudioDeviceId(track.getSettings().deviceId ?? null)
        setNotice(t(`マイク: ${track.label}`, `Microphone: ${track.label}`))
      },
      onMicrophoneLost: () => setNotice(t('マイクを使用できません', 'Microphone unavailable'))
    })
    const dominantSpeaker = new DominantSpeaker()
    players.setHandlers({
      onChange: () => setRemoteViewVersion((version) => version + 1),
      onAudioLevel: (userId, audioLevel) => dominantSpeaker.observe(userId, audioLevel, performance.now())
    })
    const speakerTimer = window.setInterval(() => {
      const nowMs = performance.now()
      const current = dominantSpeaker.current(nowMs)
      setActiveSpeakerId((previous) => (previous === current ? previous : current))
      const speaking = dominantSpeaker.speaking(nowMs)
      setSpeakingMemberIds((previous) => (sameMembers(previous, speaking) ? previous : speaking))
    }, SPEAKER_UPDATE_INTERVAL_MS)

    return () => {
      window.clearInterval(speakerTimer)
      publisher.setHandlers({})
      players.setHandlers({})
    }
  }, [session])

  useEffect(() => {
    if (!notice) {
      return
    }
    const timerId = window.setTimeout(() => setNotice(null), NOTICE_DURATION_MS)
    return () => window.clearTimeout(timerId)
  }, [notice])

  useEffect(() => {
    refreshDevices().catch((err) => console.error('Failed to enumerate devices', err))
    const handler = () => refreshDevices()
    navigator.mediaDevices?.addEventListener('devicechange', handler)
    return () => {
      navigator.mediaDevices?.removeEventListener('devicechange', handler)
    }
  }, [refreshDevices])

  useEffect(() => {
    session.publisher.setVideoEncodingSettings(selectedVideoEncoding)
  }, [selectedVideoEncoding, session])

  useEffect(() => {
    session.publisher.setScreenShareEncodingSettings(selectedScreenShareEncoding)
  }, [selectedScreenShareEncoding, session])

  useEffect(() => {
    const { publisher } = session
    publisher.setVideoCaptureConstraints({
      frameRate: captureSettings.frameRate,
      width: captureSettings.width,
      height: captureSettings.height
    })
    publisher.setAudioCaptureConstraints({
      echoCancellation: captureSettings.echoCancellation,
      noiseSuppression: captureSettings.noiseSuppression,
      autoGainControl: captureSettings.autoGainControl
    })
  }, [
    captureSettings.autoGainControl,
    captureSettings.echoCancellation,
    captureSettings.frameRate,
    captureSettings.height,
    captureSettings.noiseSuppression,
    captureSettings.width,
    session
  ])

  useEffect(() => {
    session.publisher
      .setNoiseSuppression(captureSettings.rnnoise)
      .catch((error: unknown) => console.warn('Failed to switch noise suppression', error))
  }, [captureSettings.rnnoise, session])

  const toggleCamera = useCallback(async () => {
    if (cameraBusy) {
      return
    }
    const { publisher } = session
    await withBusy(setCameraBusy, 'Failed to toggle camera:', async () => {
      if (cameraEnabled) {
        await publisher.stopCamera()
      } else {
        await publisher.startCamera(selectedVideoDeviceId ?? undefined)
      }
    })
  }, [cameraBusy, cameraEnabled, session, selectedVideoDeviceId])

  const toggleScreenShare = useCallback(async () => {
    if (cameraBusy) {
      return
    }
    const { publisher } = session
    await withBusy(setCameraBusy, 'Failed to toggle screen share:', async () => {
      if (screenShareEnabled) {
        await publisher.stopScreenShare()
      } else {
        await publisher.startScreenShare()
      }
    })
  }, [cameraBusy, screenShareEnabled, session])

  const toggleMicrophone = useCallback(async () => {
    if (microphoneBusy) {
      return
    }
    const { publisher } = session
    await withBusy(setMicrophoneBusy, 'Failed to toggle microphone:', async () => {
      if (microphoneEnabled) {
        await publisher.stopAudio()
      } else {
        await publisher.startAudio(selectedAudioDeviceId ?? undefined)
      }
      setMicrophoneEnabled(!microphoneEnabled)
    })
  }, [microphoneBusy, microphoneEnabled, selectedAudioDeviceId, session])

  const setPlayoutSettings = useCallback(
    (userId: string, settings: PlayoutSettings) => {
      session.players.setPlayoutSettings(userId, settings)
      setPlayoutSettingsState((prev) => {
        const updated = new Map(prev)
        updated.set(userId, settings)
        return updated
      })
    },
    [session]
  )

  const selectVideoDevice = useCallback(
    async (deviceId: string) => {
      if (!cameraEnabled) {
        setSelectedVideoDeviceId(deviceId)
        return
      }
      if (cameraBusy) {
        return
      }
      const { publisher } = session
      await withBusy(setCameraBusy, 'Failed to switch camera device', async () => {
        await publisher.startCamera(deviceId)
        setSelectedVideoDeviceId(deviceId)
      })
    },
    [cameraBusy, cameraEnabled, session]
  )

  const selectAudioDevice = useCallback(
    async (deviceId: string) => {
      if (!microphoneEnabled) {
        setSelectedAudioDeviceId(deviceId)
        return
      }
      if (microphoneBusy) {
        return
      }
      const { publisher } = session
      await withBusy(setMicrophoneBusy, 'Failed to switch audio device', async () => {
        await publisher.startAudio(deviceId)
        setSelectedAudioDeviceId(deviceId)
      })
    },
    [microphoneBusy, microphoneEnabled, session]
  )

  const selectVideoEncoding = useCallback((settings: Partial<VideoEncodingSettings>) => {
    setSelectedVideoEncoding((prev) => ({ ...prev, ...settings }))
  }, [])

  const selectScreenShareEncoding = useCallback((settings: Partial<VideoEncodingSettings>) => {
    setSelectedScreenShareEncoding((prev) => ({ ...prev, ...settings }))
  }, [])

  const updateCaptureSettings = useCallback((settings: Partial<CaptureSettingsState>) => {
    setCaptureSettings((prev) => ({ ...prev, ...settings }))
  }, [])

  const applyCaptureSettings = useCallback(async () => {
    const { publisher } = session
    const setCaptureBusy = (busy: boolean) => {
      setCameraBusy(busy)
      setMicrophoneBusy(busy)
    }
    await withBusy(setCaptureBusy, 'Failed to apply getUserMedia settings', async () => {
      if (cameraEnabled) {
        await publisher.startCamera(selectedVideoDeviceId ?? undefined)
      }
      if (microphoneEnabled) {
        await publisher.startAudio(selectedAudioDeviceId ?? undefined)
      }
    })
  }, [cameraEnabled, microphoneEnabled, selectedAudioDeviceId, selectedVideoDeviceId, session])

  return {
    activeSpeakerId,
    speakingMemberIds,
    cameraEnabled,
    screenShareEnabled,
    microphoneEnabled,
    cameraBusy,
    microphoneBusy,
    localVideoStream,
    localScreenShareStream,
    remoteViewVersion,
    toggleCamera,
    toggleScreenShare,
    toggleMicrophone,
    playoutSettings,
    setPlayoutSettings,
    selectedVideoEncoding,
    selectVideoEncoding,
    selectedScreenShareEncoding,
    selectScreenShareEncoding,
    videoDevices,
    audioDevices,
    selectedVideoDeviceId,
    selectedAudioDeviceId,
    selectVideoDevice,
    selectAudioDevice,
    captureSettings,
    updateCaptureSettings,
    applyCaptureSettings,
    notice
  }
}

async function withBusy(
  setBusy: (busy: boolean) => void,
  failureMessage: string,
  action: () => Promise<void>
): Promise<void> {
  setBusy(true)
  try {
    await action()
  } catch (error) {
    console.error(failureMessage, error)
  } finally {
    setBusy(false)
  }
}
