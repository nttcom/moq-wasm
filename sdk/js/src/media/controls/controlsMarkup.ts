const EN = {
  buffering: 'Buffering',
  back5: 'Back 5 seconds',
  back1: 'Back 1 second',
  pause: 'Pause',
  play: 'Play',
  playPause: 'Pause / resume',
  forward1: 'Forward 1 second',
  forward5: 'Forward 5 seconds',
  live: 'Back to live',
  speed: 'Playback speed',
  speedTitle: 'Playback speed (only while rewinding CMAF)',
  volume: 'Volume',
  qualityLabel: 'Quality settings',
  qualityTitle: 'Quality and audio',
  fullscreen: 'Fullscreen',
  exitFullscreen: 'Exit fullscreen'
}

export type ControlTexts = typeof EN

const JA: ControlTexts = {
  buffering: 'バッファリング中',
  back5: '5 秒戻る',
  back1: '1 秒戻る',
  pause: '停止',
  play: '再開',
  playPause: '停止 / 再開',
  forward1: '1 秒進む',
  forward5: '5 秒進む',
  live: 'ライブに戻る',
  speed: '再生速度',
  speedTitle: '再生速度（CMAF の巻き戻し中のみ）',
  volume: '音量',
  qualityLabel: '画質と音声の設定',
  qualityTitle: '画質と音声',
  fullscreen: '全画面',
  exitFullscreen: '全画面を終了'
}

/// Japanese for a BCP 47 tag starting with `ja`, English for any other.
export function controlTexts(language: string): ControlTexts {
  return language.toLowerCase().startsWith('ja') ? JA : EN
}

export const controlsMarkup = (text: ControlTexts): string => `
<div class="viewer-buffering" data-part="buffering" hidden role="status" aria-label="${text.buffering}" data-testid="live-player-buffering"></div>
<div class="viewer-skip">
  <button type="button" class="viewer-skip-button" data-skip-seconds="-5" data-testid="live-player-skip-back-5-button" aria-label="${text.back5}" title="${text.back5} (↓)">&#x21BA;5</button>
  <button type="button" class="viewer-skip-button" data-skip-seconds="-1" data-testid="live-player-skip-back-1-button" aria-label="${text.back1}" title="${text.back1} (←)">&#x21BA;1</button>
  <button type="button" class="viewer-skip-button viewer-play" data-part="play-pause" data-testid="live-player-play-pause-button" aria-label="${text.pause}" aria-pressed="false" title="${text.playPause}">&#x275A;&#x275A;</button>
  <button type="button" class="viewer-skip-button" data-skip-seconds="1" data-testid="live-player-skip-forward-1-button" aria-label="${text.forward1}" title="${text.forward1} (→)">1&#x21BB;</button>
  <button type="button" class="viewer-skip-button" data-skip-seconds="5" data-testid="live-player-skip-forward-5-button" aria-label="${text.forward5}" title="${text.forward5} (↑)">5&#x21BB;</button>
</div>
<div class="viewer-overlay">
  <div class="viewer-readout">
    <span data-part="seek-start" data-testid="live-player-seek-start">--:--</span>
    <span data-part="seek-elapsed" data-testid="live-player-seek-elapsed" hidden>--:-- / --:--</span>
    <output data-part="seek-position" data-testid="live-player-seek-position">LIVE</output>
  </div>
  <div class="viewer-seek">
    <div class="seek-availability">
      <div class="seek-availability-window" data-part="seek-available-window" data-testid="live-player-seek-available-window"></div>
      <div class="seek-review-progress" data-part="seek-review-progress" hidden data-testid="live-player-seek-review-progress"></div>
    </div>
    <input type="range" min="0" max="0" step="any" value="0" disabled aria-valuetext="Live" data-part="seekbar" data-testid="live-player-seekbar" />
  </div>
  <div class="viewer-controls">
    <button type="button" class="viewer-live" data-part="live" data-testid="live-player-live-button" aria-label="${text.live}"><span class="viewer-live-dot" aria-hidden="true"></span>LIVE</button>
    <select class="viewer-speed" data-part="speed" disabled aria-label="${text.speed}" title="${text.speedTitle}" data-testid="live-player-speed-select">
      <option value="0.5">0.5x</option>
      <option value="1" selected>1x</option>
      <option value="1.25">1.25x</option>
      <option value="1.5">1.5x</option>
      <option value="2">2x</option>
    </select>
    <label class="viewer-volume" title="${text.volume}">
      <span aria-hidden="true">&#x1F50A;</span>
      <input type="range" min="0" max="1" step="0.05" value="1" aria-label="${text.volume}" data-part="volume" data-testid="live-player-volume" />
    </label>
    <div class="viewer-quality">
      <button type="button" class="viewer-button" data-part="quality-button" data-testid="live-player-quality-button" aria-label="${text.qualityLabel}" title="${text.qualityTitle}">&#x2699;</button>
      <div class="viewer-menu" popover data-part="quality-menu" data-testid="live-player-quality-menu">
        <label>Video track <select data-part="video-track" data-testid="live-player-video-track-select"></select></label>
        <label>Audio track <select data-part="audio-track" data-testid="live-player-audio-track-select"></select></label>
        <label>Packaging
          <select data-part="packaging" data-testid="live-player-packaging-select">
            <option value="loc">LOC (WebCodecs)</option>
            <option value="cmaf">CMAF (MSE)</option>
          </select>
        </label>
        <label>Min buffer (ms) <input type="number" min="0" max="5000" step="50" value="0" data-part="min-buffer" data-testid="live-player-playout-buffer-input" /></label>
        <label>Max buffer (ms) <input type="number" min="0" max="5000" step="50" placeholder="∞" data-part="max-buffer" data-testid="live-player-max-buffer-input" /></label>
        <output data-part="buffer-current" data-testid="live-player-buffer-current">Current: -</output>
        <label>Catch up
          <select data-part="catch-up" data-testid="live-player-catch-up-select">
            <option value="skip">Skip (trim + crossfade)</option>
            <option value="speed-up">Speed up (WSOLA)</option>
            <option value="off">Off</option>
          </select>
        </label>
      </div>
    </div>
    <button type="button" class="viewer-button" data-part="fullscreen" data-testid="live-player-fullscreen-button" aria-label="${text.fullscreen}" title="${text.fullscreen}">&#x26F6;</button>
  </div>
</div>
`
