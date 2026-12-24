import { fileURLToPath } from "node:url";
import { bundle } from "./bundle.mjs";

const path = process.argv.slice(2).find((arg) => arg !== "--sdk");
const output = path ?? fileURLToPath(new URL("../../../dist/sync-performance.html", import.meta.url));
await bundle(output, process.argv.includes("--sdk") ? "clients" : "drive");
