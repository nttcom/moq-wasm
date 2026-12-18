import { defineConfig } from '@playwright/test'
import { computeCertificateSpkiBase64, ensureFakeVideoCaptureFile, ensureLinuxEnvironment } from './playwright.helpers'
// Records the SDK's coverage on every page when `MOQ_COVERAGE_DIR` is set (sdk/js/scripts/coverage.mjs).
import '../../sdk/js/scripts/coverage-browser.mjs'

ensureLinuxEnvironment()

const certificateSpki = computeCertificateSpkiBase64()
const fakeVideoPath = ensureFakeVideoCaptureFile()
const baseURL = process.env.MEDIA_E2E_BASE_URL ?? 'http://127.0.0.1:4173'
// `chrome` runs Google Chrome, which has the H.265 codecs the bundled Chromium lacks.
const channel = process.env.PLAYWRIGHT_CHANNEL
const forceQuicOrigins = new Set(
  [
    process.env.MEETING_E2E_RELAY_A_URL ?? 'https://127.0.0.1:4433',
    process.env.MEETING_E2E_RELAY_B_URL ?? 'https://127.0.0.1:4434',
    process.env.MEDIA_E2E_MOQT_URL ?? 'https://127.0.0.1:4433',
    ...(process.env.MEDIA_E2E_LOSSY_MOQT_URL ? [process.env.MEDIA_E2E_LOSSY_MOQT_URL] : [])
  ].map((url) => new URL(url).host)
)

export default defineConfig({
  testDir: './specs',
  // Console E2E uses its own setup in playwright.console.config.ts.
  testIgnore: ['console/**'],
  fullyParallel: false,
  workers: 1,
  timeout: 120_000,
  expect: {
    timeout: 15_000
  },
  reporter: 'list',
  use: {
    baseURL,
    browserName: 'chromium',
    channel,
    // The tests read the Japanese pages, which a browser without a stored choice gets only in this locale.
    locale: 'ja-JP',
    headless: process.env.PLAYWRIGHT_HEADLESS !== 'false',
    ignoreHTTPSErrors: true,
    permissions: ['camera', 'microphone'],
    launchOptions: {
      args: [
        // Force QUIC on the relay origins used by the E2E runners.
        `--origin-to-force-quic-on=${[...forceQuicOrigins].join(',')}`,
        `--ignore-certificate-errors-spki-list=${certificateSpki}`,
        // Fallback for environments where SPKI pinning alone is insufficient.
        '--ignore-certificate-errors',
        // getDisplayMedia captures the calling tab, at its viewport size, instead of a fake monitor.
        '--use-fake-device-for-media-stream=display-media-type=browser',
        // With a hardware encoder, Google Chrome on macOS stops getting frames from the file-backed
        // fake camera once the encoder has warmed up, so a run in Google Chrome takes the built-in one.
        ...(channel ? [] : ['--use-file-for-fake-video-capture=' + fakeVideoPath]),
        '--use-fake-ui-for-media-stream',
        '--autoplay-policy=no-user-gesture-required',
        // A runner that needs speech on the fake microphone points this at a WAV file.
        ...(process.env.E2E_FAKE_AUDIO_FILE
          ? [`--use-file-for-fake-audio-capture=${process.env.E2E_FAKE_AUDIO_FILE}`]
          : [])
      ]
    },
    trace: 'retain-on-failure',
    video: 'retain-on-failure'
  }
})
