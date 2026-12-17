import { defineConfig } from '@playwright/test'

export default defineConfig({
  testDir: './specs/console',
  testMatch: /console-e2e\.spec\.ts$/,
  outputDir: './test-results/console',
  workers: 1,
  timeout: 60_000,
  reporter: 'list',
  use: {
    baseURL: process.env.CONSOLE_E2E_BASE_URL,
    browserName: 'chromium',
    // The tests read the Japanese pages, which a browser without a stored choice gets only in this locale.
    locale: 'ja-JP',
    headless: process.env.PLAYWRIGHT_HEADLESS !== 'false',
    trace: 'retain-on-failure'
  }
})
