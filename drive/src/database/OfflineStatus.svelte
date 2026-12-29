<script lang="ts">
  import { CircleCheck, CloudAlert } from "@lucide/svelte";
  import { readable } from "../common";
  import type { DatabasePin, PinState } from "../types";
  import Spinner from "../ui/Spinner.svelte";

  let {pin}: {pin: DatabasePin} = $props();
  const labels: Record<PinState,string> = {
    ready: "Available offline",
    refreshing: "Updating offline copy…",
    storageFull: "Browser storage is full. Remove another offline copy and try again.",
    tooLarge: "Not enough offline space for this database. Remove another offline copy and try again.",
    unavailable: "Couldn’t update this copy. Reconnect and try again.",
  };
</script>

<span class="details">
  <span class={["state",pin.state]}>
    {#if pin.state==="ready"}<CircleCheck size={15}/>
    {:else if pin.state==="refreshing"}<Spinner size={15}/>
    {:else}<CloudAlert size={16}/>{/if}
    {labels[pin.state]}
  </span>
  <small>{pin.events.toLocaleString()} {pin.events===1?"event":"events"} · {readable(pin.bytes)} of data</small>
</span>

<style>
  .details{display:grid;gap:3px;min-width:0;font-size:13px;text-align:left}
  .state{display:flex;align-items:center;gap:6px;font-weight:600;color:#865012}
  .state :global(svg){flex:none}
  .ready{color:var(--green)}
  .refreshing{color:var(--blue)}
  small{font-size:12px;color:var(--muted);font-weight:450}
</style>
