import { CancelledError, type Bridge } from "./bridge";
import type { CallMap } from "./types";

type Address = {space:string; node:string};
type Result = CallMap["pin"][1];
export type OfflineSave = Address & {
  name:string;
  /** False when a saved copy exists. Cancelling would remove that copy too. */
  first:boolean;
  cancelled:boolean;
};

/** Offline copies that this tab is saving. Each can take as long as a large
 * download, so they run beside other work. Save one at a time, since several
 * together would only divide the connection. */
export class OfflineSaves {
  items = $state<OfflineSave[]>([]);
  private turn:Promise<unknown> = Promise.resolve();

  constructor(private bridge:Pick<Bridge,"call">) {}

  find({space,node}:Address) {
    return this.items.find(item => item.space===space && item.node===node);
  }

  /** Resolves to undefined if the save was cancelled, here or in another tab. */
  async save({space,node}:Address, name:string, first:boolean):Promise<Result | undefined> {
    if (this.find({space,node})) return;
    this.items.push({space,node,name,first,cancelled:false});
    const item = this.items[this.items.length-1];
    const before = this.turn;
    const run = (async () => {
      await before;
      if (item.cancelled) return;
      try {
        const result = await this.bridge.call("pin",{space,node,on:true});
        if (!item.cancelled) return result;
        // It finished just as the person cancelled, or began just after.
        await this.bridge.call("pin",{space,node,on:false});
      } catch (err) {
        if (!(item.cancelled || err instanceof CancelledError)) throw err;
      }
    })();
    this.turn = run.catch(() => {});
    try { return await run; }
    finally { this.items = this.items.filter(other => other!==item); }
  }

  /** Stop a first save. Other selections keep what they share with it. */
  async cancel(item:OfflineSave) {
    if (!item.first || item.cancelled) return;
    item.cancelled = true;
    try {
      await this.bridge.call("pin",{space:item.space,node:item.node,on:false});
    } catch (err) {
      item.cancelled = false;
      throw err;
    }
    this.items = this.items.filter(other => other!==item);
  }
}
