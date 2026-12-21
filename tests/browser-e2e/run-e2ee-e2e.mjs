#!/usr/bin/env node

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
import { startRelayAndPage } from "./relay-dev.mjs";

async function main() {
  ensureLinuxEnvironment();
  assertE2EPrerequisites();

  const baseUrl = getDefaultBaseUrl();
  const namespace = process.env.E2EE_E2E_NAMESPACE ?? `anon/e2ee/${Date.now()}`;
  const { cleanup, ready } = startRelayAndPage(
    "/moq-wasm/test-pages/e2ee/index.html",
  );

  try {
    await ready;
    await runCommand(resolveCommandName("npm"), ["run", "e2e:e2ee"], {
      cwd: jsDir,
      env: {
        ...process.env,
        MEDIA_E2E_BASE_URL: baseUrl,
        MEDIA_E2E_MOQT_URL: getDefaultMoqtUrl(),
        MEDIA_E2E_NAMESPACE: namespace,
      },
    });
  } finally {
    await cleanup();
  }
}

runMain(main);
