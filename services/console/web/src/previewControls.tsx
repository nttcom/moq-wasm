import { useCallback, useEffect, useState } from 'react'

import type { MoqPlayerElement } from 'moq-wasm/element'

import { Icon } from './icons'

const SKIP_SECONDS = 5

/// Capture times in seconds.
type SeekState = {
  reviewing: boolean
  seekable: boolean
  start: number
  end: number
  position: number
}

const LIVE_ONLY: SeekState = { reviewing: false, seekable: false, start: 0, end: 0, position: 0 }

type Props = {
  element: MoqPlayerElement | undefined
  muted: boolean
  onToggleMuted: () => void
}

export default function PreviewControls({ element, muted, onToggleMuted }: Props) {
  const seek = useSeekState(element)
  // The axis stays still while the thumb is held, so that the chosen position does not slide.
  const [dragged, setDragged] = useState<SeekState>()
  const axis = dragged ?? seek
  const behind = Math.max(0, Math.round(axis.end - axis.position))
  const played = axis.end > axis.start ? ((axis.position - axis.start) / (axis.end - axis.start)) * 100 : 100
  const revealed = seek.reviewing
    ? 'opacity-100'
    : 'pointer-events-none opacity-0 group-focus-within:pointer-events-auto group-focus-within:opacity-100 group-hover:pointer-events-auto group-hover:opacity-100 [@media(hover:none)]:pointer-events-auto [@media(hover:none)]:opacity-100'

  // React's onChange is the `input` event. The native `change` event fires once, when the position is chosen.
  const commitOnChange = useCallback(
    (input: HTMLInputElement) => {
      const commit = () => {
        setDragged(undefined)
        seekTo(element, input.valueAsNumber, Number(input.max))
      }
      input.addEventListener('change', commit)
      return () => {
        input.removeEventListener('change', commit)
        setDragged(undefined)
      }
    },
    [element]
  )

  return (
    <>
      <div
        className={`pointer-events-none absolute inset-x-0 bottom-0 h-[72px] bg-linear-to-t from-navy-deep/85 to-transparent transition-opacity ${revealed}`}
      />
      <div className="absolute inset-x-2 bottom-2 flex flex-col text-white">
        {seek.seekable && (
          <input
            ref={commitOnChange}
            type="range"
            className={`preview-seek transition-opacity ${revealed}`}
            min={axis.start}
            max={axis.end}
            step="any"
            value={axis.position}
            aria-label="再生位置"
            aria-valuetext={behind === 0 ? 'ライブ' : `${behind} 秒前`}
            style={{ '--played': `${played}%` } as React.CSSProperties}
            onChange={(event) => setDragged({ ...axis, position: event.target.valueAsNumber })}
            // No `change` follows a drag that ends where it began.
            onPointerUp={() => requestAnimationFrame(() => setDragged(undefined))}
            onPointerCancel={() => setDragged(undefined)}
          />
        )}
        <div className="flex items-center gap-3">
          <button
            type="button"
            className={`grid size-9 shrink-0 cursor-pointer place-items-center rounded-full focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-white ${
              muted ? 'bg-scrim hover:bg-navy-deep' : 'bg-primary hover:bg-primary-hover'
            }`}
            onClick={onToggleMuted}
            aria-label={muted ? '音声を出す' : 'ミュート'}
          >
            <Icon name={muted ? 'micOff' : 'mic'} />
          </button>
          {seek.seekable && (
            <div className={`flex transition-opacity ${revealed}`}>
              <SkipButton seconds={-SKIP_SECONDS} element={element} />
              <SkipButton seconds={SKIP_SECONDS} element={element} disabled={!seek.reviewing} />
            </div>
          )}
          <div className={`ml-auto text-xs font-bold transition-opacity ${revealed}`}>
            {seek.reviewing ? (
              <button
                type="button"
                className="h-9 cursor-pointer rounded-lg bg-primary px-3 hover:bg-primary-hover focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-white"
                onClick={() => element?.player?.goLive()}
              >
                ライブへ
              </button>
            ) : (
              <span className="flex items-center gap-1.5 pr-1">
                <span className="size-1.5 rounded-full bg-success" />
                LIVE
              </span>
            )}
          </div>
        </div>
      </div>
    </>
  )
}

function seekTo(element: MoqPlayerElement | undefined, seconds: number, axisEnd: number) {
  const player = element?.player
  if (!player) return
  // The right end goes live even when the live edge moved past it. Elsewhere, groups may have aged out since
  // the drag began, and seek() ignores a position before the replayable window.
  player.seek(
    seconds >= axisEnd
      ? Number.POSITIVE_INFINITY
      : Math.max(seconds, player.state.seek.replayableStartSeconds) * 1_000_000
  )
}

function SkipButton({
  seconds,
  element,
  disabled
}: {
  seconds: number
  element: MoqPlayerElement | undefined
  disabled?: boolean
}) {
  return (
    <button
      type="button"
      className="h-9 w-11 cursor-pointer rounded-lg text-xs font-bold hover:bg-scrim focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-white disabled:cursor-not-allowed disabled:opacity-40"
      disabled={disabled}
      onClick={() => element?.player?.skip(seconds)}
    >
      {seconds < 0 ? `−${-seconds}秒` : `+${seconds}秒`}
    </button>
  )
}

function useSeekState(element: MoqPlayerElement | undefined): SeekState {
  const [seek, setSeek] = useState(LIVE_ONLY)

  useEffect(() => {
    if (!element) return
    const update = () => {
      const state = element.player?.state
      setSeek(state ? toSeekState(state) : LIVE_ONLY)
    }
    update()
    element.addEventListener('statechange', update)
    return () => {
      element.removeEventListener('statechange', update)
      setSeek(LIVE_ONLY)
    }
  }, [element])

  return seek
}

function toSeekState({ mode, seek }: NonNullable<MoqPlayerElement['player']>['state']): SeekState {
  const reviewing = mode === 'review'
  const end = seek.liveEdgeSeconds
  const position = reviewing ? (seek.playheadSeconds ?? end) : end
  // A review position can age out of the replayable window.
  const start = Math.min(seek.replayableStartSeconds, position)
  return { reviewing, seekable: seek.seekable && seek.replayableSeconds > 0, start, end, position }
}
