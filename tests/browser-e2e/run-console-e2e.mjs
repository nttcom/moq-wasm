#!/usr/bin/env node

import { copyFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import {
  registerSignalHandlers,
  runCommand,
  runMain,
  spawnProcess,
  terminateAll,
} from "./process.mjs";
import { repoRoot, resolveCommandName } from "../../scripts/dev-env.mjs";
import { findFreePort, waitForHttpOk } from "./helpers.mjs";
import { startVts, vtsAppsFile, vtsVerifyUrl } from "./vts-dev.mjs";

const consoleWebDir = resolve(repoRoot, "services", "console", "web");
const childProcesses = [];

async function main() {
  const workDir = mkdtempSync(join(tmpdir(), "console-e2e-"));
  const registryFile = join(workDir, "registry.json");
  const projectsFile = join(workDir, "projects.json");
  copyFileSync(resolve(repoRoot, vtsAppsFile), registryFile);

  const cleanup = async () => {
    await terminateAll(childProcesses);
    rmSync(workDir, { recursive: true, force: true });
  };
  registerSignalHandlers(cleanup);

  try {
    const npm = resolveCommandName("npm");
    await runCommand(npm, ["ci"], { cwd: consoleWebDir, env: process.env });
    await runCommand(npm, ["run", "build"], {
      cwd: consoleWebDir,
      env: process.env,
    });

    childProcesses.push(await startVts(registryFile));

    const consolePort = await findFreePort();
    const consoleUrl = `http://127.0.0.1:${consolePort}`;
    childProcesses.push(
      spawnProcess("console", "cargo", ["run", "-p", "console"], {
        cwd: repoRoot,
        env: {
          ...process.env,
          PORT: String(consolePort),
          CONSOLE_DEV_SUB: "e2e-employee",
          CONSOLE_DEV_EMAIL: "e2e-employee@example.com",
          CONSOLE_REGISTRY_FILE: registryFile,
          CONSOLE_PROJECTS_FILE: projectsFile,
          CONSOLE_STATIC_DIR: join(consoleWebDir, "dist"),
        },
      }),
    );
    await waitForHttpOk(`${consoleUrl}/`, 300_000);

    await runCommand(
      resolveCommandName("npx"),
      [
        "playwright",
        "test",
        "--config",
        "tests/browser-e2e/playwright.console.config.ts",
      ],
      {
        cwd: repoRoot,
        env: {
          ...process.env,
          CONSOLE_E2E_BASE_URL: consoleUrl,
          CONSOLE_E2E_VERIFY_URL: vtsVerifyUrl,
        },
      },
    );
  } finally {
    await cleanup();
  }
}

runMain(main);
