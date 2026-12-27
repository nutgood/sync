<script lang="ts">
  import { ChevronDown } from "@lucide/svelte";
  import Choice from "./Choice.svelte";
  import { clock, fmt, median, rows } from "./data";

  let { load }: { load: boolean } = $props();

  const browser = rows("small-writes", 150);
  const server = rows("write-load", 36);
  const operations = [
    { key: "drive", label: "Drive · One file" },
    { key: "drive-8", label: "Drive · Eight files" },
    { key: "counter", label: "SQLite · Add one" },
    { key: "put-1", label: "SDK · One file" },
    { key: "put-8", label: "SDK · Eight calls" },
  ];
  const links = [
    { key: "local", label: "Local", detail: "No added delay or bandwidth limit" },
    { key: "home", label: "Home", detail: "40 ms round trip · 50 Mbps up · 250 Mbps down" },
    { key: "remote", label: "Distant", detail: "150 ms round trip · 200 Mbps both ways" },
  ];
  const fileWork = [
    { key: "inline", label: "Small file" },
    { key: "append", label: "Log entry" },
  ];
  const pools = [{ key: "12", label: "12 (default)" }, { key: "64", label: "64" }];
  let operation = $state("drive");
  let link = $state("local");
  let work = $state("inline");
  let pool = $state("12");
  let repeat = $state(false);
  const followup = $derived(work === "inline" ? "minute" : "reversed");
  const scenario = $derived(pool === "64" && repeat ? followup : "paired");
  const selection = $derived(load
    ? [work, "commit-" + work].map(name =>
        server.filter(r => r.work === name && r.pool_per_replica === pool && r.scenario === scenario))
    : ["before", "after"].map(build =>
        browser.filter(r => r.build === build && r.profile === link && r.work === operation)));
  const names = $derived(load ? [work === "inline" ? "Staged" : "Log", "Commit"] : ["Before", "After"]);
  const field = (row: Record<string, string>, key: string) =>
    key === "retries" ? 100 * +row.retries / +row.n :
    key === "checkouts" ? +row.checkouts / +row.n : +row[key];
  const print = (key: string, v: number) => key.endsWith("_ms") ? clock(v / 1000) :
    key === "ops_per_sec" ? fmt(v, 0) + "/s" : fmt(v, 2);
  const metrics = $derived(load ? [
    ["ops_per_sec", "Writes per second"],
    ["p95_ms", "95th percentile"],
    ["median_ms", "Median time"],
    ["p99_ms", "99th percentile"],
    ["checkouts", "Pool checkouts per write"],
    ["retries", "Database retries per 100 writes"],
  ] : [
    ["elapsed_ms", "Time to save"],
    ["transactions", "Database transactions"],
    ["api", "API requests"],
    ["preflights", "Browser preflights"],
    ["writers", "Transactions open for writing"],
    ["statements", "SQL statements"],
  ]);
  const plots = $derived(metrics.map(([key, title]) => {
    const values = selection.map(list => median(list.map(r => field(r, key))));
    const percent = values[0] === 0 ? null : Math.round((values[1] / values[0] - 1) * 100);
    return { key, title, values, percent };
  }));
  let detail = $state("");
  const chosen = $derived(plots.find(plot => plot.key === detail) ?? plots[0]);
</script>

