<script lang="ts">
  import { Calculator, ChevronDown } from "@lucide/svelte";
  import Choice from "./Choice.svelte";
  import { estimate, fileSize, files, fmt, num, size } from "./data";

  let pb = $state(30);
  let mb = $state(1000);
  let gb = $state(100);
  let keep = $state(100);
  const sizes = [0.1, ...files];
  const model = $derived(estimate(pb, mb, gb, keep));
  const all = $derived(sizes.map((value) => ({ mb: value, ...estimate(pb, value, gb, keep) })));
</script>

<header class="intro">
  <div>
    <h1>Metadata capacity</h1>
    <p>PostgreSQL 19 · One database copy · Assumes files of the selected size</p>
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
<section class="panel sizing" aria-live="polite">
  <div class="breakout">
    <h2>Estimated metadata</h2>
    <div class="headline"><strong>{size(model.total)}</strong></div>
    <p class="note">{fmt(model.percent, 3)}% of user data · {num(model.count)} files</p>
  </div>
  <div class="costs">
    <div class="stack" aria-hidden="true">
      {#each model.costs as cost, i}
        <div class="item s{i}" style:width={(100 * cost.bytes) / model.total + "%"}></div>
      {/each}
    </div>
    <div class="legend">
      {#each model.costs as cost, i}
        <span><i class="s{i}"></i>{cost.name}<b>{size(cost.bytes)}</b></span>
      {/each}
    </div>
  </div>
</section>
<div class="panel series">
  <div class="section-head">
    <h2>Same data, different file sizes</h2>
    <div class="model-choices">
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
  <table>
    <thead>
      <tr>
        <th scope="col">File size</th><th scope="col">Files</th><th scope="col">Chunks</th>
        <th scope="col">Metadata</th><th scope="col">Share</th>
      </tr>
    </thead>
    <tbody>
      {#each all as row}
        <tr class={{ selected: mb === row.mb }}>
          <th scope="row">{fileSize(row.mb)}</th><td>{num(row.count)}</td><td>{num(row.chunks)}</td>
          <td>{size(row.total)}</td><td>{fmt(row.percent, 3)}%</td>
        </tr>
      {/each}
    </tbody>
  </table>
</div>
<p class="caption">
  This extrapolation excludes standby copies, backups, transaction logs and growth headroom.
</p>
<details>
  <summary>How the estimate is calculated</summary>
  <div class="method">
    <p>
      These are decimal units. At {pb} PB and {gb} GB per user the model assumes {num(model.users)} accounts.
      It multiplies the number of files, data chunks, log entries and accounts by the measured median bytes
      for each type. The history percentage sets the fraction of files with one retained signed batch.
    </p>
    <p>
      Fifteen PostgreSQL samples contained one million unique data chunks each. Separate samples
      measured manifests, batches and accounts. Each file size from 1 MB to 1 GB has nine browser
      samples. The model uses the average chunk count and the unit cost for the median number of
      chunks per file. A 100 kB file is assumed to use one chunk.
    </p>
    <p>
      One database copy includes indexes. Projected sizes exclude the encrypted payload itself. Real
      workloads vary with sharing, file history and reuse. The largest data volume here is a planning
      scenario.
    </p>
  </div>
</details>
