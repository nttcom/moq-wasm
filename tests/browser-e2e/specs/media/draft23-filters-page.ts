/// The page side of draft23-filters-e2e.spec.ts, which Vite serves and the spec imports into a test page.
import { MoqSession, type MoqRangeFilter } from 'moq-wasm'
import { type DeliveryObserver, LivePlayer, createBroadcast } from 'moq-wasm/media'

/// Object IDs of the video since the last `take`: of the objects with a
/// payload that arrived, and of the frames decoded and shown.
let received: number[] = []
let shown: number[] = []
let player: LivePlayer | undefined
const videoDeliveries = new Set<bigint>()

const observer: DeliveryObserver = {
  label: (deliveryId, track) => {
    if (track === 'camera') {
      videoDeliveries.add(deliveryId)
    }
  },
  opened: () => {},
  object: (deliveryId, _groupId, objectId, _payloadLength, isStatus) => {
    if (!isStatus && videoDeliveries.has(deliveryId)) {
      received.push(Number(objectId))
    }
  },
  fetchObject: () => {},
  fetchFinished: () => {},
  forget: () => {},
  setPlayhead: ({ deliveryId, objectId }) => {
    if (videoDeliveries.has(deliveryId)) {
      shown.push(Number(objectId))
    }
  },
  clearPlayhead: () => {}
}

/// A camera with a keyframe, and so a group, every second.
async function publish(url: string, namespace: string[]): Promise<void> {
  const broadcast = await createBroadcast(await MoqSession.connect(url), namespace)
  const stream = await navigator.mediaDevices.getUserMedia({ video: true })
  await broadcast.addSource('camera', { video: stream.getVideoTracks()[0], encoding: { keyframeIntervalSeconds: 1 } })
}

async function connectDraft23(url: string): Promise<MoqSession> {
  return MoqSession.connect(url, { versions: ['draft-23'] })
}

async function play(url: string, namespace: string[]): Promise<void> {
  const container = document.createElement('div')
  container.style.cssText = 'width: 320px; height: 180px'
  document.body.prepend(container)
  player = new LivePlayer({ container, keyframesOnly: true, deliveryObserver: observer })
  await player.start(await connectDraft23(url), namespace)
}

function take(): { received: number[]; shown: number[] } {
  const taken = { received, shown }
  received = []
  shown = []
  return taken
}

/// The name and message of the error each `SUBSCRIBE` with one of `invalid` is refused with.
async function refusals(url: string, namespace: string[], invalid: MoqRangeFilter[][]): Promise<string[]> {
  const session = await connectDraft23(url)
  const errors: string[] = []
  for (const rangeFilters of invalid) {
    const error = await session.subscribe(namespace, 'camera', { rangeFilters }).then(
      () => 'accepted',
      (error: Error) => `${error.name}: ${error.message}`
    )
    errors.push(error)
  }
  session.close()
  return errors
}

export const draft23Filters = {
  publish,
  play,
  take,
  setKeyframesOnly: (enabled: boolean) => player!.setKeyframesOnly(enabled),
  refusals
}
