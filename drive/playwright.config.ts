import { defineConfig } from "@playwright/test";

const browser = process.env.DRIVE_BROWSER ?? "chromium";
if (browser !== "chromium" && browser !== "webkit" && browser !== "firefox") throw new Error("Unknown DRIVE_BROWSER");

export default defineConfig({
  testDir: "tests",
  timeout: 120_000,
  expect: { timeout: 15_000 },
  fullyParallel: false,
  workers: 2,
  reporter: "list",
  preserveOutput: "never",
  // Never record registration URLs, credentials, recovery keys or file contents.
  use: {
    browserName: browser,
    actionTimeout: 12_000,
    viewport: { width: 1440, height: 920 },
    launchOptions: {
      channel: process.env.DRIVE_BROWSER_CHANNEL,
      executablePath: process.env.DRIVE_BROWSER_PATH || (browser === "chromium" ? process.env.CHROMIUM_PATH : undefined),
    },
    trace: "off", screenshot: "off", video: "off",
  },
});
