// `recorder` and `bot-dispatcher` settings shared by the browser E2E runners and fixtures.

/// The `bot-dispatcher` types file entry for a `recorder bot` launched as a local child process.
export function recorderBotType({ recorderBinary, recorderUrl, relayUrl, storeUrl, workDir }) {
  return {
    launcher: { kind: 'local', program: recorderBinary },
    args: [
      'bot',
      '--recorder-url',
      recorderUrl,
      '--relay',
      relayUrl,
      '--insecure-skip-tls-verify',
      '--store',
      storeUrl,
      '--output-dir',
      workDir
    ],
    grace_seconds: 300,
    max_seconds: 7200,
    max_running: 8,
    options: {
      layout: ['combined', 'per-track'],
      composite: [true, false],
      format: ['mp4', 'moq']
    }
  }
}

/// The arguments of `recorder serve` over a local store, without the authorization flags.
export function recorderServeArgs({ listen, botListen, allowedOrigin, relayUrl, storeUrl, workDir }) {
  return [
    'serve',
    '--listen',
    listen,
    '--bot-listen',
    botListen,
    '--allowed-origin',
    allowedOrigin,
    '--relay',
    relayUrl,
    '--insecure-skip-tls-verify',
    '--store',
    storeUrl,
    '--work-dir',
    workDir
  ]
}
