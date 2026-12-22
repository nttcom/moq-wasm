import { defineConfig } from '@playwright/test'
import { computeCertificateSpkiBase64, ensureFakeVideoCaptureFile, ensureLinuxEnvironment } from './playwright.helpers'

ensureLinuxEnvironment()

const certificateSpki = computeCertificateSpkiBase64()
const fakeVideoPath = ensureFakeVideoCaptureFile()
const moqtUrl = process.env.CONSOLE_E2E_MOQT_URL ?? 'https://127.0.0.1:4433'

export default defineConfig({
  testDir: './specs/console',
  testMatch: /console-e2e\.spec\.ts$/,
  outputDir: './test-results/console',
  workers: 1,
  timeout: 120_000,
  reporter: 'list',
  use: {
    baseURL: process.env.CONSOLE_E2E_BASE_URL,
    browserName: 'chromium',
    // The tests read the Japanese pages, which a browser without a stored choice gets only in this locale.
    locale: 'ja-JP',
    headless: process.env.PLAYWRIGHT_HEADLESS !== 'false',
    ignoreHTTPSErrors: true,
    permissions: ['camera', 'microphone'],
    launchOptions: {
      args: [
        `--origin-to-force-quic-on=${new URL(moqtUrl).host}`,
        `--ignore-certificate-errors-spki-list=${certificateSpki}`,
        '--ignore-certificate-errors',
        '--use-fake-device-for-media-stream=display-media-type=browser',
        `--use-file-for-fake-video-capture=${fakeVideoPath}`,
        '--use-fake-ui-for-media-stream',
        '--autoplay-policy=no-user-gesture-required'
      ]
    },
    trace: 'retain-on-failure'
  }
})
