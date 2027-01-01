#!/usr/bin/env node
// The media E2E of DRED audio: the publisher dials the relay through a UDP
// proxy that loses 10% of its packets, the subscriber dials the relay itself.

import { runCommand, runMain } from "./process.mjs";
import {
  ensureLinuxEnvironment,
  resolveCommandName,
} from "../../scripts/dev-env.mjs";
import {
  assertE2EPrerequisites,
  getDefaultBaseUrl,
  getDefaultMoqtUrl,
  jsDir,
} from "./helpers.mjs";
import { startLossyUdpProxy } from "./lossy-udp-proxy.mjs";
import { startRelayAndPage } from "./relay-dev.mjs";

async function main() {
  ensureLinuxEnvironment();
  assertE2EPrerequisites();

  const moqtUrl = getDefaultMoqtUrl();
  let proxy = null;
  const { cleanup, ready } = startRelayAndPage(
    "/moq-wasm/examples/media/index.html",
    { onCleanup: () => proxy?.close() },
  );

  try {
    await ready;
    proxy = await startLossyUdpProxy(Number(new URL(moqtUrl).port), {
      lossRate: 0.1,
      meanBurst: 2,
      maxBurst: 3,
    });
    await runCommand(resolveCommandName("npm"), ["run", "e2e:media-dred"], {
      cwd: jsDir,
      env: {
        ...process.env,
        MEDIA_E2E_BASE_URL: getDefaultBaseUrl(),
        MEDIA_E2E_MOQT_URL: moqtUrl,
        MEDIA_E2E_LOSSY_MOQT_URL: `https://127.0.0.1:${proxy.port}`,
        MEDIA_E2E_NAMESPACE:
          process.env.MEDIA_E2E_NAMESPACE ?? `anon/e2e/dred/${Date.now()}`,
      },
    });
  } finally {
    if (proxy) {
      console.error(
        `[lossy-udp-proxy] passed ${proxy.stats.passed}, dropped ${proxy.stats.dropped}`,
      );
    }
    await cleanup();
  }
}

runMain(main);
