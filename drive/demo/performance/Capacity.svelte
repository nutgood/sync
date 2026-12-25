<script lang="ts">
  import { Calculator, ChevronDown } from "@lucide/svelte";
  import Choice from "./Choice.svelte";
  import { estimate, fileSize, files, fmt, num, size } from "./data";

  let pb = $state(30);
  let mb = $state(1000);
  let gb = $state(100);
  let keep = $state(100);
  let copies = $state(1);
  const sizes = [0.1, ...files];
  const databases = [
    { key: "postgres", name: "PostgreSQL 19", short: "PG 19" },
    { key: "foundationdb", name: "FoundationDB", short: "FDB" },
  ] as const;
  const all = $derived(sizes.map((value) => ({
    mb: value,
    models: databases.map((db) => estimate(db.key, pb, value, gb, keep, copies)),
  })));
  const current = $derived(all[sizes.indexOf(mb)].models);
  const maximum = $derived(Math.max(...current.map((model) => model.total)));
  const counts = $derived(current[0]);
</script>

<header class="intro">
  <div>
    <h1>Metadata capacity</h1>
    <p>{num(counts.count)} files · {num(counts.chunks + counts.count)} objects · {num(counts.users)} accounts</p>
  </div>
  <span class="pill violet"><Calculator size={17} /> Model estimate</span>
</header>
<div class="controls">
  <label class="volume">
    <span>User data <b>{pb} PB</b></span>
    <input
      type="range"
      min="1"
      max="30"
      step="1"
      aria-label="User data in petabytes"
      bind:value={pb}
    />
  </label>
  <Choice
    label="File size"
    value={String(mb)}
    select={(v) => (mb = Number(v))}
    options={sizes.map((n) => ({ key: String(n), label: fileSize(n) }))}
  />
</div>
<div class="two" aria-live="polite">
  {#each current as model, index}
    <section class="panel sizing">
      <h2>{databases[index].name}</h2>
      <div class="headline">
        <strong>{size(model.total)}</strong>
        <span class="hint">{fmt(model.percent, 3)}% of user data</span>
      </div>
      <div class="stack" aria-hidden="true">
        {#each model.costs as cost, i}
          <div class="item s{i}" style:width={(100 * cost.bytes) / maximum + "%"}></div>
        {/each}
      </div>
      <div class="legend">
        {#each model.costs as cost, i}
          <span><i class="s{i}"></i>{cost.name}<b>{size(cost.bytes)}</b></span>
        {/each}
      </div>
    </section>
  {/each}
</div>
<div class="panel series">
  <div class="section-head">
    <h2>Same data, different file sizes</h2>
    <div class="model-choices">
      <label class="select">
        <span class="sr-only">Database copies</span>
        <select bind:value={copies}>
          {#each [1, 2, 3] as n}<option value={n}>{n} {n === 1 ? "copy" : "copies"}</option>{/each}
        </select>
        <ChevronDown size={14} />
      </label>
      <label class="select">
        <span class="sr-only">Storage per account</span>
        <select bind:value={gb}>
          {#each [10, 100, 1000] as n}<option value={n}>{n} GB per user</option>{/each}
        </select>
        <ChevronDown size={14} />
      </label>
      <label class="select">
        <span class="sr-only">Retained log entries</span>
        <select bind:value={keep}>
          {#each [0, 10, 50, 100] as n}<option value={n}>{n}% history</option>{/each}
        </select>
        <ChevronDown size={14} />
      </label>
    </div>
  </div>
  <table class="comparison">
    <thead>
      <tr>
        <th scope="col">File size</th><th scope="col">Files</th><th scope="col">Objects</th>
        {#each databases as db}
          <th scope="col">
            <span class="long">{db.name}</span><abbr title={db.name}>{db.short}</abbr>
          </th>
        {/each}
      </tr>
    </thead>
    <tbody>
      {#each all as row}
        {const m = $derived(row.models[0])}
        <tr class={{ selected: mb === row.mb }}>
          <th scope="row">
            <button
              type="button"
              aria-label={"Model " + fileSize(row.mb)}
              aria-pressed={mb === row.mb}
              onclick={() => mb = row.mb}
            >{fileSize(row.mb)}</button>
          </th>
          <td>{num(m.count)}</td><td>{num(m.chunks + m.count)}</td>
          {#each row.models as model}<td>{size(model.total)}</td>{/each}
        </tr>
      {/each}
    </tbody>
  </table>
</div>
<p class="caption">
  {copies === 1 ? "One metadata copy" : copies + " identical metadata copies"} · Both bars use the same scale. Excludes file contents, backups, database logs and growth headroom.
</p>
<details>
  <summary>How the estimate is calculated</summary>
  <div class="method">
    <p>
      All units are decimal. Each file has a manifest plus unique data chunks. Those objects live
      in the bucket. The charts show their database records, plus file versions, signed batches
      and accounts. History is the share of files with one retained signed batch.
    </p>
    <p>
      Each database has three samples for each of five chunk distributions, with a million chunks
      per sample. Nine browser transfers per file size give the mean chunk count. The median count
      selects the distribution for estimating cost. A 100 kB file uses one chunk in this model.
    </p>
    <p>
      Each cost uses the median bytes per unit. PostgreSQL includes indexes and overflow storage.
      FoundationDB 7.4.8 includes the storage engine’s initial allocation in each sample.
      Multiplying by copies approximates replication. These projections do not establish a tested
      capacity or account for sharing, churn, compaction or recovery space.
    </p>
  </div>
</details>

<style>
  abbr { display: none }
  .sizing .headline { margin-block: 6px 14px }
  .sizing .stack { background: var(--line) }
  @media (max-width: 685px) {
    abbr { display: inline; text-decoration: none }
    .long { display: none }
  }
  @media (max-width: 460px) {
    .model-choices { display: grid; width: 100%; grid-template-columns: 2fr 3fr }
    .model-choices .select:last-child { grid-column: 1 / -1 }
    .model-choices select { width: 100%; min-width: 0 }
  }
</style>
