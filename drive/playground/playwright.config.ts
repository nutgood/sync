import { defineConfig } from "@playwright/test";
import drive from "../playwright.config";

export default defineConfig(drive, {
  testDir: "tests",
  use: { offline: true, reducedMotion: "reduce" },
});
