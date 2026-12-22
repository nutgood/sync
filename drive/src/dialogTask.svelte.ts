import { message } from "./bridge";

export class DialogTask {
  busy = $state(false);
  error = $state("");

  async run(action: () => Promise<void>) {
    if (this.busy) return;
    this.busy = true;
    this.error = "";
    try { await action(); }
    catch (err) { this.error = message(err); }
    finally { this.busy = false; }
  }
}
