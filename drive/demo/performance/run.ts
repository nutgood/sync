import { mount, type ComponentProps } from "svelte";
import Comparison from "./Comparison.svelte";
import "./performance.css";

// Replaced by Vite only when the local runner requests a report.
declare const __SYNC_COMPARISON__: ComponentProps<typeof Comparison>;
mount(Comparison, { target: document.getElementById("report")!, props: __SYNC_COMPARISON__ });
