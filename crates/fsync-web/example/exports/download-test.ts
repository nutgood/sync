// Optional entry point for the browser download benchmark.
import "../test.js";
import { downloadFiles } from "./browser-download.js";

Object.assign(window, {
  exportDownload: (names: string[]) => downloadFiles(window.example.space, names),
});
