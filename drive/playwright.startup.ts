import { defineConfig } from "@playwright/test";
import base from "./playwright.config";

// Failure prompts can include the accessibility tree during key confirmation.
process.env.PLAYWRIGHT_NO_COPY_PROMPT = "1";

export default defineConfig({
  ...base,
  testMatch: "**/startup.proof.ts",
  outputDir: "../target/drive-startup-results",
  workers: 1,
  timeout: 300_000,
});
