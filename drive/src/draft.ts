import { createContext } from "svelte";

export type FileDraft={name:string;media:string;blob:Blob;changes?:Blob;incomplete:boolean};
export type Draft={name:string;contents:string}|FileDraft;
export type ReadDraft = () => Draft | null;

// Register a reader, so the app can rescue an unsaved edit synchronously
// before locking the worker. Keep no replica or history of the editor here.
export const [trackDraft,provideDraft] = createContext<(read:ReadDraft) => () => void>();
