<script lang="ts">
  import Choice from "./Choice.svelte";
  import { values, requests, median, fmt, sum, metrics } from "./data";

  let clients = $state(32);
  let unit = $state("ops_per_sec");
  let cluster = $state(true);
  const actions = [
    ["Signed log append", "append"],
    ["Read latest change", "read"],
    ["Write a 256 KiB file", "upload"],
    ["Read a 256 KiB file", "download"],
  ];
  const units = ["Ops/s", "Median", "p95", "p99"];
  const options = $derived(
    cluster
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
    actions.map(([title, work]) => {
      const rows = options.map(([label, backend, replicas]) => ({
        label,
        v: median(values(requests, unit, { work, backend, replicas, clients })),
      }));
      const max = Math.max(...rows.map((r) => r.v));
      const best = unit === "ops_per_sec" ? max : Math.min(...rows.map((r) => r.v));
      return { title, rows, max, best };
    }),
  );
  const total = sum(requests.map((r) => Number(r.n)));
</script>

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
<div class="controls">
  <div class="network">
    <span>Concurrent clients</span>
    <Choice
      label="Concurrent clients"
      value={String(clients)}
      select={(v) => (clients = Number(v))}
      options={[1, 8, 32].map((v) => ({ key: String(v), label: String(v) }))}
    />
  </div>
  <Choice
    label="Statistic"
    value={unit}
    select={(v) => (unit = v)}
    options={metrics.map((m, i) => ({ key: m, label: units[i] }))}
  />
</div>
<div class="two" aria-live="polite">
  {#each plots as plot, i}
    <section class={["panel bar-set", { teal: i % 2 === 1 }]}>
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
<details>
  <summary>What the API benchmark measures</summary>
  <div class="method">
    <p>
      {fmt(total, 0)} operations across {requests.length} measurement windows. Each point is the median
      of three five-second windows per configuration. Percentiles are medians of the per-window percentiles.
      The p95 and p99 figures describe the time within which 95% and 99% of operations finished.
    </p>
    <p>
      The test used local builds based on d507d62 and signed loopback HTTP requests. PostgreSQL uses
      one synchronous standby on the same host. The S3-compatible storage runs on RustFS. The
      single-API storage comparison runs with coordination off. The replica comparison uses cluster
      mode even for one API, with a pool of twelve per instance.
    </p>
    <p>
      Each file write includes a reservation, a random data chunk, a manifest and a signed commit.
      Repeated reads can benefit from caches. The browser transfer tests include encryption and
      network delay.
    </p>
  </div>
</details>
