import { execFileSync } from "node:child_process";
import { once } from "node:events";
import { existsSync } from "node:fs";
import { createSocket } from "node:dgram";
import { connect, createServer } from "node:net";
import { resolve } from "node:path";
import { setTimeout } from "node:timers/promises";

import {
  certPath,
  getErrorMessage,
  keyPath,
  repoRoot,
} from "../../scripts/dev-env.mjs";

export const jsDir = resolve(repoRoot, "examples", "browser");
export const liveViewerPath = "/moq-wasm/examples/live-viewer/index.html";
const setupHelpText = "Run node tests/browser-e2e/setup-media-e2e.mjs first.";

function assertPathExists(path, label, helpText) {
  if (!existsSync(path)) {
    const suffix = helpText ? ` ${helpText}` : "";
    throw new Error(`${label} not found: ${path}.${suffix}`.trim());
  }
}

const builtPackages = new Set();

/// Builds `packages`, plus the VTS and the token CLI every runner needs, unless
/// an earlier call built them. Name every package a runner needs in its first
/// call: a build per package resolves the features of the dependencies they
/// share for that package alone, and compiles `moqt` again for each.
/// `rust_cache` in .github/workflows/e2e.yml repeats each set.
export function buildBinaries(packages) {
  const wanted = new Set([...packages, "vts", "auth-token"]);
  if (![...wanted].every((name) => builtPackages.has(name))) {
    execFileSync(
      "cargo",
      [
        "build",
        ...[...wanted].flatMap((name) => ["-p", name]),
        "--features",
        "auth-token/cli",
      ],
      { cwd: repoRoot, stdio: "inherit" },
    );
    wanted.forEach((name) => builtPackages.add(name));
  }
  return packages.map((name) => resolve(repoRoot, "target", "debug", name));
}

export function assertE2EPrerequisites() {
  assertPathExists(certPath, "TLS certificate", setupHelpText);
  assertPathExists(keyPath, "TLS private key", setupHelpText);
  assertPathExists(`${repoRoot}/node_modules`, "node_modules", setupHelpText);
  assertPathExists(`${repoRoot}/sdk/js/pkg/moqt.js`, "wasm build output", setupHelpText);
}

export function getDefaultWebPort() {
  const rawValue = process.env.MEDIA_E2E_WEB_PORT ?? "4173";
  const value = Number(rawValue);
  if (!Number.isInteger(value) || value <= 0) {
    throw new Error(`Invalid MEDIA_E2E_WEB_PORT value: ${rawValue}`);
  }
  return value;
}

/// The URL of a relay a runner starts natively, which listens on `RELAY_PORT`.
export function getDefaultMoqtUrl() {
  return (
    process.env.MEDIA_E2E_MOQT_URL ??
    `https://127.0.0.1:${process.env.RELAY_PORT ?? 4433}`
  );
}

export function getDefaultBaseUrl() {
  return (
    process.env.MEDIA_E2E_BASE_URL ?? `http://127.0.0.1:${getDefaultWebPort()}`
  );
}

/// A TCP port nothing listens on, for a server started with an explicit port.
export async function findFreePort() {
  const server = createServer();
  await once(server.listen(0, "127.0.0.1"), "listening");
  const { port } = server.address();
  server.close();
  return port;
}

export async function waitForHttpOk(url, timeoutMs = 60_000) {
  const deadline = Date.now() + timeoutMs;
  let lastError = null;
  while (Date.now() < deadline) {
    try {
      const response = await fetch(url);
      if (response.ok) {
        return;
      }
      lastError = new Error(`HTTP ${response.status} ${response.statusText}`);
    } catch (error) {
      lastError = error;
    }
    await setTimeout(500);
  }
  throw new Error(
    `Timed out waiting for ${url}: ${getErrorMessage(lastError)}`,
  );
}

/// Forwards TCP on a free port to `targetPort` and drops every UDP datagram
/// to that port, like a network that blocks UDP: a browser given
/// `https://127.0.0.1:<port>` times out on WebTransport and falls back to
/// WebSocket through the proxy. Without the UDP socket, the browser would
/// fail at once on ICMP port unreachable and skip the timeout real users hit.
export async function startTcpProxy(targetPort) {
  const server = createServer((client) => {
    const upstream = connect(targetPort, "127.0.0.1");
    client.pipe(upstream).pipe(client);
    client.on("error", () => upstream.destroy());
    upstream.on("error", () => client.destroy());
  });
  await once(server.listen(0, "127.0.0.1"), "listening");
  const port = server.address().port;
  const udpSink = createSocket("udp4");
  try {
    await new Promise((resolvePromise, rejectPromise) => {
      udpSink.once("error", rejectPromise);
      udpSink.bind(port, "127.0.0.1", resolvePromise);
    });
  } catch (error) {
    server.close();
    throw error;
  }
  return {
    port,
    close: () => {
      server.close();
      udpSink.close();
    },
  };
}

/// A 300 s 720p30 H.264 + AAC test pattern streamed to ingest-gateway over RTMP
/// or SRT.
export function buildIngestGatewayFfmpegArgs(ingest, address, namespace) {
  return [
    "-hide_banner",
    "-loglevel",
    "warning",
    "-re",
    "-f",
    "lavfi",
    "-i",
    "testsrc=size=1280x720:rate=30",
    "-f",
    "lavfi",
    "-i",
    "sine=frequency=1000:sample_rate=48000",
    "-c:v",
    "libx264",
    "-preset",
    "veryfast",
    "-profile:v",
    "baseline",
    "-pix_fmt",
    "yuv420p",
    "-g",
    "60",
    "-sc_threshold",
    "0",
    "-c:a",
    "aac",
    "-ar",
    "48000",
    "-ac",
    "2",
    "-t",
    "300",
    ...(ingest === "srt"
      ? ["-f", "mpegts", `srt://${address}?mode=caller&streamid=${namespace}`]
      : ["-f", "flv", `rtmp://${address}/${namespace}/stream`]),
  ];
}
