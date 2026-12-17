import type { SourceView } from 'moq-wasm/media'

const SAMPLE_INTERVAL_MS = 250

type Badge = { badge: HTMLDivElement; view: SourceView }

/// Puts a badge on every camera: the frames its picture presented in the last second.
export class PlaybackBadges {
  private readonly badges = new Map<HTMLElement, Badge>()
  private timer: ReturnType<typeof setInterval> | undefined

  add(host: HTMLElement, view: SourceView): void {
    const existing = this.badges.get(host)
    if (existing) {
      existing.view = view
      return
    }
    const badge = document.createElement('div')
    badge.className = 'cam-playback-badge'
    this.badges.set(host, { badge, view })
    this.timer ??= setInterval(() => this.update(), SAMPLE_INTERVAL_MS)
  }

  private update(): void {
    for (const [host, { badge, view }] of this.badges) {
      const fps = view.stats().videoFramesPerSecond
      if (fps === undefined) {
        badge.remove()
        continue
      }
      badge.textContent = `${fps} fps`
      badge.classList.toggle('cam-playback-badge-stalled', fps === 0 && !view.player.state.paused)
      // `CameraPlayers` replaces the host's children when a camera's source changes.
      if (badge.parentElement !== host) {
        host.appendChild(badge)
      }
    }
  }
}
