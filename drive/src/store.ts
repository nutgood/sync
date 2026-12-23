import { syncOrigin } from "./endpoint";
import { storage } from "../../crates/fsync-web/browser/store";

export { passwordKey, type BrowserLock, type Protection, type ProviderUnlock } from "../../crates/fsync-web/browser/store";

// Keep existing device databases, unlock envelopes and password credentials.
export const { Replica, browserLock, credential } = storage("drive", syncOrigin,
  "Another Drive session is using this device. Reload its tabs to update Drive, or sign out there first.");
export type Replica = typeof Replica.prototype;
