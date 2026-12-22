import { defineConfig } from "@playwright/test";
import base from "./playwright.config";

export default defineConfig({
  ...base,
  testMatch: "**/compose*.smoke.ts",
  workers: 1,
  timeout: 20 * 60_000,
});
