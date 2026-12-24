<script lang="ts">
  import { clock, destinationSamples, median, size } from "./data";
  import { difference } from "./format";
  import Pair from "./Pair.svelte";

  const browsers = ["Firefox", "Chromium"];
  const labels = ["OPFS", "IndexedDB"];
  const workloads = [[24, 64_000], [1, 1e6], [1, 10e6], [1, 100e6]].map(([files, bytes]) => {
    const label = files > 1 ? files + " files" : size(bytes);
    const results = browsers.map(browser => {
      const rows = destinationSamples.filter(r =>
        r.browser === browser.toLowerCase() && +r.files === files && +r.file_bytes === bytes);
      const values = labels.map(dest => {
        const trials = rows.filter(r => r.output === dest.toLowerCase());
        if (trials.length !== 6 || trials.some((r, i) => +r.trial !== i + 1 || !(+r.setup_and_save_ms > 0)))
          throw Error("Missing or mismatched destination trials");
        return trials.map(r => +r.setup_and_save_ms);
      });
      const [opfs, db] = values.map(median);
      return {browser, version: rows[0].version, profile: rows[0].profile, values, change: 100 * (db / opfs - 1)};
    });
    return {label, results, title: files > 1 ? label + " × " + size(bytes) : label};
  });
  let current = $state.raw(workloads[0]);
  const elapsed = (ms: number) => clock(ms / 1000);
</script>

<div class="controls">
  <div class="network">
    <strong>{current.title}</strong>
    <span>1 Gbps · 10 ms RTT · SQLite and local files</span>
  </div>
  <span class="hint">Median of 6 trials including setup</span>
</div>
<div class="two" aria-live="polite">
  {#each current.results as result, i}
    <Pair
      title={result.browser + " " + result.version}
      values={result.values}
      format={elapsed}
      {labels}
      tone={i ? "teal" : "blue"}
      note={"IndexedDB save · " + (result.profile === "disk" ? "On-disk profile" : "Temporary profile")}
    />
  {/each}
</div>
<section class="panel series">
  <div class="section-head">
    <h2>IndexedDB save time compared with OPFS</h2>
  </div>
  <table class="comparison" aria-label="Change in download and save time">
    <thead>
      <tr>
        <th scope="col">Download</th>
        {#each browsers as browser}<th scope="col">{browser}</th>{/each}
      </tr>
    </thead>
    <tbody>
      {#each workloads as item}
        <tr class={{selected: item === current}}>
          <th scope="row">
            <button aria-pressed={item === current} onclick={() => (current = item)}>{item.label}</button>
          </th>
          {#each item.results as {change}}<td>{difference(change)}</td>{/each}
        </tr>
      {/each}
    </tbody>
  </table>
  <p class="caption">
    Negative values mean IndexedDB was faster. Compare destinations within each browser.
    <span class="explore">Select a download to see both times.</span>
  </p>
</section>

<details>
  <summary>Method<span class="explore">&nbsp;and individual trials</span></summary>
  <div class="method">
    <p>
      The same SDK downloaded each input into the origin private file system (OPFS) or a
      separate IndexedDB store with strict durability and blocks up to 4 MB. These are private
      copies inside the browser. The app checked every saved file after timing and deleted it.
    </p>
    <p>
      Timing starts before destination setup and ends when all output streams close.
      The 24-file and 1 MB tests each opened a new database. The 10 and 100 MB tests reused
      the open connection. Destination order alternated. Browser profiles and drivers differed.
    </p>
    {#each current.results as result}
      <table aria-label={result.browser + " trials for " + current.label}>
        <thead>
          <tr>
            <th scope="col">{result.browser}</th>
            {#each labels as label}<th scope="col">{label}</th>{/each}
          </tr>
        </thead>
        <tbody>
          {#each result.values[0] as time, i}
            <tr>
              <th scope="row">Trial {i + 1}</th>
              <td>{elapsed(time)}</td>
              <td>{elapsed(result.values[1][i])}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    {/each}
  </div>
</details>

<style>
  .network strong { color: var(--ink); font-size: 15px }
  .caption { margin: 10px 5px 2px }
  @media print {
    .explore { display: none }
  }
</style>
