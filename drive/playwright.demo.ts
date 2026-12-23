import { defineConfig } from "@playwright/test";

// A separate, opt-in capture run. No Playwright tracing, video or key-bearing
// URLs in reports. The camera in demo/film.ts sees the page content only.
process.env.PLAYWRIGHT_NO_COPY_PROMPT = "1";
delete process.env.DRIVE_SCREENSHOTS;
const report = process.env.DRIVE_SCALE_DEMO === "1";
if (
  !process.env.DRIVE_FILM ||
  (!report && (!process.env.DRIVE_BIN || process.env.DRIVE_TEST_BUNDLE !== "1"))
) {
  throw new Error("Use the dedicated recording command in demo/README.md with a standalone host.");
}
export default defineConfig({
  testDir: "demo",
  testMatch: report
    ? "**/scale.short.ts"
    : process.env.DRIVE_APPS_DEMO === "1"
      ? "**/apps.short.ts"
      : process.env.DRIVE_HOST_DEMO === "1"
        ? "**/host.short.ts"
        : process.env.DRIVE_MUSIC_DEMO === "1"
          ? "**/music.short.ts"
          : process.env.DRIVE_OFFICE_DEMO === "1"
            ? "**/office.short.ts"
            : "**/*.demo.ts",
  workers: 1,
  reporter: "list",
  preserveOutput: "never",
  timeout: 420_000,
  expect: { timeout: 20_000 },
  use: {
    browserName: "chromium",
    viewport: { width: 1440, height: 720 },
    deviceScaleFactor: 1.25,
    locale: "en-US",
    timezoneId: "UTC",
    launchOptions: {
      args: ["--force-device-scale-factor=1.25"],
      executablePath: process.env.DRIVE_BROWSER_PATH || process.env.CHROMIUM_PATH,
    },
    actionTimeout: 16_000,
    trace: "off",
    video: "off",
    screenshot: "off",
  },
});
