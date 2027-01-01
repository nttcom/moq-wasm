#!/usr/bin/env node

import { createWriteStream, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { runCommand, runMain, spawnProcess, waitForOutput } from "./process.mjs";
import {
  ensureLinuxEnvironment,
  repoRoot,
  resolveCommandName,
} from "../../scripts/dev-env.mjs";
import {
  assertE2EPrerequisites,
  buildBinaries,
  buildIngestGatewayFfmpegArgs,
  getDefaultBaseUrl,
  getDefaultMoqtUrl,
  jsDir,
  liveViewerPath,
} from "./helpers.mjs";
import { startRelayAndPage } from "./relay-dev.mjs";

const rtmpAddress = process.env.LIVE_VIEWER_E2E_RTMP_ADDR ?? "127.0.0.1:1935";
const srtAddress = process.env.LIVE_VIEWER_E2E_SRT_ADDR ?? "127.0.0.1:9000";
const ingest = process.env.LIVE_VIEWER_E2E_INGEST ?? "rtmp";
const ingestAddress = ingest === "srt" ? srtAddress : rtmpAddress;
const transcode = process.env.LIVE_VIEWER_E2E_TRANSCODE !== "0";
const specs =
  process.argv.length > 2
    ? process.argv.slice(2)
    : [
        "tests/browser-e2e/specs/live-viewer/live-viewer-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/live-viewer-mp4-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/recorder-serve-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/recorder-archive-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/playback-group-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/live-viewer-vod-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/live-viewer-delivery-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/embed-e2e.spec.ts",
        "tests/browser-e2e/specs/live-viewer/onvif-e2e.spec.ts",
      ];

async function main() {
  ensureLinuxEnvironment();
  assertE2EPrerequisites();

  const baseUrl = getDefaultBaseUrl();
  const moqtUrl = getDefaultMoqtUrl();
  const namespace = process.env.LIVE_VIEWER_E2E_NAMESPACE ?? "anon/live/e2e";

  // The recorder specs run target/debug/recorder and target/debug/bot-dispatcher.
  const [ingestGatewayBinary] = buildBinaries([
    "ingest-gateway",
    "recorder",
    "bot-dispatcher",
    "relay",
  ]);
  const { childProcesses, cleanup, ready } = startRelayAndPage(liveViewerPath);

  try {
    await ready;

    // live-viewer-delivery-e2e.spec.ts compares what the viewer received
    // against the samples this log says the bridge published.
    const bridgeLog = join(
      mkdtempSync(join(tmpdir(), "live-viewer-e2e-")),
      "ingest-gateway.log",
    );
    const bridge = spawnProcess(
      "ingest-gateway",
      ingestGatewayBinary,
      [
        "listen",
        "--rtmp-addr",
        rtmpAddress,
        "--srt-addr",
        srtAddress,
        "--moqt-url",
        moqtUrl,
        "--insecure-skip-tls-verify",
        ...(transcode ? ["--transcode"] : []),
      ],
      {
        cwd: repoRoot,
        env: {
          ...process.env,
          RUST_LOG: `${process.env.RUST_LOG ?? "info"},broadcast::delivery=debug`,
        },
        hiddenLines: /broadcast::delivery/,
      },
    );
    bridge.stdout.pipe(createWriteStream(bridgeLog));
    childProcesses.push(bridge);
    await waitForOutput(
      bridge,
      ingest === "srt" ? /SRT listener started/ : /RTMP listener started/,
      "ingest-gateway",
      180_000,
    );

    const broadcastReady = waitForOutput(
      bridge,
      transcode ? /transcoding renditions started/ : /detected video codec/,
      "ingest-gateway broadcast",
      120_000,
    );
    const ffmpeg = spawnProcess(
      "ffmpeg",
      "ffmpeg",
      buildIngestGatewayFfmpegArgs(ingest, ingestAddress, namespace),
      {
        cwd: repoRoot,
      },
    );
    childProcesses.push(ffmpeg);
    await broadcastReady;

    await runCommand(
      resolveCommandName("npm"),
      [
        "exec",
        "--",
        "playwright",
        "test",
        "--config",
        "../../tests/browser-e2e/playwright.config.ts",
        ...specs,
      ],
      {
        cwd: jsDir,
        env: {
          ...process.env,
          MEDIA_E2E_BASE_URL: baseUrl,
          MEDIA_E2E_MOQT_URL: moqtUrl,
          // The recorder specs' meeting clients join this relay.
          MEETING_E2E_RELAY_A_URL: moqtUrl,
          LIVE_VIEWER_E2E_NAMESPACE: namespace,
          DELIVERY_BRIDGE_LOG: bridgeLog,
        },
      },
    );
  } finally {
    await cleanup();
  }
}

runMain(main);
