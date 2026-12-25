<script lang="ts">
  import { ArrowDown, ArrowUp, Equal } from "@lucide/svelte";
  import { fmt, median } from "./format";

  let {
    title,
    values,
    format,
    scaleMax = 0,
    higher = false,
    labels = ["Before", "After"],
    tone = "blue",
    note = "",
  }: {
    title: string;
    values: number[][];
    format: (value: number) => string;
    scaleMax?: number;
    higher?: boolean;
    labels?: string[];
    tone?: "blue" | "teal" | "violet";
    note?: string;
  } = $props();
  const numbers = $derived(values.map(median));
  const peak = $derived(Math.max(scaleMax, ...numbers));
  const delta = $derived(100 * (numbers[1] / numbers[0] - 1));
  const flat = $derived(Math.abs(delta) < 0.05);
</script>

<section class="pair panel {tone}">
  <h2>{title}</h2>
  <div class="headline">
    <strong>{format(numbers[1])}</strong>
    <span class={["change", { loss: !flat && (higher ? delta < 0 : delta > 0), flat }]}>
      {#if flat}<Equal size={16} />Similar
      {:else}
        <span class="sr-only">{delta > 0 ? "Up" : "Down"} </span>
        {#if delta > 0}<ArrowUp size={16} />{:else}<ArrowDown size={16} />{/if}
        {fmt(Math.abs(delta))}%
      {/if}
    </span>
  </div>
  <div class="bars">
    {#each numbers as v, i}
      <div class={["bar-row", { prior: i === 0 }]}>
        <span>{labels[i]}</span>
        <div class="track" aria-hidden="true">
          <div class="fill" style:width={(100 * v) / peak + "%"}></div>
        </div>
        <b>{format(v)}</b>
      </div>
    {/each}
  </div>
  {#if note}<p class="note">{note}</p>{/if}
</section>
