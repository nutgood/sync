import type { Bridge } from "../bridge";

// Coalesce bursts from a sync pass. An unmounted panel never schedules a read.
export function onChange(bridge: Bridge, update: () => void) {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const off = bridge.on(event => {
    if (event.type !== "changed" || timer !== undefined) return;
    timer = setTimeout(() => { timer = undefined; update(); }, 200);
  });
  return () => { off(); clearTimeout(timer); };
}
