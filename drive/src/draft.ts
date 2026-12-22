import { createContext } from "svelte";

export interface Draft {
  name: string;
  contents: string;
}
export type ReadDraft = () => Draft | null;

// Register a reader, so the app can rescue an unsaved edit synchronously
// before locking the worker. Keep no replica or history of the editor here.
export const [trackDraft,provideDraft] = createContext<(read:ReadDraft) => () => void>();
