import { type MoqSession, SessionClosedError } from 'moq-wasm'
import { type MediaCatalogTrack, type MediaKind, extractCatalogTracks, parseCatalog } from 'moq-wasm/media'
import { latestObjects } from '../../utils/latestObjects'
import { element, getErrorMessage, parseTrackNamespace, setStatusText } from '../../utils/page'
import { t } from '../../utils/i18n'

type CatalogPick = Record<MediaKind, { tracks: MediaCatalogTrack[]; selected?: MediaCatalogTrack }>

const KINDS: MediaKind[] = ['video', 'audio']
const STATUS_ID = 'catalog-track-status'

function formatTrackLabel(kind: MediaKind, track: MediaCatalogTrack): string {
  const details =
    kind === 'video'
      ? [typeof track.width === 'number' && typeof track.height === 'number' ? `${track.width}x${track.height}` : '']
      : [
          track.codec,
          typeof track.samplerate === 'number' ? `${track.samplerate}Hz` : '',
          track.channelConfig,
          typeof track.bitrate === 'number' ? `${Math.round(track.bitrate / 1000)}kbps` : '',
          track.datagram ? 'datagram' : '',
          track.dred ? 'DRED' : ''
        ]
  const metadata = details.filter(Boolean).join(', ')
  return metadata ? `${track.label} (${metadata})` : track.label
}

function placeholderOption(kind: MediaKind): HTMLOptionElement {
  const option = new Option(
    t(`catalog の ${kind} トラックは未取得です`, `Catalog ${kind} tracks are not loaded yet`),
    '',
    true,
    true
  )
  option.disabled = true
  return option
}

export function setUpCatalogPicker(
  session: () => MoqSession | undefined,
  form: HTMLFormElement,
  onSelect?: (kind: MediaKind, track: MediaCatalogTrack) => void
): { pick: CatalogPick; reset: () => void } {
  const pick: CatalogPick = { video: { tracks: [] }, audio: { tracks: [] } }
  const selects: Record<MediaKind, HTMLSelectElement | null> = {
    video: document.getElementById('selected-video-track') as HTMLSelectElement | null,
    audio: document.getElementById('selected-audio-track') as HTMLSelectElement | null
  }

  const choose = (kind: MediaKind, name: string | undefined) => {
    const track = pick[kind].tracks.find((entry) => entry.name === name)
    pick[kind].selected = track
    if (track) {
      onSelect?.(kind, track)
    }
  }

  const render = () => {
    for (const kind of KINDS) {
      const { tracks, selected } = pick[kind]
      const name = tracks.find((track) => track.name === selected?.name)?.name ?? tracks[0]?.name
      const select = selects[kind]
      if (select) {
        select.replaceChildren(
          ...(tracks.length
            ? tracks.map((track) => new Option(formatTrackLabel(kind, track), track.name))
            : [placeholderOption(kind)])
        )
        select.value = name ?? ''
      }
      choose(kind, name)
    }
    setStatusText(
      STATUS_ID,
      pick.video.tracks.length || pick.audio.tracks.length
        ? t(
            `catalog を取得しました: video=${pick.video.tracks.length}, audio=${pick.audio.tracks.length}`,
            `Catalog loaded: video=${pick.video.tracks.length}, audio=${pick.audio.tracks.length}`
          )
        : t('catalog は未取得です', 'Catalog not loaded yet')
    )
  }

  const reset = () => {
    pick.video.tracks = []
    pick.audio.tracks = []
    render()
  }

  for (const kind of KINDS) {
    const select = selects[kind]
    select?.addEventListener('change', () => choose(kind, select.value))
  }

  element('sendCatalogSubscribeBtn').addEventListener('click', async () => {
    const trackNamespace = parseTrackNamespace(form['subscribe-track-namespace'].value)
    const catalogTrackName = form['catalog-track-name'].value.trim()
    const connected = session()
    if (!connected) {
      setStatusText(STATUS_ID, t('先に接続してください', 'Connect first'))
      return
    }
    if (!catalogTrackName) {
      setStatusText(STATUS_ID, t('catalog トラックを入力してください', 'Catalog track is required'))
      return
    }
    setStatusText(
      STATUS_ID,
      t(`catalog を Subscribe しました: ${catalogTrackName}`, `Catalog subscribe requested: ${catalogTrackName}`)
    )
    // The publisher sends its catalog when it changes and every 30 s, so a
    // SUBSCRIBE alone would wait for the next one; the joining FETCH brings
    // the current one.
    const catalogs = await connected.subscribeCurrentGroup(trackNamespace, catalogTrackName)
    void catalogs.done.then((done) => {
      if (done) {
        reset()
        setStatusText(STATUS_ID, t('Publisher が catalog トラックを終了しました', 'Publisher ended the catalog track'))
      }
    })
    try {
      for await (const { objectPayload } of latestObjects(catalogs)) {
        try {
          const catalog = parseCatalog(new TextDecoder().decode(objectPayload))
          pick.video.tracks = extractCatalogTracks(catalog, 'video')
          pick.audio.tracks = extractCatalogTracks(catalog, 'audio')
          render()
        } catch (error) {
          console.error('[CatalogPicker] failed to parse catalog', error)
          setStatusText(STATUS_ID, t('catalog を解析できませんでした', 'Catalog parse failed'))
        }
      }
    } catch (error) {
      if (error instanceof SessionClosedError) {
        setStatusText(STATUS_ID, getErrorMessage(error))
        return
      }
      throw error
    }
  })

  render()
  return { pick, reset }
}
