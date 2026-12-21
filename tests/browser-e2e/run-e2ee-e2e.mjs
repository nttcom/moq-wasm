#!/usr/bin/env node

import { getDefaultMoqtUrl } from "./helpers.mjs";
import { runPageE2E } from "./relay-dev.mjs";

runPageE2E(
  "e2ee",
  {
    MEDIA_E2E_MOQT_URL: getDefaultMoqtUrl(),
    MEDIA_E2E_NAMESPACE:
      process.env.E2EE_E2E_NAMESPACE ?? `anon/e2ee/${Date.now()}`,
  },
  "/moq-wasm/test-pages/e2ee/index.html",
);
