<script lang="ts">
  let {
    label,
    options,
    value,
    select,
  }: {
    label: string;
    options: readonly { label: string; key: string }[];
    value: string;
    select: (key: string) => void;
  } = $props();
</script>

<div role="group" aria-label={label} class="choices">
  {#each options as option}
    <button type="button" aria-pressed={value === option.key} onclick={() => select(option.key)}>
      {option.label}
    </button>
  {/each}
</div>
