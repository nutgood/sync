import { fileURLToPath } from "node:url";
import { bundle } from "./bundle.mjs";

const args = process.argv.slice(2);
const flags = args.filter((arg) => arg.startsWith("--"));
if (flags.length > 1 || flags.some((arg) => !["--sdk", "--hosting", "--spaces", "--albums"].includes(arg)))
  throw new Error("Choose one of --sdk, --hosting, --spaces or --albums, or omit for the Drive edition");
const path = args.find((arg) => !arg.startsWith("--"));
const output = path ?? fileURLToPath(new URL("../../../dist/sync-performance.html", import.meta.url));
await bundle(output, flags[0] === "--sdk" ? "clients" : flags[0]?.slice(2) ?? "drive");
