<script lang="ts">
  import { FileText } from "@lucide/svelte";
  import { clock, docSamples, fmt, median, size, values } from "./data";
  import Pair from "./Pair.svelte";

  const series = (field: string) =>
    ["before", "after"].map((build) => values(docSamples, field, { build }));
  const payload = series("local_payload_bytes");
  const confirmation = series("save_confirmation_ms").map((ms) => ms.map((v) => v / 1000));
  const writes = series("local_draft_writes");
  const exact = docSamples.filter((r) => r.reopened_exact === "true").length;
  const versions = docSamples.every((r) => Number(r.published_versions) === 1);
</script>

<header class="intro">
  <div>
    <h1>Saving an Office document</h1>
    <p>Quick edit · 270 keystrokes in 30 seconds · Three runs per build</p>
  </div>
  <span class="pill"><FileText size={17} /> DOCX · {size(Number(docSamples[0].docx_bytes))}</span>
</header>
<div class="two">
  <Pair
    title="Local draft data written"
    values={payload}
    format={size}
    note="Includes the base document and subsequent edits."
  />
  <Pair
    title="Save confirmation time"
    values={confirmation}
    format={clock}
    tone="teal"
    note="From the Save command until confirmation."
  />
</div>
<div class="panel series">
  <div class="section-head">
    <h2>Every edit session</h2>
    <span class="hint">{exact} of {docSamples.length} documents reopened exactly</span>
  </div>
  <table class="drafts">
    <thead>
      <tr>
        <th scope="col">Run</th><th scope="col">Build</th><th scope="col">Draft writes</th>
        <th scope="col">Local data</th><th scope="col">Save</th>
      </tr>
    </thead>
    <tbody>
      {#each docSamples as r}
        <tr class={{ selected: r.build === "after" }}>
          <th scope="row">{r.run}</th><td>{r.build === "before" ? "Before" : "After"}</td>
          <td>{r.local_draft_writes}</td><td>{size(Number(r.local_payload_bytes))}</td>
          <td>{fmt(Number(r.save_confirmation_ms), 0)} ms</td>
        </tr>
      {/each}
    </tbody>
  </table>
</div>
<details>
  <summary>How the draft changed</summary>
  <div class="method">
    <p>
      In Chromium, Quick edit switched from complete snapshots to an encrypted base and small updates
      (aa35089). The median write count went from
      {median(writes[0])} to {median(writes[1])} as the amount of data per write fell. The local data totals
      exclude network traffic and storage engine overhead.
    </p>
    <p>
      {#if versions}Each run published one complete version.
      {/if}{" "}The test covers single-user DOCX editing. A different document, editor or browser may
      give different timings.
    </p>
  </div>
</details>
