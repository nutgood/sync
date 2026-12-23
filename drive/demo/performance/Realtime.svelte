<script lang="ts">
  import { median, fmt, values, peakSamples, pushSamples } from "./data";
  import Choice from "./Choice.svelte";
  import Pair from "./Pair.svelte";

  let { throughput = $bindable(false) } = $props();
  let tuned = $state(false);
  let bytes = $state(921600);
  const policy = $derived(tuned ? "tuned" : "shared");
  const labels = ["Per client", "Shared"];
  const sizes = [200, 16384, 921600];
  const sizeNames = ["200 B", "16 KiB", "900 KiB"];
  const policies = $derived(["individual", policy]);
  const rate = (len: number) =>
    policies.map((p) => values(pushSamples, "events_per_second", { policy: p, bytes: len }));
  const readings = (name: string) => policies.map((p) => values(peakSamples, name, { policy: p }, 2));
  const mb = (n: number) => fmt(n) + " MiB";
  const ms = (n: number) => fmt(n, 2) + " ms";
  const perSec = (n: number) => fmt(n, 0) + "/s";
  const band = (n: number) => (n < 1 ? fmt(n * 1024) + " MiB/s" : fmt(n, 2) + " GiB/s");
  const events = $derived(rate(bytes));
  const all = $derived(sizes.map((n) => ({ n, y: rate(n).map(median) })));
  const metric = [
    ["Peak resident memory", "peak_rss_mib", "MiB"],
    ["TCP memory", "tcp_mib", "MiB"],
    ["Commit time · p99", "commit_p99_ms", "ms"],
    ["Longest commit", "commit_max_ms", "ms"],
    ["900 KiB delivery · p99", "p99_900k_ms", "ms"],
  ];
</script>

<header class="intro">
  <div>
    <h1>Realtime delivery</h1>
    <p>
      {throughput
        ? "One active reader · Median of three runs"
        : "1,900 slow readers and 20 active readers · Two 40-second runs"}
    </p>
  </div>
  <Choice
    label="Scenario"
    value={throughput ? "fast" : "busy"}
    select={(v) => (throughput = v === "fast")}
    options={[
      { key: "busy", label: "Slow readers" },
      { key: "fast", label: "Throughput" },
    ]}
  />
</header>
<div class="controls">
  <label class="check">
    <input type="checkbox" bind:checked={tuned} />
    Use four memory arenas for the shared build
  </label>
  {#if throughput}
    <Choice
      label="Event size"
      value={String(bytes)}
      select={(s) => (bytes = Number(s))}
      options={sizes.map((n, i) => ({ key: String(n), label: sizeNames[i] }))}
    />
  {:else}
    <span class="hint">Shared adds a 128 MiB limit across all readers</span>
  {/if}
</div>
{#if throughput}
  <div class="two" aria-live="polite">
    <Pair title="Events delivered per second" values={events} format={perSec} {labels} higher />
    <Pair
      title="Payload throughput"
      values={events.map((a) => a.map((n) => (n * bytes) / 2 ** 30))}
      format={band}
      {labels}
      higher
      tone="teal"
    />
  </div>
  <div class="panel series">
    <div class="section-head">
      <h2>Delivery by event size</h2>
      <span class="hint">Events per second · Higher is better</span>
    </div>
    <table>
      <thead>
        <tr>
          <th scope="col">Payload</th><th scope="col">Per client</th><th scope="col">Shared</th><th
            scope="col"
          >
            Change
          </th>
        </tr>
      </thead>
      <tbody>
        {#each all as { n, y: [a, b] }, i}
          <tr class={{ selected: n === bytes }}>
            <th scope="row">{sizeNames[i]}</th><td>{fmt(a, 0)}</td><td>{fmt(b, 0)}</td>
            <td class={{ increase: b > a, decrease: b < a }}>
              {b > a ? "+" : ""}{fmt((b / a - 1) * 100)}%
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
{:else}
  <div class="two" aria-live="polite">
    <Pair
      title="Peak resident memory"
      values={readings("peak_rss_mib")}
      format={mb}
      {labels}
      note="Includes the server and the test clients."
    />
    <Pair
      title="Longest commit"
      values={readings("commit_max_ms")}
      format={ms}
      {labels}
      tone="teal"
      note="Average of the longest commit in each run."
    />
  </div>
  <div class="panel series">
    <div class="section-head">
      <h2>Both runs</h2>
      <span class="hint">Slow readers paused for 25 seconds</span>
    </div>
    <table class="peaks">
      <thead>
        <tr>
          <th scope="col" rowspan="2">Metric</th><th colspan="2" scope="colgroup">Per client</th>
          <th colspan="2" scope="colgroup">Shared</th>
        </tr>
        <tr>
          <th scope="col">Run 1</th><th scope="col">Run 2</th>
          <th scope="col">Run 1</th><th scope="col">Run 2</th>
        </tr>
      </thead>
      <tbody>
        {#each metric as [name, field, unit]}
          <tr>
            <th scope="row">{name} <span class="unit">({unit})</span></th>
            {#each readings(field).flat() as n}<td>{fmt(n, 2)}</td>{/each}
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
{/if}
<details>
  <summary>Workload and trade-offs</summary>
  <div class="method">
    <p>
      Release builds on loopback with SQLite. The first build (cce7cf4) limits each connection. The
      second (0c64f7f) also shares a 128 MiB payload budget across connections. Measured process
      memory includes clients, buffers and other allocations. TCP memory is reported separately.
    </p>
    <p>
      The optional allocator setting uses MALLOC_ARENA_MAX=4 with glibc. The baseline always uses its
      default. The slow-reader comparison uses the mean of two peaks. The throughput test delivers
      synthetic records to one reader without storage or network delays. Event counts were recorded to
      the nearest thousand for small payloads and the nearest hundred for 900 KiB.
    </p>
    <p>
      The shared limit sharply reduced memory use. The largest pushes took longer. Full file uploads
      and downloads use a separate transfer path.
    </p>
  </div>
</details>
