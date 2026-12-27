import { createContext } from "svelte";

// One glossary for the page. Opening an entry must leave the current
// lesson, replay position and unfinished form intact.
export const [useDictionary, registerDictionary] = createContext<(name: string) => void>();
export const [useKeyMap, registerKeyMap] = createContext<() => void>();
