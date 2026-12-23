import * as wasm from "./wasm/sync";
import { serveHelper } from "../../crates/fsync-web/browser/helper";

serveHelper(wasm);
