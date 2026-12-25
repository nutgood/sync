<script lang="ts">
  import Choice from "./Choice.svelte";
  import Stages from "./Stages.svelte";
  import { values, requests, clusterSamples, median, fmt, sum, metrics } from "./data";

  let { hosted = false }: { hosted?: boolean } = $props();
  let clients = $state(32);
  const source = $derived(hosted ? clusterSamples : requests);
  let unit = $state("ops_per_sec");
  let cluster = $state(true);
  const actions = [
    ["Signed log append", "append"],
    ["Read latest change", "read"],
    ["Write a 256 KiB file", "upload"],
    ["Read a 256 KiB file", "download"],
  ];
  const units = ["Ops/s", "Median", "p95", "p99"];
  const statistics = metrics.map((key, i) => ({ key, label: units[i] }));
  const options = $derived(
    hosted
      ? ([
          ["PostgreSQL", "cluster", 2],
          ["FoundationDB", "foundationdb-cluster", 2],
        ] as const)
      : cluster
      ? ([
          ["1 API", "cluster", 1],
          ["2 APIs", "cluster", 2],
          ["4 APIs", "cluster", 4],
        ] as const)
      : ([
          ["SQLite · files", "sqlite", 1],
          ["PG · files", "postgres", 1],
          ["PG · S3", "s3", 1],
        ] as const),
  );
  const plots = $derived(
    unit === "stages" ? [] : actions.map(([title, work]) => {
      const rows = options.map(([label, backend, replicas]) => ({
        label,
        v: median(values(source, unit, { work, backend, replicas, clients })),
      }));
      const max = Math.max(...rows.map((r) => r.v));
      const best = unit === "ops_per_sec" ? max : Math.min(...rows.map((r) => r.v));
      return { title, rows, max, best };
    }),
  );
  const total = $derived(sum(source.map((r) => Number(r.n))));
</script>

{#if !hosted}
<header class="intro">
  <div>
    <h1>API throughput and latency</h1>
    <p>
      {cluster
        ? "PostgreSQL 19 with object storage · Clients alternate between instances"
        : "One API instance per storage setup · PG means PostgreSQL 19"}
    </p>
  </div>
  <Choice
    label="Comparison"
    value={cluster ? "apis" : "store"}
    select={(v) => (cluster = v === "apis")}
    options={[
      { label: "API count", key: "apis" },
      { label: "Storage", key: "store" },
    ]}
  />
</header>
{/if}
<div class="controls">
  <div class="network">
    <span>Concurrent clients</span>
    <Choice
      label="Concurrent clients"
      value={String(clients)}
      select={(v) => (clients = Number(v))}
      options={(hosted ? [1, 8, 32, 96] : [1, 8, 32]).map((v) => ({ key: String(v), label: String(v) }))}
    />
  </div>
  <Choice
    label="Statistic"
    value={unit}
    select={(v) => (unit = v)}
    options={hosted ? [...statistics, { key: "stages", label: "File steps" }] : statistics}
  />
</div>
{#if hosted && unit === "stages"}
  <Stages {clients} />
{:else}
<div class="two" aria-live="polite">
  {#each plots as plot, i}
    <section class={["panel bar-set", { hosted, teal: i % 2 === 1 }]}>
      <div class="section-head">
        <h2>{plot.title}</h2>
        <span class="hint">{unit === "ops_per_sec" ? "ops/s" : "ms"}</span>
      </div>
      <div class="bars">
        {#each plot.rows as r}
          <div class={["bar-row", { best: r.v === plot.best }]}>
            <span>{r.label}</span>
            <div class="track" aria-hidden="true">
              <div class="fill" style:width={(100 * r.v) / plot.max + "%"}></div>
            </div>
            <b>{fmt(r.v, r.v < 10 ? 2 : 1)}</b>
          </div>
        {/each}
      </div>
    </section>
  {/each}
</div>
<p class="caption">
  {unit === "ops_per_sec" ? "Higher throughput is better." : "Lower latency is better."}
  Each chart uses its own scale. Bold numbers mark the best median.
</p>
{/if}
<details>
  <summary>What the API benchmark measures</summary>
  <div class="method">
    {#if hosted && unit === "stages"}
      <p>
        Each trial lasted four seconds. The client timed the upload. The server timed
        each group of objects, including parallel writes of the file and its manifest.
        Server counters also timed downloads. Timers omit some work and their medians
        need not add up to the total time.
      </p>
    {:else}
    <p>
      {fmt(total, 0)} operations across {source.length} measurement windows. Each point is the median
      of three {hosted ? "four" : "five"}-second windows per configuration. Percentiles are medians of the per-window percentiles.
      The p95 and p99 figures describe the time within which 95% and 99% of operations finished.
    </p>
    {/if}
    {#if hosted}
    <p>
      Both systems used the same release build, loopback HTTP clients and a local RustFS bucket over TLS.
      PostgreSQL 19 used a single primary. FoundationDB 7.4.8 ran seven processes with triple replication.
      They differ in redundancy and shared the same physical host. These rates describe these
      configurations only. No geographic network delays were added.
    </p>
    {:else}
    <p>
      The test used local builds based on d507d62 and signed loopback HTTP requests. PostgreSQL uses
      one synchronous standby on the same host. The S3-compatible storage runs on RustFS. The
      single-API storage comparison runs with coordination off. The replica comparison uses cluster
      mode even for one API, with a pool of twelve per instance.
    </p>
    {/if}
    <p>
      Each file write includes a reservation, a random data chunk, a manifest and a signed commit.
      Repeated reads can benefit from caches. The browser transfer tests include encryption and
      network delay.
    </p>
  </div>
</details>

<style>
  .bar-set.hosted .bar-row { grid-template-columns: 101px 1fr minmax(56px,auto) }
  @media (max-width: 900px) {
    .bar-set.hosted .bar-row { font-size: 12px; grid-template-columns: 87px 1fr 55px }
  }
</style>
