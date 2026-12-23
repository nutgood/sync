// Optional, pinned Playwright benchmark instrumentation for Node 24.
// Chromium normally copies upload bodies into the automation protocol.
// Set a 1-byte POST event limit without changing the browser's wire data.
// Fail on Playwright changes rather than comparing different instruments.
if (process.env.DRIVE_TRANSFER_BENCH === "1") {
  const { registerHooks } = require("node:module");
  const { readFileSync } = require("node:fs");
  const { fileURLToPath } = require("node:url");
  registerHooks({
    load(url, context, next) {
      if (!url.endsWith("/playwright-core/lib/coreBundle.js")) return next(url, context);
      const source = readFileSync(fileURLToPath(url), "utf8");
      const needle = 'session.send("Network.enable")';
      if (!source.includes(needle)) throw new Error("Check the Chromium network instrumentation for this Playwright build");
      console.error("Benchmark only: CDP POST data limit 1 byte");
      return {
        shortCircuit: true,
        format: "commonjs",
        source: source.replace(needle, 'session.send("Network.enable", {maxPostDataSize:1})'),
      };
    },
  });
}
