#!/usr/bin/env node

import { chmodSync, mkdirSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { pathToFileURL } from "node:url";
import {
  certPath,
  ensureLinuxEnvironment,
  getErrorMessage,
  keyPath,
  repoRoot,
  serverKeysDir,
} from "./dev-env.mjs";

const requiredSubjectAltNames = [
  "DNS:localhost",
  "DNS:relay-a",
  "DNS:relay-b",
  "IP Address:127.0.0.1",
];

export async function ensureRelayCertificates() {
  ensureLinuxEnvironment();
  try {
    openssl(["version"]);
  } catch (error) {
    throw new Error(
      `${getErrorMessage(error)} Install openssl before running E2E setup.`,
    );
  }

  if (!hasValidCertificates()) {
    mkdirSync(serverKeysDir, { recursive: true });
    generateRelayCertificate();
  }
  ensureCertificatePermissions();
}

function openssl(args, stdio = ["ignore", "pipe", "pipe"]) {
  return execFileSync("openssl", args, {
    cwd: repoRoot,
    encoding: "utf8",
    stdio,
  });
}

function hasValidCertificates() {
  try {
    openssl(["x509", "-in", certPath, "-noout"]);
    openssl(["rsa", "-in", keyPath, "-check", "-noout"]);
    const extensions = openssl([
      "x509",
      "-in",
      certPath,
      "-noout",
      "-ext",
      "subjectAltName,basicConstraints",
    ]);
    return (
      requiredSubjectAltNames.every((entry) => extensions.includes(entry)) &&
      extensions.includes("CA:FALSE")
    );
  } catch (_error) {
    return false;
  }
}

function ensureCertificatePermissions() {
  // The relay container runs as distroless nonroot and bind-mounts these
  // disposable E2E keys read-only, so make them world-readable for tests.
  chmodSync(certPath, 0o644);
  chmodSync(keyPath, 0o644);
}

function generateRelayCertificate() {
  openssl(
    [
      "req",
      "-newkey",
      "rsa:2048",
      "-nodes",
      "-keyout",
      keyPath,
      "-x509",
      "-out",
      certPath,
      "-days",
      "365",
      "-subj",
      "/CN=Test Certificate",
      "-addext",
      "subjectAltName = DNS:localhost,DNS:relay-a,DNS:relay-b,IP:127.0.0.1",
      // relay-a and relay-b trust this certificate to dial each other, and
      // rustls refuses a server certificate that is a CA (openssl's default).
      "-addext",
      "basicConstraints = critical,CA:FALSE",
    ],
    "inherit",
  );
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  ensureRelayCertificates().catch((error) => {
    console.error(getErrorMessage(error));
    process.exitCode = 1;
  });
}
