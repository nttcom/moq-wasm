#!/usr/bin/env node

import { runPageE2E } from "./relay-dev.mjs";
import { experimentAppId } from "./vts-dev.mjs";

runPageE2E("message", {
  MESSAGE_E2E_NAMESPACE:
    process.env.MESSAGE_E2E_NAMESPACE ?? `anon/e2e/${Date.now()}`,
  MESSAGE_E2E_REFRESH_APP_ID: experimentAppId,
});
