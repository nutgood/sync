<script lang="ts">
  import Choice from "./Choice.svelte";
  import Pair from "./Pair.svelte";
  import { burstSamples, clock, fmt, median, values } from "./data";

  const builds = ["before", "after"];
  const readers = [1, 4, 8];
  const modes = [
    { key: "alternate", label: "Alternating", note: "Readers alternate between two API replicas with a full allowance." },
    { key: "random", label: "Random", note: "Four API replicas receive requests in a repeatable random order." },
    { key: "steady", label: "Steady", note: "Four API replicas receive randomly routed requests at a target of 40 per second." },
    { key: "busy", label: "Busy", note: "A prior debit of 64 requests leaves at most 136 available before the four-replica burst." },
  ];
  let mode = $state("alternate");
  let parallel = $state(1);
  const samples = (field: string) => builds.map((build) =>
    values(burstSamples, field, { mode, build, parallel }, 5));
  const duration = $derived(samples("seconds"));
  const commits = $derived(samples("traffic_commits"));
  const details = $derived(["prepaid_grants", "mean_budget_ms", "median_ms", "p95_ms"]
    .map((field) => samples(field).map(median)));
  const ms = (n: number) => fmt(n, 2) + " ms";
</script>

<div class="controls">
  <div class="network">
    <span>Parallel reads</span>
    <Choice label="Parallel reads" options={readers.map((n) => ({ label: String(n), key: String(n) }))}
      value={String(parallel)} select={(v) => parallel = Number(v)} />
  </div>
  <Choice label="Account traffic" value={mode} options={modes} select={(v) => mode = v} />
</div>
<div class="two" aria-live="polite">
  {#if mode === "steady"}
    <Pair title="p95 read time at 40 requests/s" values={samples("p95_ms")} format={ms} />
  {:else}
    <Pair title="Time for 128 verified reads" values={duration} format={clock} />
  {/if}
  <Pair title="Database writes for rate limits" values={commits} format={(v) => fmt(v, 0)} tone="teal" />
</div>
<section class="panel series">
  <div class="section-head">
    <h2>Read latency and budget checks</h2>
    <span class="hint">Medians of five trials · Each read returns 256 KiB</span>
  </div>
  <table>
    <thead>
      <tr>
        <th scope="col">Build</th><th scope="col">Prepaid reads</th>
        <th scope="col">Mean budget wait</th><th scope="col">Median read</th><th scope="col">p95 read</th>
      </tr>
    </thead>
    <tbody>
      {#each ["Before", "After"] as label, i}
        <tr>
          <th scope="row">{label}</th>
          {#each details as pair, field}
            <td>{field ? ms(pair[i]) : pair[i] + " / 128"}</td>
          {/each}
        </tr>
      {/each}
    </tbody>
  </table>
</section>
<p class="caption">
  {modes.find((m) => m.key === mode)?.note}
  The account limit is 50 requests per second with a burst of 200.
</p>
<details>
  <summary>How the two builds handle requests</summary>
  <div class="method">
    <p>
      Both versions can debit a group of waiting requests in one transaction. The second can also
      pay for a few upcoming requests. Using those permits still checks the database and file
      permissions. The budget wait is part of total read time.
    </p>
    <p>
      All 128 reads use one signed account and a warm object. Both builds use the
      same seven FoundationDB processes and S3 service on one host. The test alternates build order,
      uses a new account for each group and verifies every response. The charts use separate scales.
    </p>
    <table>
      <thead>
        <tr>
          <th scope="col">Trial</th><th scope="col">Time</th><th scope="col">Writes</th>
          <th scope="col">Prepaid</th><th scope="col">p95 read</th>
        </tr>
      </thead>
      <tbody>
        {#each ["Before", "After"] as label, i}
          {#each duration[i] as seconds, trial}
            <tr>
              <th scope="row">{label} · {trial + 1}</th><td>{clock(seconds)}</td>
              <td>{commits[i][trial]}</td><td>{samples("prepaid_grants")[i][trial]}</td>
              <td>{ms(samples("p95_ms")[i][trial])}</td>
            </tr>
          {/each}
        {/each}
      </tbody>
    </table>
  </div>
</details>
