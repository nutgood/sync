import { message } from "./bridge";

export class DialogTask {
  busy = $state(false);
  error = $state("");

  async run(action: () => Promise<void>) {
    if (this.busy) return;
    this.busy = true;
    this.error = "";
    try { await action(); }
    // Closing a save picker is a choice, not a failure.
    catch (err) { if (!(err instanceof Error && err.name === "AbortError")) this.error = message(err); }
    finally { this.busy = false; }
  }
}