<div class="controls">
  {#if load}
    <div class="network">
      <span>Write</span>
      <Choice label="Type of write" value={work} options={fileWork} select={v => work = v} />
    </div>
    <div class="network">
      <span>Database connections</span>
      <Choice label="Database connections" value={pool} options={pools} select={v => pool = v} />
    </div>
    {#if pool === "64"}
      <div class="network">
        <span>{work === "inline" ? "Test length" : "Route order"}</span>
        <Choice label="Test conditions" value={scenario} options={work === "inline"
          ? [{key:"paired", label:"12 seconds"}, {key:"minute", label:"60 seconds"}]
          : [{key:"paired", label:"Log first"}, {key:"reversed", label:"Commit first"}]}
          select={v => repeat = v !== "paired"} />
      </div>
    {/if}
  {:else}
    <label class="network">
      <span>Action</span>
      <span class="select">
        <select aria-label="Save action" bind:value={operation}>
          {#each operations as item}
            <option value={item.key}>{item.label}</option>
          {/each}
        </select>
        <ChevronDown size={16} />
      </span>
    </label>
    <div class="network">
      <span>Network</span>
      <Choice label="Simulated link" value={link} options={links} select={v => link = v} />
    </div>
  {/if}
</div>

<div class="two writes" aria-live="polite">
  {#each plots.slice(0, 2) as plot, panel}
    <section class={["panel", {teal:panel === 1}]}>
      <h2>{plot.title}</h2>
      <div class="headline">
        <strong>{print(plot.key, plot.values[1])}</strong>
        {#if plot.percent !== null}
          <span class={["change", { flat:plot.percent === 0, loss:plot.key === "ops_per_sec" ? plot.percent < 0 : plot.percent > 0 }]}>
            {plot.percent > 0 ? "+" : ""}{fmt(plot.percent)}%
          </span>
        {/if}
      </div>
      <div class="bars">
        {#each plot.values as value, i}
          <div class={["bar-row", {prior:!i}]}>
            <span>{names[i]}</span>
            <div class="track" aria-hidden="true">
              <div class="fill" style:width={(100 * value / Math.max(...plot.values)) + "%"}></div>
            </div>
            <b>{print(plot.key, value)}</b>
          </div>
        {/each}
      </div>
    </section>
  {/each}
  <section class="panel">
    <h2>{load ? "Latency and database work" : "Work per save"}</h2>
    <table aria-label="Other measurements">
      <thead>
        <tr><th scope="col">Median</th>{#each names as name}<th scope="col">{name}</th>{/each}</tr>
      </thead>
      <tbody>
        {#each plots.slice(2) as plot}
          <tr>
            <th scope="row">{plot.title}</th>
            {#each plot.values as value}<td>{print(plot.key, value)}</td>{/each}
          </tr>
        {/each}
      </tbody>
    </table>
  </section>
  <section class="panel explanation">
    {#if load}
      <h2>What each client sends</h2>
      {#if work === "inline"}
        <p>Each account writes a new file with a 512-byte manifest. The staged route makes four requests. The new route sends the manifest and the signed change together.</p>
      {:else}
        <p>Each account signs a change with no file. Both routes take one request. The new route checks the session in the write transaction and returns the signed record.</p>
      {/if}
      {#if scenario === "minute"}
        <p>Each route starts with a fresh database. The same accounts keep writing through three one-minute runs.</p>
      {:else}
        <p>Each run lasts 12 seconds plus time to finish pending writes. Both routes use the same database. Each pair starts with {scenario === "reversed" ? "Commit" : work === "inline" ? "Staged" : "Log"}.</p>
      {/if}
      <p>In each run, 95 out of 100 writes finished within that run’s 95th percentile time.</p>
      <p class="hint">One local API server · {pool} connections · Local disk</p>
    {:else}
      <h2>{operation === "counter" ? "One counter change" : "How the files reach the server"}</h2>
      {#if operation === "counter"}
        <p>A browser updates one row in SQLite with live sync on. The server checks the session and saves the signed change in one transaction. The writer checks the reply.</p>
      {:else}
        {#if operation.startsWith("drive")}
          <p>Drive uploads {operation === "drive" ? "one 21-byte file" : "eight 21-byte files in one selection"}. Timing ends when Drive says “Synced”, shows the file and updates the storage meter.</p>
        {:else}
          <p>The app makes {operation === "put-1" ? "one save" : "eight independent saves at once"}. Each file is 21 bytes. Timing includes the wait for the server to confirm the save.</p>
        {/if}
        <p>The first transaction checks access and reserves space. The server saves the encrypted files. The second checks access again and publishes the change.</p>
      {/if}
      <p class="hint">{links.find(l => l.key === link)?.detail}</p>
    {/if}
  </section>
</div>
<details class="method write-runs">
  <summary>See individual runs and how to read them</summary>
  <label class="network">
    <span>Measure</span>
    <span class="select">
      <select aria-label="Individual runs" value={chosen.key} onchange={e => detail = e.currentTarget.value}>
        {#each plots as plot}<option value={plot.key}>{plot.title}</option>{/each}
      </select>
      <ChevronDown size={16} />
    </span>
  </label>
  <table aria-label="Values for each run">
    <thead><tr><th scope="col">Run</th>{#each names as name}<th scope="col">{name}</th>{/each}</tr></thead>
    <tbody>
      {#each selection[0] as run, i}
        <tr><th scope="row">{run.trial}</th>
          {#each selection as samples}<td>{print(chosen.key, field(samples[i], chosen.key))}</td>{/each}
        </tr>
      {/each}
    </tbody>
  </table>
  {#if load}
    <p>These figures are the median of three results for each route. A checkout means the server borrowed a database connection. Retries can raise that count. This test uses a native HTTP client and signed sample data on the same machine. It leaves out browser encryption and internet delays.</p>
  {:else}
    <p>Each test starts with a signed-in browser, a warm space and a separate API origin. The browser can reuse a recent preflight. A cold start can need extra requests. The link simulator adds delay and limits bandwidth in both directions.</p>
    <p>The counts include another 750 ms after the save, so delayed calls and background database work can appear. The timer excludes that interval. The CSV contains every observation.</p>
  {/if}
</details>

<style>
  .writes { font-variant-numeric: tabular-nums }
  .writes .bar-row { grid-template-columns: 55px 1fr 86px; gap: 10px }
  .writes .bar-row b { min-width: 0 }
  .writes table { margin-top: 10px }
  .writes th:first-child { padding-left: 0 }
  .writes td:last-child, .writes th:last-child { padding-right: 0 }
  .writes td { white-space: nowrap }
  .writes .change { padding-inline: 9px }
  .explanation p { margin-top: 10px; color:var(--secondary); text-wrap:pretty }
  .explanation p.hint { color: var(--dim) }
  .select, select { max-width: 100% }
  .method .network { margin-top: 8px }
  @media print {
    .write-runs .network { display: none }
    .write-runs { margin-top: 14px }
  }
  @media (max-width: 460px) {
    .network .select { flex: none }
    .writes .bar-row { grid-template-columns: 48px 1fr 73px; gap: 6px }
  }
</style>
