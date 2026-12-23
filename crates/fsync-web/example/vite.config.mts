import { cpSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

// Keep Sync external to this app. Serve the same ready-to-use ES module
// and workers that a consumer would copy into their own static directory.
export default {
  build: {
    target: "es2022", assetsInlineLimit: 0,
    rolldownOptions: {
      external: ["@fsync/browser"],
      output: {paths: {"@fsync/browser": "/assets/index.js"}},
    },
  },
  plugins: [{
    name: "example-sdk",
    writeBundle(output: {dir: string}) {
      const source = fileURLToPath(new URL("../dist/", import.meta.url));
      cpSync(source, resolve(output.dir, "assets"), {recursive: true});
    },
  }],
};
