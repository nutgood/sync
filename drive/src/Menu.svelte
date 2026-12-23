<script lang="ts">
  import type { Snippet } from "svelte";
  import type { MenuAnchor } from "./library";

  let {at, close, children}: {at: MenuAnchor; close: () => void; children: Snippet} = $props();
  let menu: HTMLDivElement;
  let origin: DOMRect;

  function items() {
    return Array.from(menu.querySelectorAll<HTMLButtonElement>("button:not(:disabled)"));
  }

  $effect(() => {
    origin = at.opener.getBoundingClientRect();
    const {width, height} = menu.getBoundingClientRect();
    const top = at.top + height < innerHeight ? at.top : Math.max(8, Math.min(at.before - height, innerHeight - height - 8));
    menu.style.top = top + "px";
    menu.style.left = Math.max(8, Math.min(innerWidth - width - 8, at.left - width)) + "px";
    (items()[0] ?? menu).focus({preventScroll:true});
  });

  function dismiss() {
    at.opener.focus({preventScroll:true});
    close();
  }

  function key(e: KeyboardEvent) {
    if (e.key === "Escape" || e.key === "Tab") {
      if (e.key === "Escape") e.preventDefault();
      dismiss();
    } else if (["ArrowUp","ArrowDown","End","Home"].includes(e.key)) {
      e.preventDefault();
      const options = items();
      const i = options.indexOf(document.activeElement as HTMLButtonElement);
      const next = e.key === "Home" ? 0 : e.key === "End" ? options.length - 1 :
        (i + (e.key === "ArrowUp" ? -1 : 1) + options.length) % options.length;
      options[next]?.focus();
    }
  }

  function isTrigger(e: Event) {
    return at.opener.hasAttribute("aria-haspopup") && at.opener.contains(e.target as Node);
  }

  function away(e: Event) {
    if (menu.contains(e.target as Node)) return;
    if (e.type === "scroll") {
      // A delayed scroll event from revealing the trigger, or a scroll in a
      // sibling pane, must not dismiss a menu the user has just opened.
      const rect = at.opener.getBoundingClientRect();
      if (at.opener.isConnected && origin && rect.x === origin.x && rect.y === origin.y) return;
    } else if (isTrigger(e)) return;
    close();
  }

  function click(e: MouseEvent) {
    if (isTrigger(e)) {
      e.stopPropagation();
      dismiss();
    }
  }
</script>

<svelte:window onpointerdown={away} onclickcapture={click} onresize={close} onscrollcapture={away}/>
<div class="menu" role="menu" tabindex="-1" bind:this={menu} onkeydown={key}
  onclick={e => { if ((e.target as Element).closest("button:not(:disabled)")) dismiss(); }}>
  {@render children()}
</div>
