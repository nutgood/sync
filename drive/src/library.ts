import { itemKey } from "./model";
import type { Item } from "./types";

export type Order = { by: "name" | "modified" | "size"; reverse: boolean };
export type MenuAnchor = { left: number; top: number; before: number; opener: HTMLElement };
export function anchor(event: MouseEvent): MenuAnchor {
  const opener = event.currentTarget as HTMLElement;
  const rect = opener.getBoundingClientRect();
  return event.type === "contextmenu" && (event.clientX !== 0 || event.clientY !== 0)
    ? { left:event.clientX + 190, top:event.clientY, before:event.clientY, opener }
    : { left:rect.right, top:rect.bottom + 5, before:rect.top - 5, opener };
}

export const orders = {name:"Name", modified:"Last modified", size:"Size"};
const collator = new Intl.Collator(undefined, {numeric:true, sensitivity:"base"});
export function ordered(items: Item[], {by, reverse}: Order) {
  return [...items].sort((a,b) => {
    const diff = by === "name" ? collator.compare(a.name,b.name) : (a[by] ?? -1) - (b[by] ?? -1);
    return (reverse ? -1 : 1) * diff || collator.compare(a.name,b.name) || itemKey(a).localeCompare(itemKey(b));
  });
}
