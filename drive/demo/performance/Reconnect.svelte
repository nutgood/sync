<script lang="ts">
  import Choice from "./Choice.svelte";
  import Pair from "./Pair.svelte";
  import { clock, fmt, median, reconnectSamples, sum, values } from "./data";

  const loads = [
    { key: "list", label: "List 1,000", clients: 1, spaces: 1000 },
    { key: "small", label: "1 × 20", clients: 1, spaces: 20 },
    { key: "large", label: "1 × 1,000", clients: 1, spaces: 1000 },
    { key: "shared", label: "8 × 1,000", clients: 8, spaces: 1000 },
  ];
  const profiles = [
    { key: "postgres", title: "PostgreSQL 19", short: "PG", tone: "blue" },
    { key: "delayed", title: "PostgreSQL 19 + 1 ms", short: "PG + 1 ms", tone: "violet" },
    { key: "foundationdb", title: "FoundationDB 7.4", short: "FDB", tone: "teal" },
  ] as const;
  const builds = ["before", "after"];
  const trials = [1, 2, 3, 4, 5];
  let load = $state("shared");
  const listing = $derived(load === "list");
  const selected = $derived(loads.find((row) => row.key === load)!);

  function study(profile: string, build: string) {
    const { clients, spaces } = selected;
    const filter = { profile, build, clients, spaces, work: listing ? "list" : "subscribe" };
    const elapsed = trials.map((trial) =>
      Math.max(...values(reconnectSamples, "elapsed_ms", { ...filter, trial }, clients)) / 1000);
    // The counter covers both replicas for the whole trial. Count it only once.
    const conflicts = listing ? 0 : sum(trials.map((trial) =>
      values(reconnectSamples, "trial_db_conflicts", { ...filter, trial, client: 0 }, 1)[0]));
    return { elapsed, conflicts };
  }
  const studies = $derived(profiles.map((profile) =>
    builds.map((build) => study(profile.key, build))));
  const scale = $derived(Math.max(...studies.flat().map((s) => median(s.elapsed))));
</script>

<div class="controls">
  <div class="network">
    <span>List or subscribe · clients × spaces</span>
    <Choice label="Reconnect workload" options={loads} value={load} select={(v) => load = v} />
  </div>
  <span class="hint">
    {#if listing}
      Median time to load a complete space list
    {:else}
      Median time until {selected.clients === 1 ? "the client gets" : "all eight clients get"} confirmation
    {/if}
  </span>
</div>
<div class="reconnect" aria-live="polite">
  {#each profiles as profile, i}
    <Pair title={profile.title} values={studies[i].map((s) => s.elapsed)}
      format={clock} tone={profile.tone} scaleMax={scale} />
  {/each}
</div>
<section class="panel series">
  <div class="section-head">
    <h2>Time by trial</h2>
    <span class="hint">Before → After</span>
  </div>
  <table>
    <thead>
      <tr>
        <th scope="col">Trial</th>
        {#each profiles as profile}
          <th scope="col"><span class="full">{profile.title}</span><span class="short">{profile.short}</span></th>
        {/each}
      </tr>
    </thead>
    <tbody>
      {#each trials as trial, t}
        <tr>
          <th scope="row">{trial}</th>
          {#each studies as pair}
            <td><span class="prior">{clock(pair[0].elapsed[t])}<span class="full"> → </span></span>
              <b>{clock(pair[1].elapsed[t])}</b></td>
          {/each}
        </tr>
      {/each}
    </tbody>
  </table>
</section>
<p class="caption">
  {#if listing}
    One client lists 1,000 spaces in a single authenticated HTTP request.
    Both builds check access to every space. The test verifies every returned ID in order.
  {:else}
    Each client resumes {fmt(selected.spaces, 0)} spaces over an authenticated WebSocket.
    The timer stops at the last acknowledgement. It excludes login, listing and downloading changes.
  {/if}
</p>
<details>
  <summary>How the two builds resume sync</summary>
  <div class="method">
    {#if listing}
    <p>
      The first build queries membership and log positions separately for each space.
      The second reads these rows in batches from the same database snapshot.
      The client can reuse unchanged positions on reconnect.
    </p>
    <p>
      One API replica creates the test data and the other serves the list.
      The delayed run adds 1 ms per PostgreSQL response. Trial zero warms the database.
    </p>
    {:else}
    <p>
      The first build records 12 positions per transaction. The second records up to 256 and
      reduces the group on commit conflicts. On PostgreSQL, different devices can now record
      positions in the same space concurrently.
    </p>
    <p>
      The APIs share a process. The eight-client test splits accounts evenly across replicas.
      The delayed test adds 1 ms to each PostgreSQL response. Trial zero warms the database.
      Both builds verify all 8,000 device positions after the last trial.
    </p>
    <p>
      Database conflicts over the five timed trials, including background work,
      were {#each profiles as p, i}{i ? ", " : ""}{p.short}
        {fmt(studies[i][0].conflicts, 0)} → {fmt(studies[i][1].conflicts, 0)}{/each}.
      Each client sent one request per trial.
    </p>
    {/if}
  </div>
</details>

<style>
  .reconnect { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 14px }
  .reconnect :global(.bar-row) { grid-template-columns: 48px 1fr 62px; gap: 8px }
  .reconnect :global(.bar-row b) { min-width: 0 }
  .prior { color: var(--secondary) }
  b { font-weight: 600 }
  .short { display: none }
  @media screen and (max-width: 940px) {
    .reconnect { grid-template-columns: 1fr; gap: 12px }
  }
  @media screen and (max-width: 640px) {
    .full { display: none }
    .short { display: inline }
    .prior { display: block }
  }
  @media screen and (max-width: 490px) {
    .network :global(.choices) { display: grid; grid-template-columns: 1fr 1fr; width: 100% }
  }
</style>
